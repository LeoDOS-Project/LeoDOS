//! Internal receive state and helpers shared by [`super::endpoint::SrsppEndpoint`].
//!
//! Public entry points are `SrsppEndpoint::receiver(source)` and
//! `SrsppEndpoint::mailbox()` in [`super::endpoint`]. Nothing in
//! this file is `pub` to crate consumers — only the endpoint reaches
//! in here.

use leodos_libcfs::cfe::duration::Duration;
use leodos_libcfs::cfe::time::SysTime;

use crate::network::NetworkWrite;
use crate::network::isl::address::Address;
use crate::network::spp::SequenceCount;
use crate::transport::srspp::api::cfs::Clock;
use crate::transport::srspp::machine::receiver::AckInfo;
use crate::transport::srspp::machine::receiver::HandleResult;
use crate::transport::srspp::machine::receiver::Reassembler;
use crate::transport::srspp::machine::receiver::ReceiverConfig;
use crate::transport::srspp::machine::receiver::ReceiverError;
use crate::transport::srspp::machine::receiver::ReceiverMachine;
use crate::transport::srspp::machine::receiver::TimerAction;
use crate::transport::srspp::packet::SrsppAckPacket;
use crate::transport::srspp::packet::SrsppDataPacket;
use crate::transport::srspp::packet::SrsppEosPacket;
use crate::transport::srspp::packet::SrsppPacket;
use crate::transport::srspp::packet::SrsppType;
use crate::utils::cell::SyncRefCell;
use heapless::LinearMap;

use super::Connection;
use super::TransportError;

/// Buffer size for outgoing ACK packets.
pub(super) const ACK_BUFFER_SIZE: usize = 32;

const CONNECTION_ID_WORDS: usize = 4;

/// Connection identifiers already opened by one remote sender.
pub(super) struct ConnectionHistory {
    seen: [u64; CONNECTION_ID_WORDS],
}

impl ConnectionHistory {
    fn new() -> Self {
        Self {
            seen: [0; CONNECTION_ID_WORDS],
        }
    }

    fn contains(&self, connection_id: u8) -> bool {
        let id = connection_id as usize;
        self.seen[id / u64::BITS as usize] & (1 << (id % u64::BITS as usize)) != 0
    }

    fn prepare(&mut self, connection_id: u8) {
        if connection_id == 0 && self.seen.iter().all(|word| *word == u64::MAX) {
            self.seen = [0; CONNECTION_ID_WORDS];
        }
    }

    fn record(&mut self, connection_id: u8) {
        let id = connection_id as usize;
        self.seen[id / u64::BITS as usize] |= 1 << (id % u64::BITS as usize);
    }
}

/// Receiver state for one incoming connection.
pub(super) struct StreamState<R: Reassembler> {
    pub(super) machine: ReceiverMachine<R>,
    pub(super) ack_deadline: Option<SysTime>,
    pub(super) progress_deadline: Option<SysTime>,
}

/// Multi-source receive state shared by mailbox and explicit receiver views.
pub(super) struct MultiReceiverState<
    E,
    R: Reassembler,
    const MAX_STREAMS: usize,
    const MAX_PEERS: usize,
> {
    pub(super) config: ReceiverConfig,
    pub(super) streams: LinearMap<Connection, StreamState<R>, MAX_STREAMS>,
    pub(super) connection_history: LinearMap<Address, ConnectionHistory, MAX_PEERS>,
    pub(super) ack_delay: Duration,
    pub(super) error: Option<TransportError<E>>,
}

enum DispatchResult {
    Handled(HandleResult),
    Duplicate,
    Unavailable,
}

/// Processes an incoming data or end-of-stream packet.
pub(super) async fn process_data<E, R, C, const MAX_STREAMS: usize, const MAX_PEERS: usize>(
    state: &SyncRefCell<MultiReceiverState<E, R, MAX_STREAMS, MAX_PEERS>>,
    ack_buffer: &mut [u8],
    packet: &[u8],
    clock: &C,
    link: &mut impl NetworkWrite<Error = E>,
) -> Result<(), TransportError<E>>
where
    E: Clone,
    R: Reassembler,
    C: Clock,
{
    let Ok(parsed) = SrsppPacket::parse(packet) else {
        return Ok(());
    };
    match parsed.srspp_type() {
        Ok(SrsppType::Data) => {
            let Ok(data) = SrsppDataPacket::parse(packet) else {
                return Ok(());
            };
            let connection = Connection::new(
                data.srspp_header.source_address(),
                data.srspp_header.connection_id(),
            );
            let seq = data.primary.sequence_count();
            let flags = data.primary.sequence_flag();
            let result = drive_machine(state, connection, |machine| {
                machine.handle_data(seq, flags, &data.payload)
            })?;
            finish_dispatch(state, ack_buffer, connection, seq, result, clock, link).await
        }
        Ok(SrsppType::Eos) => {
            let Ok(eos) = SrsppEosPacket::parse(packet) else {
                return Ok(());
            };
            let connection = Connection::new(
                eos.srspp_header.source_address(),
                eos.srspp_header.connection_id(),
            );
            let seq = eos.primary.sequence_count();
            let flags = eos.primary.sequence_flag();
            let result =
                drive_machine(state, connection, |machine| machine.handle_eos(seq, flags))?;
            finish_dispatch(state, ack_buffer, connection, seq, result, clock, link).await
        }
        _ => Ok(()),
    }
}

