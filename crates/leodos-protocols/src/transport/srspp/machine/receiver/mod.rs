//! Receiver state machine for SRSPP.

mod base;
/// Shared data structures used by reassemblers.
pub mod utils;

/// Reassemblers with different performance and memory tradeoffs.
pub mod reassembly;

pub use reassembly::dumb::DumbReassembler;
pub use reassembly::fast::FastReassembler;
pub use reassembly::lite::LiteReassembler;
pub use reassembly::packed::PackedReassembler;

use crate::network::isl::address::Address;
use crate::network::spp::Apid;
use crate::network::spp::SequenceCount;
use crate::network::spp::SequenceFlag;

/// ACK information emitted by the receiver state machine.
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub struct AckInfo {
    /// Address to send the ACK to.
    pub destination: Address,
    /// Highest contiguously received sequence number.
    pub cumulative_ack: SequenceCount,
    /// Bitmap of selectively acknowledged packets.
    pub selective_bitmap: u16,
}

/// Timer action from the receiver state machine.
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub enum TimerAction {
    /// Start (or restart) the timer with the given duration.
    Start {
        /// Timer duration in ticks.
        ticks: u32,
    },
    /// Stop the timer.
    Stop,
}

/// Result of a receiver state machine event.
#[derive(Debug, Copy, Clone, Default)]
pub struct HandleResult {
    /// ACK to send, if any.
    pub ack: Option<AckInfo>,
    /// Action for the delayed ACK timer; `None` means no change.
    pub ack_timer: Option<TimerAction>,
    /// Action for the progress timer; `None` means no change.
    pub progress_timer: Option<TimerAction>,
}

/// Outcome of processing a data packet in a reassembler.
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub struct DataOutcome {
    /// Whether the expected sequence advanced (gap filled or in-order delivery).
    pub progressed: bool,
    /// Whether out-of-order packets remain buffered.
    pub has_gap: bool,
}

/// Outcome of skipping a gap in a reassembler.
#[derive(Debug, Copy, Clone)]
pub struct GapOutcome {
    /// Whether out-of-order packets remain buffered after the skip.
    pub has_gap: bool,
}

/// Error from receiver operations.
#[derive(Debug, Copy, Clone, Eq, PartialEq, thiserror::Error)]
pub enum ReceiverError {
    /// Reorder buffer full.
    #[error("Reorder buffer full")]
    BufferFull,
    /// Packet payload exceeds the configured maximum.
    #[error("Packet payload exceeds the configured maximum")]
    PacketTooLarge,
    /// Message too large for reassembly buffer.
    #[error("Message too large for reassembly buffer")]
    MessageTooLarge,
    /// Reassembly error (e.g., continuation without first).
    #[error("Reassembly error")]
    ReassemblyError,
}

/// Configuration for the receiver.
#[derive(Debug, Clone, bon::Builder)]
pub struct ReceiverConfig {
    /// Local address of this receiver.
    pub local_address: Address,
    /// APID filter for incoming packets.
    pub apid: Apid,
    /// cFE function code for outgoing ACK packets.
    pub function_code: u8,
    /// If true, send ACKs immediately; otherwise use delayed ACKs.
    pub immediate_ack: bool,
    /// Delayed ACK timer duration in ticks.
    pub ack_delay_ticks: u32,
    /// Progress timeout in ticks; `None` disables gap-skipping.
    pub progress_timeout_ticks: Option<u32>,
}

/// ACK and timer state, driven by `DataOutcome`/`GapOutcome` from a reassembler.
struct AckState {
    /// Address of the remote sender (ACK destination).
    remote_address: Option<Address>,
    /// If true, send ACKs immediately; otherwise use delayed ACKs.
    immediate_ack: bool,
    /// Delayed ACK timer duration in ticks.
    ack_delay_ticks: u32,
    /// Progress timeout in ticks; `None` disables gap-skipping.
    progress_timeout_ticks: Option<u32>,
    /// Whether an ACK needs to be sent.
    ack_pending: bool,
    /// Whether the delayed ACK timer is currently running.
    ack_timer_running: bool,
}

impl AckState {
    /// Create ACK state for a stream from receiver config and remote address.
    fn new(config: &ReceiverConfig, remote_address: Address) -> Self {
        Self {
            remote_address: Some(remote_address),
            immediate_ack: config.immediate_ack,
            ack_delay_ticks: config.ack_delay_ticks,
            progress_timeout_ticks: config.progress_timeout_ticks,
            ack_pending: false,
            ack_timer_running: false,
        }
    }

    /// Creates ACK state that will be bound when the first packet arrives.
    #[cfg(feature = "tokio")]
    pub(crate) fn unbound(config: &ReceiverConfig) -> Self {
        Self {
            remote_address: None,
            immediate_ack: config.immediate_ack,
            ack_delay_ticks: config.ack_delay_ticks,
            progress_timeout_ticks: config.progress_timeout_ticks,
            ack_pending: false,
            ack_timer_running: false,
        }
    }

    /// Sets the sender to which acknowledgments are returned.
    #[cfg(feature = "tokio")]
    pub(crate) fn bind_remote(&mut self, remote_address: Address) {
        self.remote_address = Some(remote_address);
    }

