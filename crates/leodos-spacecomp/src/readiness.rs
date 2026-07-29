use leodos_protocols::network::isl::address::Address;

#[derive(Clone, Copy, Eq, PartialEq)]
enum Phase {
    Reducer,
    Mapper(usize),
    Complete,
}

/// Tracks the next readiness reply expected during sequential assignment.
pub(crate) struct AssignmentReadiness {
    phase: Phase,
}

impl AssignmentReadiness {
    pub(crate) const fn new() -> Self {
        Self {
            phase: Phase::Reducer,
        }
    }

    pub(crate) fn expect_reducer(
        &self,
        source: Address,
        assignment_id: u8,
        reducer: Address,
    ) -> Result<bool, &'static str> {
        if assignment_id != 0 || source != reducer {
            return Err("reducer readiness does not match assignment");
        }
        Ok(self.phase == Phase::Reducer)
    }

    pub(crate) fn wait_for_mapper(&mut self, mapper: usize) {
        self.phase = Phase::Mapper(mapper);
    }

    pub(crate) fn expected_mapper(&self) -> Result<usize, &'static str> {
        match self.phase {
            Phase::Reducer => Err("mapper became ready before it was assigned"),
            Phase::Mapper(mapper) => Ok(mapper),
            Phase::Complete => Err("assignment is already complete"),
        }
    }

    pub(crate) fn expect_mapper(
        &self,
        source: Address,
        assignment_id: u8,
        mapper: Address,
    ) -> Result<bool, &'static str> {
        if self.expected_mapper()? != assignment_id as usize || source != mapper {
            return Err("mapper readiness does not match assignment");
        }
        Ok(true)
    }

    pub(crate) fn complete(&mut self) {
        self.phase = Phase::Complete;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mapper_cannot_become_ready_before_it_is_assigned() {
        let state = AssignmentReadiness::new();
        assert_eq!(
            state.expected_mapper(),
            Err("mapper became ready before it was assigned")
        );
    }

    #[test]
    fn mapper_readiness_advances_sequentially() {
        let mut state = AssignmentReadiness::new();
        assert_eq!(
            state.expect_reducer(Address::satellite(0, 3), 0, Address::satellite(0, 3)),
            Ok(true)
        );

        state.wait_for_mapper(0);
        assert_eq!(
            state.expect_mapper(Address::satellite(0, 1), 0, Address::satellite(0, 1)),
            Ok(true)
        );

        state.wait_for_mapper(1);
        assert_eq!(
            state.expect_mapper(Address::satellite(0, 2), 1, Address::satellite(0, 2)),
            Ok(true)
        );

        state.complete();
        assert_eq!(
            state.expected_mapper(),
            Err("assignment is already complete")
        );
    }

    #[test]
    fn readiness_must_match_the_assigned_satellite() {
        let mut state = AssignmentReadiness::new();
        assert_eq!(
            state.expect_reducer(Address::satellite(1, 3), 0, Address::satellite(0, 3)),
            Err("reducer readiness does not match assignment")
        );

        state.wait_for_mapper(0);
        assert_eq!(
            state.expect_mapper(Address::satellite(1, 1), 0, Address::satellite(0, 1)),
            Err("mapper readiness does not match assignment")
        );
    }
}
