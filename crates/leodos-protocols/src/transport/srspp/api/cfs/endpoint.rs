//! Shared SRSPP link with composable per-peer views.
//!
//! [`SrsppEndpoint`] owns one link plus a pool of pre-allocated sender
//! and receiver state, and exposes three orthogonal views:
//!
//! - [`SrsppEndpoint::sender`] — outbound connection to one target.
//! - [`SrsppEndpoint::receiver`] — inbound bound to one source.
//! - [`SrsppEndpoint::listener`] — inbound from any source.
//!
//! The endpoint demuxes incoming packets to the right view and routes
//! outgoing packets through the shared link. Conflict rules:
//!
//! 1. Two listeners are not allowed simultaneously.
//! 2. Two receivers bound to the same source are not allowed.
//! 3. A listener and any explicit receiver are mutually exclusive.
//!
//! Dropping a sender releases its slot after end-of-stream has been
//! acknowledged. Receiver and listener handles release their bindings
//! when dropped.

use core::cell::Cell;
use core::future::poll_fn;
use core::task::Poll;

use futures::FutureExt;
use heapless::Vec;
use leodos_libcfs::cfe::duration::Duration;
use leodos_libcfs::cfe::time::SysTime;

use zerocopy::Immutable;
use zerocopy::IntoBytes;

use crate::buffer_pool::BufferPool;
use crate::network::NetworkRead;
use crate::network::NetworkWrite;
use crate::network::isl::address::Address;
use crate::network::spp::SequenceFlag;
use crate::transport::srspp::api::cfs::TimerSet;
use crate::transport::srspp::api::cfs::TransportError;
use crate::transport::srspp::dtn::AlwaysReachable;
use crate::transport::srspp::dtn::MessageStore;
use crate::transport::srspp::dtn::NoStore;
use crate::transport::srspp::dtn::Reachable;
use crate::transport::srspp::machine::receiver::ReceiverBackend;
use crate::transport::srspp::machine::receiver::ReceiverConfig;
use crate::transport::srspp::machine::receiver::ReceiverError;
use crate::transport::srspp::machine::receiver::ReceiverMachine;
use crate::transport::srspp::machine::sender::SenderActions;
use crate::transport::srspp::machine::sender::SenderConfig;
use crate::transport::srspp::machine::sender::SenderError;
use crate::transport::srspp::machine::sender::SenderEvent;
use crate::transport::srspp::machine::sender::SenderMachine;
use crate::transport::srspp::packet::SrsppAckPacket;
use crate::transport::srspp::packet::SrsppPacket;
use crate::transport::srspp::packet::SrsppType;
use crate::transport::srspp::rto::RtoPolicy;
use crate::utils::cell::SyncRefCell;

use super::clock::Clock;
use super::receiver::ACK_BUFFER_SIZE;
use super::receiver::MultiReceiverState;
use super::receiver::StreamState;
use super::receiver::eos_reached;
use super::receiver::handle_timeouts as receiver_handle_timeouts;
use super::receiver::next_deadline as receiver_next_deadline;
use super::receiver::process_data;
use super::sender::DtnContext;
use super::sender::SenderState;
use super::sender::drain_stored;
use super::sender::duration_until;
use super::sender::handle_timeouts as sender_handle_timeouts;
use super::sender::next_deadline as sender_next_deadline;
use super::sender::process_ack;
use super::sender::transmit;

/// Operating mode for the receive side of the endpoint.
///
/// Listener and Receivers are mutually exclusive (rule 4); a single
/// flag tracks which is active so view constructors can fail early.
#[derive(Copy, Clone, PartialEq, Eq)]
enum Mode {
    None,
    Listener,
    Receivers,
}

/// Identifies an incoming connection.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct Connection {
    sender: Address,
    id: u8,
}

impl Connection {
    /// Creates a connection identifier from its sender and sender-assigned ID.
    pub const fn new(sender: Address, id: u8) -> Self {
        Self { sender, id }
    }

    /// Returns the address that created the connection.
    pub const fn sender(self) -> Address {
        self.sender
    }

