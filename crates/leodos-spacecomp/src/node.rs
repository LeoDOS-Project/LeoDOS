//! [`SpaceCompNode`] — the main entry point for running
//! a SpaceCoMP computation on a cFS satellite.
#![allow(async_fn_in_trait)]

use core::time::Duration;
use heapless::Vec;
use leodos_libcfs::cfe::es::pool::MemPool;
use leodos_libcfs::cfe::es::system;
use leodos_libcfs::cfe::evs::event;
use leodos_libcfs::cfe::sb::msg::MsgId;
use leodos_libcfs::error::CfsError;
use leodos_libcfs::join;
use leodos_libcfs::log;

use crate::job::Job;
use crate::packet::AssignCollectorPayload;
use crate::packet::AssignMapperPayload;
use crate::packet::AssignReducerPayload;
use crate::packet::Channel;
use crate::packet::OpCode;
use crate::packet::ParseError;
use crate::packet::SpaceCompMessage;
use crate::transport::AnySpaceCompTx;
use crate::transport::LocalMessage;
use crate::transport::LocalSpaceCompTx;
use crate::transport::QueueRx;
use crate::transport::QueuedChunk;
use crate::transport::Rx;
use crate::transport::SpaceCompTx;
use crate::transport::Tx;
use leodos_protocols::datalink::link::cfs::sb::SbDatalink;
use leodos_protocols::network::isl::address::Address;
use leodos_protocols::network::isl::address::SpacecraftId;
use leodos_protocols::network::ptp::PointToPoint;
use leodos_protocols::transport::srspp::api::cfs::CfeClock;
use leodos_protocols::transport::srspp::api::cfs::EndpointListener;
use leodos_protocols::transport::srspp::api::cfs::EndpointSender;
use leodos_protocols::transport::srspp::api::cfs::RecvKind;
use leodos_protocols::transport::srspp::api::cfs::SrsppEndpoint;
use leodos_protocols::transport::srspp::dtn::AlwaysReachable;
use leodos_protocols::transport::srspp::dtn::MessageStore;
use leodos_protocols::transport::srspp::dtn::NoStore;
use leodos_protocols::transport::srspp::dtn::Reachable;
use leodos_protocols::transport::srspp::machine::receiver::ReceiverConfig;
use leodos_protocols::transport::srspp::machine::receiver::ReceiverMachine;
use leodos_protocols::transport::srspp::machine::sender::SenderConfig;
use leodos_protocols::transport::srspp::packet::SrsppDataPacket;
use leodos_protocols::transport::srspp::rto::FixedRto;

use crate::SpaceCompConfig;
use crate::SpaceCompError;

/// Listener handle alias used by SpaceCoMP role functions.
pub type Listener<
    'a,
    const WIN: usize = 8,
    const BUF: usize = 4096,
    const RX_BUF: usize = 8192,
    const MAX_STREAMS: usize = 4,
> = EndpointListener<'a, CfsError, ReceiverMachine<WIN, BUF, RX_BUF>, MAX_STREAMS>;

/// Sender handle alias used by SpaceCoMP role functions.
pub type Sender<
    'a,
    'pool,
    S = NoStore,
    Re = AlwaysReachable,
    const WIN: usize = 8,
    const MTU: usize = 512,
> = EndpointSender<'a, 'pool, CfsError, MemPool, S, Re, WIN, MTU>;

const MAX_JOBS: usize = 4;
const MAX_REDUCER_CHUNKS: usize = 32;
const MAX_CHUNK_BYTES: usize = 512;
const MAX_LOCAL_MESSAGES: usize = 32;
const LOCAL_MESSAGE_BYTES: usize = 512;
const DISPATCH_BUF: usize = 8192;

struct MapperState {
    job_id: u16,
    reducer_addr: Address,
    expected_done: u8,
    done_count: u8,
}

struct ReducerState {
    job_id: u16,
    los_addr: Address,
    expected_done: u8,
    done_count: u8,
    chunks: Vec<QueuedChunk<MAX_CHUNK_BYTES>, MAX_REDUCER_CHUNKS>,
}

struct SubmitterState {
    job_id: u16,
    addr: Address,
}

#[derive(Clone, Copy)]
struct StreamContext {
    source: Address,
    job_id: u16,
    channel: Channel,
}

