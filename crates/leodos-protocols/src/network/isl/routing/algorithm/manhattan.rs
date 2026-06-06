//! Manhattan (Pure Topology)

use crate::network::isl::address::Address;
use crate::network::isl::routing::algorithm::RoutingAlgorithm;
use crate::network::isl::routing::algorithm::gateway::GatewayTable;
use crate::network::isl::shell::Shell;
use crate::network::isl::torus::{Direction, Hop};
use crate::network::isl::torus::Point;

/// Shortest-hop routing using Manhattan distance on the toroidal grid.
pub struct Manhattan<const N: usize> {
    shell: Shell,
    gateway_table: GatewayTable<N>,
}

impl<const N: usize> Manhattan<N> {
    /// Creates a new Manhattan router.
    pub fn new(shell: Shell, gateway_table: GatewayTable<N>) -> Self {
        Self { shell, gateway_table }
    }

    fn route_to_point(
        &self,
        current: Point,
        target: Point,
    ) -> Direction {
        let torus = &self.shell.torus;
        if current.orb != target.orb {
            return torus.direction_to_orb(
                current, target,
            );
        }
        torus.direction_to_sat(current, target)
    }
}

impl<const N: usize> RoutingAlgorithm for Manhattan<N> {
    fn route(
        &self,
        current: Point,
        target: Address,
        time_s: u32,
    ) -> Hop {
        let (target_point, local_hop) = match target {
            Address::Satellite(p) => (p, Hop::Local),
            Address::Ground { station } => {
                let Some(gw) =
                    self.gateway_table.gateway(&self.shell, station, time_s)
                else {
                    return Hop::Unreachable;
                };
                (gw, Hop::Ground)
            }
        };
        if current == target_point {
            return local_hop;
        }
        Hop::Isl(self.route_to_point(current, target_point))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::network::isl::torus::Torus;

    #[test]
    fn reports_unreachable_when_no_gateway_is_known() {
        let torus = Torus::new(3, 3);
        let shell = Shell::new(torus, 550_000.0, 87.0);
        let table = GatewayTable::<4>::new(5.0);
        let router = Manhattan::new(shell, table);

        let hop = router.route(
            Point { orb: 0, sat: 1 },
            Address::Ground { station: 0 },
            0,
        );

        assert_eq!(hop, Hop::Unreachable);
    }
}
