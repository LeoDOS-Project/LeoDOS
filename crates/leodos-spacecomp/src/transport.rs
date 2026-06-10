//! Transport traits and contextualized channels for SpaceComp.
#![allow(async_fn_in_trait)]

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
use crate::packet::Channel;
use crate::packet::OpCode;
use crate::packet::SpaceCompMessage;
use crate::reader::RecordIter;
use crate::SpaceCompError;

/// Sends data to the assigned next-stage node.
///
/// Target address, job ID, and message framing are handled
/// internally. The role function just sends payload bytes.
pub trait Tx {
    /// Sends a data chunk to the next stage.
    async fn send(&mut self, data: &[u8]) -> Result<(), SpaceCompError>;
    /// Signals end of data to the next stage.
    async fn done(&mut self) -> Result<(), SpaceCompError>;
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
    async fn done(&mut self) -> Result<(), SpaceCompError> {
        T::done(self).await
    }
    fn partition_id(&self) -> u8 {
        T::partition_id(self)
    }
}

/// Receives data from upstream nodes.
///
/// Filters by job ID and handles PhaseDone counting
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
    channel: Channel,
    data_op: OpCode,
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
        channel: Channel,
        data_op: OpCode,
    ) -> Self {
        Self {
            tx,
            job_id,
            partition_id,
            channel,
            data_op,
            buf: [0u8; 512],
        }
    }

    /// Waits for all queued data to be acknowledged by the bound target.
    pub async fn flush(&mut self) -> Result<(), SpaceCompError> {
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
            .op_code(self.data_op)
            .channel(self.channel)
            .job_id(self.job_id)
            .payload_len(data.len())
            .build()?;
        m.payload_mut().copy_from_slice(data);
        self.tx.send(m.as_bytes()).await?;
        Ok(())
    }

    async fn done(&mut self) -> Result<(), SpaceCompError> {
        self.tx.send_eos().await?;
        self.tx.flush().await?;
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

/// Sender for local phase messages that should re-enter the node dispatcher
/// without going through SRSPP.
pub struct LocalSpaceCompTx<'a, const MAX_MESSAGES: usize, const N: usize> {
    queue: &'a mut Vec<LocalMessage<N>, MAX_MESSAGES>,
    source: Address,
    job_id: u16,
    partition_id: u8,
    channel: Channel,
    data_op: OpCode,
    buf: [u8; N],
}

impl<'a, const MAX_MESSAGES: usize, const N: usize> LocalSpaceCompTx<'a, MAX_MESSAGES, N> {
    pub fn new(
        queue: &'a mut Vec<LocalMessage<N>, MAX_MESSAGES>,
        source: Address,
        job_id: u16,
        partition_id: u8,
        channel: Channel,
        data_op: OpCode,
    ) -> Self {
        Self {
            queue,
            source,
            job_id,
            partition_id,
            channel,
            data_op,
            buf: [0u8; N],
        }
    }

    pub async fn flush(&mut self) -> Result<(), SpaceCompError> {
        Ok(())
    }

    fn push(&mut self, op: OpCode, payload: &[u8]) -> Result<(), SpaceCompError> {
        let m = SpaceCompMessage::builder()
            .buffer(&mut self.buf)
            .op_code(op)
            .channel(self.channel)
            .job_id(self.job_id)
            .payload_len(payload.len())
            .build()?;
        m.payload_mut().copy_from_slice(payload);
        self.queue
            .push(LocalMessage::new(self.source, m.as_bytes())?)
            .map_err(|_| SpaceCompError::QueueFull)
    }
}

impl<'a, const MAX_MESSAGES: usize, const N: usize> Tx for LocalSpaceCompTx<'a, MAX_MESSAGES, N> {
    async fn send(&mut self, data: &[u8]) -> Result<(), SpaceCompError> {
        self.push(self.data_op, data)
    }

    async fn done(&mut self) -> Result<(), SpaceCompError> {
        self.push(OpCode::PhaseDone, &[])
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
    const MAX_LOCAL: usize,
    const LOCAL_BYTES: usize,
> {
    Remote(SpaceCompTx<'a, 'pool, P, S, R, WIN, MTU>),
    Local(LocalSpaceCompTx<'a, MAX_LOCAL, LOCAL_BYTES>),
}

impl<
        'a,
        'pool,
        P: leodos_protocols::buffer_pool::BufferPool + 'pool,
        S: MessageStore,
        R: Reachable,
        const WIN: usize,
        const MTU: usize,
        const MAX_LOCAL: usize,
        const LOCAL_BYTES: usize,
    > AnySpaceCompTx<'a, 'pool, P, S, R, WIN, MTU, MAX_LOCAL, LOCAL_BYTES>
{
    pub async fn flush(&mut self) -> Result<(), SpaceCompError> {
        match self {
            Self::Remote(tx) => tx.flush().await,
            Self::Local(tx) => tx.flush().await,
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
        const MAX_LOCAL: usize,
        const LOCAL_BYTES: usize,
    > Tx for AnySpaceCompTx<'a, 'pool, P, S, R, WIN, MTU, MAX_LOCAL, LOCAL_BYTES>
{
    async fn send(&mut self, data: &[u8]) -> Result<(), SpaceCompError> {
        match self {
            Self::Remote(tx) => tx.send(data).await,
            Self::Local(tx) => tx.send(data).await,
        }
    }

    async fn done(&mut self) -> Result<(), SpaceCompError> {
        match self {
            Self::Remote(tx) => tx.done().await,
            Self::Local(tx) => tx.done().await,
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

    #[test]
    fn local_tx_queues_framed_data_and_done() {
        let source = Address::satellite(0, 0);
        let mut queue: Vec<LocalMessage<64>, 4> = Vec::new();
        let mut tx = LocalSpaceCompTx::new(
            &mut queue,
            source,
            7,
            2,
            Channel::CollectToMap,
            OpCode::DataChunk,
        );

        assert_eq!(tx.partition_id(), 2);
        tx.push(OpCode::DataChunk, b"abc").unwrap();
        tx.push(OpCode::PhaseDone, &[]).unwrap();
        drop(tx);

        assert_eq!(queue.len(), 2);
        assert_eq!(queue[0].source, source);

        let data = SpaceCompMessage::parse(queue[0].as_slice()).unwrap();
        assert_eq!(data.op_code(), Ok(OpCode::DataChunk));
        assert_eq!(data.channel(), Ok(Channel::CollectToMap));
        assert_eq!(data.job_id(), 7);
        assert_eq!(data.payload(), b"abc");

        let done = SpaceCompMessage::parse(queue[1].as_slice()).unwrap();
        assert_eq!(done.op_code(), Ok(OpCode::PhaseDone));
        assert_eq!(done.channel(), Ok(Channel::CollectToMap));
        assert_eq!(done.job_id(), 7);
        assert!(done.payload().is_empty());
    }
}
