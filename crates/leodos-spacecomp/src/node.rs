//! [`SpaceCompNode`] — the main entry point for running
//! a SpaceCoMP computation on a cFS satellite.
#![allow(async_fn_in_trait)]

use core::cell::RefCell;
use core::future::poll_fn;
use core::task::Poll;
use core::time::Duration;
use heapless::{Deque, Vec};
use leodos_libcfs::cfe::es::pool::MemPool;
use leodos_libcfs::cfe::es::system;
use leodos_libcfs::cfe::evs::event;
use leodos_libcfs::cfe::sb::msg::MsgId;
use leodos_libcfs::error::CfsError;
use leodos_libcfs::join;
use leodos_libcfs::log;
use leodos_libcfs::runtime::scope::Scope;
use leodos_libcfs::runtime::select_either::{select_either, Either};

use crate::job::Job;
use crate::packet::AssignCollectorPayload;
use crate::packet::AssignMapperPayload;
use crate::packet::AssignReducerPayload;
use crate::packet::ParseError;
use crate::packet::ReadyPayload;
use crate::packet::Role;
use crate::packet::RoleFailurePayload;
use crate::packet::SpaceCompMessage;
use crate::packet::SpaceCompMessageType;
use crate::plan::PlanLimits;
use crate::transport::AnySpaceCompTx;
use crate::transport::ChannelRx;
use crate::transport::InputChannels;
use crate::transport::InputRole;
use crate::transport::LocalMessage;
use crate::transport::LocalSpaceCompTx;
use crate::transport::Rx;
use crate::transport::SpaceCompTx;
use crate::transport::Tx;
use leodos_protocols::datalink::link::cfs::sb::SbDatalink;
use leodos_protocols::network::isl::address::Address;
use leodos_protocols::network::isl::address::SpacecraftId;
use leodos_protocols::network::isl::geo::GeoAoi;
use leodos_protocols::network::ptp::PointToPoint;
use leodos_protocols::transport::srspp::api::cfs::CfeClock;
use leodos_protocols::transport::srspp::api::cfs::EndpointMailbox;
use leodos_protocols::transport::srspp::api::cfs::EndpointSender;
use leodos_protocols::transport::srspp::api::cfs::ReceiveDecision;
use leodos_protocols::transport::srspp::api::cfs::SrsppEndpoint;
use leodos_protocols::transport::srspp::dtn::AlwaysReachable;
use leodos_protocols::transport::srspp::dtn::MessageStore;
use leodos_protocols::transport::srspp::dtn::NoStore;
use leodos_protocols::transport::srspp::dtn::Reachable;
use leodos_protocols::transport::srspp::machine::receiver::PackedReassembler;
use leodos_protocols::transport::srspp::machine::receiver::ReceiverConfig;
use leodos_protocols::transport::srspp::machine::sender::SenderConfig;
use leodos_protocols::transport::srspp::packet::SrsppDataPacket;
use leodos_protocols::transport::srspp::rto::FixedRto;
use leodos_protocols::utils::clock::Clock as ProtocolClock;
use leodos_protocols::utils::clock::MetClock;
use zerocopy::IntoBytes;

use crate::SpaceCompConfig;
use crate::SpaceCompError;

/// Mailbox handle alias used by SpaceCoMP role functions.
pub type Mailbox<
    'a,
    const WIN: usize = 8,
    const MAX_PAYLOAD: usize = 512,
    const BUF: usize = 4096,
    const RX_BUF: usize = 8192,
    const MAX_STREAMS: usize = 4,
    const MAX_PEERS: usize = 64,
> = EndpointMailbox<
    'a,
    CfsError,
    PackedReassembler<WIN, MAX_PAYLOAD, BUF, RX_BUF>,
    MAX_STREAMS,
    MAX_PEERS,
>;

/// Sender handle alias used by SpaceCoMP role functions.
pub type Sender<
    'a,
    'pool,
    S = NoStore,
    Re = AlwaysReachable,
    const WIN: usize = 8,
    const MTU: usize = 512,
> = EndpointSender<'a, 'pool, CfsError, MemPool, S, Re, WIN, MTU>;

