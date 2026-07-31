//! Coordinator role — plans jobs and assigns roles.
//!
//! Moved from `apps/spacecomp/fsw/src/roles/coordinator.rs`.
//! Fully generic — only uses Job, Plan, and assignment payloads.

use core::cell::RefCell;
use core::mem::size_of;

use crate::job::Job;
use crate::packet::encode_reducer_assignment;
use crate::packet::AssignCollectorPayload;
use crate::packet::AssignMapperPayload;
use crate::packet::SpaceCompMessage;
use crate::packet::SpaceCompMessageType;
use crate::plan::Plan;
use crate::plan::PlanLimits;
use crate::readiness::AssignmentReadiness;
use crate::transport::LocalMessage;
use heapless::{Deque, Vec};
use leodos_libcfs::cfe::es::pool::MemPool;
use leodos_libcfs::error::CfsError;
use leodos_libcfs::log;
use leodos_protocols::network::isl::address::Address;
use leodos_protocols::network::isl::geo::GeoAoi;
use leodos_protocols::network::isl::shell::Shell;
use leodos_protocols::network::isl::torus::Point;
use leodos_protocols::transport::srspp::api::cfs::{EndpointError, SrsppEndpoint};
use leodos_protocols::transport::srspp::dtn::MessageStore;
use leodos_protocols::transport::srspp::dtn::Reachable;
use leodos_protocols::transport::srspp::machine::receiver::Reassembler;
use zerocopy::IntoBytes;

use crate::SpaceCompError;

const MAX_SATELLITES: usize = 64;

/// A submitted job waiting for its assignment phase.
#[derive(Clone, Copy)]
pub(crate) struct PendingJob {
    job_id: u16,
    job: Job,
    result_addr: Address,
}

impl PendingJob {
    pub(crate) const fn new(job_id: u16, job: Job, result_addr: Address) -> Self {
        Self {
            job_id,
            job,
            result_addr,
        }
    }

    pub(crate) const fn job_id(&self) -> u16 {
        self.job_id
    }
}

/// State retained while one job is being assigned.
pub struct AssignmentState {
    job_id: u16,
    geo_aoi: GeoAoi,
    plan: Plan<MAX_SATELLITES>,
    readiness: AssignmentReadiness,
}

impl AssignmentState {
    pub(crate) fn job_id(&self) -> u16 {
        self.job_id
    }
}

pub async fn send_message<
    S: MessageStore,
    R: Reachable,
    Ra: Reassembler,
    const WIN: usize,
    const MTU: usize,
    const MAX_TX: usize,
    const MAX_STREAMS: usize,
    const MAX_PEERS: usize,
    const MAX_LOCAL: usize,
    const LOCAL_BYTES: usize,
>(
    endpoint: &SrsppEndpoint<
        '_,
        CfsError,
        MemPool,
        S,
        R,
        Ra,
        WIN,
        MTU,
        MAX_TX,
        MAX_STREAMS,
        MAX_PEERS,
    >,
    local_addr: Address,
    local_messages: &RefCell<Vec<LocalMessage<LOCAL_BYTES>, MAX_LOCAL>>,
    target: Address,
    message: &[u8],
) -> Result<(), SpaceCompError> {
    if target == local_addr {
        local_messages
            .borrow_mut()
            .push(LocalMessage::new(local_addr, message)?)
            .map_err(|_| SpaceCompError::QueueFull)?;
        return Ok(());
    }

    let mut tx = endpoint.sender(target).map_err(|e| match e {
        EndpointError::NoTxSlots => SpaceCompError::Plan("endpoint sender allocation failed"),
        _ => SpaceCompError::Plan("endpoint sender setup failed"),
    })?;
    tx.send(message).await?;
    tx.send_eos().await?;
    tx.flush().await?;
    drop(tx);
    Ok(())
}

/// Starts the first queued job when no other assignment is in progress.
pub(crate) async fn start_next<
    S: MessageStore,
    R: Reachable,
    Ra: Reassembler,
    const WIN: usize,
    const MTU: usize,
    const MAX_TX: usize,
    const MAX_STREAMS: usize,
    const MAX_PEERS: usize,
    const MAX_LOCAL: usize,
    const LOCAL_BYTES: usize,
    const MAX_PENDING: usize,
>(
    endpoint: &SrsppEndpoint<
        '_,
        CfsError,
        MemPool,
        S,
        R,
        Ra,
        WIN,
        MTU,
        MAX_TX,
        MAX_STREAMS,
        MAX_PEERS,
    >,
    buf: &mut [u8],
    shell: Shell,
    time_s: u32,
    local_point: Point,
    local_addr: Address,
    local_messages: &RefCell<Vec<LocalMessage<LOCAL_BYTES>, MAX_LOCAL>>,
    limits: PlanLimits,
    pending: &mut Deque<PendingJob, MAX_PENDING>,
    active: &mut Option<AssignmentState>,
) -> Result<(), SpaceCompError> {
    if active.is_some() {
        return Ok(());
    }

    while let Some(job) = pending.pop_front() {
        match start(
            endpoint,
            buf,
            shell,
            time_s,
            local_point,
            local_addr,
            job.result_addr,
            local_messages,
            limits,
            job.job_id,
            job.job,
        )
        .await
        {
            Ok(state) => {
                *active = Some(state);
                return Ok(());
            }
            Err(error) => {
                log!("SpaceCoMP assignment job={}: {}", job.job_id, error)?;
            }
        }
    }

    Ok(())
}

