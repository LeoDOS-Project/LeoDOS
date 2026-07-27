//! End-to-end MapReduce job cost calculation.
//!
//! Computes total job cost combining map and reduce phases (Equations 15-17):
//!
//! ```text
//! C = C_m + C_r
//!
//! C_m = Σ (m_p × K + h_i × t_h + S(d_col→map, V))
//!
//! C_r = r_p × K
//!     + S(d_red→los, kV/(F_M F_R))
//!     + Σ S(d_map→red, V/F_M)
//! ```

use crate::job::Job;
use leodos_protocols::network::isl::torus::{Point, Torus};

use super::SpaceCompCost;

const BASE_PROCESSING_US: u64 = 1000;

fn output_volume(input_bytes: u64, reduction_factor: f32) -> u64 {
    if !reduction_factor.is_finite() || reduction_factor <= 0.0 {
        return u64::MAX;
    }

    let output = libm::ceil(input_bytes as f64 / reduction_factor as f64);
    if output >= u64::MAX as f64 {
        u64::MAX
    } else {
        output as u64
    }
}

/// Returns the Manhattan distance (minimum hops) between two points on the torus.
pub fn hop_distance(torus: &Torus, from: Point, to: Point) -> u32 {
    let dx = Torus::distance(from.sat, to.sat, torus.num_sats).min(Torus::distance(
        to.sat,
        from.sat,
        torus.num_sats,
    ));
    let dy = Torus::distance(from.orb, to.orb, torus.num_orbs).min(Torus::distance(
        to.orb,
        from.orb,
        torus.num_orbs,
    ));
    (dx + dy) as u32
}

impl Job {
    /// Computes the total map-phase cost across all collector-mapper pairs.
    pub fn map_cost(
        &self,
        torus: &Torus,
        collectors: &[Point],
        mappers: &[Point],
        assignment: &[usize],
    ) -> u64 {
        let processing = (self.map_processing_factor() * BASE_PROCESSING_US as f32) as u64;
        let communication = SpaceCompCost::default();

        collectors
            .iter()
            .enumerate()
            .map(|(i, &collector)| {
                let mapper = mappers[assignment[i]];
                processing.saturating_add(communication.communication_cost(
                    torus,
                    collector,
                    mapper,
                    self.data_volume_bytes(),
                ))
            })
            .fold(0u64, |acc, cost| acc.saturating_add(cost))
    }

    /// Computes the reduce-phase cost including aggregation and result delivery.
    pub fn reduce_cost(&self, torus: &Torus, mappers: &[Point], reducer: Point, los: Point) -> u64 {
        let processing = (self.reduce_processing_factor() * BASE_PROCESSING_US as f32) as u64;
        let communication = SpaceCompCost::default();
        let mapper_output_bytes =
            output_volume(self.data_volume_bytes(), self.map_reduction_factor());
        let reducer_input_bytes = mapper_output_bytes.saturating_mul(mappers.len() as u64);
        let result_bytes = output_volume(reducer_input_bytes, self.reduce_reduction_factor());

        let reducer_to_los = communication.communication_cost(torus, reducer, los, result_bytes);

        let aggregation: u64 = mappers
            .iter()
            .map(|&mapper| {
                communication.communication_cost(torus, mapper, reducer, mapper_output_bytes)
            })
            .fold(0u64, |acc, cost| acc.saturating_add(cost));

        processing
            .saturating_add(reducer_to_los)
            .saturating_add(aggregation)
    }