    /// Returns the identifier assigned by the sender.
    pub const fn id(self) -> u8 {
        self.id
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
struct TxBinding {
    target: Address,
    connection_id: u8,
}

/// Pre-allocated sender slot. Bound on `sender()` and released after
/// its sender has closed cleanly and been dropped.
struct TxSlot<'pool, E, P: BufferPool + 'pool, const WIN: usize, const MTU: usize> {
    binding: Cell<Option<TxBinding>>,
    release_requested: Cell<bool>,
    state: SyncRefCell<SenderState<'pool, E, P, WIN, MTU>>,
}

const CONNECTION_ID_COUNT: usize = u8::MAX as usize + 1;

/// Errors produced by [`SrsppEndpoint`] view constructors.
#[derive(Debug, Clone, thiserror::Error)]
pub enum EndpointError<E> {
    /// Underlying transport error.
    #[error(transparent)]
    Transport(#[from] TransportError<E>),
    /// A listener is already alive (rule 1).
    #[error("listener already exists")]
    ListenerExists,
    /// Cannot allocate explicit receiver while a listener is alive (rule 4).
    #[error("listener active")]
    ListenerActive,
    /// Cannot create listener while explicit receivers exist (rule 4).
    #[error("explicit receivers active")]
    ReceiversActive,
    /// A receiver is already bound to this source (rule 2).
    #[error("source already bound")]
    SourceBound(Address),
    /// All sender slots are in use.
    #[error("no free tx slots")]
    NoTxSlots,
    /// Every connection ID is active or waiting for its reuse delay.
    #[error("no connection IDs available")]
    NoConnectionIds,
    /// All receiver slots are in use.
    #[error("no free rx slots")]
    NoRxSlots,
}

/// SRSPP link shared by composable per-peer views.
///
/// See the [module docs](self) for the conflict rules. `MAX_TX`
/// bounds concurrent senders, `MAX_STREAMS` bounds concurrent inbound
/// sources (used by both listener and explicit receivers).
pub struct SrsppEndpoint<
    'pool,
    E,
    P: BufferPool + 'pool,
    S: MessageStore = NoStore,
    Re: Reachable = AlwaysReachable,
    Rb: ReceiverBackend = ReceiverMachine<8, 512, 4096, 8192>,
    const WIN: usize = 8,
    const MTU: usize = 512,
    const MAX_TX: usize = 4,
    const MAX_STREAMS: usize = 4,
> {
    tx_slots: Vec<TxSlot<'pool, E, P, WIN, MTU>, MAX_TX>,
    rx_state: SyncRefCell<MultiReceiverState<E, Rb, MAX_STREAMS>>,
    bound_sources: SyncRefCell<Vec<Address, MAX_STREAMS>>,
    mode: Cell<Mode>,
    shutdown: Cell<bool>,
    dtn: SyncRefCell<DtnContext<S, Re>>,
    retired_connection_ids: SyncRefCell<[Option<SysTime>; CONNECTION_ID_COUNT]>,
    last_now: Cell<Option<SysTime>>,
    connection_reuse_delay: Duration,
    origin: Address,
}

/// Outcome of a single receive call.
///
/// `Data` carries the byte length of the message copied into the
/// caller's buffer. `Eos` signals that the bound source (or the
/// reported source for a listener) finished its stream and will not
/// produce further data; the caller's buffer is left untouched.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum RecvKind {
    /// `len` bytes of payload were written to the caller's buffer.
    Data(usize),
    /// End-of-stream marker — peer signaled it is done sending.
    Eos,
}

/// Decides whether a received message can be consumed.
pub enum ReceiveDecision<T> {
    /// Removes the message from SRSPP and returns the supplied value.
    Accept(T),
    /// Leaves the message in SRSPP so it can be offered again later.
    Retry,
}

impl<
    'pool,
    E: Clone,
    P: BufferPool + 'pool,
    S: MessageStore,
    Re: Reachable,
    Rb: ReceiverBackend,
    const WIN: usize,
    const MTU: usize,
    const MAX_TX: usize,
    const MAX_STREAMS: usize,
> SrsppEndpoint<'pool, E, P, S, Re, Rb, WIN, MTU, MAX_TX, MAX_STREAMS>
{
    /// Constructs a new endpoint with `MAX_TX` pre-allocated sender slots.
    ///
    /// Each sender slot reserves `buf_size` bytes from `pool` for its
    /// send buffer. The receive side allocates per-source state lazily
    /// as packets arrive. `connection_reuse_delay` must be at least the
    /// maximum time that an old packet may remain in transit.
    pub fn new(
        pool: &'pool P,
        buf_size: usize,
        sender_config: SenderConfig,
        receiver_config: ReceiverConfig,
        connection_reuse_delay_ms: u32,
        store: S,
        reachable: Re,
    ) -> Result<Self, P::Error> {
        let origin = sender_config.source_address;
        let ack_delay = Duration::from_millis(receiver_config.ack_delay_ticks);
        let mut tx_slots = Vec::new();
        for _ in 0..MAX_TX {
            let machine = SenderMachine::new(sender_config.clone(), pool, buf_size)?;
            let _ = tx_slots.push(TxSlot {
                binding: Cell::new(None),
                release_requested: Cell::new(false),
                state: SyncRefCell::new(SenderState {
                    machine,
                    actions: SenderActions::new(),
                    timers: TimerSet::new(),
                    closed: false,
                    error: None,
                }),
            });
        }
        Ok(Self {
            tx_slots,
            rx_state: SyncRefCell::new(MultiReceiverState {
                config: receiver_config,
                streams: heapless::LinearMap::new(),
                ack_delay,
                error: None,
            }),
            bound_sources: SyncRefCell::new(Vec::new()),
            mode: Cell::new(Mode::None),
            shutdown: Cell::new(false),
            dtn: SyncRefCell::new(DtnContext { store, reachable }),
            retired_connection_ids: SyncRefCell::new([None; CONNECTION_ID_COUNT]),
            last_now: Cell::new(None),
            connection_reuse_delay: Duration::from_millis(connection_reuse_delay_ms),
            origin,
        })
    }

    /// Signals the run loop to exit gracefully once all sender slots
    /// are idle and all receiver streams have surfaced their EOS.
    ///
    /// Calling [`run`](Self::run) after `shutdown` is set returns
    /// immediately. Already-running `run` futures observe the flag at
    /// the top of each iteration and exit when no work is pending.
    pub fn shutdown(&self) {
        self.shutdown.set(true);
    }

    /// Opens a connection to `target`.
    ///
    /// Each live sender receives a distinct connection ID. More than one
    /// sender may therefore communicate with the same target concurrently.
    pub fn sender(
        &self,
        target: Address,
    ) -> Result<EndpointSender<'_, 'pool, E, P, S, Re, WIN, MTU>, EndpointError<E>> {
        let Some(slot) = self
            .tx_slots
            .iter()
            .find(|slot| slot.binding.get().is_none())
        else {
            return Err(EndpointError::NoTxSlots);
        };
        let connection_id = self.allocate_connection_id()?;
        reset_slot(slot);
        slot.release_requested.set(false);
        slot.binding.set(Some(TxBinding {
            target,
            connection_id,
        }));
        Ok(EndpointSender {
            state: &slot.state,
            slot_binding: &slot.binding,
            release_requested: &slot.release_requested,
            retired_connection_ids: &self.retired_connection_ids,
            last_now: &self.last_now,
            connection_reuse_delay: self.connection_reuse_delay,
            dtn: &self.dtn,
            origin: self.origin,
            target,
            connection_id,
        })
    }

    /// Allocates a receiver bound to `source`.
    ///
    /// Errors if a listener is alive (rule 4), the source is already
    /// bound (rule 2), or capacity is exhausted.
    pub fn receiver(
        &self,
        source: Address,
    ) -> Result<EndpointReceiver<'_, E, Rb, MAX_STREAMS>, EndpointError<E>> {
        if self.mode.get() == Mode::Listener {
            return Err(EndpointError::ListenerActive);
        }
        let already = self
            .bound_sources
            .with(|bs| bs.iter().any(|&a| a == source));
        if already {
            return Err(EndpointError::SourceBound(source));
        }
        let pushed = self.bound_sources.with_mut(|bs| bs.push(source).is_ok());
        if !pushed {
            return Err(EndpointError::NoRxSlots);
        }
        self.mode.set(Mode::Receivers);
        Ok(EndpointReceiver {
            rx_state: &self.rx_state,
            bound_sources: &self.bound_sources,
            mode: &self.mode,
            source,
        })
    }

    /// Allocates the listener.
    ///
    /// Errors if a listener already exists (rule 1) or any explicit
    /// receiver is active (rule 4).
    pub fn listener(&self) -> Result<EndpointListener<'_, E, Rb, MAX_STREAMS>, EndpointError<E>> {
        match self.mode.get() {
            Mode::Listener => return Err(EndpointError::ListenerExists),
            Mode::Receivers => return Err(EndpointError::ReceiversActive),
            Mode::None => {}
        }
        self.mode.set(Mode::Listener);
        Ok(EndpointListener {
            rx_state: &self.rx_state,
            mode: &self.mode,
        })
    }