    fn emit_ack(&mut self, seq: SequenceCount, bitmap: u16) -> HandleResult {
        let cumulative = seq.value().wrapping_sub(1) & SequenceCount::MAX;
        let ack_timer = self.ack_timer_running.then(|| TimerAction::Stop);
        self.ack_timer_running = false;
        self.ack_pending = false;
        HandleResult {
            ack: self.remote_address.map(|destination| AckInfo {
                destination,
                cumulative_ack: SequenceCount::from(cumulative),
                selective_bitmap: bitmap,
            }),
            ack_timer,
            progress_timer: None,
        }
    }

    /// Handle delayed ACK timer expiry.
    fn on_ack_timeout(&mut self, seq: SequenceCount, bitmap: u16) -> HandleResult {
        self.ack_timer_running = false;
        if self.ack_pending {
            self.emit_ack(seq, bitmap)
        } else {
            HandleResult::default()
        }
    }

    /// Produce ACK/timer actions after the reassembler processed a data packet.
    fn on_data(&mut self, outcome: DataOutcome, seq: SequenceCount, bitmap: u16) -> HandleResult {
        let progress_timer = self.progress_timeout_ticks.and_then(|ticks| {
            outcome
                .has_gap
                .then(|| TimerAction::Start { ticks })
                .or_else(|| outcome.progressed.then(|| TimerAction::Stop))
        });

        self.ack_pending = true;

        let (ack, ack_timer) = if self.immediate_ack {
            let r = self.emit_ack(seq, bitmap);
            (r.ack, r.ack_timer)
        } else if !self.ack_timer_running {
            self.ack_timer_running = true;
            let timer = TimerAction::Start {
                ticks: self.ack_delay_ticks,
            };
            (None, Some(timer))
        } else {
            (None, None)
        };

        HandleResult {
            ack,
            ack_timer,
            progress_timer,
        }
    }

    /// Produce timer actions after the reassembler skipped a gap.
    fn on_gap_skip(&mut self, outcome: GapOutcome) -> HandleResult {
        let progress_timer = (!outcome.has_gap).then(|| TimerAction::Stop).or_else(|| {
            self.progress_timeout_ticks
                .map(|ticks| TimerAction::Start { ticks })
        });
        HandleResult {
            ack: None,
            ack_timer: None,
            progress_timer,
        }
    }
}

/// Stores packet payloads and reassembles messages at a receiver.
pub trait Reassembler: Sized {
    /// Create a new reassembler with empty buffers.
    fn new() -> Self;
    /// Process a received data packet.
    fn handle_data(
        &mut self,
        seq: SequenceCount,
        flags: SequenceFlag,
        payload: &[u8],
    ) -> Result<DataOutcome, ReceiverError>;
    /// Skip the current gap (advance past missing packets).
    fn skip_gap(&mut self) -> Result<GapOutcome, ReceiverError>;
    /// Returns a slice of the reassembly buffer.
    fn reassembly_data(&self, len: usize) -> &[u8];
    /// Check if there's a complete message ready.
    fn has_message(&self) -> bool;
    /// Returns the length of the pending message, if any.
    fn message_len(&self) -> Option<usize>;
    /// Pass the pending message to `f`, mark it consumed, and resume
    /// reassembly from packets that were already stored out of order.
    fn consume_message<Ret>(
        &mut self,
        f: impl FnOnce(&[u8]) -> Ret,
    ) -> Result<Option<(Ret, DataOutcome)>, ReceiverError>;
    /// Get the current expected sequence number.
    fn expected_seq(&self) -> SequenceCount;
    /// Get the selective ACK bitmap.
    fn recv_bitmap(&self) -> u16;
}

/// Protocol state for one incoming SRSPP connection.
///
/// The machine combines acknowledgment state with the selected reassembler.
/// Network I/O and timer deadlines are handled by the driver that owns it.
pub struct ReceiverMachine<R: Reassembler> {
    reassembler: R,
    ack_state: AckState,
    eos_seq: Option<SequenceCount>,
}

impl<R: Reassembler> ReceiverMachine<R> {
    /// Creates receiver state for a known sender.
    pub fn new(config: &ReceiverConfig, remote_address: Address) -> Self {
        Self {
            reassembler: R::new(),
            ack_state: AckState::new(config, remote_address),
            eos_seq: None,
        }
    }

    /// Creates receiver state that binds to the first sender it accepts.
    #[cfg(feature = "tokio")]
    pub(crate) fn unbound(config: &ReceiverConfig) -> Self {
        Self {
            reassembler: R::new(),
            ack_state: AckState::unbound(config),
            eos_seq: None,
        }
    }

    /// Sets the sender to which acknowledgments are returned.
    #[cfg(feature = "tokio")]
    pub(crate) fn bind_remote(&mut self, remote_address: Address) {
        self.ack_state.bind_remote(remote_address);
    }

    /// Processes one data packet and returns the resulting protocol actions.
    pub fn handle_data(
        &mut self,
        seq: SequenceCount,
        flags: SequenceFlag,
        payload: &[u8],
    ) -> Result<HandleResult, ReceiverError> {
        self.handle_segment(seq, flags, payload)
    }