/// A SpaceCoMP node that handles SRSPP transport,
/// message dispatch, and coordinator orchestration.
///
/// Type parameters:
/// - `F`: closure that constructs the app after startup sync
/// - `S`: message store for DTN (default: [`NoStore`])
/// - `R`: reachability oracle for DTN (default: [`AlwaysReachable`])
#[derive(bon::Builder)]
pub struct SpaceCompNode<F, S: MessageStore = NoStore, R: Reachable = AlwaysReachable> {
    app_fn: F,
    config: SpaceCompConfig,
    store: S,
    reachable: R,
}

/// App-defined computation for each SpaceCoMP role.
///
/// Implement this to define what happens when this node
/// is assigned as a collector, mapper, or reducer.
pub trait SpaceComp {
    /// Called after startup sync to initialize hardware.
    fn init(&mut self) -> Result<(), SpaceCompError> {
        Ok(())
    }

    /// Collects local data and sends it to the assigned mapper.
    async fn collect(&mut self, tx: impl Tx) -> Result<(), SpaceCompError>;

    /// Processes one message from a collector. Called once per received chunk.
    async fn map(&mut self, data: &[u8], tx: impl Tx) -> Result<(), SpaceCompError>;

    /// Aggregates results from mappers and sends the final output.
    async fn reduce(&mut self, rx: impl Rx, tx: impl Tx) -> Result<(), SpaceCompError>;
}

impl<F, S: MessageStore, R: Reachable> SpaceCompNode<F, S, R> {
    /// Starts the node with default SRSPP buffer sizes.
    ///
    /// Takes ownership of `pool` — the cFE memory pool used for
    /// SRSPP buffers (sender data, driver tx, driver recv). The
    /// pool's lifetime is tied to this call, which never returns.
    pub fn start<A: SpaceComp>(self, pool: MemPool) -> !
    where
        F: FnOnce() -> Result<A, SpaceCompError>,
    {
        leodos_libcfs::runtime::Runtime::new().run(async {
            if let Err(e) = self.run::<A, 8, 4096, 512, 8192, 4, 4>(pool).await {
                let _ = log!("SpaceCoMP node exited: {}", e);
            }
        })
    }