    /// Drives the I/O loop. Reads packets from `link`, demuxes to the
    /// matching receiver stream or sender slot, and runs retransmission
    /// and ACK timers. Returns on link error.
    ///
    /// `clock` supplies the time source for retransmit deadlines and
    /// the inter-poll sleep. Production callers pass [`CfeClock`];
    /// tests may substitute a mock that returns scripted values
    /// without touching cFE FFI.
    pub async fn run<L, Rto, C>(
        &self,
        mut link: L,
        rto_policy: Rto,
        clock: C,
    ) -> Result<(), TransportError<E>>
    where
        L: NetworkRead<Error = E> + NetworkWrite<Error = E>,
        Rto: RtoPolicy,
        C: Clock,
    {
        let mut tx_buffer = [0u8; MTU];
        let mut recv_buffer = [0u8; MTU];
        let mut ack_buffer = [0u8; ACK_BUFFER_SIZE];

        loop {
            let now = clock.now();
            self.last_now.set(Some(now));
            self.retire_released_senders(now);

            if let Some(e) = self.global_error() {
                return Err(e);
            }

            if self.shutdown.get() && self.is_quiescent() {
                return Ok(());
            }

            for slot in self.tx_slots.iter() {
                let Some(binding) = slot.binding.get() else {
                    continue;
                };
                if let Err(e) = drain_stored(
                    &slot.state,
                    &self.dtn,
                    &mut tx_buffer,
                    self.origin,
                    binding.connection_id,
                    &rto_policy,
                    &clock,
                    &mut link,
                )
                .await
                {
                    self.set_errors(e.clone());
                    return Err(e);
                }
                if let Err(e) = transmit(
                    &slot.state,
                    &mut tx_buffer,
                    binding.connection_id,
                    &rto_policy,
                    &clock,
                    &mut link,
                )
                .await
                {
                    self.set_errors(e.clone());
                    return Err(e);
                }
            }

            let timeout = self.next_timeout(&clock);

            let event = {
                let read_fut = link.read(&mut recv_buffer).fuse();
                let sleep_fut = clock.sleep(timeout).fuse();
                pin_utils::pin_mut!(read_fut, sleep_fut);
                futures::select_biased! {
                    r = read_fut => Some(r),
                    _ = sleep_fut => None,
                }
            };

            match event {
                Some(Ok(len)) => {
                    if let Err(e) = self
                        .handle_incoming(&recv_buffer[..len], &mut ack_buffer, &clock, &mut link)
                        .await
                    {
                        self.set_errors(e.clone());
                        return Err(e);
                    }
                }
                Some(Err(e)) => {
                    let err = TransportError::Network(e);
                    self.set_errors(err.clone());
                    return Err(err);
                }
                None => {
                    if let Err(e) =
                        receiver_handle_timeouts(&self.rx_state, &mut ack_buffer, &clock, &mut link)
                            .await
                    {
                        self.set_errors(e.clone());
                        return Err(e);
                    }
                    for slot in self.tx_slots.iter() {
                        let Some(binding) = slot.binding.get() else {
                            continue;
                        };
                        if let Err(e) = sender_handle_timeouts(
                            &slot.state,
                            &mut tx_buffer,
                            binding.connection_id,
                            &rto_policy,
                            &clock,
                            &mut link,
                        )
                        .await
                        {
                            self.set_errors(e.clone());
                            return Err(e);
                        }
                    }
                }
            }
        }
    }

