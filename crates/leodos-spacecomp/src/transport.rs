//! Transport traits and contextualized channels for SpaceComp.
#![allow(async_fn_in_trait)]

use core::cell::RefCell;
use core::future::poll_fn;
use core::task::Poll;
use leodos_libcfs::error::CfsError;
use leodos_protocols::network::isl::address::Address;
use leodos_protocols::transport::srspp::api::cfs::EndpointSender;
use leodos_protocols::transport::srspp::dtn::MessageStore;
use leodos_protocols::transport::srspp::dtn::Reachable;

use heapless::Vec;
use zerocopy::FromBytes;
use zerocopy::Immutable;
use zerocopy::IntoBytes;
use zerocopy::KnownLayout;

use crate::bufwriter::BufWriter;
use crate::packet::SpaceCompMessage;
use crate::packet::SpaceCompMessageType;
use crate::packet::{Role, RoleFailurePayload};
use crate::reader::RecordIter;
use crate::SpaceCompError;

/// Sends data to the assigned next-stage node.
///
/// Target address, job ID, and message framing are handled
/// internally. The role function just sends payload bytes.
pub trait Tx {
    /// Sends a data chunk to the next stage.
    async fn send(&mut self, data: &[u8]) -> Result<(), SpaceCompError>;
    /// Returns the partition/collector ID for this role.
    fn partition_id(&self) -> u8;
    /// Returns a batched writer for fixed-size records.
    fn batched<'a, 'b, T: IntoBytes + Immutable>(
        &'a mut self,
        buf: &'b mut [u8],
    ) -> BufWriter<'a, 'b, T, Self>
    where
        Self: Sized,
    {
        BufWriter::new(self, buf)
    }
}

impl<T: Tx> Tx for &mut T {
    async fn send(&mut self, data: &[u8]) -> Result<(), SpaceCompError> {
        T::send(self, data).await
    }
    fn partition_id(&self) -> u8 {
        T::partition_id(self)
    }
}

/// Receives data from upstream nodes.
///
/// Filters by job ID and handles completion counting
/// internally. Returns `None` when all senders are done.
pub trait Rx {
    async fn recv(&mut self, buf: &mut [u8]) -> Option<Result<usize, SpaceCompError>>;
    async fn recv_with<T>(
        &mut self,
        f: impl FnMut(&[u8]) -> T,
    ) -> Option<Result<T, SpaceCompError>>;
    /// Receives a batch and returns an iterator over fixed-size records.
    async fn recv_batch<'b, T: FromBytes + Immutable + KnownLayout + 'b>(
        &mut self,
        buf: &'b mut [u8],
    ) -> Option<Result<RecordIter<'b, T>, SpaceCompError>> {
        match self.recv(buf).await {
            None => None,
            Some(Err(e)) => Some(Err(e)),
            Some(Ok(len)) => Some(Ok(RecordIter::new(&buf[..len]))),
        }
    }
}

impl<T: Rx + ?Sized> Rx for &mut T {
    async fn recv(&mut self, buf: &mut [u8]) -> Option<Result<usize, SpaceCompError>> {
        T::recv(self, buf).await
    }

    async fn recv_with<U>(
        &mut self,
        f: impl FnMut(&[u8]) -> U,
    ) -> Option<Result<U, SpaceCompError>> {
        T::recv_with(self, f).await
    }
}

// ── Contextualized SRSPP channels ───────────────────────────

/// SRSPP-backed sender with target + job context.
pub struct SpaceCompTx<
    'a,
    'pool,
    P: leodos_protocols::buffer_pool::BufferPool + 'pool,
    S: MessageStore,
    R: Reachable,
    const WIN: usize,
    const MTU: usize,
> {
    tx: EndpointSender<'a, 'pool, CfsError, P, S, R, WIN, MTU>,
    job_id: u16,
    partition_id: u8,
    data_type: SpaceCompMessageType,
    buf: [u8; 512],
}