    /// Computes the total job cost as the sum of map and reduce costs.
    pub fn estimated_cost(
        &self,
        torus: &Torus,
        collectors: &[Point],
        mappers: &[Point],
        assignment: &[usize],
        reducer: Point,
        los: Point,
    ) -> u64 {
        let map = self.map_cost(torus, collectors, mappers, assignment);
        let reduce = self.reduce_cost(torus, mappers, reducer, los);
        map.saturating_add(reduce)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use leodos_protocols::network::isl::geo::{GeoAoi, LatLon};

    fn test_job() -> Job {
        Job::builder()
            .geo_aoi(GeoAoi::new(
                LatLon::new(10.0, -5.0),
                LatLon::new(-10.0, 5.0),
            ))
            .data_volume_bytes(1_000_000)
            .build()
    }

    #[test]
    fn test_map_cost_same_location() {
        let torus = Torus::new(8, 8);
        let job = test_job();
        let collectors = [Point::new(1, 1), Point::new(2, 2)];
        let mappers = [Point::new(1, 1), Point::new(2, 2)];
        let assignment = [0, 1];

        let cost = job.map_cost(&torus, &collectors, &mappers, &assignment);
        let expected = 2 * BASE_PROCESSING_US;
        assert_eq!(cost, expected);
    }

    #[test]
    fn test_map_cost_with_hops() {
        let torus = Torus::new(8, 8);
        let job = test_job();
        let collectors = [Point::new(0, 0)];
        let mappers = [Point::new(2, 2)];
        let assignment = [0];

        let cost = job.map_cost(&torus, &collectors, &mappers, &assignment);
        assert!(cost > BASE_PROCESSING_US);
    }

    #[test]
    fn test_reduce_cost() {
        let torus = Torus::new(8, 8);
        let job = test_job();
        let mappers = [Point::new(1, 1), Point::new(3, 3)];
        let reducer = Point::new(2, 2);
        let los = Point::new(0, 0);

        let cost = job.reduce_cost(&torus, &mappers, reducer, los);
        assert!(cost > BASE_PROCESSING_US);
    }

    #[test]
    fn test_reduction_factors_reduce_their_respective_transfer_costs() {
        let torus = Torus::new(8, 8);
        let mappers = [Point::new(1, 1), Point::new(3, 3)];
        let reducer = Point::new(2, 2);
        let los = Point::new(0, 0);

        let unreduced = Job::builder()
            .geo_aoi(GeoAoi::new(
                LatLon::new(10.0, -5.0),
                LatLon::new(-10.0, 5.0),
            ))
            .data_volume_bytes(10_000_000_000)
            .map_reduction_factor(1.0)
            .reduce_reduction_factor(1.0)
            .build();
        let map_reduced = Job::builder()
            .geo_aoi(unreduced.geo_aoi())
            .data_volume_bytes(10_000_000_000)
            .map_reduction_factor(2.0)
            .reduce_reduction_factor(1.0)
            .build();
        let reduce_reduced = Job::builder()
            .geo_aoi(unreduced.geo_aoi())
            .data_volume_bytes(10_000_000_000)
            .map_reduction_factor(1.0)
            .reduce_reduction_factor(4.0)
            .build();

        let unreduced_cost = unreduced.reduce_cost(&torus, &mappers, reducer, los);
        assert!(map_reduced.reduce_cost(&torus, &mappers, reducer, los) < unreduced_cost);
        assert!(reduce_reduced.reduce_cost(&torus, &mappers, reducer, los) < unreduced_cost);
    }

    #[test]
    fn test_invalid_reduction_factor_saturates_cost() {
        let torus = Torus::new(8, 8);
        let job = Job::builder()
            .geo_aoi(GeoAoi::new(
                LatLon::new(10.0, -5.0),
                LatLon::new(-10.0, 5.0),
            ))
            .data_volume_bytes(1_000_000)
            .map_reduction_factor(0.0)
            .build();

        assert_eq!(
            job.reduce_cost(
                &torus,
                &[Point::new(1, 1)],
                Point::new(2, 2),
                Point::new(0, 0),
            ),
            u64::MAX
        );
    }

    #[test]
    fn test_center_reducer_lower_aggregation() {
        let torus = Torus::new(16, 16);
        let mappers = [
            Point::new(4, 4),
            Point::new(4, 8),
            Point::new(8, 4),
            Point::new(8, 8),
        ];

        let center = Point::new(6, 6);
        let corner = Point::new(0, 0);

        let agg_center: u32 = mappers
            .iter()
            .map(|&m| hop_distance(&torus, m, center))
            .sum();
        let agg_corner: u32 = mappers
            .iter()
            .map(|&m| hop_distance(&torus, m, corner))
            .sum();

        assert!(
            agg_center < agg_corner,
            "center {} < corner {}",
            agg_center,
            agg_corner
        );
    }
}