    async fn handle_incoming<L, C>(
        &self,
        packet: &[u8],
        ack_buffer: &mut [u8],
        clock: &C,
        link: &mut L,
    ) -> Result<(), TransportError<E>>
    where
        L: NetworkWrite<Error = E>,
        C: Clock,
    {
        self.last_now.set(Some(clock.now()));
        let Ok(parsed) = SrsppPacket::parse(packet) else {
            return Ok(());
        };
        match parsed.srspp_type() {
            Ok(SrsppType::Data) | Ok(SrsppType::Eos) => {
                let connection = Connection::new(parsed.source_address(), parsed.connection_id());
                if self.mode.get() == Mode::Receivers {
                    let bound = self
                        .bound_sources
                        .with(|bs| bs.iter().any(|&a| a == connection.sender()));
                    if !bound {
                        return Ok(());
                    }
                }
                process_data(
                    &self.rx_state,
                    ack_buffer,
                    packet,
                    self.connection_reuse_delay,
                    clock,
                    link,
                )
                .await
            }
            Ok(SrsppType::Ack) => {
                let Ok(ack) = SrsppAckPacket::parse(packet) else {
                    return Ok(());
                };
                let from = ack.srspp_header.source_address();
                let connection_id = ack.srspp_header.connection_id();
                let Some(slot) = self.tx_slots.iter().find(|slot| {
                    slot.binding.get()
                        == Some(TxBinding {
                            target: from,
                            connection_id,
                        })
                }) else {
                    return Ok(());
                };
                process_ack(&slot.state, packet)
            }
            Err(_) => Ok(()),
        }
    }

    fn next_timeout(&self, clock: &impl Clock) -> Duration {
        let r = receiver_next_deadline(&self.rx_state);
        let mut earliest = r;
        for slot in self.tx_slots.iter() {
            if slot.binding.get().is_none() {
                continue;
            }
            let s = sender_next_deadline(&slot.state);
            earliest = match (earliest, s) {
                (Some(a), Some(b)) => Some(if a < b { a } else { b }),
                (a, b) => a.or(b),
            };
        }
        duration_until(clock, earliest)
    }

    fn set_errors(&self, err: TransportError<E>) {
        self.rx_state.with_mut(|s| s.error = Some(err.clone()));
        for slot in self.tx_slots.iter() {
            slot.state.with_mut(|s| s.error = Some(err.clone()));
        }
    }

    fn global_error(&self) -> Option<TransportError<E>> {
        self.rx_state.with(|s| s.error.clone())
    }

    fn allocate_connection_id(&self) -> Result<u8, EndpointError<E>> {
        let now = self.last_now.get();
        for raw in 0..CONNECTION_ID_COUNT {
            let connection_id = raw as u8;
            let active = self.tx_slots.iter().any(|slot| {
                slot.binding
                    .get()
                    .is_some_and(|binding| binding.connection_id == connection_id)
            });
            if active {
                continue;
            }

            let available = self.retired_connection_ids.with(|retired| {
                retired[raw].is_none_or(|deadline| now.is_some_and(|time| time >= deadline))
            });
            if available {
                self.retired_connection_ids.with_mut(|retired| {
                    retired[raw] = None;
                });
                return Ok(connection_id);
            }
        }
        Err(EndpointError::NoConnectionIds)
    }

    fn retire_released_senders(&self, now: SysTime) {
        for slot in self.tx_slots.iter() {
            if slot.release_requested.get() {
                retire_slot(
                    slot,
                    &self.retired_connection_ids,
                    self.connection_reuse_delay,
                    now,
                );
            }
        }
    }

    /// True when no live sender slot has work in flight and every
    /// receiver stream has surfaced its EOS to a consumer. Paired with
    /// the `shutdown` flag to drive a clean run-loop exit.
    fn is_quiescent(&self) -> bool {
        let senders_idle = self
            .tx_slots
            .iter()
            .all(|slot| slot.binding.get().is_none() || slot.state.with(|s| s.machine.is_idle()));
        let recv_done = self.rx_state.with(|s| {
            s.streams
                .iter()
                .all(|(_, stream)| stream.eos_observed && !stream.machine.has_message())
        });
        senders_idle && recv_done
    }
}