pub(super) fn eos_reached<R: Reassembler>(stream: &StreamState<R>) -> bool {
    stream.machine.eos_reached()
}

/// Creates receiver state for a new connection and applies one machine event.
fn drive_machine<E, R, F, const MAX_STREAMS: usize, const MAX_PEERS: usize>(
    state: &SyncRefCell<MultiReceiverState<E, R, MAX_STREAMS, MAX_PEERS>>,
    connection: Connection,
    event: F,
) -> Result<DispatchResult, TransportError<E>>
where
    E: Clone,
    R: Reassembler,
    F: FnOnce(&mut ReceiverMachine<R>) -> Result<HandleResult, ReceiverError>,
{
    state.with_mut(|s| -> Result<DispatchResult, TransportError<E>> {
        if let Some(stream) = s.streams.get_mut(&connection) {
            return Ok(DispatchResult::Handled(event(&mut stream.machine)?));
        }

        let inserted_history = !s.connection_history.contains_key(&connection.sender());
        if inserted_history
            && s.connection_history
                .insert(connection.sender(), ConnectionHistory::new())
                .is_err()
        {
            return Ok(DispatchResult::Unavailable);
        }

        let Some(history) = s.connection_history.get_mut(&connection.sender()) else {
            return Ok(DispatchResult::Unavailable);
        };
        history.prepare(connection.id());
        if history.contains(connection.id()) {
            return Ok(DispatchResult::Duplicate);
        }

        if s.streams
            .insert(
                connection,
                StreamState {
                    machine: ReceiverMachine::new(&s.config, connection.sender()),
                    ack_deadline: None,
                    progress_deadline: None,
                },
            )
            .is_err()
        {
            if inserted_history {
                s.connection_history.remove(&connection.sender());
            }
            return Ok(DispatchResult::Unavailable);
        }

        let Some(history) = s.connection_history.get_mut(&connection.sender()) else {
            s.streams.remove(&connection);
            return Ok(DispatchResult::Unavailable);
        };
        history.record(connection.id());
        let Some(stream) = s.streams.get_mut(&connection) else {
            return Ok(DispatchResult::Unavailable);
        };
        Ok(DispatchResult::Handled(event(&mut stream.machine)?))
    })
}

async fn finish_dispatch<E, R, C, const MAX_STREAMS: usize, const MAX_PEERS: usize>(
    state: &SyncRefCell<MultiReceiverState<E, R, MAX_STREAMS, MAX_PEERS>>,
    ack_buffer: &mut [u8],
    connection: Connection,
    sequence_count: SequenceCount,
    result: DispatchResult,
    clock: &C,
    link: &mut impl NetworkWrite<Error = E>,
) -> Result<(), TransportError<E>>
where
    E: Clone,
    R: Reassembler,
    C: Clock,
{
    match result {
        DispatchResult::Handled(result) => {
            drive_actions(state, ack_buffer, connection, result, clock, link).await
        }
        DispatchResult::Duplicate => {
            let result = HandleResult {
                ack: Some(AckInfo {
                    destination: connection.sender(),
                    cumulative_ack: sequence_count,
                    selective_bitmap: 0,
                }),
                ..HandleResult::default()
            };
            drive_actions(state, ack_buffer, connection, result, clock, link).await
        }
        DispatchResult::Unavailable => Ok(()),
    }
}