impl<
        'a,
        'pool,
        P: leodos_protocols::buffer_pool::BufferPool + 'pool,
        S: MessageStore,
        R: Reachable,
        const WIN: usize,
        const MTU: usize,
    > SpaceCompTx<'a, 'pool, P, S, R, WIN, MTU>
{
    /// Wraps a per-target endpoint sender. The sender's bound target
    /// is the next-stage destination for this role.
    pub fn new(
        tx: EndpointSender<'a, 'pool, CfsError, P, S, R, WIN, MTU>,
        job_id: u16,
        partition_id: u8,
        data_type: SpaceCompMessageType,
    ) -> Self {
        Self {
            tx,
            job_id,
            partition_id,
            data_type,
            buf: [0u8; 512],
        }
    }

    /// Waits for all queued data to be acknowledged by the bound target.
    pub async fn flush(&mut self) -> Result<(), SpaceCompError> {
        self.tx.flush().await?;
        Ok(())
    }

    pub(crate) async fn finish(&mut self) -> Result<(), SpaceCompError> {
        self.tx.send_eos().await?;
        self.tx.flush().await?;
        Ok(())
    }

    pub(crate) async fn send_failure(
        &mut self,
        role: Role,
        assignment_id: u8,
        error_code: u16,
        details: &[u8],
    ) -> Result<(), SpaceCompError> {
        let payload_len = RoleFailurePayload::HEADER_SIZE + details.len();
        let message = SpaceCompMessage::builder()
            .buffer(&mut self.buf)
            .message_type(SpaceCompMessageType::RoleFailure)
            .job_id(self.job_id)
            .payload_len(payload_len)
            .build()?;
        {
            let failure = RoleFailurePayload::builder()
                .buffer(message.payload_mut())
                .role(role)
                .assignment_id(assignment_id)
                .error_code(error_code)
                .details_len(details.len())
                .build()?;
            failure.details_mut().copy_from_slice(details);
        }
        self.tx.send(message.as_bytes()).await?;
        self.tx.send_eos().await?;
        self.tx.flush().await?;
        Ok(())
    }
}

impl<
        'a,
        'pool,
        P: leodos_protocols::buffer_pool::BufferPool + 'pool,
        S: MessageStore,
        R: Reachable,
        const WIN: usize,
        const MTU: usize,
    > Tx for SpaceCompTx<'a, 'pool, P, S, R, WIN, MTU>
{
    async fn send(&mut self, data: &[u8]) -> Result<(), SpaceCompError> {
        let m = SpaceCompMessage::builder()
            .buffer(&mut self.buf)
            .message_type(self.data_type)
            .job_id(self.job_id)
            .payload_len(data.len())
            .build()?;
        m.payload_mut().copy_from_slice(data);
        self.tx.send(m.as_bytes()).await?;
        Ok(())
    }

    fn partition_id(&self) -> u8 {
        self.partition_id
    }
}

/// Complete SpaceCoMP message queued for local in-process delivery.
pub struct LocalMessage<const N: usize> {
    pub source: Address,
    len: usize,
    data: [u8; N],
}

impl<const N: usize> LocalMessage<N> {
    pub fn new(source: Address, data: &[u8]) -> Result<Self, SpaceCompError> {
        if data.len() > N {
            return Err(SpaceCompError::BufferTooSmall);
        }
        let mut buf = [0u8; N];
        buf[..data.len()].copy_from_slice(data);
        Ok(Self {
            source,
            len: data.len(),
            data: buf,
        })
    }

    pub fn as_slice(&self) -> &[u8] {
        &self.data[..self.len]
    }
}

/// Sender that writes directly to a receiving role on the same satellite.
pub struct LocalSpaceCompTx<
    'a,
    const MAX_CHANNELS: usize,
    const MAX_MESSAGES: usize,
    const N: usize,
> {
    channels: &'a RefCell<InputChannels<MAX_CHANNELS, MAX_MESSAGES, N>>,
    job_id: u16,
    target_role: InputRole,
    partition_id: u8,
}

impl<'a, const MAX_CHANNELS: usize, const MAX_MESSAGES: usize, const N: usize>
    LocalSpaceCompTx<'a, MAX_CHANNELS, MAX_MESSAGES, N>
{
    pub(crate) fn new(
        channels: &'a RefCell<InputChannels<MAX_CHANNELS, MAX_MESSAGES, N>>,
        job_id: u16,
        target_role: InputRole,
        partition_id: u8,
    ) -> Self {
        Self {
            channels,
            job_id,
            target_role,
            partition_id,
        }
    }

    pub async fn flush(&mut self) -> Result<(), SpaceCompError> {
        Ok(())
    }

    pub(crate) fn finish(&mut self) -> Result<(), SpaceCompError> {
        self.channels
            .borrow_mut()
            .finish_sender(self.job_id, self.target_role)
    }

    pub(crate) async fn send_failure(
        &mut self,
        role: Role,
        assignment_id: u8,
        error_code: u16,
        _details: &[u8],
    ) -> Result<(), SpaceCompError> {
        poll_fn(|_| {
            match self.channels.borrow_mut().push_failure(
                self.job_id,
                self.target_role,
                role,
                assignment_id,
                error_code,
            ) {
                Err(SpaceCompError::QueueFull) => Poll::Pending,
                result => Poll::Ready(result),
            }
        })
        .await
    }
}