fn reset_slot<'pool, E, P, const WIN: usize, const MTU: usize>(slot: &TxSlot<'pool, E, P, WIN, MTU>)
where
    P: BufferPool + 'pool,
{
    slot.state.with_mut(|s| {
        s.machine.reset();
        s.actions.clear();
        s.timers = TimerSet::new();
        s.closed = false;
        s.error = None;
    });
}

fn retire_slot<'pool, E, P, const WIN: usize, const MTU: usize>(
    slot: &TxSlot<'pool, E, P, WIN, MTU>,
    retired_connection_ids: &SyncRefCell<[Option<SysTime>; CONNECTION_ID_COUNT]>,
    connection_reuse_delay: Duration,
    now: SysTime,
) where
    P: BufferPool + 'pool,
{
    retire_sender_state(
        &slot.state,
        &slot.binding,
        &slot.release_requested,
        retired_connection_ids,
        connection_reuse_delay,
        now,
    );
}

fn retire_sender_state<'pool, E, P, const WIN: usize, const MTU: usize>(
    state: &SyncRefCell<SenderState<'pool, E, P, WIN, MTU>>,
    slot_binding: &Cell<Option<TxBinding>>,
    release_requested: &Cell<bool>,
    retired_connection_ids: &SyncRefCell<[Option<SysTime>; CONNECTION_ID_COUNT]>,
    connection_reuse_delay: Duration,
    now: SysTime,
) where
    P: BufferPool + 'pool,
{
    let ready =
        state.with(|sender| sender.closed && sender.error.is_none() && sender.machine.is_idle());
    if !ready {
        return;
    }
    let Some(binding) = slot_binding.get() else {
        return;
    };

    reset_sender_state(state);
    retired_connection_ids.with_mut(|retired| {
        retired[binding.connection_id as usize] = Some(now + SysTime::from(connection_reuse_delay));
    });
    slot_binding.set(None);
    release_requested.set(false);
}

fn reset_sender_state<'pool, E, P, const WIN: usize, const MTU: usize>(
    state: &SyncRefCell<SenderState<'pool, E, P, WIN, MTU>>,
) where
    P: BufferPool + 'pool,
{
    state.with_mut(|sender| {
        sender.machine.reset();
        sender.actions.clear();
        sender.timers = TimerSet::new();
        sender.closed = false;
        sender.error = None;
    });
}

/// Outbound view bound to a single target.
///
/// Drop requests release of the slot. Rebinding occurs only after
/// end-of-stream has been acknowledged.
pub struct EndpointSender<
    'a,
    'pool,
    E,
    P: BufferPool + 'pool,
    S: MessageStore,
    Re: Reachable,
    const WIN: usize,
    const MTU: usize,
> {
    state: &'a SyncRefCell<SenderState<'pool, E, P, WIN, MTU>>,
    slot_binding: &'a Cell<Option<TxBinding>>,
    release_requested: &'a Cell<bool>,
    retired_connection_ids: &'a SyncRefCell<[Option<SysTime>; CONNECTION_ID_COUNT]>,
    last_now: &'a Cell<Option<SysTime>>,
    connection_reuse_delay: Duration,
    dtn: &'a SyncRefCell<DtnContext<S, Re>>,
    origin: Address,
    target: Address,
    connection_id: u8,
}

impl<
    'a,
    'pool,
    E,
    P: BufferPool + 'pool,
    S: MessageStore,
    Re: Reachable,
    const WIN: usize,
    const MTU: usize,
> Drop for EndpointSender<'a, 'pool, E, P, S, Re, WIN, MTU>
{
    fn drop(&mut self) {
        self.release_requested.set(true);
        if let Some(now) = self.last_now.get() {
            retire_sender_state(
                self.state,
                self.slot_binding,
                self.release_requested,
                self.retired_connection_ids,
                self.connection_reuse_delay,
                now,
            );
        }
    }
}

impl<
    'a,
    'pool,
    E: Clone,
    P: BufferPool + 'pool,
    S: MessageStore,
    Re: Reachable,
    const WIN: usize,
    const MTU: usize,
