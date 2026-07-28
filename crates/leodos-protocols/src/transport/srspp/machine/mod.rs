/// Receiver state machine for reordering, reassembly, and ACK generation.
pub mod receiver;
/// Sender state machine for segmentation, buffering, and retransmission.
pub mod sender;

use crate::network::spp::SequenceCount;

/// Largest valid SRSPP window in the 14-bit sequence number space.
pub const MAX_WINDOW_SIZE: usize = SequenceCount::HALF_RANGE as usize;

/// Fails compilation when an SRSPP window cannot be compared unambiguously.
pub(crate) const fn assert_valid_window_size<const WIN: usize>() {
    assert!(WIN > 0, "SRSPP window size must be greater than zero");
    assert!(
        WIN <= MAX_WINDOW_SIZE,
        "SRSPP window size must not exceed 8192 packets"
    );
}
