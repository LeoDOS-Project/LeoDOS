//! Coordinator role — plans jobs and assigns roles.
//!
//! Moved from `apps/spacecomp/fsw/src/roles/coordinator.rs`.
//! Fully generic — only uses Job, Plan, and assignment payloads.

use core::cell::RefCell;
use core::mem::size_of;

use crate::job::Job;
use crate::packet::AssignCollectorPayload;
use crate::packet::AssignMapperPayload;
use crate::packet::AssignReducerPayload;
use crate::packet::SpaceCompMessage;
use crate::packet::SpaceCompMessageType;
use crate::plan::Plan;
use crate::readiness::AssignmentReadiness;
use crate::transport::LocalMessage;
use heapless::Vec;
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
use leodos_protocols::transport::srspp::machine::receiver::ReceiverBackend;
use zerocopy::IntoBytes;

use crate::SpaceCompError;

const MAX_SATELLITES: usize = 64;

/// Coordinator state retained while downstream roles become ready.
pub struct CoordinatorState {
    pub job_id: u16,
    geo_aoi: GeoAoi,
    plan: Plan<MAX_SATELLITES>,
    readiness: AssignmentReadiness<MAX_SATELLITES>,
}

pub async fn send_message<
    S: MessageStore,
    R: Reachable,
    Rb: ReceiverBackend,
    const WIN: usize,
    const MTU: usize,
    const MAX_TX: usize,
    const MAX_STREAMS: usize,
    const MAX_LOCAL: usize,
    const LOCAL_BYTES: usize,