> EndpointSender<'a, 'pool, E, P, S, Re, WIN, MTU>
{
    /// Returns the bound target.
    pub fn target(&self) -> Address {
        self.target
    }

    /// Returns the ID assigned to this connection.
    pub fn connection_id(&self) -> u8 {
        self.connection_id
    }

    /// Sends data to the bound target.
    ///
    /// Stores the message via the DTN store if the target is currently
    /// unreachable; otherwise enters SRSPP for reliable delivery.
    pub async fn send(
        &mut self,
        data: &(impl IntoBytes + Immutable + ?Sized),
    ) -> Result<(), TransportError<E>> {
        if self.state.with(|s| s.closed) {
            return Err(TransportError::ConnectionClosed);
        }
        let target = self.target;
        let data = data.as_bytes();

        if !self
            .dtn
            .with(|d| d.reachable.is_reachable(self.origin, target))
        {
            self.dtn
                .with_mut(|d| d.store.write(target, data, 0, SysTime::now().seconds()));
            return Ok(());
        }

        let segment_capacity = self.state.with(|s| s.machine.segment_capacity());
        if segment_capacity == 0 && !data.is_empty() {
            return Err(SenderError::BufferFull.into());
        }

        let segmented = data.len() > segment_capacity;
        let mut offset = 0;
        loop {
            let segment_len = if data.is_empty() {
                0
            } else {
                (data.len() - offset).min(segment_capacity)
            };
            let end = offset + segment_len == data.len();
            let sequence_flag = match (segmented, offset == 0, end) {
                (false, _, _) => SequenceFlag::Unsegmented,
                (true, true, _) => SequenceFlag::First,
                (true, false, true) => SequenceFlag::Last,
                (true, false, false) => SequenceFlag::Continuation,
            };

            poll_fn(|_cx| {
                self.state.with(|s| {
                    if let Some(ref e) = s.error {
                        return Poll::Ready(Err(e.clone()));
                    }
                    if s.machine.available_bytes() >= segment_len
                        && s.machine.available_window() > 0
                    {
                        Poll::Ready(Ok(()))
                    } else {
                        Poll::Pending
                    }
                })
            })
            .await?;

            self.state.with_mut(|s| {
                s.machine.handle(
                    SenderEvent::SendSegment {
                        target,
                        data: &data[offset..offset + segment_len],
                        sequence_flag,
                    },
                    &mut s.actions,
                )
            })?;

            if end {
                break;
            }
            offset += segment_len;
        }

        Ok(())
    }

    /// Sends an end-of-stream packet to the bound target.
    pub async fn send_eos(&mut self) -> Result<(), TransportError<E>> {
        if self.state.with(|s| s.closed) {
            return Err(TransportError::ConnectionClosed);
        }
        let target = self.target;
        poll_fn(|_cx| {
            self.state.with(|s| {
                if let Some(ref e) = s.error {
                    return Poll::Ready(Err(e.clone()));
                }
                if s.machine.available_window() > 0 {
                    Poll::Ready(Ok(()))
                } else {
                    Poll::Pending
                }
            })
        })
        .await?;

        self.state.with_mut(|s| {
            s.machine
                .handle(SenderEvent::SendEos { target }, &mut s.actions)?;
            s.closed = true;
            Ok::<(), SenderError>(())
        })?;
        Ok(())
    }

    /// Returns true once all queued data has been acknowledged.
    pub fn is_idle(&self) -> bool {
        self.state.with(|s| s.machine.is_idle())
    }

    /// Waits until all queued data has been acknowledged.
    ///
    /// Send end-of-stream before dropping the sender. A sender that is
    /// dropped without closing keeps its connection ID reserved.
    pub async fn flush(&mut self) -> Result<(), TransportError<E>> {
        poll_fn(|_cx| {
            self.state.with(|s| {
                if let Some(ref e) = s.error {
                    return Poll::Ready(Err(e.clone()));
                }
                if s.machine.is_idle() {
                    Poll::Ready(Ok(()))
                } else {
                    Poll::Pending
                }
            })
        })
        .await
    }

    /// Returns the buffer space available for new send payloads.
    pub fn available_bytes(&self) -> usize {
        self.state.with(|s| s.machine.available_bytes())
    }

    /// Returns the number of free window slots.
    pub fn available_window(&self) -> usize {
        self.state.with(|s| s.machine.available_window())
    }
}

/// Inbound view bound to a single source.
///
/// Drop releases the source so the endpoint may switch back to listener
/// mode (or accept a new explicit receiver for a different source).
pub struct EndpointReceiver<'a, E, Rb: ReceiverBackend, const MAX_STREAMS: usize> {
    rx_state: &'a SyncRefCell<MultiReceiverState<E, Rb, MAX_STREAMS>>,
    bound_sources: &'a SyncRefCell<Vec<Address, MAX_STREAMS>>,
    mode: &'a Cell<Mode>,
    source: Address,
}

impl<'a, E, Rb: ReceiverBackend, const MAX_STREAMS: usize> Drop
    for EndpointReceiver<'a, E, Rb, MAX_STREAMS>
{
    fn drop(&mut self) {
        let now_empty = self.bound_sources.with_mut(|bs| {
            if let Some(idx) = bs.iter().position(|&a| a == self.source) {
                let _ = bs.swap_remove(idx);
            }
            bs.is_empty()
        });
        if now_empty {
            self.mode.set(Mode::None);
        }
    }
}

