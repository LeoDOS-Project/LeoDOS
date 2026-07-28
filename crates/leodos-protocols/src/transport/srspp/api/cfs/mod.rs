/// Time-source abstraction for the endpoint.
mod clock;
/// Shared link with composable per-peer views.
mod endpoint;
/// Multi-stream SRSPP receive state and helpers used by the endpoint.
mod receiver;
/// SRSPP send state and helpers used by the endpoint.
mod sender;

pub use clock::{CfeClock, Clock};
pub use endpoint::{
    Connection, EndpointError, EndpointListener, EndpointReceiver, EndpointSender, ReceiveDecision,
    RecvKind, SrsppEndpoint,
};

use leodos_libcfs::cfe::time::SysTime;

use crate::network::spp::SequenceCount;
use crate::transport::srspp::machine::receiver::ReceiverError;
use crate::transport::srspp::machine::sender::SenderError;
use crate::transport::srspp::packet;

/// Errors from the SRSPP CFS transport layer.
#[derive(Debug, Clone, thiserror::Error)]
pub enum TransportError<E> {
    /// The sender state machine reported an error.
    #[error(transparent)]
    Sender(#[from] SenderError),
    /// The receiver state machine reported an error.
    #[error(transparent)]
    Receiver(#[from] ReceiverError),
    /// The underlying network failed.
    #[error("network error: {0}")]
    Network(E),
    /// A packet could not be built or parsed.
    #[error(transparent)]
    Packet(#[from] packet::SrsppPacketError),
    /// A packet was not acknowledged before the configured retransmission limit.
    #[error("delivery failed for sequence count {sequence}")]
    DeliveryFailed {
        /// Sequence count of the packet that reached the limit.
        sequence: u16,
    },
    /// End-of-stream has already been queued for this connection.
    #[error("connection is closed")]
    ConnectionClosed,
}

/// Fixed-capacity set of retransmission timers keyed by sequence number.
struct TimerSet<const N: usize> {
    /// Array of (sequence number, optional deadline) slots.
    timers: [(SequenceCount, Option<SysTime>); N],
}

impl<const N: usize> TimerSet<N> {
    /// Creates an empty timer set.
    fn new() -> Self {
        Self {
            timers: [(SequenceCount::new(), None); N],
        }
    }

    /// Starts a timer for the given sequence number with the specified deadline.
    fn start(&mut self, seq: SequenceCount, deadline: SysTime) {
        for slot in &mut self.timers {
            if slot.1.is_none() {
                *slot = (seq, Some(deadline));
                return;
            }
        }
    }

    /// Cancels the timer for the given sequence number.
    fn stop(&mut self, seq: SequenceCount) {
        for slot in &mut self.timers {
            if slot.0 == seq && slot.1.is_some() {
                slot.1 = None;
            }
        }
    }

    /// Returns an iterator of sequence numbers whose timers have expired.
    fn expired(&mut self, now: SysTime) -> impl Iterator<Item = SequenceCount> + '_ {
        self.timers.iter_mut().filter_map(move |slot| {
            if let Some(deadline) = slot.1 {
                if now >= deadline {
                    slot.1 = None;
                    return Some(slot.0);
                }
            }
            None
        })
    }

    /// Returns the earliest active deadline, if any.
    fn next_deadline(&self) -> Option<SysTime> {
        self.timers
            .iter()
            .filter_map(|(_, deadline)| *deadline)
            .min()
    }
}