/// Capacities used by [`SpaceCompNode::start`].
pub mod default_limits {
    /// Packets retained in one SRSPP sender or receiver window.
    pub const WINDOW_SIZE: usize = 8;
    /// Maximum size of one Space Packet.
    pub const PACKET_BYTES: usize = 512;
    /// Bytes retained by one SRSPP sender.
    pub const SEND_BYTES: usize = 4096;
    /// Bytes retained for out-of-order SRSPP packets.
    pub const OUT_OF_ORDER_BYTES: usize = 4096;
    /// Maximum reassembled SRSPP message size.
    pub const REASSEMBLY_BYTES: usize = 8192;
    /// Concurrent outgoing SRSPP connections.
    pub const OUTGOING_CONNECTIONS: usize = 4;
    /// Concurrent incoming SRSPP connections.
    pub const INCOMING_CONNECTIONS: usize = 4;
    /// Remote addresses whose SRSPP connection identifiers are remembered.
    pub const CONNECTION_PEERS: usize = 64;
    /// Concurrent assignments of each role on one node.
    pub const JOBS: usize = 4;
    /// Submitted jobs waiting for sequential assignment.
    pub const PENDING_JOBS: usize = 256;
    /// Messages waiting in the local and role-input queues.
    pub const QUEUED_MESSAGES: usize = 32;
    /// Maximum bytes retained for one SpaceComp message.
    pub const MESSAGE_BYTES: usize = 512;
    /// Mapper and Reducer input channels retained by one node.
    pub const INPUT_CHANNELS: usize = JOBS * 2;
    /// Concurrent asynchronous role invocations.
    pub const ROLE_TASKS: usize = JOBS * 3;
    /// Storage reserved for each asynchronous role invocation.
    pub const ROLE_TASK_BYTES: usize = 4096;
}

struct MapperState {
    job_id: u16,
}

struct ReducerState {
    job_id: u16,
}

struct RoleCompletion {
    job_id: u16,
    role: Role,
    result: Result<(), SpaceCompError>,
}

#[derive(Clone, Copy)]
struct StreamContext {
    source: Address,
    connection_id: u8,
    job_id: u16,
    data_type: SpaceCompMessageType,
}

fn input_role(data_type: SpaceCompMessageType) -> Option<InputRole> {
    match data_type {
        SpaceCompMessageType::CollectData => Some(InputRole::Mapper),
        SpaceCompMessageType::MapData => Some(InputRole::Reducer),
        _ => None,
    }
}

enum AcceptedMessage {
    Dispatch(usize),
    Input {
        job_id: u16,
        message_type: SpaceCompMessageType,
        result: Result<(), SpaceCompError>,
    },
    Ignore,
}

fn dispatch_message<const DISPATCH_BYTES: usize>(
    message: &[u8],
    buffer: &mut [u8; DISPATCH_BYTES],
) -> ReceiveDecision<AcceptedMessage> {
    if message.len() > buffer.len() {
        return ReceiveDecision::Accept(AcceptedMessage::Ignore);
    }
    buffer[..message.len()].copy_from_slice(message);
    ReceiveDecision::Accept(AcceptedMessage::Dispatch(message.len()))
}

fn input_result(
    job_id: u16,
    message_type: SpaceCompMessageType,
    result: Result<(), SpaceCompError>,
) -> ReceiveDecision<AcceptedMessage> {
    match result {
        Err(SpaceCompError::QueueFull) => ReceiveDecision::Retry,
        result => ReceiveDecision::Accept(AcceptedMessage::Input {
            job_id,
            message_type,
            result,
        }),
    }
}

fn accept_network_message<
    const DISPATCH_BYTES: usize,
    const MAX_INPUT_CHANNELS: usize,
    const MAX_INPUT_MESSAGES: usize,
    const MAX_MESSAGE_BYTES: usize,
>(
    message: &[u8],
    dispatch_buffer: &mut [u8; DISPATCH_BYTES],
    input_channels: &RefCell<
        InputChannels<MAX_INPUT_CHANNELS, MAX_INPUT_MESSAGES, MAX_MESSAGE_BYTES>,
    >,
) -> ReceiveDecision<AcceptedMessage> {
    let Ok(message_view) = SpaceCompMessage::parse(message) else {
        return ReceiveDecision::Accept(AcceptedMessage::Ignore);
    };
    let Ok(message_type) = message_view.message_type() else {
        return ReceiveDecision::Accept(AcceptedMessage::Ignore);
    };
    let job_id = message_view.job_id();

    match message_type {
        SpaceCompMessageType::CollectData | SpaceCompMessageType::MapData => {
            let role = input_role(message_type).unwrap();
            let result =
                input_channels
                    .borrow_mut()
                    .push_data(job_id, role, message_view.payload());
            input_result(job_id, message_type, result)
        }
        SpaceCompMessageType::RoleFailure => {
            let Ok(failure) = RoleFailurePayload::parse(message_view.payload()) else {
                return dispatch_message(message, dispatch_buffer);
            };
            let Ok(source_role) = failure.role() else {
                return dispatch_message(message, dispatch_buffer);
            };
            let target_role = match source_role {
                Role::Collector => InputRole::Mapper,
                Role::Mapper => InputRole::Reducer,
                Role::Reducer => return dispatch_message(message, dispatch_buffer),
            };
            let result = input_channels.borrow_mut().push_failure(
                job_id,
                target_role,
                source_role,
                failure.assignment_id(),
                failure.error_code(),
            );
            input_result(job_id, message_type, result)
        }
        _ => dispatch_message(message, dispatch_buffer),
    }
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
    pool: MemPool,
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
    async fn collect(
        &self,
        assignment: CollectAssignment,
        tx: impl Tx,
    ) -> Result<(), SpaceCompError>;

    /// Processes data received from the assigned collectors.
    async fn map(&self, rx: impl Rx, tx: impl Tx) -> Result<(), SpaceCompError>;

    /// Aggregates results from mappers and sends the final output.
    async fn reduce(&self, rx: impl Rx, tx: impl Tx) -> Result<(), SpaceCompError>;
}

