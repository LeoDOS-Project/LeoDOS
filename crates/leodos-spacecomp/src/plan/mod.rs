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

#[cfg(any(feature = "cfs", test))]
#[derive(Clone, Copy)]
pub(crate) struct PlanLimits {
    pub role_entries: usize,
    pub outgoing_connections: usize,
    pub incoming_connections: usize,
    pub local_messages: usize,
    pub input_channels: usize,
    pub role_tasks: usize,
}

#[cfg(any(feature = "cfs", test))]
#[derive(Default)]
struct NodeRequirements {
    collectors: usize,
    mappers: usize,
    reducers: usize,
    outgoing_connections: usize,
    incoming_connections: usize,
    local_messages: usize,
}

#[cfg(any(feature = "cfs", test))]
impl<const N: usize> Plan<N> {
    pub(crate) fn validate_limits(
        &self,
        coordinator: Point,
        limits: PlanLimits,
    ) -> Result<(), &'static str> {
        for point in self
            .collectors
            .iter()
            .chain(self.mappers.iter())
            .chain(core::iter::once(&self.reducer))
            .chain(core::iter::once(&coordinator))
        {
            let required = self.requirements_at(*point, coordinator)?;
            if required.collectors > limits.role_entries
                || required.mappers > limits.role_entries
                || required.reducers > limits.role_entries
            {
                return Err("plan exceeds role entry capacity");
            }
            if required.mappers + required.reducers > limits.input_channels {
                return Err("plan exceeds input channel capacity");
            }
            if required.collectors + required.mappers + required.reducers > limits.role_tasks {
                return Err("plan exceeds role task capacity");
            }
            if required.outgoing_connections > limits.outgoing_connections {
                return Err("plan exceeds outgoing connection capacity");
            }
            if required.incoming_connections > limits.incoming_connections {
                return Err("plan exceeds incoming connection capacity");
            }
            if required.local_messages > limits.local_messages {
                return Err("plan requires local message capacity");
            }
        }
        Ok(())
    }

    fn requirements_at(
        &self,
        point: Point,
        coordinator: Point,
    ) -> Result<NodeRequirements, &'static str> {
        let collectors = self
            .collectors
            .iter()
            .filter(|collector| **collector == point)
            .count();
        let mappers = self
            .mappers
            .iter()
            .filter(|mapper| **mapper == point)
            .count();
        let reducers = usize::from(self.reducer == point);

        let mut role_outputs = reducers;
        let mut mapper_and_reducer_outputs = reducers;
        let mut incoming_data = 0;
        let mut local_messages = 0;

        for (collector_index, collector) in self.collectors.iter().enumerate() {
            let mapper_index = *self
                .assignment
                .get(collector_index)
                .ok_or("plan has no mapper for a collector")?;
            let mapper = *self
                .mappers
                .get(mapper_index)
                .ok_or("plan identifies an unknown mapper")?;

            if *collector == point && mapper != point {
                role_outputs += 1;
            }
            if mapper == point && *collector != point {
                incoming_data += 1;
            }
            if *collector == mapper && *collector == point {
                local_messages = 1;
            }
        }

        for mapper in &self.mappers {
            if *mapper == point && self.reducer != point {
                role_outputs += 1;
                mapper_and_reducer_outputs += 1;
            }
            if self.reducer == point && *mapper != point {
                incoming_data += 1;
            }
            if *mapper == self.reducer && *mapper == point {
                local_messages = 1;
            }
        }

        let remote_readiness = usize::from(point != coordinator && mappers + reducers > 0);
        let remote_assignment =
            usize::from(point == coordinator && self.has_remote_assignment(coordinator));
        let outgoing_connections = role_outputs
            .max(mapper_and_reducer_outputs + remote_readiness)
            .max(mapper_and_reducer_outputs + remote_assignment);

        let assignment_connections =
            usize::from(point != coordinator) * (collectors + mappers + reducers);
        let readiness_connections = usize::from(
            point == coordinator
                && (self.reducer != coordinator
                    || self.mappers.iter().any(|mapper| *mapper != coordinator)),
        );
        let submission_connection = usize::from(point == coordinator);
        let incoming_connections =
            assignment_connections + incoming_data + readiness_connections + submission_connection;

        if point == coordinator && collectors + mappers + reducers > 0 {
            local_messages = 1;
        }

        Ok(NodeRequirements {
            collectors,
            mappers,
            reducers,
            outgoing_connections,
            incoming_connections,
            local_messages,
        })
    }

    fn has_remote_assignment(&self, coordinator: Point) -> bool {
        self.reducer != coordinator
            || self.mappers.iter().any(|mapper| *mapper != coordinator)
            || self
                .collectors
                .iter()
                .any(|collector| *collector != coordinator)
    }
}