impl<const MAX_CHANNELS: usize, const MAX_MESSAGES: usize, const N: usize> Tx
    for LocalSpaceCompTx<'_, MAX_CHANNELS, MAX_MESSAGES, N>
{
    async fn send(&mut self, data: &[u8]) -> Result<(), SpaceCompError> {
        poll_fn(|_| {
            match self
                .channels
                .borrow_mut()
                .push_data(self.job_id, self.target_role, data)
            {
                Err(SpaceCompError::QueueFull) => Poll::Pending,
                result => Poll::Ready(result),
            }
        })
        .await
    }

    fn partition_id(&self) -> u8 {
        self.partition_id
    }
}

pub enum AnySpaceCompTx<
    'a,
    'pool,
    P: leodos_protocols::buffer_pool::BufferPool + 'pool,
    S: MessageStore,
    R: Reachable,
    const WIN: usize,
    const MTU: usize,
    const MAX_CHANNELS: usize,
    const MAX_MESSAGES: usize,
    const MESSAGE_BYTES: usize,
> {
    Remote(SpaceCompTx<'a, 'pool, P, S, R, WIN, MTU>),
    Local(LocalSpaceCompTx<'a, MAX_CHANNELS, MAX_MESSAGES, MESSAGE_BYTES>),
}

impl<
        'a,
        'pool,
        P: leodos_protocols::buffer_pool::BufferPool + 'pool,
        S: MessageStore,
        R: Reachable,
        const WIN: usize,
        const MTU: usize,
        const MAX_CHANNELS: usize,
        const MAX_MESSAGES: usize,
        const MESSAGE_BYTES: usize,
    > AnySpaceCompTx<'a, 'pool, P, S, R, WIN, MTU, MAX_CHANNELS, MAX_MESSAGES, MESSAGE_BYTES>
{
    pub async fn flush(&mut self) -> Result<(), SpaceCompError> {
        match self {
            Self::Remote(tx) => tx.flush().await,
            Self::Local(tx) => tx.flush().await,
        }
    }

    pub(crate) async fn finish(&mut self) -> Result<(), SpaceCompError> {
        match self {
            Self::Remote(tx) => tx.finish().await,
            Self::Local(tx) => tx.finish(),
        }
    }

    pub(crate) async fn send_failure(
        &mut self,
        role: Role,
        assignment_id: u8,
        error_code: u16,
        details: &[u8],
    ) -> Result<(), SpaceCompError> {
        match self {
            Self::Remote(tx) => {
                tx.send_failure(role, assignment_id, error_code, details)
                    .await
            }
            Self::Local(tx) => {
                tx.send_failure(role, assignment_id, error_code, details)
                    .await
            }
        }
    }
}

impl<
        'a,
        'pool,
        P: leodos_protocols::buffer_pool::BufferPool + 'pool,
        S: MessageStore,
        R: Reachable,
        const WIN: usize,
        const MTU: usize,
        const MAX_CHANNELS: usize,
        const MAX_MESSAGES: usize,
        const MESSAGE_BYTES: usize,
    > Tx
    for AnySpaceCompTx<'a, 'pool, P, S, R, WIN, MTU, MAX_CHANNELS, MAX_MESSAGES, MESSAGE_BYTES>
{
    async fn send(&mut self, data: &[u8]) -> Result<(), SpaceCompError> {
        match self {
            Self::Remote(tx) => tx.send(data).await,
            Self::Local(tx) => tx.send(data).await,
        }
    }

    fn partition_id(&self) -> u8 {
        match self {
            Self::Remote(tx) => tx.partition_id(),
            Self::Local(tx) => tx.partition_id(),
        }
    }
}

/// Queued SpaceCoMP payload.
pub struct QueuedChunk<const N: usize> {
    len: usize,
    data: [u8; N],
}

impl<const N: usize> QueuedChunk<N> {
    pub fn new(data: &[u8]) -> Result<Self, SpaceCompError> {
        if data.len() > N {
            return Err(SpaceCompError::BufferTooSmall);
        }
        let mut buf = [0u8; N];
        buf[..data.len()].copy_from_slice(data);
        Ok(Self {
            len: data.len(),
            data: buf,
        })
    }
}

/// Receiving role for a channel carrying upstream application data.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub(crate) enum InputRole {
    Mapper,
    Reducer,
}