/// Input supplied when a satellite is assigned as a Collector.
#[derive(Debug, Clone, Copy)]
pub struct CollectAssignment {
    partition_id: u8,
    partition_count: u8,
    geo_aoi: GeoAoi,
}

impl CollectAssignment {
    /// Creates the input for one Collector invocation.
    pub fn new(partition_id: u8, partition_count: u8, geo_aoi: GeoAoi) -> Self {
        Self {
            partition_id,
            partition_count,
            geo_aoi,
        }
    }

    /// Returns the identifier for the Collector's data partition.
    pub fn partition_id(&self) -> u8 {
        self.partition_id
    }

    /// Returns the total number of data partitions assigned for the job.
    pub fn partition_count(&self) -> u8 {
        self.partition_count
    }

    /// Returns the geographic area from which the Collector acquires data.
    pub fn geo_aoi(&self) -> GeoAoi {
        self.geo_aoi
    }
}

impl<F, S: MessageStore, R: Reachable> SpaceCompNode<F, S, R> {
    /// Starts the node with the capacities in [`default_limits`].
    pub fn start<A: SpaceComp>(self) -> !
    where
        F: FnOnce() -> Result<A, SpaceCompError>,
    {
        self.start_with_limits::<
            A,
            { default_limits::WINDOW_SIZE },
            { default_limits::PACKET_BYTES },
            { default_limits::SEND_BYTES },
            { default_limits::OUT_OF_ORDER_BYTES },
            { default_limits::REASSEMBLY_BYTES },
            { default_limits::OUTGOING_CONNECTIONS },
            { default_limits::INCOMING_CONNECTIONS },
            { default_limits::CONNECTION_PEERS },
            { default_limits::JOBS },
            { default_limits::PENDING_JOBS },
            { default_limits::QUEUED_MESSAGES },
            { default_limits::MESSAGE_BYTES },
            { default_limits::INPUT_CHANNELS },
            { default_limits::ROLE_TASKS },
            { default_limits::ROLE_TASK_BYTES },
        >()
    }

    /// Starts the node with capacities selected by the mission.
    ///
    /// The const parameters configure the SRSPP window, packet size, sender
    /// storage, out-of-order storage, reassembly storage, outgoing connections,
    /// incoming connections, and remote connection peers, followed by
    /// SpaceCoMP role entries, submitted jobs waiting for assignment, queued
    /// messages, message size, input channels, role tasks, and bytes reserved
    /// for each role task.
    pub fn start_with_limits<
        A: SpaceComp,
        const WIN: usize,
        const MTU: usize,
        const TX_BUF: usize,
        const REORDER_BUF: usize,
        const REASSEMBLY_BUF: usize,
        const MAX_TX: usize,
        const MAX_STREAMS: usize,
        const MAX_PEERS: usize,
        const MAX_JOBS: usize,
        const MAX_PENDING_JOBS: usize,
        const MAX_MESSAGES: usize,
        const MESSAGE_BYTES: usize,
        const MAX_INPUT_CHANNELS: usize,
        const MAX_ROLE_TASKS: usize,
        const MAX_ROLE_TASK_SIZE: usize,
    >(
        self,
    ) -> !
    where
        F: FnOnce() -> Result<A, SpaceCompError>,
    {
        leodos_libcfs::runtime::Runtime::new().run(async {
            if let Err(e) = self
                .run::<
                    A,
                    WIN,
                    MTU,
                    TX_BUF,
                    REORDER_BUF,
                    REASSEMBLY_BUF,
                    MAX_TX,
                    MAX_STREAMS,
                    MAX_PEERS,
                    MAX_JOBS,
                    MAX_PENDING_JOBS,
                    MAX_MESSAGES,
                    MESSAGE_BYTES,
                    MAX_INPUT_CHANNELS,
                    MAX_ROLE_TASKS,
                    MAX_ROLE_TASK_SIZE,
                >()
                .await
            {
                let _ = log!("SpaceCoMP node exited: {}", e);
            }
        })
    }

