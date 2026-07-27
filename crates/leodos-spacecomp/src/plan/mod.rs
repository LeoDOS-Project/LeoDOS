//! SpaceCoMP job planning (Section II of the paper).
//!
//! Given a job request and orbital shell configuration, produces a complete
//! execution plan: which satellites collect, which map, where to reduce, and
//! the optimal collector-to-mapper assignment via bipartite matching.

/// Assignment solver trait and implementations.
pub mod assignment;
/// Job cost estimation.
pub mod cost;
/// Point-to-point distance/cost models for the assignment solver.
pub mod distance;

pub use assignment::hungarian::Hungarian;
pub use assignment::lapjv::JonkerVolgenant;
pub use assignment::{Bounded, Solver};
pub use cost::hop_distance;
pub use distance::manhattan::ManhattanCost;
pub use distance::spacecomp::SpaceCompCost;
pub use distance::CostModel;
pub use leodos_protocols::network::isl::aoi::Aoi;

use heapless::Vec;

use crate::job::{AssignmentSolver, Job, ReducerPlacement};
use leodos_protocols::network::isl::projection::Projection;
use leodos_protocols::network::isl::shell::Shell;
use leodos_protocols::network::isl::torus::Point;

/// The result of planning a SpaceCoMP job.
#[derive(Debug, Clone)]
pub struct Plan<const N: usize> {
    /// Satellite positions assigned as data collectors.
    pub collectors: Vec<Point, N>,
    /// Satellite positions assigned as data mappers.
    pub mappers: Vec<Point, N>,
    /// Collector-to-mapper assignment: `assignment[i]` is the mapper index for collector `i`.
    pub assignment: Vec<usize, N>,
    /// Position of the reducer satellite.
    pub reducer: Point,
    /// Grid-space bounding box of the area of interest.
    pub grid_aoi: Aoi,
    /// Estimated total job cost in microseconds.
    pub estimated_cost: u64,
}

impl Job {
    /// Plans this job, producing collector/mapper assignments and
    /// reducer placement. `N` is the maximum number of satellites that can
    /// participate (compile-time bound for heapless allocation).
    pub fn plan<const N: usize>(
        &self,
        shell: Shell,
        los_node: Point,
    ) -> Result<Plan<N>, &'static str> {
        let projection = Projection::new(shell);

        let all_covering: Vec<Point, N> = projection.satellites_in_geo_aoi(&self.geo_aoi());
        if all_covering.is_empty() {
            return Err("no satellites cover the AOI");
        }

        let collectors = if self.ascending_only() {
            filter_ascending(shell, &all_covering)
        } else {
            all_covering
        };
        if collectors.is_empty() {
            return Err("no satellites match direction constraint");
        }

        let grid_aoi = projection
            .geo_to_grid_aoi(&self.geo_aoi())
            .ok_or("failed to compute grid AOI")?;

        let candidate_mappers = select_mappers::<N>(shell, &grid_aoi);
        if candidate_mappers.len() < collectors.len() {
            return Err("not enough mapper nodes for collectors");
        }

        let (mappers, assignment) =
            solve_assignment::<N>(shell, &collectors, &candidate_mappers, self)?;

        let reducer = match self.reducer_placement() {
            ReducerPlacement::LineOfSight => los_node,
            ReducerPlacement::CenterOfAoi => grid_aoi.center(&shell.torus),
        };

        let estimated_cost = self.estimated_cost(
            &shell.torus,
            collectors.as_slice(),
            mappers.as_slice(),
            assignment.as_slice(),
            reducer,
            los_node,
        );

        Ok(Plan {
            collectors,
            mappers,
            assignment,
            reducer,
            grid_aoi,
            estimated_cost,
        })
    }
}

fn filter_ascending<const N: usize>(shell: Shell, points: &Vec<Point, N>) -> Vec<Point, N> {
    let half = shell.torus.num_orbs / 2;
    let mut result = Vec::new();
    for &point in points {
        if point.orb < half {
            if result.push(point).is_err() {
                break;
            };
        }
    }
    result
}