    /// Processes an end-of-stream packet and returns the resulting actions.
    pub fn handle_eos(
        &mut self,
        seq: SequenceCount,
        flags: SequenceFlag,
    ) -> Result<HandleResult, ReceiverError> {
        if self.eos_seq.is_none() {
            self.eos_seq = Some(seq);
        }
        self.handle_segment(seq, flags, &[])
    }

    fn handle_segment(
        &mut self,
        seq: SequenceCount,
        flags: SequenceFlag,
        payload: &[u8],
    ) -> Result<HandleResult, ReceiverError> {
        let before = self.reassembler.expected_seq();
        let outcome = self.reassembler.handle_data(seq, flags, payload)?;
        let after = self.reassembler.expected_seq();

        if self.crossed_eos(before, after) && self.reassembler.message_len() == Some(0) {
            let _ = self.reassembler.consume_message(|_| ())?;
        }

        Ok(self.ack_state.on_data(
            outcome,
            self.reassembler.expected_seq(),
            self.reassembler.recv_bitmap(),
        ))
    }

    fn crossed_eos(&self, before: SequenceCount, after: SequenceCount) -> bool {
        self.eos_seq
            .is_some_and(|eos| !before.is_after(eos) && after.is_after(eos))
    }

    /// Processes expiration of the delayed acknowledgment timer.
    pub fn on_ack_timeout(&mut self) -> HandleResult {
        self.ack_state.on_ack_timeout(
            self.reassembler.expected_seq(),
            self.reassembler.recv_bitmap(),
        )
    }

    /// Skips the current sequence gap and returns the resulting timer actions.
    pub fn skip_gap(&mut self) -> Result<HandleResult, ReceiverError> {
        let outcome = self.reassembler.skip_gap()?;
        Ok(self.ack_state.on_gap_skip(outcome))
    }

    /// Returns whether a complete message is ready for delivery.
    pub fn has_message(&self) -> bool {
        self.reassembler.has_message()
    }

    /// Returns the length of the pending message, if any.
    pub fn message_len(&self) -> Option<usize> {
        self.reassembler.message_len()
    }

    /// Returns the pending message bytes.
    pub fn reassembly_data(&self, len: usize) -> &[u8] {
        self.reassembler.reassembly_data(len)
    }

    /// Passes the pending message to `f` and marks it consumed.
    pub fn consume_message<Ret>(
        &mut self,
        f: impl FnOnce(&[u8]) -> Ret,
    ) -> Result<Option<(Ret, DataOutcome)>, ReceiverError> {
        self.reassembler.consume_message(f)
    }

    /// Returns the next sequence count expected from the sender.
    pub fn expected_seq(&self) -> SequenceCount {
        self.reassembler.expected_seq()
    }

    /// Returns whether the end-of-stream sequence has been received in order.
    pub fn eos_reached(&self) -> bool {
        self.eos_seq
            .is_some_and(|eos| self.reassembler.expected_seq().is_after(eos))
    }

    /// Returns whether the reassembler holds the synthetic message used for EOS.
    pub fn has_pending_eos_message(&self) -> bool {
        self.eos_reached() && self.reassembler.message_len() == Some(0)
    }

    /// Removes the synthetic message used to advance reassembly through EOS.
    pub fn discard_eos_message(&mut self) -> Result<Option<DataOutcome>, ReceiverError> {
        if !self.has_pending_eos_message() {
            return Ok(None);
        }
        Ok(self
            .reassembler
            .consume_message(|_| ())?
            .map(|(_, outcome)| outcome))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(feature = "std")]
    use crate::buffer_pool::HeapBufferPool;
    #[cfg(feature = "std")]
    use crate::transport::srspp::machine::sender::SenderActions;
    #[cfg(feature = "std")]
    use crate::transport::srspp::machine::sender::SenderConfig;
    #[cfg(feature = "std")]
    use crate::transport::srspp::machine::sender::SenderEvent;
    #[cfg(feature = "std")]
    use crate::transport::srspp::machine::sender::SenderMachine;
    #[cfg(feature = "std")]
    use crate::transport::srspp::packet::SrsppDataPacket;

    fn test_remote_address() -> Address {
        Address::satellite(1, 2)
    }

    fn make_config() -> ReceiverConfig {
        ReceiverConfig {
            local_address: Address::satellite(1, 1),
            apid: Apid::new(0x42).unwrap(),
            function_code: 0,
            immediate_ack: true,
            ack_delay_ticks: 20,
            progress_timeout_ticks: None,
        }
    }

    fn make_delayed_config() -> ReceiverConfig {
        ReceiverConfig {
            local_address: Address::satellite(1, 1),
            apid: Apid::new(0x42).unwrap(),
            function_code: 0,
            immediate_ack: false,
            ack_delay_ticks: 20,
            progress_timeout_ticks: None,
        }
    }

    fn make_progress_config(ticks: u32) -> ReceiverConfig {
        ReceiverConfig {
            local_address: Address::satellite(1, 1),
            apid: Apid::new(0x42).unwrap(),
            function_code: 0,
            immediate_ack: true,
            ack_delay_ticks: 20,
            progress_timeout_ticks: Some(ticks),
        }
    }