impl Job {
    /// Plans this job, producing collector/mapper assignments and
    /// reducer placement. `N` is the maximum number of satellites that can
    /// participate (compile-time bound for heapless allocation).
    pub fn plan<const N: usize>(
        &self,
        shell: Shell,
        los_node: Point,
        time_s: u32,
    ) -> Result<Plan<N>, &'static str> {
        let projection = Projection::new(shell);

        let all_covering: Vec<Point, N> = projection.satellites_in_geo_aoi(&self.geo_aoi(), time_s);
        if all_covering.is_empty() {
            return Err("no satellites cover the AOI");
        }

        let collectors = if self.ascending_only() {
            filter_ascending(&projection, &all_covering, time_s)
        } else {
            all_covering
        };
        if collectors.is_empty() {
            return Err("no satellites match direction constraint");
        }

        let grid_aoi = projection
            .geo_to_grid_aoi(&self.geo_aoi(), time_s)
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

fn filter_ascending<const N: usize>(
    projection: &Projection,
    points: &Vec<Point, N>,
    time_s: u32,
) -> Vec<Point, N> {
    let mut result = Vec::new();
    for &point in points {
        if projection.is_ascending(point, time_s) {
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

    let cost = |collector: usize, mapper: usize| {
        collectors.get(collector).map_or(0, |&point| {
            cost_model.cost(&shell.torus, point, mappers[mapper]) as i128
        })
    };

    let raw = match job.solver() {
        AssignmentSolver::Hungarian => {
            let mut s = Hungarian::<i128, MAX>::new();
            s.solve(mappers.len(), cost)
        }
        AssignmentSolver::JonkerVolgenant => {
            let mut s = JonkerVolgenant::<i128, MAX>::new();
            s.solve(mappers.len(), cost)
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
    use leodos_protocols::network::isl::projection::Projection;
    use leodos_protocols::network::isl::torus::Torus;

    fn test_shell() -> Shell {
        let torus = Torus::new(20, 72);
        Shell::new(torus, 550_000.0, 87.0, 0.0, 0.0, 0)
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
        let assignment = solver.solve(4, |i, j| matrix[i][j]);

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
        let assignment = solver.solve(3, |i, j| matrix[i][j]);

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

        let result = job.plan::<64>(shell, Point::new(0, 0), 0);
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
    fn plan_projects_the_aoi_at_the_supplied_time() {
        let shell = Shell::new(Torus::new(4, 8), 550_000.0, 87.0, 2.0, 30.0, 1_000);
        let target = Point::new(0, 0);
        let position = Projection::new(shell).nadir(target, 1_600);
        let job = Job::builder()
            .geo_aoi(GeoAoi::new(
                LatLon::new(position.lat_deg + 2.0, position.lon_deg - 2.0),
                LatLon::new(position.lat_deg - 2.0, position.lon_deg + 2.0),
            ))
            .data_volume_bytes(1_000)
            .build();

        let plan = job.plan::<64>(shell, target, 1_600).unwrap();

        assert!(plan.collectors.contains(&target));
    }

    #[test]
    fn test_assignment_considers_all_mapper_candidates() {
        let shell = Shell::new(Torus::new(8, 8), 550_000.0, 87.0, 0.0, 0.0, 0);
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

    fn collocated_plan() -> Plan<4> {
        let point = Point::new(0, 0);
        Plan {
            collectors: Vec::from_slice(&[point]).unwrap(),
            mappers: Vec::from_slice(&[point]).unwrap(),
            assignment: Vec::from_slice(&[0]).unwrap(),
            reducer: point,
            grid_aoi: Aoi::new(point, point),
            estimated_cost: 0,
        }
    }

    fn limits() -> PlanLimits {
        PlanLimits {
            role_entries: 1,
            outgoing_connections: 1,
            incoming_connections: 1,
            local_messages: 1,
            input_channels: 2,
            role_tasks: 3,
        }
    }

    #[test]
    fn collocated_plan_fits_exact_limits() {
        let plan = collocated_plan();
        assert_eq!(plan.validate_limits(Point::new(0, 0), limits()), Ok(()));
    }

    #[test]
    fn plan_rejects_insufficient_role_task_capacity() {
        let plan = collocated_plan();
        assert_eq!(
            plan.validate_limits(
                Point::new(0, 0),
                PlanLimits {
                    role_tasks: 2,
                    ..limits()
                }
            ),
            Err("plan exceeds role task capacity")
        );
    }

    #[test]
    fn plan_rejects_insufficient_input_channel_capacity() {
        let plan = collocated_plan();
        assert_eq!(
            plan.validate_limits(
                Point::new(0, 0),
                PlanLimits {
                    input_channels: 1,
                    ..limits()
                }
            ),
            Err("plan exceeds input channel capacity")
        );
    }

    #[test]
    fn plan_rejects_missing_local_message_capacity() {
        let plan = collocated_plan();
        assert_eq!(
            plan.validate_limits(
                Point::new(0, 0),
                PlanLimits {
                    local_messages: 0,
                    ..limits()
                }
            ),
            Err("plan requires local message capacity")
        );
    }

    #[test]
    fn plan_counts_remote_connections_before_assignment() {
        let mut plan = collocated_plan();
        plan.mappers[0] = Point::new(0, 1);
        plan.reducer = Point::new(0, 2);
        let coordinator = Point::new(0, 3);
        let generous = PlanLimits {
            role_entries: 1,
            outgoing_connections: 2,
            incoming_connections: 4,
            local_messages: 1,
            input_channels: 1,
            role_tasks: 1,
        };

        assert_eq!(plan.validate_limits(coordinator, generous), Ok(()));
        assert_eq!(
            plan.validate_limits(
                coordinator,
                PlanLimits {
                    incoming_connections: 2,
                    ..generous
                }
            ),
            Ok(())
        );
        assert_eq!(
            plan.validate_limits(
                coordinator,
                PlanLimits {
                    incoming_connections: 1,
                    ..generous
                }
            ),
            Err("plan exceeds incoming connection capacity")
        );
        assert_eq!(
            plan.validate_limits(
                coordinator,
                PlanLimits {
                    outgoing_connections: 1,
                    ..generous
                }
            ),
            Err("plan exceeds outgoing connection capacity")
        );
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

        let center_plan = job.plan::<64>(shell, los, 0).unwrap();
        let los_job = Job::builder()
            .geo_aoi(GeoAoi::new(
                LatLon::new(10.0, -5.0),
                LatLon::new(-10.0, 5.0),
            ))
            .data_volume_bytes(1_000_000)
            .reducer_placement(ReducerPlacement::LineOfSight)
            .build();
        let los_plan = los_job.plan::<64>(shell, los, 0).unwrap();

        assert!(
            center_plan.estimated_cost <= los_plan.estimated_cost,
            "center {} should be <= LOS {}",
            center_plan.estimated_cost,
            los_plan.estimated_cost
        );
    }
}