fn select_mappers<const N: usize>(shell: Shell, grid_aoi: &Aoi) -> Vec<Point, N> {
    let mut mappers = Vec::new();
    for x in 0..shell.torus.num_sats {
        for y in 0..shell.torus.num_orbs {
            let point = Point::new(y, x);
            if grid_aoi.contains(&shell.torus, point) {
                if mappers.push(point).is_err() {
                    return mappers;
                }
            }
        }
    }
    mappers
}

fn solve_assignment<const N: usize>(
    shell: Shell,
    collectors: &Vec<Point, N>,
    mappers: &Vec<Point, N>,
    job: &Job,
) -> Result<(Vec<Point, N>, Vec<usize, N>), &'static str> {
    const MAX: usize = 64;

    if collectors.len() > MAX || mappers.len() > MAX {
        return Err("problem size exceeds solver capacity");
    }

    let cost_model = SpaceCompCost {
        data_volume_bytes: job.data_volume_bytes(),
        ..Default::default()
    };

    let mut cost_matrix = [[0i128; MAX]; MAX];
    for (i, &collector) in collectors.iter().enumerate() {
        for (j, &mapper) in mappers.iter().enumerate() {
            cost_matrix[i][j] = cost_model.cost(&shell.torus, collector, mapper) as i128;
        }
    }

    let raw = match job.solver() {
        AssignmentSolver::Hungarian => {
            let mut s = Hungarian::<i128, MAX>::new();
            s.solve(&cost_matrix, mappers.len())
        }
        AssignmentSolver::JonkerVolgenant => {
            let mut s = JonkerVolgenant::<i128, MAX>::new();
            s.solve(&cost_matrix, mappers.len())
        }
    };

    let mut selected_mappers = Vec::new();
    let mut selected_indices: Vec<usize, N> = Vec::new();
    let mut assignment = Vec::new();

    for &candidate_idx in raw.iter().take(collectors.len()) {
        if candidate_idx >= mappers.len() {
            return Err("assignment solver returned an invalid mapper");
        }

        let selected_idx = if let Some(idx) = selected_indices
            .iter()
            .position(|&idx| idx == candidate_idx)
        {
            idx
        } else {
            selected_indices
                .push(candidate_idx)
                .map_err(|_| "selected mapper list exceeds capacity")?;
            selected_mappers
                .push(mappers[candidate_idx])
                .map_err(|_| "selected mapper list exceeds capacity")?;
            selected_mappers.len() - 1
        };

        if assignment.push(selected_idx).is_err() {
            return Err("assignment result exceeds capacity");
        }
    }

    Ok((selected_mappers, assignment))
}

#[cfg(test)]
mod tests {
    use super::*;
    use leodos_protocols::network::isl::geo::{GeoAoi, LatLon};
    use leodos_protocols::network::isl::torus::Torus;

    fn test_shell() -> Shell {
        let torus = Torus::new(20, 72);
        Shell::new(torus, 550_000.0, 87.0)
    }

    #[test]
    fn test_full_workflow() {
        let torus = Torus::new(4, 4);
        let cost_model = ManhattanCost { hop_cost: 10 };

        let tasks = [
            Point::new(0, 0),
            Point::new(1, 1),
            Point::new(2, 2),
            Point::new(3, 3),
        ];

        let processors = [
            Point::new(0, 1),
            Point::new(1, 0),
            Point::new(2, 3),
            Point::new(3, 2),
        ];

        let mut matrix = [[0u32; 8]; 8];
        for (i, &task) in tasks.iter().enumerate() {
            for (j, &proc) in processors.iter().enumerate() {
                matrix[i][j] = cost_model.cost(&torus, task, proc);
            }
        }

        let mut solver = Hungarian::<u32, 8>::new();
        let assignment = solver.solve(&matrix, 4);

        assert_eq!(assignment.len(), 4);

        let total: u32 = assignment
            .iter()
            .enumerate()
            .map(|(i, &j)| matrix[i][j])
            .sum();

        assert_eq!(total, 10 * 4);
    }