/// Plans a submitted job and assigns its Reducer.
pub(crate) async fn start<
    S: MessageStore,
    R: Reachable,
    Ra: Reassembler,
    const WIN: usize,
    const MTU: usize,
    const MAX_TX: usize,
    const MAX_STREAMS: usize,
    const MAX_PEERS: usize,
    const MAX_LOCAL: usize,
    const LOCAL_BYTES: usize,
>(
    endpoint: &SrsppEndpoint<
        '_,
        CfsError,
        MemPool,
        S,
        R,
        Ra,
        WIN,
        MTU,
        MAX_TX,
        MAX_STREAMS,
        MAX_PEERS,
    >,
    buf: &mut [u8],
    shell: Shell,
    time_s: u32,
    local_point: Point,
    local_addr: Address,
    result_addr: Address,
    local_messages: &RefCell<Vec<LocalMessage<LOCAL_BYTES>, MAX_LOCAL>>,
    limits: PlanLimits,
    job_id: u16,
    job: Job,
) -> Result<AssignmentState, SpaceCompError> {
    let geo_aoi = job.geo_aoi();
    let plan: Plan<MAX_SATELLITES> = job
        .plan(shell, local_point, time_s)
        .map_err(SpaceCompError::Plan)?;
    plan.validate_limits(local_point, limits)
        .map_err(SpaceCompError::Plan)?;
    log!(
        "SpaceCoMP plan job={} collectors={} mappers={} reducer=({}, {})",
        job_id,
        plan.collectors.len(),
        plan.mappers.len(),
        plan.reducer.orb,
        plan.reducer.sat
    )?;

    let m = encode_reducer_assignment(buf, job_id, result_addr, plan.mappers.len() as u8)?;
    send_message(
        endpoint,
        local_addr,
        local_messages,
        Address::Satellite(plan.reducer),
        m.as_bytes(),
    )
    .await?;

    Ok(AssignmentState {
        job_id,
        geo_aoi,
        plan,
        readiness: AssignmentReadiness::new(),
    })
}

async fn assign_mapper<
    S: MessageStore,
    R: Reachable,
    Ra: Reassembler,
    const WIN: usize,
    const MTU: usize,
    const MAX_TX: usize,
    const MAX_STREAMS: usize,
    const MAX_PEERS: usize,
    const MAX_LOCAL: usize,
    const LOCAL_BYTES: usize,
>(
    endpoint: &SrsppEndpoint<
        '_,
        CfsError,
        MemPool,
        S,
        R,
        Ra,
        WIN,
        MTU,
        MAX_TX,
        MAX_STREAMS,
        MAX_PEERS,
    >,
    buf: &mut [u8],
    local_addr: Address,
    local_messages: &RefCell<Vec<LocalMessage<LOCAL_BYTES>, MAX_LOCAL>>,
    state: &AssignmentState,
    mapper: usize,
) -> Result<(), SpaceCompError> {
    let point = state
        .plan
        .mappers
        .get(mapper)
        .copied()
        .ok_or(SpaceCompError::Plan("plan identifies an unknown mapper"))?;
    let collector_count = state
        .plan
        .assignment
        .iter()
        .filter(|assignment| **assignment == mapper)
        .count() as u8;
    let payload = AssignMapperPayload::builder()
        .reducer_addr(state.plan.reducer)
        .assignment_id(mapper as u8)
        .collector_count(collector_count)
        .build();
    let message = SpaceCompMessage::builder()
        .buffer(buf)
        .message_type(SpaceCompMessageType::AssignMapper)
        .job_id(state.job_id)
        .payload_len(size_of::<AssignMapperPayload>())
        .build()?;
    message.payload_mut().copy_from_slice(payload.as_bytes());
    send_message(
        endpoint,
        local_addr,
        local_messages,
        Address::Satellite(point),
        message.as_bytes(),
    )
    .await
}

async fn assign_collectors<
    S: MessageStore,
    R: Reachable,
    Ra: Reassembler,
    const WIN: usize,
    const MTU: usize,
    const MAX_TX: usize,
    const MAX_STREAMS: usize,
    const MAX_PEERS: usize,
    const MAX_LOCAL: usize,
    const LOCAL_BYTES: usize,