    fn consume_and_compare<R: Reassembler>(rx: &mut R, expected: &[u8]) {
        let consumed = rx
            .consume_message(|message| message == expected)
            .unwrap()
            .map(|(matches, _)| matches);
        assert_eq!(consumed, Some(true));
    }

    fn discard_message<R: Reassembler>(rx: &mut R) {
        assert!(rx.consume_message(|_| ()).unwrap().is_some());
    }

    #[test]
    fn receiver_machine_combines_reassembly_and_acknowledgment_state() {
        type TestReassembler = DumbReassembler<64, 256>;

        let mut machine =
            ReceiverMachine::<TestReassembler>::new(&make_config(), test_remote_address());
        let result = machine
            .handle_data(
                SequenceCount::from(0),
                SequenceFlag::Unsegmented,
                b"message",
            )
            .unwrap();

        assert_eq!(result.ack.unwrap().cumulative_ack.value(), 0);
        assert_eq!(machine.message_len(), Some(7));
        let message = machine
            .consume_message(|message| message.to_vec())
            .unwrap()
            .unwrap()
            .0;
        assert_eq!(message, b"message");
    }

    #[test]
    fn receiver_machine_emits_delayed_ack_after_timeout() {
        type TestReassembler = DumbReassembler<64, 256>;

        let mut machine =
            ReceiverMachine::<TestReassembler>::new(&make_delayed_config(), test_remote_address());
        let received = machine
            .handle_data(
                SequenceCount::from(0),
                SequenceFlag::Unsegmented,
                b"message",
            )
            .unwrap();
        assert!(received.ack.is_none());
        assert_eq!(received.ack_timer, Some(TimerAction::Start { ticks: 20 }));

        let timeout = machine.on_ack_timeout();
        assert_eq!(timeout.ack.unwrap().cumulative_ack.value(), 0);
    }

    // ── Generic test functions (all reassemblers) ──

    fn test_immediate_ack<R: Reassembler>() {
        let mut rx = R::new();
        let mut ack = AckState::new(&make_config(), test_remote_address());
        let outcome = rx
            .handle_data(
                SequenceCount::from(0),
                SequenceFlag::Unsegmented,
                &[1, 2, 3],
            )
            .unwrap();
        let r = ack.on_data(outcome, rx.expected_seq(), rx.recv_bitmap());
        assert!(r.ack.is_some());
    }

    fn test_delayed_ack_starts_timer<R: Reassembler>() {
        let mut rx = R::new();
        let mut ack = AckState::new(&make_delayed_config(), test_remote_address());
        let outcome = rx
            .handle_data(
                SequenceCount::from(0),
                SequenceFlag::Unsegmented,
                &[1, 2, 3],
            )
            .unwrap();
        let r = ack.on_data(outcome, rx.expected_seq(), rx.recv_bitmap());
        assert!(matches!(
            r.ack_timer,
            Some(TimerAction::Start { ticks: 20 })
        ));
        assert!(r.ack.is_none());
    }

    fn test_ack_timeout_sends_ack<R: Reassembler>() {
        let mut rx = R::new();
        let mut ack = AckState::new(&make_delayed_config(), test_remote_address());
        let outcome = rx
            .handle_data(
                SequenceCount::from(0),
                SequenceFlag::Unsegmented,
                &[1, 2, 3],
            )
            .unwrap();
        ack.on_data(outcome, rx.expected_seq(), rx.recv_bitmap());
        let r = ack.on_ack_timeout(rx.expected_seq(), rx.recv_bitmap());
        assert!(r.ack.is_some());
    }

    fn test_receive_single_packet<R: Reassembler>() {
        let mut rx = R::new();
        rx.handle_data(
            SequenceCount::from(0),
            SequenceFlag::Unsegmented,
            &[1, 2, 3, 4, 5],
        )
        .unwrap();
        assert!(rx.has_message());
        consume_and_compare(&mut rx, &[1, 2, 3, 4, 5]);
    }

    fn test_out_of_order_delivery<R: Reassembler>() {
        let mut rx = R::new();
        let mut ack = AckState::new(&make_config(), test_remote_address());
        let outcome = rx
            .handle_data(SequenceCount::from(1), SequenceFlag::Unsegmented, &[2])
            .unwrap();
        let r1 = ack.on_data(outcome, rx.expected_seq(), rx.recv_bitmap());
        assert!(!rx.has_message());
        assert_eq!(r1.ack.map(|a| a.selective_bitmap), Some(0b0010));

        rx.handle_data(SequenceCount::from(0), SequenceFlag::Unsegmented, &[1])
            .unwrap();
        assert!(rx.has_message());
    }

    fn test_duplicate_ignored<R: Reassembler>() {
        let mut rx = R::new();
        rx.handle_data(SequenceCount::from(0), SequenceFlag::Unsegmented, &[1])
            .unwrap();
        discard_message(&mut rx);
        rx.handle_data(SequenceCount::from(0), SequenceFlag::Unsegmented, &[99])
            .unwrap();
        assert!(!rx.has_message());
    }