>(
    endpoint: &SrsppEndpoint<'_, CfsError, MemPool, S, R, Rb, WIN, MTU, MAX_TX, MAX_STREAMS>,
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

/// Plans a submitted job and assigns its Reducer.
pub async fn start<
    S: MessageStore,
    R: Reachable,
    Rb: ReceiverBackend,
    const WIN: usize,
    const MTU: usize,
    const MAX_TX: usize,
    const MAX_STREAMS: usize,
    const MAX_LOCAL: usize,
    const LOCAL_BYTES: usize,
>(
    endpoint: &SrsppEndpoint<'_, CfsError, MemPool, S, R, Rb, WIN, MTU, MAX_TX, MAX_STREAMS>,
    buf: &mut [u8],
    shell: Shell,
    local_point: Point,
    local_addr: Address,
    result_addr: Address,
    local_messages: &RefCell<Vec<LocalMessage<LOCAL_BYTES>, MAX_LOCAL>>,
    job_id: u16,
    job: Job,
) -> Result<CoordinatorState, SpaceCompError> {
    let geo_aoi = job.geo_aoi();
    let plan: Plan<MAX_SATELLITES> = job.plan(shell, local_point).map_err(SpaceCompError::Plan)?;
    log!(
        "SpaceCoMP plan job={} collectors={} mappers={} reducer=({}, {})",
        job_id,
        plan.collectors.len(),
        plan.mappers.len(),
        plan.reducer.orb,
        plan.reducer.sat
    )?;

    let payload = AssignReducerPayload::builder()
        .ground_addr(result_addr)
        .assignment_id(0)
        .mapper_count(plan.mappers.len() as u8)
        .build();
    let m = SpaceCompMessage::builder()
        .buffer(buf)
        .message_type(SpaceCompMessageType::AssignReducer)
        .job_id(job_id)
        .payload_len(size_of::<AssignReducerPayload>())
        .build()?;
    m.payload_mut().copy_from_slice(payload.as_bytes());
    send_message(
        endpoint,
        local_addr,
        local_messages,
        Address::Satellite(plan.reducer),
        m.as_bytes(),
    )
    .await?;

    let readiness = AssignmentReadiness::new(
        Address::Satellite(plan.reducer),
        plan.mappers.iter().copied().map(Address::Satellite),
    )
    .map_err(SpaceCompError::Plan)?;

    Ok(CoordinatorState {
        job_id,
        geo_aoi,
        plan,
        readiness,
    })
}

/// Assigns Mappers after the Reducer confirms that it is ready.
pub async fn reducer_ready<
    S: MessageStore,
    R: Reachable,
    Rb: ReceiverBackend,
    const WIN: usize,
    const MTU: usize,
    const MAX_TX: usize,
    const MAX_STREAMS: usize,
    const MAX_LOCAL: usize,
    const LOCAL_BYTES: usize,
>(
    endpoint: &SrsppEndpoint<'_, CfsError, MemPool, S, R, Rb, WIN, MTU, MAX_TX, MAX_STREAMS>,
    buf: &mut [u8],
    local_addr: Address,
    source: Address,
    local_messages: &RefCell<Vec<LocalMessage<LOCAL_BYTES>, MAX_LOCAL>>,
    state: &mut CoordinatorState,
    assignment_id: u8,
) -> Result<(), SpaceCompError> {
    if !state
        .readiness
        .accept_reducer(source, assignment_id)
        .map_err(SpaceCompError::Plan)?
    {
        return Ok(());
    }

    for (j, pt) in state.plan.mappers.iter().enumerate() {
        let count = state.plan.assignment.iter().filter(|&&a| a == j).count() as u8;
        let payload = AssignMapperPayload::builder()
            .reducer_addr(state.plan.reducer)
            .assignment_id(j as u8)
            .collector_count(count)
            .build();
        let m = SpaceCompMessage::builder()
            .buffer(buf)
            .message_type(SpaceCompMessageType::AssignMapper)
            .job_id(state.job_id)
            .payload_len(size_of::<AssignMapperPayload>())
            .build()?;
        m.payload_mut().copy_from_slice(payload.as_bytes());
        send_message(
            endpoint,
            local_addr,
            local_messages,
            Address::Satellite(*pt),
            m.as_bytes(),
        )
        .await?;
    }

    state.readiness.mappers_assigned();
    Ok(())
}

/// Records one Mapper readiness reply and assigns Collectors once all Mappers
/// are ready. Returns `true` after the Collector assignments have been sent.
pub async fn mapper_ready<
    S: MessageStore,
    R: Reachable,
    Rb: ReceiverBackend,
    const WIN: usize,
    const MTU: usize,
    const MAX_TX: usize,
    const MAX_STREAMS: usize,
    const MAX_LOCAL: usize,
    const LOCAL_BYTES: usize,
>(
    endpoint: &SrsppEndpoint<'_, CfsError, MemPool, S, R, Rb, WIN, MTU, MAX_TX, MAX_STREAMS>,
    buf: &mut [u8],
    local_addr: Address,
    source: Address,
    local_messages: &RefCell<Vec<LocalMessage<LOCAL_BYTES>, MAX_LOCAL>>,
    state: &mut CoordinatorState,
    assignment_id: u8,
) -> Result<bool, SpaceCompError> {
    if !state
        .readiness
        .accept_mapper(source, assignment_id)
        .map_err(SpaceCompError::Plan)?
    {
        return Ok(false);
    }

    for (i, pt) in state.plan.collectors.iter().enumerate() {
        let payload = AssignCollectorPayload::builder()
            .mapper_addr(state.plan.mappers[state.plan.assignment[i]])
            .assignment_id(i as u8)
            .partition_id(i as u8)
            .geo_aoi(state.geo_aoi)
            .build();
        let m = SpaceCompMessage::builder()
            .buffer(buf)
            .message_type(SpaceCompMessageType::AssignCollector)
            .job_id(state.job_id)
            .payload_len(size_of::<AssignCollectorPayload>())
            .build()?;
        m.payload_mut().copy_from_slice(payload.as_bytes());
        send_message(
            endpoint,
            local_addr,
            local_messages,
            Address::Satellite(*pt),
            m.as_bytes(),
        )
        .await?;
    }

    state.readiness.collectors_assigned();
    Ok(true)
}
