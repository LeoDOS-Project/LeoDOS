use heapless::Vec;
use leodos_protocols::network::isl::address::Address;

#[derive(Clone, Copy, Eq, PartialEq)]
enum Phase {
    Reducer,
    Mappers,
    Complete,
}

/// Tracks which assigned roles have confirmed that they can receive input.
pub(crate) struct AssignmentReadiness<const N: usize> {
    reducer: Address,
    mappers: Vec<Address, N>,
    mapper_ready: Vec<bool, N>,
    phase: Phase,
}

impl<const N: usize> AssignmentReadiness<N> {
    pub(crate) fn new(
        reducer: Address,
        mappers: impl IntoIterator<Item = Address>,
    ) -> Result<Self, &'static str> {
        let mut mapper_addresses = Vec::new();
        let mut mapper_ready = Vec::new();
        for mapper in mappers {
            mapper_addresses
                .push(mapper)
                .map_err(|_| "mapper readiness exceeds capacity")?;
            mapper_ready
                .push(false)
                .map_err(|_| "mapper readiness exceeds capacity")?;
        }
        Ok(Self {
            reducer,
            mappers: mapper_addresses,
            mapper_ready,
            phase: Phase::Reducer,
        })
    }

    pub(crate) fn accept_reducer(
        &self,
        source: Address,
        assignment_id: u8,
    ) -> Result<bool, &'static str> {
        if assignment_id != 0 || source != self.reducer {
            return Err("reducer readiness does not match assignment");
        }
        Ok(self.phase == Phase::Reducer)
    }

    pub(crate) fn mappers_assigned(&mut self) {
        self.phase = Phase::Mappers;
    }

    pub(crate) fn accept_mapper(
        &mut self,
        source: Address,
        assignment_id: u8,
    ) -> Result<bool, &'static str> {
        if self.phase == Phase::Reducer {
            return Err("mapper became ready before mapper assignments were sent");
        }
        if self.phase == Phase::Complete {
            return Ok(false);
        }

        let mapper = assignment_id as usize;
        if self.mappers.get(mapper).copied() != Some(source) {
            return Err("mapper readiness does not match assignment");
        }
        self.mapper_ready[mapper] = true;
        Ok(self.mapper_ready.iter().all(|ready| *ready))
    }

    pub(crate) fn collectors_assigned(&mut self) {
        self.phase = Phase::Complete;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn readiness() -> AssignmentReadiness<4> {
        AssignmentReadiness::new(
            Address::satellite(0, 3),
            [
                Address::satellite(0, 1),
                Address::satellite(0, 2),
            ],
        )
        .unwrap()
    }

    #[test]
    fn mapper_cannot_become_ready_before_it_is_assigned() {
        let mut state = readiness();
        assert_eq!(
            state.accept_mapper(Address::satellite(0, 1), 0),
            Err("mapper became ready before mapper assignments were sent")
        );
    }

    #[test]
    fn collector_assignments_wait_for_every_mapper() {
        let mut state = readiness();
        assert_eq!(
            state.accept_reducer(Address::satellite(0, 3), 0),
            Ok(true)
        );
        state.mappers_assigned();

        assert_eq!(
            state.accept_mapper(Address::satellite(0, 2), 1),
            Ok(false)
        );
        assert_eq!(
            state.accept_mapper(Address::satellite(0, 1), 0),
            Ok(true)
        );
        state.collectors_assigned();
        assert_eq!(
            state.accept_mapper(Address::satellite(0, 1), 0),
            Ok(false)
        );
    }

    #[test]
    fn readiness_must_match_the_assigned_satellite() {
        let mut state = readiness();
        assert_eq!(
            state.accept_reducer(Address::satellite(1, 3), 0),
            Err("reducer readiness does not match assignment")
        );
        state.mappers_assigned();
        assert_eq!(
            state.accept_mapper(Address::satellite(1, 1), 0),
            Err("mapper readiness does not match assignment")
        );
    }
}