    fn test_progress_timeout_skips_gap<R: Reassembler>() {
        let mut rx = R::new();
        rx.handle_data(SequenceCount::from(0), SequenceFlag::Unsegmented, &[1])
            .unwrap();
        discard_message(&mut rx);
        rx.handle_data(SequenceCount::from(2), SequenceFlag::Unsegmented, &[3])
            .unwrap();
        assert!(!rx.has_message());
        rx.skip_gap().unwrap();
        assert_eq!(rx.expected_seq().value(), 3);
        assert!(rx.has_message());
        consume_and_compare(&mut rx, &[3]);
    }

    fn test_no_progress_timeout_in_reliable_mode<R: Reassembler>() {
        let mut rx = R::new();
        let mut ack = AckState::new(&make_config(), test_remote_address());
        rx.handle_data(SequenceCount::from(0), SequenceFlag::Unsegmented, &[1])
            .unwrap();
        discard_message(&mut rx);
        let outcome = rx
            .handle_data(SequenceCount::from(2), SequenceFlag::Unsegmented, &[3])
            .unwrap();
        let r = ack.on_data(outcome, rx.expected_seq(), rx.recv_bitmap());
        assert!(!matches!(r.progress_timer, Some(TimerAction::Start { .. })));
    }

    fn test_progress_timer_resets_on_progress<R: Reassembler>() {
        let mut rx = R::new();
        let mut ack = AckState::new(&make_progress_config(50), test_remote_address());
        let o1 = rx
            .handle_data(SequenceCount::from(1), SequenceFlag::Unsegmented, &[2])
            .unwrap();
        let r1 = ack.on_data(o1, rx.expected_seq(), rx.recv_bitmap());
        assert!(matches!(
            r1.progress_timer,
            Some(TimerAction::Start { ticks: 50 })
        ));
        let o2 = rx
            .handle_data(SequenceCount::from(0), SequenceFlag::Unsegmented, &[1])
            .unwrap();
        let r2 = ack.on_data(o2, rx.expected_seq(), rx.recv_bitmap());
        assert!(matches!(
            r2.progress_timer,
            Some(TimerAction::Start { ticks: 50 } | TimerAction::Stop)
        ));
        let (_, resumed) = rx.consume_message(|_| ()).unwrap().unwrap();
        assert!(!resumed.has_gap);
    }

    fn test_completed_message_backpressure<R: Reassembler>() {
        let mut rx = R::new();

        rx.handle_data(SequenceCount::from(1), SequenceFlag::Unsegmented, &[2])
            .unwrap();
        rx.handle_data(SequenceCount::from(0), SequenceFlag::Unsegmented, &[1])
            .unwrap();

        consume_and_compare(&mut rx, &[1]);
        assert!(rx.has_message());
        consume_and_compare(&mut rx, &[2]);
    }

    fn test_in_order_message_waits_for_consumption<R: Reassembler>() {
        let mut rx = R::new();
        let mut ack = AckState::new(&make_config(), test_remote_address());

        let first = rx
            .handle_data(SequenceCount::from(0), SequenceFlag::Unsegmented, &[1])
            .unwrap();
        ack.on_data(first, rx.expected_seq(), rx.recv_bitmap());
        let outcome = rx
            .handle_data(SequenceCount::from(1), SequenceFlag::Unsegmented, &[2])
            .unwrap();
        let second_ack = ack
            .on_data(outcome, rx.expected_seq(), rx.recv_bitmap())
            .ack
            .unwrap();

        let acknowledged = second_ack.cumulative_ack == SequenceCount::from(1)
            || second_ack.cumulative_ack == SequenceCount::from(0)
                && second_ack.selective_bitmap & 1 != 0;
        assert!(acknowledged);
        consume_and_compare(&mut rx, &[1]);
        assert!(rx.has_message());
        consume_and_compare(&mut rx, &[2]);
    }

    // ── Segmented tests (Packed + Fast only — Lite tiles at MTU boundaries) ──

    fn test_segmented_message<R: Reassembler>() {
        let mut rx = R::new();
        rx.handle_data(SequenceCount::from(0), SequenceFlag::First, &[1, 2, 3])
            .unwrap();
        assert!(!rx.has_message());
        rx.handle_data(
            SequenceCount::from(1),
            SequenceFlag::Continuation,
            &[4, 5, 6],
        )
        .unwrap();
        assert!(!rx.has_message());
        rx.handle_data(SequenceCount::from(2), SequenceFlag::Last, &[7, 8])
            .unwrap();
        assert!(rx.has_message());
        consume_and_compare(&mut rx, &[1, 2, 3, 4, 5, 6, 7, 8]);
    }

    fn test_progress_timeout_discards_partial<R: Reassembler>() {
        let mut rx = R::new();
        rx.handle_data(SequenceCount::from(0), SequenceFlag::First, &[1, 2, 3])
            .unwrap();
        rx.handle_data(SequenceCount::from(3), SequenceFlag::Unsegmented, &[10, 11])
            .unwrap();
        assert!(!rx.has_message());
        rx.skip_gap().unwrap();
        assert!(!rx.has_message());
        rx.skip_gap().unwrap();
        assert!(rx.has_message());
        consume_and_compare(&mut rx, &[10, 11]);
        rx.handle_data(SequenceCount::from(4), SequenceFlag::Unsegmented, &[20, 21])
            .unwrap();
        assert!(rx.has_message());
        consume_and_compare(&mut rx, &[20, 21]);
    }