impl<'a, E: Clone, Rb: ReceiverBackend, const MAX_STREAMS: usize>
    EndpointReceiver<'a, E, Rb, MAX_STREAMS>
{
    /// Returns the bound source.
    pub fn source(&self) -> Address {
        self.source
    }

    /// Receives the next event from the bound source.
    ///
    /// Returns [`RecvKind::Data`] when a payload was copied into `buf`,
    /// or [`RecvKind::Eos`] once the peer's EOS marker has been processed.
    /// After [`RecvKind::Eos`] is returned, no further events arrive
    /// from this source unless the receiver is dropped and recreated.
    pub async fn recv(&mut self, buf: &mut [u8]) -> Result<RecvKind, TransportError<E>> {
        poll_fn(|_cx| {
            self.rx_state.with_mut(|s| {
                if let Some(ref e) = s.error {
                    return Poll::Ready(Err(e.clone()));
                }
                for (connection, stream) in s.streams.iter_mut() {
                    if connection.sender() == self.source {
                        match take_recv_event(stream, buf) {
                            Ok(Some(kind)) => return Poll::Ready(Ok(kind)),
                            Ok(None) => {}
                            Err(error) => {
                                return Poll::Ready(Err(TransportError::Receiver(error)));
                            }
                        }
                    }
                }
                Poll::Pending
            })
        })
        .await
    }

    /// Receives the next data message and processes it in-place with `f`.
    ///
    /// EOS markers are surfaced as `Ok(None)`; data messages as `Ok(Some(_))`.
    pub async fn recv_with<F, Ret>(&mut self, f: F) -> Result<Option<Ret>, TransportError<E>>
    where
        F: FnOnce(&[u8]) -> Ret,
    {
        let outcome = poll_fn(|_cx| {
            self.rx_state.with(|s| {
                if let Some(ref e) = s.error {
                    return Poll::Ready(Err(e.clone()));
                }
                for (connection, stream) in s.streams.iter() {
                    if connection.sender() == self.source {
                        if let Some(outcome) = peek_recv_event(stream) {
                            return Poll::Ready(Ok((*connection, outcome)));
                        }
                    }
                }
                Poll::Pending
            })
        })
        .await?;

        let (connection, outcome) = outcome;
        match outcome {
            PeekOutcome::Eos => {
                self.rx_state.with_mut(|s| -> Result<(), ReceiverError> {
                    if let Some(stream) = s.streams.get_mut(&connection) {
                        discard_eos_message(stream)?;
                        stream.eos_observed = true;
                    }
                    Ok(())
                })?;
                Ok(None)
            }
            PeekOutcome::Data => {
                let ret = self
                    .rx_state
                    .with_mut(|s| -> Result<Option<Ret>, ReceiverError> {
                        let stream = s.streams.get_mut(&connection).unwrap();
                        let Some((ret, outcome)) = stream.machine.consume_message(f)? else {
                            return Ok(None);
                        };
                        apply_consumption_outcome(stream, outcome);
                        Ok(Some(ret))
                    })?;
                Ok(ret)
            }
        }
    }
}

/// Multi-source inbound view.
///
/// Receives messages from any source. Drop releases listener mode.
pub struct EndpointListener<'a, E, Rb: ReceiverBackend, const MAX_STREAMS: usize> {
    rx_state: &'a SyncRefCell<MultiReceiverState<E, Rb, MAX_STREAMS>>,
    mode: &'a Cell<Mode>,
}

impl<'a, E, Rb: ReceiverBackend, const MAX_STREAMS: usize> Drop
    for EndpointListener<'a, E, Rb, MAX_STREAMS>
{
    fn drop(&mut self) {
        self.mode.set(Mode::None);
    }
}