    /// Runs the node with custom SRSPP buffer sizes.
    pub async fn run<
        A: SpaceComp,
        const WIN: usize,
        const BUF: usize,
        const MTU: usize,
        const RX_BUF: usize,
        const MAX_TX: usize,
        const MAX_STREAMS: usize,
    >(
        self,
        pool: MemPool,
    ) -> Result<(), SpaceCompError>
    where
        F: FnOnce() -> Result<A, SpaceCompError>,
    {
        event::register(&[])?;
        log!("SpaceCoMP node starting")?;

        let scid = SpacecraftId::new(system::get_spacecraft_id());
        let Some(address) = scid.to_address(self.config.num_orbits, self.config.num_sats) else {
            log!("Invalid spacecraft ID")?;
            return Ok(());
        };
        let Address::Satellite(point) = address else {
            unreachable!()
        };

        let recv_mid = MsgId::local_cmd(self.config.router_recv_topic);
        let send_mid = MsgId::local_cmd(self.config.router_send_topic);
        let sb_link = SbDatalink::new("SPCOMP_ISL", 32, recv_mid, send_mid)?;
        let network = PointToPoint::new(sb_link);

        let apid = self.config.apid;
        let rto = self.config.rto_ms;

        let sender_config = SenderConfig::builder()
            .source_address(address)
            .apid(apid)
            .function_code(0)
            .rto_ticks(rto)
            .max_retransmits(3)
            .header_overhead(SrsppDataPacket::HEADER_SIZE)
            .build();

        let receiver_config = ReceiverConfig::builder()
            .local_address(address)
            .apid(apid)
            .function_code(0)
            .immediate_ack(true)
            .ack_delay_ticks(100)
            .build();

        let endpoint: SrsppEndpoint<
            '_,
            CfsError,
            MemPool,
            S,
            R,
            ReceiverMachine<WIN, BUF, RX_BUF>,
            WIN,
            MTU,
            MAX_TX,
            MAX_STREAMS,
        > = SrsppEndpoint::new(
            &pool,
            BUF,
            sender_config,
            receiver_config,
            self.store,
            self.reachable,
        )?;

        let mut listener = endpoint
            .listener()
            .map_err(|_| SpaceCompError::Cfs(CfsError::ExternalResourceFail))?;

        system::wait_for_startup_sync(Duration::from_millis(10_000));

        let mut app = (self.app_fn)()?;
        let shell = self.config.shell();
        let mut recv_buf = [0u8; DISPATCH_BUF];
        let mut msg_buf = [0u8; SpaceCompMessage::MAX_ASSIGN_SIZE];

        let dispatch = async {
            let mut initialized = false;
            let mut mappers: Vec<MapperState, MAX_JOBS> = Vec::new();
            let mut reducers: Vec<ReducerState, MAX_JOBS> = Vec::new();
            let mut submitters: Vec<SubmitterState, MAX_JOBS> = Vec::new();
            let mut streams: Vec<StreamContext, MAX_STREAMS> = Vec::new();
            let mut local_messages: Vec<LocalMessage<LOCAL_MESSAGE_BYTES>, MAX_LOCAL_MESSAGES> =
                Vec::new();
            loop {
                let (source, len, from_local) = if !local_messages.is_empty() {
                    let msg = local_messages.remove(0);
                    let data = msg.as_slice();
                    let len = data.len();
                    recv_buf[..len].copy_from_slice(data);
                    (msg.source, len, true)
                } else {
                    let (source, kind) = match listener.recv(&mut recv_buf).await {
                        Ok(event) => event,
                        Err(e) => {
                            log!("SpaceCoMP listener: {}", e)?;
                            break;
                        }
                    };
                    let len = match kind {
                        RecvKind::Data(n) => n,
                        RecvKind::Eos => {
                            let Some(idx) = streams.iter().position(|s| s.source == source) else {
                                continue;
                            };
                            let ctx = streams.swap_remove(idx);
                            let m = SpaceCompMessage::builder()
                                .buffer(&mut recv_buf)
                                .op_code(OpCode::PhaseDone)
                                .channel(ctx.channel)
                                .job_id(ctx.job_id)
                                .payload_len(0)
                                .build()?;
                            m.as_bytes().len()
                        }
                    };
                    (source, len, false)
                };
                if !initialized {
                    app.init()?;
                    initialized = true;
                }
                let Ok(msg) = SpaceCompMessage::parse(&recv_buf[..len]) else {
                    continue;
                };
                let Ok(op) = msg.op_code() else { continue };
                let Ok(channel) = msg.channel() else { continue };
                let job_id = msg.job_id();

                if !from_local && matches!(op, OpCode::DataChunk | OpCode::JobResult) {
                    if let Some(ctx) = streams.iter_mut().find(|s| s.source == source) {
                        ctx.job_id = job_id;
                        ctx.channel = channel;
                    } else {
                        let _ = streams.push(StreamContext {
                            source,
                            job_id,
                            channel,
                        });
                    }
                }

                let result = match op {
                    OpCode::SubmitJob => {
                        if channel != Channel::Control {
                            continue;
                        }
                        let job: Job = match msg.parse_payload(ParseError::SubmitJob) {
                            Ok(j) => j,
                            Err(e) => {
                                log!("SubmitJob: {}", e)?;
                                continue;
                            }
                        };
                        if let Some(state) = submitters.iter_mut().find(|s| s.job_id == job_id) {
                            state.addr = source;
                        } else if submitters
                            .push(SubmitterState {
                                job_id,
                                addr: source,
                            })
                            .is_err()
                        {
                            log!("SubmitJob: submitter table full")?;
                            continue;
                        }
                        crate::coordinator::run(
                            &endpoint,
                            &mut msg_buf,
                            shell,
                            point,
                            address,
                            &mut local_messages,
                            job_id,
                            job,
                        )
                        .await
                    }
                    OpCode::AssignCollector => {
                        if channel != Channel::Control {
                            continue;
                        }
                        let p: AssignCollectorPayload =
                            match msg.parse_payload(ParseError::AssignCollector) {
                                Ok(p) => p,
                                Err(e) => {
                                    log!("{}", e)?;
                                    continue;
                                }
                            };
                        let mapper_addr = p.mapper_addr();
                        let mut stx = if mapper_addr == address {
                            AnySpaceCompTx::Local(LocalSpaceCompTx::new(
                                &mut local_messages,
                                address,
                                job_id,
                                p.partition_id(),
                                Channel::CollectToMap,
                                OpCode::DataChunk,
                            ))
                        } else {
                            let mapper_tx = match endpoint.sender(mapper_addr) {
                                Ok(s) => s,
                                Err(_) => {
                                    log!("AssignCollector: sender allocation failed")?;
                                    continue;
                                }
                            };
                            AnySpaceCompTx::Remote(SpaceCompTx::new(
                                mapper_tx,
                                job_id,
                                p.partition_id(),
                                Channel::CollectToMap,
                                OpCode::DataChunk,
                            ))
                        };
                        let result = app.collect(&mut stx).await;
                        if result.is_ok() {
                            stx.done().await?;
                        }
                        result
                    }
                    OpCode::AssignMapper => {
                        if channel != Channel::Control {
                            continue;
                        }
                        let p: AssignMapperPayload =
                            match msg.parse_payload(ParseError::AssignMapper) {
                                Ok(p) => p,
                                Err(e) => {
                                    log!("{}", e)?;
                                    continue;
                                }
                            };
                        if let Some(state) = mappers.iter_mut().find(|s| s.job_id == job_id) {
                            state.reducer_addr = p.reducer_addr();
                            state.expected_done = p.collector_count();
                            state.done_count = 0;
                        } else if mappers
                            .push(MapperState {
                                job_id,
                                reducer_addr: p.reducer_addr(),
                                expected_done: p.collector_count(),
                                done_count: 0,
                            })
                            .is_err()
                        {
                            log!("AssignMapper: job table full")?;
                            continue;
                        }
                        Ok(())
                    }
                    OpCode::AssignReducer => {
                        if channel != Channel::Control {
                            continue;
                        }
                        let p: AssignReducerPayload =
                            match msg.parse_payload(ParseError::AssignReducer) {
                                Ok(p) => p,
                                Err(e) => {
                                    log!("{}", e)?;
                                    continue;
                                }
                            };
                        if let Some(state) = reducers.iter_mut().find(|s| s.job_id == job_id) {
                            state.los_addr = p.los_addr();
                            state.expected_done = p.mapper_count();
                            state.done_count = 0;
                            state.chunks.clear();
                        } else if reducers
                            .push(ReducerState {
                                job_id,
                                los_addr: p.los_addr(),
                                expected_done: p.mapper_count(),
                                done_count: 0,
                                chunks: Vec::new(),
                            })
                            .is_err()
                        {
                            log!("AssignReducer: job table full")?;
                            continue;
                        }
                        Ok(())
                    }
                    OpCode::DataChunk => match channel {
                        Channel::CollectToMap => {
                            let Some(reducer_addr) = mappers
                                .iter()
                                .find(|s| s.job_id == job_id)
                                .map(|s| s.reducer_addr)
                            else {
                                log!("DataChunk: missing mapper state")?;
                                continue;
                            };
                            let mut stx = if reducer_addr == address {
                                AnySpaceCompTx::Local(LocalSpaceCompTx::new(
                                    &mut local_messages,
                                    address,
                                    job_id,
                                    0,
                                    Channel::MapToReduce,
                                    OpCode::DataChunk,
                                ))
                            } else {
                                let reducer_tx = match endpoint.sender(reducer_addr) {
                                    Ok(s) => s,
                                    Err(_) => {
                                        log!("DataChunk: mapper sender allocation failed")?;
                                        continue;
                                    }
                                };
                                AnySpaceCompTx::Remote(SpaceCompTx::new(
                                    reducer_tx,
                                    job_id,
                                    0,
                                    Channel::MapToReduce,
                                    OpCode::DataChunk,
                                ))
                            };
                            let result = app.map(msg.payload(), &mut stx).await;
                            if result.is_ok() {
                                stx.flush().await?;
                            }
                            result
                        }
                        Channel::MapToReduce => {
                            let Some(state) = reducers.iter_mut().find(|s| s.job_id == job_id)
                            else {
                                log!("DataChunk: missing reducer state")?;
                                continue;
                            };
                            let chunk = QueuedChunk::new(msg.payload())?;
                            if state.chunks.push(chunk).is_err() {
                                Err(SpaceCompError::QueueFull)
                            } else {
                                Ok(())
                            }
                        }
                        Channel::Control | Channel::Result => continue,
                    },
                    OpCode::PhaseDone => match channel {
                        Channel::CollectToMap => {
                            let Some(idx) = mappers.iter().position(|s| s.job_id == job_id) else {
                                log!("PhaseDone: missing mapper state")?;
                                continue;
                            };
                            let state = &mut mappers[idx];
                            state.done_count = state.done_count.saturating_add(1);
                            if state.done_count < state.expected_done {
                                Ok(())
                            } else {
                                let reducer_addr = state.reducer_addr;
                                let _ = mappers.swap_remove(idx);
                                let mut stx = if reducer_addr == address {
                                    AnySpaceCompTx::Local(LocalSpaceCompTx::new(
                                        &mut local_messages,
                                        address,
                                        job_id,
                                        0,
                                        Channel::MapToReduce,
                                        OpCode::DataChunk,
                                    ))
                                } else {
                                    let reducer_tx = match endpoint.sender(reducer_addr) {
                                        Ok(s) => s,
                                        Err(_) => {
                                            log!("PhaseDone: mapper sender allocation failed")?;
                                            continue;
                                        }
                                    };
                                    AnySpaceCompTx::Remote(SpaceCompTx::new(
                                        reducer_tx,
                                        job_id,
                                        0,
                                        Channel::MapToReduce,
                                        OpCode::DataChunk,
                                    ))
                                };
                                stx.done().await
                            }
                        }
                        Channel::MapToReduce => {
                            let Some(idx) = reducers.iter().position(|s| s.job_id == job_id) else {
                                log!("PhaseDone: missing reducer state")?;
                                continue;
                            };
                            let state = &mut reducers[idx];
                            state.done_count = state.done_count.saturating_add(1);
                            if state.done_count < state.expected_done {
                                Ok(())
                            } else {
                                let state = reducers.swap_remove(idx);
                                let srx = QueueRx::new(state.chunks);
                                let mut stx = if state.los_addr == address {
                                    AnySpaceCompTx::Local(LocalSpaceCompTx::new(
                                        &mut local_messages,
                                        address,
                                        job_id,
                                        0,
                                        Channel::Result,
                                        OpCode::JobResult,
                                    ))
                                } else {
                                    let los_tx = match endpoint.sender(state.los_addr) {
                                        Ok(s) => s,
                                        Err(_) => {
                                            log!("PhaseDone: reducer sender allocation failed")?;
                                            continue;
                                        }
                                    };
                                    AnySpaceCompTx::Remote(SpaceCompTx::new(
                                        los_tx,
                                        job_id,
                                        0,
                                        Channel::Result,
                                        OpCode::JobResult,
                                    ))
                                };
                                let result = app.reduce(srx, &mut stx).await;
                                if result.is_ok() {
                                    stx.done().await?;
                                }
                                result
                            }
                        }
                        Channel::Result => {
                            let Some(idx) = submitters.iter().position(|s| s.job_id == job_id)
                            else {
                                log!("PhaseDone: missing submitter state")?;
                                continue;
                            };
                            let return_addr = submitters[idx].addr;
                            let _ = submitters.swap_remove(idx);
                            if return_addr == source {
                                Ok(())
                            } else {
                                let return_tx = match endpoint.sender(return_addr) {
                                    Ok(s) => s,
                                    Err(_) => {
                                        log!("PhaseDone: result sender allocation failed")?;
                                        continue;
                                    }
                                };
                                let mut stx = SpaceCompTx::new(
                                    return_tx,
                                    job_id,
                                    0,
                                    Channel::Result,
                                    OpCode::JobResult,
                                );
                                stx.done().await
                            }
                        }
                        Channel::Control => continue,
                    },
                    OpCode::JobResult => {
                        if channel != Channel::Result {
                            continue;
                        }
                        log!(
                            "SpaceCoMP result job={} bytes={}",
                            job_id,
                            msg.payload().len()
                        )?;
                        let Some(return_addr) = submitters
                            .iter()
                            .find(|s| s.job_id == job_id)
                            .map(|s| s.addr)
                        else {
                            continue;
                        };
                        if return_addr == source {
                            Ok(())
                        } else {
                            let return_tx = match endpoint.sender(return_addr) {
                                Ok(s) => s,
                                Err(_) => {
                                    log!("JobResult: result sender allocation failed")?;
                                    continue;
                                }
                            };
                            let mut stx = SpaceCompTx::new(
                                return_tx,
                                job_id,
                                0,
                                Channel::Result,
                                OpCode::JobResult,
                            );
                            stx.send(msg.payload()).await?;
                            stx.flush().await
                        }
                    }
                };

                if let Err(e) = result {
                    log!("SpaceCoMP: {}", e)?;
                }
            }
            Ok::<(), SpaceCompError>(())
        };

        let (d, dr) = join!(
            dispatch,
            endpoint.run(network, FixedRto::new(rto), CfeClock)
        )
        .await;
        if let Err(e) = &d {
            log!("SpaceCoMP dispatch: {}", e)?;
        }
        if let Err(e) = &dr {
            log!("SpaceCoMP transport: {}", e)?;
        }
        d?;
        dr.map_err(SpaceCompError::Transport)?;

        Ok(())
    }
}