    fn test_segmented_message_waits_for_previous_consumption<R: Reassembler>() {
        let mut rx = R::new();

        rx.handle_data(SequenceCount::from(1), SequenceFlag::First, &[2, 3])
            .unwrap();
        rx.handle_data(SequenceCount::from(2), SequenceFlag::Last, &[4, 5])
            .unwrap();
        rx.handle_data(SequenceCount::from(0), SequenceFlag::Unsegmented, &[1])
            .unwrap();

        consume_and_compare(&mut rx, &[1]);
        assert!(rx.has_message());
        consume_and_compare(&mut rx, &[2, 3, 4, 5]);
    }

    // ── Test instantiation ──

    macro_rules! reassembler_tests {
        ($mod_name:ident, $ty:ty) => {
            mod $mod_name {
                use super::*;
                #[test]
                fn immediate_ack() {
                    test_immediate_ack::<$ty>()
                }
                #[test]
                fn delayed_ack_starts_timer() {
                    test_delayed_ack_starts_timer::<$ty>()
                }
                #[test]
                fn ack_timeout_sends_ack() {
                    test_ack_timeout_sends_ack::<$ty>()
                }
                #[test]
                fn receive_single_packet() {
                    test_receive_single_packet::<$ty>()
                }
                #[test]
                fn out_of_order_delivery() {
                    test_out_of_order_delivery::<$ty>()
                }
                #[test]
                fn duplicate_ignored() {
                    test_duplicate_ignored::<$ty>()
                }
                #[test]
                fn progress_timeout_skips_gap() {
                    test_progress_timeout_skips_gap::<$ty>()
                }
                #[test]
                fn no_progress_timeout_in_reliable_mode() {
                    test_no_progress_timeout_in_reliable_mode::<$ty>()
                }
                #[test]
                fn progress_timer_resets_on_progress() {
                    test_progress_timer_resets_on_progress::<$ty>()
                }
                #[test]
                fn completed_message_backpressure() {
                    test_completed_message_backpressure::<$ty>()
                }
                #[test]
                fn in_order_message_waits_for_consumption() {
                    test_in_order_message_waits_for_consumption::<$ty>()
                }
            }
        };
    }

    reassembler_tests!(packed, PackedReassembler<8, 512, 4096, 8192>);
    reassembler_tests!(fast, FastReassembler<8, 512, 8192, 8>);
    reassembler_tests!(lite, LiteReassembler<4096, 8, 512>);

    // Segmented reassembly tests — not applicable to LiteReassembler
    mod packed_segmented {
        use super::*;
        #[test]
        fn segmented_message() {
            test_segmented_message::<PackedReassembler<8, 512, 4096, 8192>>()
        }
        #[test]
        fn progress_timeout_discards_partial() {
            test_progress_timeout_discards_partial::<PackedReassembler<8, 512, 4096, 8192>>()
        }
        #[test]
        fn later_segmented_message_is_retained() {
            test_segmented_message_waits_for_previous_consumption::<
                PackedReassembler<8, 512, 4096, 8192>,
            >()
        }
    }
    mod fast_segmented {
        use super::*;
        #[test]
        fn segmented_message() {
            test_segmented_message::<FastReassembler<8, 512, 8192, 8>>()
        }
        #[test]
        fn progress_timeout_discards_partial() {
            test_progress_timeout_discards_partial::<FastReassembler<8, 512, 8192, 8>>()
        }
        #[test]
        fn later_segmented_message_is_retained() {
            test_segmented_message_waits_for_previous_consumption::<FastReassembler<8, 512, 8192, 8>>(
            )
        }
    }

    // ── Reassembler-specific standalone tests ──

    #[test]
    fn packed_reassembler_receives_message() {
        let mut rx: PackedReassembler<8, 512, 4096, 8192> = PackedReassembler::new();
        rx.handle_data(SequenceCount::from(0), SequenceFlag::Unsegmented, &[42])
            .unwrap();
        consume_and_compare(&mut rx, &[42]);
    }

    #[test]
    fn fast_reassembler_seq_wraparound() {
        let mut rx: FastReassembler<8, 512, 8192, 8> = FastReassembler::new();
        let mut ack_state = AckState::new(&make_config(), test_remote_address());

        for i in 0..SequenceCount::MAX {
            rx.handle_data(
                SequenceCount::from(i),
                SequenceFlag::Unsegmented,
                &[i as u8],
            )
            .unwrap();
            discard_message(&mut rx);
        }

        let outcome = rx
            .handle_data(
                SequenceCount::from(SequenceCount::MAX),
                SequenceFlag::Unsegmented,
                &[0xFF],
            )
            .unwrap();
        let ack = ack_state
            .on_data(outcome, rx.expected_seq(), rx.recv_bitmap())
            .ack
            .unwrap();
        assert_eq!(ack.cumulative_ack, SequenceCount::from(SequenceCount::MAX));
        consume_and_compare(&mut rx, &[0xFF]);

        let outcome = rx
            .handle_data(SequenceCount::from(0), SequenceFlag::Unsegmented, &[0x00])
            .unwrap();
        let ack = ack_state
            .on_data(outcome, rx.expected_seq(), rx.recv_bitmap())
            .ack
            .unwrap();
        assert_eq!(ack.cumulative_ack, SequenceCount::from(0));
        consume_and_compare(&mut rx, &[0x00]);
        assert_eq!(rx.expected_seq().value(), 1);
    }