impl<'a, E: Clone, Rb: ReceiverBackend, const MAX_STREAMS: usize>
    EndpointListener<'a, E, Rb, MAX_STREAMS>
{
    /// Receives the next event from any source.
    ///
    /// Returns the connection paired with [`RecvKind::Data`]
    /// (payload copied into `buf`) or [`RecvKind::Eos`] (peer signaled
    /// end-of-stream). Each connection produces exactly one Eos event.
    pub async fn recv(
        &mut self,
        buf: &mut [u8],
    ) -> Result<(Connection, RecvKind), TransportError<E>> {
        poll_fn(|_cx| {
            self.rx_state.with_mut(|s| {
                if let Some(ref e) = s.error {
                    return Poll::Ready(Err(e.clone()));
                }
                for (connection, stream) in s.streams.iter_mut() {
                    match take_recv_event(stream, buf) {
                        Ok(Some(kind)) => return Poll::Ready(Ok((*connection, kind))),
                        Ok(None) => {}
                        Err(error) => {
                            return Poll::Ready(Err(TransportError::Receiver(error)));
                        }
                    }
                }
                Poll::Pending
            })
        })
        .await
    }

    /// Receives the next data message and processes it in-place with `f`.
    ///
    /// Returns `Ok((connection, Some(ret)))` for a data event and
    /// `Ok((connection, None))` for an EOS event.
    pub async fn recv_with<F, Ret>(
        &mut self,
        f: F,
    ) -> Result<(Connection, Option<Ret>), TransportError<E>>
    where
        F: FnOnce(&[u8]) -> Ret,
    {
        let (connection, outcome) = poll_fn(|_cx| {
            self.rx_state.with(|s| {
                if let Some(ref e) = s.error {
                    return Poll::Ready(Err(e.clone()));
                }
                for (connection, stream) in s.streams.iter() {
                    if let Some(o) = peek_recv_event(stream) {
                        return Poll::Ready(Ok((*connection, o)));
                    }
                }
                Poll::Pending
            })
        })
        .await?;

        match outcome {
            PeekOutcome::Eos => {
                self.rx_state.with_mut(|s| -> Result<(), ReceiverError> {
                    if let Some(stream) = s.streams.get_mut(&connection) {
                        discard_eos_message(stream)?;
                        stream.eos_observed = true;
                    }
                    Ok(())
                })?;
                Ok((connection, None))
            }
            PeekOutcome::Data => {
                let ret = self
                    .rx_state
                    .with_mut(|s| -> Result<Option<Ret>, ReceiverError> {
                        let stream = s.streams.get_mut(&connection).unwrap();
                        let Some((ret, outcome)) = stream.machine.consume_message(f)? else {
                            return Ok(None);
                        };
                        apply_consumption_outcome(stream, outcome);
                        Ok(Some(ret))
                    })?;
                Ok((connection, ret))
            }
        }
    }

    /// Offers each available data message to `f` without consuming it first.
    ///
    /// [`ReceiveDecision::Accept`] consumes the message and returns the value
    /// produced by `f`. [`ReceiveDecision::Retry`] leaves the message in the
    /// receiver and allows other connections to be considered.
    pub async fn recv_when<F, Ret>(
        &mut self,
        mut f: F,
    ) -> Result<(Connection, Option<Ret>), TransportError<E>>
    where
        F: FnMut(Connection, &[u8]) -> ReceiveDecision<Ret>,
    {
        poll_fn(|_cx| {
            self.rx_state.with_mut(|state| {
                if let Some(ref error) = state.error {
                    return Poll::Ready(Err(error.clone()));
                }

                for (connection, stream) in state.streams.iter_mut() {
                    match peek_recv_event(stream) {
                        Some(PeekOutcome::Eos) => {
                            if let Err(error) = discard_eos_message(stream) {
                                return Poll::Ready(Err(TransportError::Receiver(error)));
                            }
                            stream.eos_observed = true;
                            return Poll::Ready(Ok((*connection, None)));
                        }
                        Some(PeekOutcome::Data) => {
                            let Some(len) = stream.machine.message_len() else {
                                continue;
                            };
                            let decision = f(*connection, stream.machine.reassembly_data(len));
                            let ReceiveDecision::Accept(value) = decision else {
                                continue;
                            };
                            let consumed = stream.machine.consume_message(|_| ());
                            let outcome = match consumed {
                                Ok(Some(((), outcome))) => outcome,
                                Ok(None) => {
                                    return Poll::Ready(Err(TransportError::Receiver(
                                        ReceiverError::ReassemblyError,
                                    )));
                                }
                                Err(error) => {
                                    return Poll::Ready(Err(TransportError::Receiver(error)));
                                }
                            };
                            apply_consumption_outcome(stream, outcome);
                            return Poll::Ready(Ok((*connection, Some(value))));
                        }
                        None => {}
                    }
                }

                Poll::Pending
            })
        })
        .await
    }
}

#[derive(Copy, Clone)]
enum PeekOutcome {
    Data,
    Eos,
}

/// Decide what the next recv event for `stream` should be without
/// consuming any buffered message.
///
/// Returns `Some(Data)` whenever a payload is ready (including 0-byte
/// payloads, which are valid DATA), `Some(Eos)` once the EOS sequence
/// has been ACKed and the consumer has not yet observed it, or `None`.
fn peek_recv_event<R: ReceiverBackend>(stream: &StreamState<R>) -> Option<PeekOutcome> {
    if pending_eos_message(stream) {
        return Some(PeekOutcome::Eos);
    }
    if stream.machine.has_message() {
        return Some(PeekOutcome::Data);
    }
    if !stream.eos_observed && eos_reached(stream) {
        return Some(PeekOutcome::Eos);
    }
    None
}

/// Consume the next recv event for `stream`, copying any payload bytes
/// into `buf` and updating the stream's EOS-observed state. Returns
/// `None` when the stream has nothing ready.
fn take_recv_event<R: ReceiverBackend>(
    stream: &mut StreamState<R>,
    buf: &mut [u8],
) -> Result<Option<RecvKind>, ReceiverError> {
    if pending_eos_message(stream) {
        discard_eos_message(stream)?;
        stream.eos_observed = true;
        return Ok(Some(RecvKind::Eos));
    }
    if stream.machine.has_message() {
        let Some((len, outcome)) = stream.machine.consume_message(|message| {
            let len = message.len().min(buf.len());
            buf[..len].copy_from_slice(&message[..len]);
            len
        })?
        else {
            return Ok(None);
        };
        apply_consumption_outcome(stream, outcome);
        return Ok(Some(RecvKind::Data(len)));
    }
    if !stream.eos_observed && eos_reached(stream) {
        stream.eos_observed = true;
        return Ok(Some(RecvKind::Eos));
    }
    Ok(None)
}

fn pending_eos_message<R: ReceiverBackend>(stream: &StreamState<R>) -> bool {
    !stream.eos_observed && stream.machine.message_len() == Some(0) && eos_reached(stream)
}

fn discard_eos_message<R: ReceiverBackend>(
    stream: &mut StreamState<R>,
) -> Result<(), ReceiverError> {
    if pending_eos_message(stream) {
        if let Some((_, outcome)) = stream.machine.consume_message(|_| ())? {
            apply_consumption_outcome(stream, outcome);
        }
    }
    Ok(())
}

fn apply_consumption_outcome<R: ReceiverBackend>(
    stream: &mut StreamState<R>,
    outcome: crate::transport::srspp::machine::receiver::DataOutcome,
) {
    if !outcome.has_gap {
        stream.progress_deadline = None;
    }
}