struct InputState {
    job_id: u16,
    role: InputRole,
    remaining_senders: u8,
}

enum InputValue<const N: usize> {
    Data(QueuedChunk<N>),
    Failure {
        role: Role,
        assignment_id: u8,
        error_code: u16,
    },
}

struct InputMessage<const N: usize> {
    job_id: u16,
    role: InputRole,
    value: InputValue<N>,
}

enum ReceiveResult {
    Data(usize),
    BufferTooSmall,
    Failure {
        role: Role,
        assignment_id: u8,
        error_code: u16,
    },
    Closed,
    Pending,
}

/// Bounded storage shared by active Mapper and Reducer input channels.
pub(crate) struct InputChannels<
    const MAX_CHANNELS: usize,
    const MAX_MESSAGES: usize,
    const N: usize,
> {
    states: Vec<InputState, MAX_CHANNELS>,
    messages: Vec<InputMessage<N>, MAX_MESSAGES>,
}

impl<const MAX_CHANNELS: usize, const MAX_MESSAGES: usize, const N: usize>
    InputChannels<MAX_CHANNELS, MAX_MESSAGES, N>
{
    pub(crate) const fn new() -> Self {
        Self {
            states: Vec::new(),
            messages: Vec::new(),
        }
    }

    pub(crate) fn open(
        &mut self,
        job_id: u16,
        role: InputRole,
        remaining_senders: u8,
    ) -> Result<(), SpaceCompError> {
        if let Some(state) = self
            .states
            .iter_mut()
            .find(|state| state.job_id == job_id && state.role == role)
        {
            state.remaining_senders = remaining_senders;
            self.remove_messages(job_id, role);
            return Ok(());
        }
        self.states
            .push(InputState {
                job_id,
                role,
                remaining_senders,
            })
            .map_err(|_| SpaceCompError::QueueFull)
    }

    pub(crate) fn push_data(
        &mut self,
        job_id: u16,
        role: InputRole,
        data: &[u8],
    ) -> Result<(), SpaceCompError> {
        self.require_channel(job_id, role)?;
        self.messages
            .push(InputMessage {
                job_id,
                role,
                value: InputValue::Data(QueuedChunk::new(data)?),
            })
            .map_err(|_| SpaceCompError::QueueFull)
    }

    pub(crate) fn push_failure(
        &mut self,
        job_id: u16,
        role: InputRole,
        source_role: Role,
        assignment_id: u8,
        error_code: u16,
    ) -> Result<(), SpaceCompError> {
        self.require_channel(job_id, role)?;
        self.messages
            .push(InputMessage {
                job_id,
                role,
                value: InputValue::Failure {
                    role: source_role,
                    assignment_id,
                    error_code,
                },
            })
            .map_err(|_| SpaceCompError::QueueFull)?;
        self.finish_sender(job_id, role)
    }

    pub(crate) fn finish_sender(
        &mut self,
        job_id: u16,
        role: InputRole,
    ) -> Result<(), SpaceCompError> {
        let state = self
            .states
            .iter_mut()
            .find(|state| state.job_id == job_id && state.role == role)
            .ok_or(SpaceCompError::Plan("input channel is not open"))?;
        state.remaining_senders = state.remaining_senders.saturating_sub(1);
        Ok(())
    }

    fn require_channel(&self, job_id: u16, role: InputRole) -> Result<(), SpaceCompError> {
        if self
            .states
            .iter()
            .any(|state| state.job_id == job_id && state.role == role)
        {
            Ok(())
        } else {
            Err(SpaceCompError::Plan("input channel is not open"))
        }
    }

    fn receive(&mut self, job_id: u16, role: InputRole, buf: &mut [u8]) -> ReceiveResult {
        if let Some(index) = self
            .messages
            .iter()
            .position(|message| message.job_id == job_id && message.role == role)
        {
            if let InputValue::Data(chunk) = &self.messages[index].value {
                if chunk.len > buf.len() {
                    return ReceiveResult::BufferTooSmall;
                }
            }

            let message = self.messages.remove(index);
            return match message.value {
                InputValue::Data(chunk) => {
                    buf[..chunk.len].copy_from_slice(&chunk.data[..chunk.len]);
                    ReceiveResult::Data(chunk.len)
                }
                InputValue::Failure {
                    role,
                    assignment_id,
                    error_code,
                } => ReceiveResult::Failure {
                    role,
                    assignment_id,
                    error_code,
                },
            };
        }

        let closed = self
            .states
            .iter()
            .position(|state| state.job_id == job_id && state.role == role)
            .is_some_and(|index| self.states[index].remaining_senders == 0);
        if closed {
            self.discard(job_id, role);
            ReceiveResult::Closed
        } else {
            ReceiveResult::Pending
        }
    }

    pub(crate) fn discard(&mut self, job_id: u16, role: InputRole) {
        if let Some(index) = self
            .states
            .iter()
            .position(|state| state.job_id == job_id && state.role == role)
        {
            self.states.swap_remove(index);
        }
        self.remove_messages(job_id, role);
    }

    fn remove_messages(&mut self, job_id: u16, role: InputRole) {
        let mut i = self.messages.len();
        while i > 0 {
            i -= 1;
            if self.messages[i].job_id == job_id && self.messages[i].role == role {
                self.messages.swap_remove(i);
            }
        }
    }
}