    #[test]
    fn packed_reassembler_slab_reset() {
        let mut rx: PackedReassembler<8, 64, 512, 8192> = PackedReassembler::new();

        let big = [0xAA; 60];
        rx.handle_data(SequenceCount::from(1), SequenceFlag::Unsegmented, &big)
            .unwrap();
        rx.handle_data(SequenceCount::from(0), SequenceFlag::Unsegmented, &big)
            .unwrap();
        discard_message(&mut rx);
        discard_message(&mut rx);

        rx.handle_data(SequenceCount::from(3), SequenceFlag::Unsegmented, &big)
            .unwrap();
        rx.handle_data(SequenceCount::from(2), SequenceFlag::Unsegmented, &big)
            .unwrap();
        assert!(rx.has_message());
    }

    #[test]
    fn packed_reassembler_retains_out_of_order_payload_across_later_gap() {
        let mut rx: PackedReassembler<4, 4, 16, 16> = PackedReassembler::new();
        let mut ack_state = AckState::new(&make_config(), test_remote_address());

        let outcome = rx
            .handle_data(SequenceCount::from(2), SequenceFlag::Continuation, b"C")
            .unwrap();
        let ack = ack_state
            .on_data(outcome, rx.expected_seq(), rx.recv_bitmap())
            .ack
            .unwrap();
        assert_eq!(ack.selective_bitmap, 1 << 2);

        rx.handle_data(SequenceCount::from(0), SequenceFlag::First, b"A")
            .unwrap();
        rx.handle_data(SequenceCount::from(3), SequenceFlag::Last, b"D")
            .unwrap();
        rx.handle_data(SequenceCount::from(1), SequenceFlag::Continuation, b"B")
            .unwrap();

        consume_and_compare(&mut rx, b"ABCD");
    }

    #[test]
    fn packed_reassembler_rejects_packet_larger_than_configured_payload() {
        let mut receiver: PackedReassembler<4, 4, 4, 16> = PackedReassembler::new();
        assert_eq!(
            receiver.handle_data(SequenceCount::from(0), SequenceFlag::Unsegmented, &[0; 5]),
            Err(ReceiverError::PacketTooLarge)
        );
    }

    #[test]
    fn dumb_reassembler_discards_out_of_order_packet_until_retransmission() {
        let mut receiver: DumbReassembler<4, 16> = DumbReassembler::new();
        let mut ack_state = AckState::new(&make_config(), test_remote_address());

        let discarded = receiver
            .handle_data(SequenceCount::from(1), SequenceFlag::Last, b"B")
            .unwrap();
        let ack = ack_state
            .on_data(discarded, receiver.expected_seq(), receiver.recv_bitmap())
            .ack
            .unwrap();
        assert_eq!(ack.selective_bitmap, 0);
        assert!(!receiver.has_message());

        receiver
            .handle_data(SequenceCount::from(0), SequenceFlag::First, b"A")
            .unwrap();
        receiver
            .handle_data(SequenceCount::from(1), SequenceFlag::Last, b"B")
            .unwrap();
        consume_and_compare(&mut receiver, b"AB");
    }

    #[test]
    fn fast_reassembler_slots_can_be_smaller_than_receive_window() {
        let mut receiver: FastReassembler<4, 4, 16, 1> = FastReassembler::new();
        let mut ack_state = AckState::new(&make_config(), test_remote_address());

        let retained = receiver
            .handle_data(SequenceCount::from(1), SequenceFlag::Continuation, b"B")
            .unwrap();
        let retained_ack = ack_state
            .on_data(retained, receiver.expected_seq(), receiver.recv_bitmap())
            .ack
            .unwrap();
        assert_ne!(retained_ack.selective_bitmap, 0);

        let discarded = receiver
            .handle_data(SequenceCount::from(2), SequenceFlag::Last, b"C")
            .unwrap();
        let discarded_ack = ack_state
            .on_data(discarded, receiver.expected_seq(), receiver.recv_bitmap())
            .ack
            .unwrap();
        assert_eq!(
            discarded_ack.selective_bitmap,
            retained_ack.selective_bitmap
        );

        receiver
            .handle_data(SequenceCount::from(0), SequenceFlag::First, b"A")
            .unwrap();
        receiver
            .handle_data(SequenceCount::from(2), SequenceFlag::Last, b"C")
            .unwrap();
        consume_and_compare(&mut receiver, b"ABC");
    }