    /// Runs the node with capacities selected by the mission.
    pub async fn run<
        A: SpaceComp,
        const WIN: usize,
        const MTU: usize,
        const TX_BUF: usize,
        const REORDER_BUF: usize,
        const REASSEMBLY_BUF: usize,
        const MAX_TX: usize,
        const MAX_STREAMS: usize,
        const MAX_PEERS: usize,
        const MAX_JOBS: usize,
        const MAX_PENDING_JOBS: usize,
        const MAX_MESSAGES: usize,
        const MESSAGE_BYTES: usize,
        const MAX_INPUT_CHANNELS: usize,
        const MAX_ROLE_TASKS: usize,
        const MAX_ROLE_TASK_SIZE: usize,
    >(
        self,
    ) -> Result<(), SpaceCompError>
    where
        F: FnOnce() -> Result<A, SpaceCompError>,
    {
        let SpaceCompNode {
            app_fn,
            config,
            pool,
            store,
            reachable,
        } = self;

        event::register(&[])?;
        log!("SpaceCoMP node starting")?;

        let scid = SpacecraftId::new(system::get_spacecraft_id());
        let Some(address) = scid.to_address(config.num_orbits, config.num_sats) else {
            log!("Invalid spacecraft ID")?;
            return Ok(());
        };
        let Address::Satellite(point) = address else {
            unreachable!()
        };

        let recv_mid = MsgId::local_cmd(config.router_recv_topic);
        let send_mid = MsgId::local_cmd(config.router_send_topic);
        let sb_link = SbDatalink::new("SPCOMP_ISL", 32, recv_mid, send_mid)?;
        let network = PointToPoint::new(sb_link);

        let apid = config.apid;
        let rto = config.rto_ms;

        let sender_config = SenderConfig::builder()
            .source_address(address)
            .apid(apid)
            .function_code(0)
            .rto_ticks(rto)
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
            PackedReassembler<WIN, MTU, REORDER_BUF, REASSEMBLY_BUF>,
            WIN,
            MTU,
            MAX_TX,
            MAX_STREAMS,
            MAX_PEERS,
        > = SrsppEndpoint::new(
            &pool,
            TX_BUF,
            sender_config,
            receiver_config,
            store,
            reachable,
        )?;

        let mut mailbox = endpoint
            .mailbox()
            .map_err(|_| SpaceCompError::Cfs(CfsError::ExternalResourceFail))?;

        system::wait_for_startup_sync(Duration::from_millis(10_000));

        let mut app = (app_fn)()?;
        app.init()?;
        let shell = config.shell();
        let planning_clock = MetClock::new();
        let mut recv_buf = [0u8; REASSEMBLY_BUF];
        let mut msg_buf = [0u8; SpaceCompMessage::MAX_ASSIGN_SIZE];

        let dispatch = async {
            let mut collectors: Vec<u16, MAX_JOBS> = Vec::new();
            let mut mappers: Vec<MapperState, MAX_JOBS> = Vec::new();
            let mut reducers: Vec<ReducerState, MAX_JOBS> = Vec::new();
            let mut assignment: Option<crate::coordinator::AssignmentState> = None;
            let mut pending_jobs: Deque<crate::coordinator::PendingJob, MAX_PENDING_JOBS> =
                Deque::new();
            let mut streams: Vec<StreamContext, MAX_STREAMS> = Vec::new();
            let local_messages: RefCell<Vec<LocalMessage<MESSAGE_BYTES>, MAX_MESSAGES>> =
                RefCell::new(Vec::new());
            let input_channels: RefCell<
                InputChannels<MAX_INPUT_CHANNELS, MAX_MESSAGES, MESSAGE_BYTES>,
            > = RefCell::new(InputChannels::new());
            let role_completions: RefCell<Vec<RoleCompletion, MAX_ROLE_TASKS>> =
                RefCell::new(Vec::new());
            let mut role_tasks: Scope<MAX_ROLE_TASK_SIZE, MAX_ROLE_TASKS> = Scope::new();
            let plan_limits = PlanLimits {
                role_entries: MAX_JOBS,
                outgoing_connections: MAX_TX,
                incoming_connections: MAX_STREAMS,
                local_messages: MAX_MESSAGES,
                input_channels: MAX_INPUT_CHANNELS,
                role_tasks: MAX_ROLE_TASKS,
            };
            loop {
                let local_message = poll_fn(|_| {
                    let mut queue = local_messages.borrow_mut();
                    if queue.is_empty() {
                        Poll::Pending
                    } else {
                        Poll::Ready(queue.remove(0))
                    }
                });
                let task_completion = poll_fn(|cx| role_tasks.poll_next(cx));
                let network_message = mailbox.recv_when(|_connection, message| {
                    accept_network_message(message, &mut recv_buf, &input_channels)
                });
                let event = select_either(
                    local_message,
                    select_either(task_completion, network_message),
                )
                .await;

                let (source, connection_id, len, from_local) = match event {
                    Either::Left(message) => {
                        let data = message.as_slice();
                        let len = data.len();
                        recv_buf[..len].copy_from_slice(data);
                        (message.source, None, len, true)
                    }
                    Either::Right(Either::Left(task_result)) => {
                        if let Err(error) = task_result {
                            log!("SpaceCoMP role task: {}", error)?;
                        }
                        if let Some(completion) = role_completions.borrow_mut().pop() {
                            match completion.role {
                                Role::Collector => {
                                    if let Some(index) =
                                        collectors.iter().position(|job| *job == completion.job_id)
                                    {
                                        collectors.swap_remove(index);
                                    }
                                }
                                Role::Mapper => {
                                    input_channels
                                        .borrow_mut()
                                        .discard(completion.job_id, InputRole::Mapper);
                                    if let Some(index) =
                                        mappers.iter().position(|s| s.job_id == completion.job_id)
                                    {
                                        mappers.swap_remove(index);
                                    }
                                }
                                Role::Reducer => {
                                    input_channels
                                        .borrow_mut()
                                        .discard(completion.job_id, InputRole::Reducer);
                                    if let Some(index) =
                                        reducers.iter().position(|s| s.job_id == completion.job_id)
                                    {
                                        reducers.swap_remove(index);
                                    }
                                }
                            }
                            if let Err(error) = completion.result {
                                log!("SpaceCoMP role: {}", error)?;
                            }
                        }
                        continue;
                    }
                    Either::Right(Either::Right(network_result)) => {
                        let (connection, message) = match network_result {
                            Ok(event) => event,
                            Err(error) => {
                                log!("SpaceCoMP mailbox: {}", error)?;
                                break;
                            }
                        };
                        let source = connection.sender();
                        let len = match message {
                            None => {
                                let Some(index) = streams.iter().position(|stream| {
                                    stream.source == source
                                        && stream.connection_id == connection.id()
                                }) else {
                                    continue;
                                };
                                let context = streams.swap_remove(index);
                                if let Some(role) = input_role(context.data_type) {
                                    if let Err(error) = input_channels
                                        .borrow_mut()
                                        .finish_sender(context.job_id, role)
                                    {
                                        log!("SpaceCoMP channel completion: {}", error)?;
                                    }
                                }
                                continue;
                            }
                            Some(AcceptedMessage::Dispatch(len)) => len,
                            Some(AcceptedMessage::Input {
                                job_id,
                                message_type,
                                result,
                            }) => {
                                if result.is_ok() && input_role(message_type).is_some() {
                                    if let Some(context) = streams.iter_mut().find(|stream| {
                                        stream.source == source
                                            && stream.connection_id == connection.id()
                                    }) {
                                        context.job_id = job_id;
                                        context.data_type = message_type;
                                    } else {
                                        let _ = streams.push(StreamContext {
                                            source,
                                            connection_id: connection.id(),
                                            job_id,
                                            data_type: message_type,
                                        });
                                    }
                                }
                                if let Err(error) = result {
                                    log!("SpaceCoMP: {}", error)?;
                                }
                                continue;
                            }
                            Some(AcceptedMessage::Ignore) => continue,
                        };
                        (source, Some(connection.id()), len, false)
                    }
                };

                let Ok(msg) = SpaceCompMessage::parse(&recv_buf[..len]) else {
                    continue;
                };
                let Ok(message_type) = msg.message_type() else {
                    continue;
                };
                let job_id = msg.job_id();
                if !from_local && matches!(message_type, SpaceCompMessageType::JobResult) {
                    let Some(connection_id) = connection_id else {
                        continue;
                    };
                    if let Some(ctx) = streams
                        .iter_mut()
                        .find(|s| s.source == source && s.connection_id == connection_id)
                    {
                        ctx.job_id = job_id;
                        ctx.data_type = message_type;
                    } else {
                        let _ = streams.push(StreamContext {
                            source,
                            connection_id,
                            job_id,
                            data_type: message_type,
                        });
                    }
                }

                let result = match message_type {
                    SpaceCompMessageType::SubmitJob => {
                        let job: Job = match msg.parse_payload(ParseError::SubmitJob) {
                            Ok(j) => j,
                            Err(e) => {
                                log!("SubmitJob: {}", e)?;
                                continue;
                            }
                        };
                        if !matches!(source, Address::Ground { .. }) {
                            log!("SubmitJob: source is not a ground station")?;
                            continue;
                        }
                        if assignment
                            .as_ref()
                            .is_some_and(|state| state.job_id() == job_id)
                            || pending_jobs.iter().any(|job| job.job_id() == job_id)
                        {
                            Err(SpaceCompError::Plan(
                                "job identifier is already being coordinated",
                            ))
                        } else {
                            pending_jobs
                                .push_back(crate::coordinator::PendingJob::new(job_id, job, source))
                                .map_err(|_| SpaceCompError::QueueFull)?;
                            crate::coordinator::start_next(
                                &endpoint,
                                &mut msg_buf,
                                shell,
                                planning_clock.now(),
                                point,
                                address,
                                &local_messages,
                                plan_limits,
                                &mut pending_jobs,
                                &mut assignment,
                            )
                            .await
                        }
                    }
                    SpaceCompMessageType::AssignCollector => {
                        let p: AssignCollectorPayload =
                            match msg.parse_payload(ParseError::AssignCollector) {
                                Ok(p) => p,
                                Err(e) => {
                                    log!("{}", e)?;
                                    continue;
                                }
                            };
                        let mapper_addr = p.mapper_addr();
                        if collectors.iter().any(|active_job| *active_job == job_id) {
                            log!("AssignCollector: assignment already active")?;
                            continue;
                        }
                        if collectors.is_full() {
                            log!("AssignCollector: assignment capacity exhausted")?;
                            continue;
                        }
                        if role_tasks.is_full() {
                            log!("AssignCollector: role task capacity exhausted")?;
                            continue;
                        }
                        let mut stx = if mapper_addr == address {
                            AnySpaceCompTx::Local(LocalSpaceCompTx::new(
                                &input_channels,
                                job_id,
                                InputRole::Mapper,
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
                                SpaceCompMessageType::CollectData,
                            ))
                        };
                        let assignment_id = p.assignment_id();
                        let assignment = CollectAssignment::new(
                            p.partition_id(),
                            p.partition_count(),
                            p.geo_aoi(),
                        );
                        collectors
                            .push(job_id)
                            .map_err(|_| SpaceCompError::QueueFull)?;
                        let app_ref = &app;
                        let completions = &role_completions;
                        role_tasks.spawn(async move {
                            let result = match app_ref.collect(assignment, &mut stx).await {
                                Ok(()) => stx.finish().await,
                                Err(error) => {
                                    let code = error.failure_code();
                                    match stx
                                        .send_failure(Role::Collector, assignment_id, code, &[])
                                        .await
                                    {
                                        Ok(()) => Err(error),
                                        Err(send_error) => Err(send_error),
                                    }
                                }
                            };
                            completions
                                .borrow_mut()
                                .push(RoleCompletion {
                                    job_id,
                                    role: Role::Collector,
                                    result,
                                })
                                .map_err(|_| CfsError::TaskPoolFull)?;
                            Ok(())
                        })?;
                        Ok(())
                    }
                    SpaceCompMessageType::AssignMapper => {
                        let p: AssignMapperPayload =
                            match msg.parse_payload(ParseError::AssignMapper) {
                                Ok(p) => p,
                                Err(e) => {
                                    log!("{}", e)?;
                                    continue;
                                }
                            };
                        if mappers.iter().any(|state| state.job_id == job_id) {
                            log!("AssignMapper: assignment already active")?;
                            continue;
                        }
                        if mappers.is_full() {
                            log!("AssignMapper: assignment capacity exhausted")?;
                            continue;
                        }
                        if role_tasks.is_full() {
                            log!("AssignMapper: role task capacity exhausted")?;
                            continue;
                        }
                        if let Err(error) = input_channels.borrow_mut().open(
                            job_id,
                            InputRole::Mapper,
                            p.collector_count(),
                        ) {
                            log!("AssignMapper: {}", error)?;
                            continue;
                        }
                        let reducer_addr = p.reducer_addr();
                        let mut stx = if reducer_addr == address {
                            AnySpaceCompTx::Local(LocalSpaceCompTx::new(
                                &input_channels,
                                job_id,
                                InputRole::Reducer,
                            ))
                        } else {
                            let reducer_tx = match endpoint.sender(reducer_addr) {
                                Ok(sender) => sender,
                                Err(_) => {
                                    input_channels
                                        .borrow_mut()
                                        .discard(job_id, InputRole::Mapper);
                                    log!("AssignMapper: sender allocation failed")?;
                                    continue;
                                }
                            };
                            AnySpaceCompTx::Remote(SpaceCompTx::new(
                                reducer_tx,
                                job_id,
                                SpaceCompMessageType::MapData,
                            ))
                        };
                        mappers
                            .push(MapperState { job_id })
                            .map_err(|_| SpaceCompError::QueueFull)?;
                        let mut srx = ChannelRx::new(&input_channels, job_id, InputRole::Mapper);
                        let assignment_id = p.assignment_id();
                        let app_ref = &app;
                        let completions = &role_completions;
                        role_tasks.spawn(async move {
                            let result = match app_ref.map(&mut srx, &mut stx).await {
                                Ok(()) => stx.finish().await,
                                Err(error) => {
                                    let code = error.failure_code();
                                    match stx
                                        .send_failure(Role::Mapper, assignment_id, code, &[])
                                        .await
                                    {
                                        Ok(()) => Err(error),
                                        Err(send_error) => Err(send_error),
                                    }
                                }
                            };
                            completions
                                .borrow_mut()
                                .push(RoleCompletion {
                                    job_id,
                                    role: Role::Mapper,
                                    result,
                                })
                                .map_err(|_| CfsError::TaskPoolFull)?;
                            Ok(())
                        })?;
                        let payload = ReadyPayload::new(p.assignment_id());
                        let ready = SpaceCompMessage::builder()
                            .buffer(&mut msg_buf)
                            .message_type(SpaceCompMessageType::MapperReady)
                            .job_id(job_id)
                            .payload_len(core::mem::size_of::<ReadyPayload>())
                            .build()?;
                        ready.payload_mut().copy_from_slice(payload.as_bytes());
                        crate::coordinator::send_message(
                            &endpoint,
                            address,
                            &local_messages,
                            source,
                            ready.as_bytes(),
                        )
                        .await
                    }
                    SpaceCompMessageType::AssignReducer => {
                        let p: AssignReducerPayload =
                            match msg.parse_payload(ParseError::AssignReducer) {
                                Ok(p) => p,
                                Err(e) => {
                                    log!("{}", e)?;
                                    continue;
                                }
                            };
                        if reducers.iter().any(|state| state.job_id == job_id) {
                            log!("AssignReducer: assignment already active")?;
                            continue;
                        }
                        if reducers.is_full() {
                            log!("AssignReducer: assignment capacity exhausted")?;
                            continue;
                        }
                        if role_tasks.is_full() {
                            log!("AssignReducer: role task capacity exhausted")?;
                            continue;
                        }
                        let ground_addr = p.ground_addr();
                        if !matches!(ground_addr, Address::Ground { .. }) {
                            log!("AssignReducer: result address is not a ground station")?;
                            continue;
                        }
                        if let Err(error) = input_channels.borrow_mut().open(
                            job_id,
                            InputRole::Reducer,
                            p.mapper_count(),
                        ) {
                            log!("AssignReducer: {}", error)?;
                            continue;
                        }
                        let ground_tx = match endpoint.sender(ground_addr) {
                            Ok(sender) => sender,
                            Err(_) => {
                                input_channels
                                    .borrow_mut()
                                    .discard(job_id, InputRole::Reducer);
                                log!("AssignReducer: sender allocation failed")?;
                                continue;
                            }
                        };
                        let mut stx = SpaceCompTx::<_, _, _, WIN, MTU, MESSAGE_BYTES>::new(
                            ground_tx,
                            job_id,
                            SpaceCompMessageType::JobResult,
                        );
                        reducers
                            .push(ReducerState { job_id })
                            .map_err(|_| SpaceCompError::QueueFull)?;
                        let mut srx = ChannelRx::new(&input_channels, job_id, InputRole::Reducer);
                        let assignment_id = p.assignment_id();
                        let app_ref = &app;
                        let completions = &role_completions;
                        role_tasks.spawn(async move {
                            let result = match app_ref.reduce(&mut srx, &mut stx).await {
                                Ok(()) => stx.finish().await,
                                Err(error) => {
                                    let code = error.failure_code();
                                    match stx
                                        .send_failure(Role::Reducer, assignment_id, code, &[])
                                        .await
                                    {
                                        Ok(()) => Err(error),
                                        Err(send_error) => Err(send_error),
                                    }
                                }
                            };
                            completions
                                .borrow_mut()
                                .push(RoleCompletion {
                                    job_id,
                                    role: Role::Reducer,
                                    result,
                                })
                                .map_err(|_| CfsError::TaskPoolFull)?;
                            Ok(())
                        })?;
                        let payload = ReadyPayload::new(p.assignment_id());
                        let ready = SpaceCompMessage::builder()
                            .buffer(&mut msg_buf)
                            .message_type(SpaceCompMessageType::ReducerReady)
                            .job_id(job_id)
                            .payload_len(core::mem::size_of::<ReadyPayload>())
                            .build()?;
                        ready.payload_mut().copy_from_slice(payload.as_bytes());
                        crate::coordinator::send_message(
                            &endpoint,
                            address,
                            &local_messages,
                            source,
                            ready.as_bytes(),
                        )
                        .await
                    }
                    SpaceCompMessageType::ReducerReady => {
                        let payload: ReadyPayload = match msg.parse_payload(ParseError::Ready) {
                            Ok(payload) => payload,
                            Err(e) => {
                                log!("{}", e)?;
                                continue;
                            }
                        };
                        let Some(state) = assignment.as_mut() else {
                            log!("ReducerReady: missing coordinator state")?;
                            continue;
                        };
                        if state.job_id() != job_id {
                            log!("ReducerReady: readiness is for another job")?;
                            continue;
                        }
                        let complete = crate::coordinator::reducer_ready(
                            &endpoint,
                            &mut msg_buf,
                            address,
                            source,
                            &local_messages,
                            state,
                            payload.assignment_id(),
                        )
                        .await?;
                        if complete {
                            assignment = None;
                            crate::coordinator::start_next(
                                &endpoint,
                                &mut msg_buf,
                                shell,
                                planning_clock.now(),
                                point,
                                address,
                                &local_messages,
                                plan_limits,
                                &mut pending_jobs,
                                &mut assignment,
                            )
                            .await?;
                        }
                        Ok(())
                    }
                    SpaceCompMessageType::MapperReady => {
                        let payload: ReadyPayload = match msg.parse_payload(ParseError::Ready) {
                            Ok(payload) => payload,
                            Err(e) => {
                                log!("{}", e)?;
                                continue;
                            }
                        };
                        let Some(state) = assignment.as_mut() else {
                            log!("MapperReady: missing coordinator state")?;
                            continue;
                        };
                        if state.job_id() != job_id {
                            log!("MapperReady: readiness is for another job")?;
                            continue;
                        }
                        let assigned = crate::coordinator::mapper_ready(
                            &endpoint,
                            &mut msg_buf,
                            address,
                            source,
                            &local_messages,
                            state,
                            payload.assignment_id(),
                        )
                        .await?;
                        if assigned {
                            assignment = None;
                            crate::coordinator::start_next(
                                &endpoint,
                                &mut msg_buf,
                                shell,
                                planning_clock.now(),
                                point,
                                address,
                                &local_messages,
                                plan_limits,
                                &mut pending_jobs,
                                &mut assignment,
                            )
                            .await?;
                        }
                        Ok(())
                    }
                    SpaceCompMessageType::CollectData => input_channels.borrow_mut().push_data(
                        job_id,
                        InputRole::Mapper,
                        msg.payload(),
                    ),
                    SpaceCompMessageType::MapData => input_channels.borrow_mut().push_data(
                        job_id,
                        InputRole::Reducer,
                        msg.payload(),
                    ),
                    SpaceCompMessageType::RoleFailure => {
                        let failure = match RoleFailurePayload::parse(msg.payload()) {
                            Ok(failure) => failure,
                            Err(error) => {
                                log!("{}", error)?;
                                continue;
                            }
                        };
                        let source_role = failure.role()?;
                        let target_role = match source_role {
                            Role::Collector => InputRole::Mapper,
                            Role::Mapper => InputRole::Reducer,
                            Role::Reducer => {
                                log!("RoleFailure: reducer failure received by satellite")?;
                                continue;
                            }
                        };
                        if !from_local {
                            if let Some(connection_id) = connection_id {
                                if let Some(index) = streams.iter().position(|stream| {
                                    stream.source == source && stream.connection_id == connection_id
                                }) {
                                    streams.swap_remove(index);
                                }
                            }
                        }
                        input_channels.borrow_mut().push_failure(
                            job_id,
                            target_role,
                            source_role,
                            failure.assignment_id(),
                            failure.error_code(),
                        )
                    }
                    SpaceCompMessageType::JobResult => {
                        log!(
                            "SpaceCoMP result job={} bytes={}",
                            job_id,
                            msg.payload().len()
                        )?;
                        Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn network_message_waits_until_the_input_channel_has_space() {
        let channels = RefCell::new(InputChannels::<
            { default_limits::INPUT_CHANNELS },
            { default_limits::QUEUED_MESSAGES },
            { default_limits::MESSAGE_BYTES },
        >::new());
        channels.borrow_mut().open(7, InputRole::Mapper, 1).unwrap();
        for _ in 0..default_limits::QUEUED_MESSAGES {
            channels
                .borrow_mut()
                .push_data(7, InputRole::Mapper, b"queued")
                .unwrap();
        }

        let mut message_buffer = [0u8; SpaceCompMessage::HEADER_SIZE + 4];
        let message = SpaceCompMessage::builder()
            .buffer(&mut message_buffer)
            .message_type(SpaceCompMessageType::CollectData)
            .job_id(7)
            .payload_len(4)
            .build()
            .unwrap();
        message.payload_mut().copy_from_slice(b"next");
        let mut dispatch_buffer = [0u8; default_limits::REASSEMBLY_BYTES];

        assert!(matches!(
            accept_network_message(message.as_bytes(), &mut dispatch_buffer, &channels),
            ReceiveDecision::Retry
        ));

        let mut received = [0u8; default_limits::MESSAGE_BYTES];
        let mut receiver = ChannelRx::new(&channels, 7, InputRole::Mapper);
        let len = futures::executor::block_on(receiver.recv(&mut received))
            .unwrap()
            .unwrap();
        assert_eq!(len, 6);

        assert!(matches!(
            accept_network_message(message.as_bytes(), &mut dispatch_buffer, &channels),
            ReceiveDecision::Accept(AcceptedMessage::Input { result: Ok(()), .. })
        ));
    }
}