/// Receiving handle passed to one Mapper or Reducer invocation.
pub(crate) struct ChannelRx<
    'a,
    const MAX_CHANNELS: usize,
    const MAX_MESSAGES: usize,
    const N: usize,
> {
    channels: &'a RefCell<InputChannels<MAX_CHANNELS, MAX_MESSAGES, N>>,
    job_id: u16,
    role: InputRole,
}

impl<'a, const MAX_CHANNELS: usize, const MAX_MESSAGES: usize, const N: usize>
    ChannelRx<'a, MAX_CHANNELS, MAX_MESSAGES, N>
{
    pub(crate) fn new(
        channels: &'a RefCell<InputChannels<MAX_CHANNELS, MAX_MESSAGES, N>>,
        job_id: u16,
        role: InputRole,
    ) -> Self {
        Self {
            channels,
            job_id,
            role,
        }
    }
}

impl<const MAX_CHANNELS: usize, const MAX_MESSAGES: usize, const N: usize> Rx
    for ChannelRx<'_, MAX_CHANNELS, MAX_MESSAGES, N>
{
    async fn recv(&mut self, buf: &mut [u8]) -> Option<Result<usize, SpaceCompError>> {
        poll_fn(|_| {
            match self
                .channels
                .borrow_mut()
                .receive(self.job_id, self.role, buf)
            {
                ReceiveResult::Data(len) => Poll::Ready(Some(Ok(len))),
                ReceiveResult::BufferTooSmall => {
                    Poll::Ready(Some(Err(SpaceCompError::BufferTooSmall)))
                }
                ReceiveResult::Failure {
                    role,
                    assignment_id,
                    error_code,
                } => Poll::Ready(Some(Err(SpaceCompError::UpstreamFailure {
                    role,
                    assignment_id,
                    error_code,
                }))),
                ReceiveResult::Closed => Poll::Ready(None),
                ReceiveResult::Pending => Poll::Pending,
            }
        })
        .await
    }

    async fn recv_with<T>(
        &mut self,
        mut f: impl FnMut(&[u8]) -> T,
    ) -> Option<Result<T, SpaceCompError>> {
        let mut buf = [0u8; 8192];
        match self.recv(&mut buf).await {
            Some(Ok(len)) => Some(Ok(f(&buf[..len]))),
            Some(Err(error)) => Some(Err(error)),
            None => None,
        }
    }
}

/// Receiver over payloads already demuxed by SpaceCompNode.
pub struct QueueRx<const MAX_CHUNKS: usize, const CHUNK: usize> {
    chunks: Vec<QueuedChunk<CHUNK>, MAX_CHUNKS>,
    next: usize,
}

impl<const MAX_CHUNKS: usize, const CHUNK: usize> QueueRx<MAX_CHUNKS, CHUNK> {
    pub fn new(chunks: Vec<QueuedChunk<CHUNK>, MAX_CHUNKS>) -> Self {
        Self { chunks, next: 0 }
    }
}

impl<const MAX_CHUNKS: usize, const CHUNK: usize> Rx for QueueRx<MAX_CHUNKS, CHUNK> {
    async fn recv(&mut self, buf: &mut [u8]) -> Option<Result<usize, SpaceCompError>> {
        if self.next >= self.chunks.len() {
            return None;
        }
        let chunk = &self.chunks[self.next];
        if chunk.len > buf.len() {
            return Some(Err(SpaceCompError::BufferTooSmall));
        }
        buf[..chunk.len].copy_from_slice(&chunk.data[..chunk.len]);
        self.next += 1;
        Some(Ok(chunk.len))
    }