    #[test]
    fn packed_reassembler_retransmits_when_temporary_storage_is_full() {
        let mut receiver: PackedReassembler<4, 4, 4, 16> = PackedReassembler::new();
        let mut ack_state = AckState::new(&make_config(), test_remote_address());

        let retained = receiver
            .handle_data(SequenceCount::from(1), SequenceFlag::Continuation, b"BBBB")
            .unwrap();
        let retained_ack = ack_state
            .on_data(retained, receiver.expected_seq(), receiver.recv_bitmap())
            .ack
            .unwrap();
        assert_ne!(retained_ack.selective_bitmap, 0);

        let discarded = receiver
            .handle_data(SequenceCount::from(2), SequenceFlag::Last, b"CCCC")
            .unwrap();
        let discarded_ack = ack_state
            .on_data(discarded, receiver.expected_seq(), receiver.recv_bitmap())
            .ack
            .unwrap();
        assert_eq!(
            discarded_ack.selective_bitmap,
            retained_ack.selective_bitmap
        );

        receiver
            .handle_data(SequenceCount::from(0), SequenceFlag::First, b"AAAA")
            .unwrap();
        receiver
            .handle_data(SequenceCount::from(2), SequenceFlag::Last, b"CCCC")
            .unwrap();
        consume_and_compare(&mut receiver, b"AAAABBBBCCCC");
    }

    #[test]
    fn packed_reassembler_reclaims_partially_drained_storage() {
        let mut receiver: PackedReassembler<5, 3, 6, 32> = PackedReassembler::new();

        receiver
            .handle_data(SequenceCount::from(1), SequenceFlag::Continuation, b"BBB")
            .unwrap();
        receiver
            .handle_data(SequenceCount::from(3), SequenceFlag::Continuation, b"DDD")
            .unwrap();
        receiver
            .handle_data(SequenceCount::from(0), SequenceFlag::First, b"AAA")
            .unwrap();

        receiver
            .handle_data(SequenceCount::from(4), SequenceFlag::Last, b"EEE")
            .unwrap();
        receiver
            .handle_data(SequenceCount::from(2), SequenceFlag::Continuation, b"CCC")
            .unwrap();

        consume_and_compare(&mut receiver, b"AAABBBCCCDDDEEE");
    }

    #[test]
    fn lite_reassembler_advances_beyond_one_window() {
        const MTU: usize = 4;
        let mut rx: LiteReassembler<32, 4, MTU> = LiteReassembler::new();

        rx.handle_data(SequenceCount::from(0), SequenceFlag::First, b"AAAA")
            .unwrap();
        for seq in 1..5 {
            rx.handle_data(
                SequenceCount::from(seq),
                SequenceFlag::Continuation,
                b"BBBB",
            )
            .unwrap();
        }
        rx.handle_data(SequenceCount::from(5), SequenceFlag::Last, b"CC")
            .unwrap();

        assert_eq!(rx.expected_seq(), SequenceCount::from(6));
        assert_eq!(rx.message_len(), Some(22));
    }

    #[test]
    #[cfg(feature = "std")]
    fn selective_ack_bitmap_matches_sender_for_every_position() {
        let pool = HeapBufferPool::new(512);
        let sender_config = SenderConfig {
            source_address: test_remote_address(),
            apid: Apid::new(0x42).unwrap(),
            function_code: 0,
            rto_ticks: 100,
            max_retransmits: Some(3),
            header_overhead: SrsppDataPacket::HEADER_SIZE,
        };
        let mut sender: SenderMachine<'_, HeapBufferPool, 16, 64> =
            SenderMachine::new(sender_config, &pool, 256).unwrap();
        let mut sender_actions = SenderActions::new();

        for seq in 0..16 {
            sender
                .handle(
                    SenderEvent::SendRequest {
                        target: Address::satellite(1, 1),
                        data: &[seq as u8],
                    },
                    &mut sender_actions,
                )
                .unwrap();
            sender.mark_transmitted(SequenceCount::from(seq));
        }

        let mut receiver: PackedReassembler<16, 4, 64, 64> = PackedReassembler::new();
        let mut ack_state = AckState::new(&make_config(), test_remote_address());
        let mut latest_ack = None;

        for seq in 1..16 {
            let outcome = receiver
                .handle_data(
                    SequenceCount::from(seq),
                    SequenceFlag::Unsegmented,
                    &[seq as u8],
                )
                .unwrap();
            latest_ack = ack_state
                .on_data(outcome, receiver.expected_seq(), receiver.recv_bitmap())
                .ack;
        }

        let ack = latest_ack.unwrap();
        assert_eq!(ack.cumulative_ack.value(), SequenceCount::MAX);
        assert_eq!(ack.selective_bitmap, u16::MAX & !1);

        sender_actions.clear();
        sender
            .handle(
                SenderEvent::AckReceived {
                    cumulative_ack: ack.cumulative_ack,
                    selective_bitmap: ack.selective_bitmap,
                },
                &mut sender_actions,
            )
            .unwrap();

        assert!(sender.get_payload(SequenceCount::from(0)).is_some());
        for seq in 1..16 {
            assert!(sender.get_payload(SequenceCount::from(seq)).is_none());
        }
    }
}