>(
    endpoint: &SrsppEndpoint<
        '_,
        CfsError,
        MemPool,
        S,
        R,
        Ra,
        WIN,
        MTU,
        MAX_TX,
        MAX_STREAMS,
        MAX_PEERS,
    >,
    buf: &mut [u8],
    local_addr: Address,
    local_messages: &RefCell<Vec<LocalMessage<LOCAL_BYTES>, MAX_LOCAL>>,
    state: &AssignmentState,
) -> Result<(), SpaceCompError> {
    for (index, point) in state.plan.collectors.iter().enumerate() {
        let payload = AssignCollectorPayload::builder()
            .mapper_addr(state.plan.mappers[state.plan.assignment[index]])
            .assignment_id(index as u8)
            .partition_id(index as u8)
            .partition_count(state.plan.collectors.len() as u8)
            .geo_aoi(state.geo_aoi)
            .build();
        let message = SpaceCompMessage::builder()
            .buffer(buf)
            .message_type(SpaceCompMessageType::AssignCollector)
            .job_id(state.job_id)
            .payload_len(size_of::<AssignCollectorPayload>())
            .build()?;
        message.payload_mut().copy_from_slice(payload.as_bytes());
        send_message(
            endpoint,
            local_addr,
            local_messages,
            Address::Satellite(*point),
            message.as_bytes(),
        )
        .await?;
    }
    Ok(())
}

/// Assigns the first Mapper after the Reducer confirms that it is ready.
/// Returns `true` if the plan contains no Mappers and assignment is complete.
pub async fn reducer_ready<
    S: MessageStore,
    R: Reachable,
    Ra: Reassembler,
    const WIN: usize,
    const MTU: usize,
    const MAX_TX: usize,
    const MAX_STREAMS: usize,
    const MAX_PEERS: usize,
    const MAX_LOCAL: usize,
    const LOCAL_BYTES: usize,
>(
    endpoint: &SrsppEndpoint<
        '_,
        CfsError,
        MemPool,
        S,
        R,
        Ra,
        WIN,
        MTU,
        MAX_TX,
        MAX_STREAMS,
        MAX_PEERS,
    >,
    buf: &mut [u8],
    local_addr: Address,
    source: Address,
    local_messages: &RefCell<Vec<LocalMessage<LOCAL_BYTES>, MAX_LOCAL>>,
    state: &mut AssignmentState,
    assignment_id: u8,
) -> Result<bool, SpaceCompError> {
    if !state
        .readiness
        .expect_reducer(
            source,
            assignment_id,
            Address::Satellite(state.plan.reducer),
        )
        .map_err(SpaceCompError::Plan)?
    {
        return Ok(false);
    }

    if state.plan.mappers.is_empty() {
        assign_collectors(endpoint, buf, local_addr, local_messages, state).await?;
        state.readiness.complete();
        return Ok(true);
    }

    assign_mapper(endpoint, buf, local_addr, local_messages, state, 0).await?;
    state.readiness.wait_for_mapper(0);
    Ok(false)
}

/// Assigns the next Mapper after the previous Mapper confirms that it is ready.
/// Returns `true` after every Mapper is ready and Collector assignments are sent.
pub async fn mapper_ready<
    S: MessageStore,
    R: Reachable,
    Ra: Reassembler,
    const WIN: usize,
    const MTU: usize,
    const MAX_TX: usize,
    const MAX_STREAMS: usize,
    const MAX_PEERS: usize,
    const MAX_LOCAL: usize,
    const LOCAL_BYTES: usize,
>(
    endpoint: &SrsppEndpoint<
        '_,
        CfsError,
        MemPool,
        S,
        R,
        Ra,
        WIN,
        MTU,
        MAX_TX,
        MAX_STREAMS,
        MAX_PEERS,
    >,
    buf: &mut [u8],
    local_addr: Address,
    source: Address,
    local_messages: &RefCell<Vec<LocalMessage<LOCAL_BYTES>, MAX_LOCAL>>,
    state: &mut AssignmentState,
    assignment_id: u8,
) -> Result<bool, SpaceCompError> {
    let mapper = state
        .readiness
        .expected_mapper()
        .map_err(SpaceCompError::Plan)?;
    let mapper_addr = state
        .plan
        .mappers
        .get(mapper)
        .copied()
        .map(Address::Satellite)
        .ok_or(SpaceCompError::Plan("plan identifies an unknown mapper"))?;
    if !state
        .readiness
        .expect_mapper(source, assignment_id, mapper_addr)
        .map_err(SpaceCompError::Plan)?
    {
        return Ok(false);
    }

    let next_mapper = mapper + 1;
    if next_mapper < state.plan.mappers.len() {
        assign_mapper(
            endpoint,
            buf,
            local_addr,
            local_messages,
            state,
            next_mapper,
        )
        .await?;
        state.readiness.wait_for_mapper(next_mapper);
        return Ok(false);
    }

    assign_collectors(endpoint, buf, local_addr, local_messages, state).await?;
    state.readiness.complete();
    Ok(true)
}