    async fn recv_with<T>(
        &mut self,
        mut f: impl FnMut(&[u8]) -> T,
    ) -> Option<Result<T, SpaceCompError>> {
        loop {
            let mut buf = [0u8; 8192];
            let len = match self.recv(&mut buf).await {
                Some(Ok(len)) => len,
                Some(Err(e)) => return Some(Err(e)),
                None => return None,
            };
            return Some(Ok(f(&buf[..len])));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::future::Future;
    use core::task::Context;
    use futures::task::noop_waker;

    #[test]
    fn local_tx_delivers_data_and_completion_to_the_receiving_channel() {
        futures::executor::block_on(async {
            let channels = RefCell::new(InputChannels::<2, 4, 8>::new());
            channels.borrow_mut().open(7, InputRole::Mapper, 1).unwrap();
            let mut tx = LocalSpaceCompTx::new(&channels, 7, InputRole::Mapper, 2);

            assert_eq!(tx.partition_id(), 2);
            tx.send(b"abc").await.unwrap();
            tx.finish().unwrap();

            let mut rx = ChannelRx::new(&channels, 7, InputRole::Mapper);
            let mut buf = [0u8; 8];
            let len = rx.recv(&mut buf).await.unwrap().unwrap();
            assert_eq!(&buf[..len], b"abc");
            assert!(rx.recv(&mut buf).await.is_none());
        });
    }

    #[test]
    fn local_tx_waits_until_the_receiving_channel_has_space() {
        let channels = RefCell::new(InputChannels::<1, 1, 8>::new());
        channels
            .borrow_mut()
            .open(3, InputRole::Reducer, 1)
            .unwrap();
        let mut tx = LocalSpaceCompTx::new(&channels, 3, InputRole::Reducer, 0);
        futures::executor::block_on(tx.send(b"first")).unwrap();

        let mut second = core::pin::pin!(tx.send(b"next"));
        let waker = noop_waker();
        let mut context = Context::from_waker(&waker);
        assert!(matches!(second.as_mut().poll(&mut context), Poll::Pending));

        let mut buf = [0u8; 8];
        assert!(matches!(
            channels
                .borrow_mut()
                .receive(3, InputRole::Reducer, &mut buf),
            ReceiveResult::Data(5)
        ));
        assert!(matches!(
            second.as_mut().poll(&mut context),
            Poll::Ready(Ok(()))
        ));
    }

    #[test]
    fn input_channel_delivers_data_until_every_sender_finishes() {
        futures::executor::block_on(async {
            let channels = RefCell::new(InputChannels::<2, 4, 8>::new());
            channels.borrow_mut().open(9, InputRole::Mapper, 2).unwrap();
            channels
                .borrow_mut()
                .push_data(9, InputRole::Mapper, b"abc")
                .unwrap();

            let mut rx = ChannelRx::new(&channels, 9, InputRole::Mapper);
            let mut buf = [0u8; 8];
            let len = rx.recv(&mut buf).await.unwrap().unwrap();
            assert_eq!(&buf[..len], b"abc");

            channels
                .borrow_mut()
                .finish_sender(9, InputRole::Mapper)
                .unwrap();
            channels
                .borrow_mut()
                .finish_sender(9, InputRole::Mapper)
                .unwrap();
            assert!(rx.recv(&mut buf).await.is_none());
        });
    }

    #[test]
    fn input_channel_reports_upstream_failure_then_closes() {
        futures::executor::block_on(async {
            let channels = RefCell::new(InputChannels::<2, 4, 8>::new());
            channels
                .borrow_mut()
                .open(11, InputRole::Reducer, 1)
                .unwrap();
            channels
                .borrow_mut()
                .push_failure(11, InputRole::Reducer, Role::Mapper, 3, 42)
                .unwrap();

            let mut rx = ChannelRx::new(&channels, 11, InputRole::Reducer);
            let mut buf = [0u8; 8];
            let error = rx.recv(&mut buf).await.unwrap().unwrap_err();
            assert!(matches!(
                error,
                SpaceCompError::UpstreamFailure {
                    role: Role::Mapper,
                    assignment_id: 3,
                    error_code: 42,
                }
            ));
            assert!(rx.recv(&mut buf).await.is_none());
        });
    }
}