/// Walks expired ACK and progress timers across all streams.
pub(super) async fn handle_timeouts<E, R, C, const MAX_STREAMS: usize, const MAX_PEERS: usize>(
    state: &SyncRefCell<MultiReceiverState<E, R, MAX_STREAMS, MAX_PEERS>>,
    ack_buffer: &mut [u8],
    clock: &C,
    link: &mut impl NetworkWrite<Error = E>,
) -> Result<(), TransportError<E>>
where
    E: Clone,
    R: Reassembler,
    C: Clock,
{
    let now = clock.now();

    let ack_expired = state.with(|s| {
        s.streams
            .iter()
            .filter_map(|(connection, stream)| {
                stream
                    .ack_deadline
                    .filter(|&d| now >= d)
                    .map(|_| *connection)
            })
            .collect::<heapless::Vec<_, MAX_STREAMS>>()
    });

    for connection in ack_expired {
        let result = state.with_mut(|s| {
            if let Some(stream) = s.streams.get_mut(&connection) {
                stream.ack_deadline = None;
                stream.machine.on_ack_timeout()
            } else {
                HandleResult::default()
            }
        });
        drive_actions(state, ack_buffer, connection, result, clock, link).await?;
    }

    let progress_expired = state.with(|s| {
        s.streams
            .iter()
            .filter_map(|(connection, stream)| {
                stream
                    .progress_deadline
                    .filter(|&d| now >= d)
                    .map(|_| *connection)
            })
            .collect::<heapless::Vec<_, MAX_STREAMS>>()
    });

    for connection in progress_expired {
        let result = state.with_mut(|s| -> Result<HandleResult, TransportError<E>> {
            if let Some(stream) = s.streams.get_mut(&connection) {
                stream.progress_deadline = None;
                Ok(stream.machine.skip_gap()?)
            } else {
                Ok(HandleResult::default())
            }
        })?;
        drive_actions(state, ack_buffer, connection, result, clock, link).await?;
    }

    Ok(())
}

/// Earliest deadline across all streams (ACK or progress).
pub(super) fn next_deadline<E, R, const MAX_STREAMS: usize, const MAX_PEERS: usize>(
    state: &SyncRefCell<MultiReceiverState<E, R, MAX_STREAMS, MAX_PEERS>>,
) -> Option<SysTime>
where
    R: Reassembler,
{
    state.with(|s| {
        s.streams
            .iter()
            .map(|(_, s)| s)
            .flat_map(|s| [s.ack_deadline, s.progress_deadline])
            .flatten()
            .min()
    })
}

async fn drive_actions<E, R, C, const MAX_STREAMS: usize, const MAX_PEERS: usize>(
    state: &SyncRefCell<MultiReceiverState<E, R, MAX_STREAMS, MAX_PEERS>>,
    ack_buffer: &mut [u8],
    connection: Connection,
    result: HandleResult,
    clock: &C,
    link: &mut impl NetworkWrite<Error = E>,
) -> Result<(), TransportError<E>>
where
    E: Clone,
    R: Reassembler,
    C: Clock,
{
    if let Some(AckInfo {
        destination,
        cumulative_ack,
        selective_bitmap,
    }) = result.ack
    {
        let (local_address, apid, function_code) = state.with(|s| {
            (
                s.config.local_address,
                s.config.apid,
                s.config.function_code,
            )
        });
        let ack = SrsppAckPacket::builder()
            .buffer(ack_buffer)
            .source_address(local_address)
            .connection_id(connection.id())
            .target(destination)
            .apid(apid)
            .function_code(function_code)
            .cumulative_ack(cumulative_ack)
            .selective_bitmap(selective_bitmap)
            .sequence_count(SequenceCount::from(0))
            .build()?;
        link.write(zerocopy::IntoBytes::as_bytes(ack))
            .await
            .map_err(TransportError::Network)?;
    }

    let ack_delay = state.with(|s| s.ack_delay);
    let now = clock.now();
    state.with_mut(|s| {
        if let Some(action) = result.ack_timer {
            if let Some(entry) = s.streams.get_mut(&connection) {
                entry.ack_deadline = match action {
                    TimerAction::Start { .. } => Some(now + SysTime::from(ack_delay)),
                    TimerAction::Stop => None,
                };
            }
        }
        if let Some(action) = result.progress_timer {
            if let Some(entry) = s.streams.get_mut(&connection) {
                entry.progress_deadline = match action {
                    TimerAction::Start { ticks } => {
                        let delay = Duration::from_millis(ticks);
                        Some(now + SysTime::from(delay))
                    }
                    TimerAction::Stop => None,
                };
            }
        }
    });

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::ConnectionHistory;

    #[test]
    fn connection_history_rejects_reuse_until_the_identifier_wraps() {
        let mut history = ConnectionHistory::new();
        history.record(0);

        history.prepare(0);
        assert!(history.contains(0));

        for connection_id in 1..=u8::MAX {
            history.record(connection_id);
        }

        history.prepare(0);
        assert!(!history.contains(0));
        history.record(0);
        assert!(history.contains(0));
    }
}