    #[test]
    fn test_optimal_assignment_diagonal() {
        let torus = Torus::new(4, 4);
        let cost_model = ManhattanCost { hop_cost: 1 };

        let tasks = [Point::new(0, 0), Point::new(1, 1), Point::new(2, 2)];
        let processors = [Point::new(0, 0), Point::new(1, 1), Point::new(2, 2)];

        let mut matrix = [[0u32; 4]; 4];
        for (i, &task) in tasks.iter().enumerate() {
            for (j, &proc) in processors.iter().enumerate() {
                matrix[i][j] = cost_model.cost(&torus, task, proc);
            }
        }

        let mut solver = Hungarian::<u32, 4>::new();
        let assignment = solver.solve(&matrix, 3);

        let total: u32 = assignment
            .iter()
            .enumerate()
            .map(|(i, &j)| matrix[i][j])
            .sum();

        assert_eq!(total, 0);
    }

    #[test]
    fn test_plan_produces_valid_assignment() {
        let shell = test_shell();

        let job = Job::builder()
            .geo_aoi(GeoAoi::new(
                LatLon::new(10.0, -5.0),
                LatLon::new(-10.0, 5.0),
            ))
            .data_volume_bytes(1_000_000)
            .build();

        let result = job.plan::<64>(shell, Point::new(0, 0));
        assert!(result.is_ok(), "plan failed: {:?}", result.err());

        let p = result.unwrap();
        assert!(!p.collectors.is_empty());
        assert_eq!(p.mappers.len(), p.collectors.len());
        assert_eq!(p.assignment.len(), p.collectors.len());
        assert!(
            (0..p.mappers.len()).all(|mapper| p.assignment.contains(&mapper)),
            "every selected mapper must receive a collector assignment"
        );
    }

    #[test]
    fn test_assignment_considers_all_mapper_candidates() {
        let shell = Shell::new(Torus::new(8, 8), 550_000.0, 87.0);
        let collectors: Vec<Point, 4> =
            Vec::from_slice(&[Point::new(0, 0), Point::new(0, 1)]).unwrap();
        let candidates: Vec<Point, 4> = Vec::from_slice(&[
            Point::new(4, 4),
            Point::new(3, 3),
            Point::new(0, 0),
            Point::new(0, 1),
        ])
        .unwrap();

        for solver in [
            AssignmentSolver::Hungarian,
            AssignmentSolver::JonkerVolgenant,
        ] {
            let job = Job::builder()
                .geo_aoi(GeoAoi::new(
                    LatLon::new(10.0, -5.0),
                    LatLon::new(-10.0, 5.0),
                ))
                .data_volume_bytes(1_000_000)
                .solver(solver)
                .build();

            let (mappers, assignment) =
                solve_assignment(shell, &collectors, &candidates, &job).unwrap();

            assert_eq!(mappers.as_slice(), collectors.as_slice());
            assert_eq!(assignment.as_slice(), &[0, 1]);
        }
    }

    #[test]
    fn test_center_reducer_cheaper_than_los() {
        let shell = test_shell();

        let job = Job::builder()
            .geo_aoi(GeoAoi::new(
                LatLon::new(10.0, -5.0),
                LatLon::new(-10.0, 5.0),
            ))
            .data_volume_bytes(1_000_000)
            .reducer_placement(ReducerPlacement::CenterOfAoi)
            .build();

        let los = Point::new(0, 36);

        let center_plan = job.plan::<64>(shell, los).unwrap();
        let los_job = Job::builder()
            .geo_aoi(GeoAoi::new(
                LatLon::new(10.0, -5.0),
                LatLon::new(-10.0, 5.0),
            ))
            .data_volume_bytes(1_000_000)
            .reducer_placement(ReducerPlacement::LineOfSight)
            .build();
        let los_plan = los_job.plan::<64>(shell, los).unwrap();

        assert!(
            center_plan.estimated_cost <= los_plan.estimated_cost,
            "center {} should be <= LOS {}",
            center_plan.estimated_cost,
            los_plan.estimated_cost
        );
    }
}
