//! Coordinator role — plans jobs and assigns roles.
//!
//! Moved from `apps/spacecomp/fsw/src/roles/coordinator.rs`.
//! Fully generic — only uses Job, Plan, and assignment payloads.

use core::mem::size_of;

use crate::job::Job;
use crate::packet::AssignCollectorPayload;
use crate::packet::AssignMapperPayload;
use crate::packet::AssignReducerPayload;
use crate::packet::Channel;
use crate::packet::OpCode;
use crate::packet::SpaceCompMessage;
use crate::plan::Plan;
use crate::plan::ReducerPlacement;
use crate::transport::LocalMessage;
use heapless::Vec;
use leodos_libcfs::cfe::es::pool::MemPool;
use leodos_libcfs::error::CfsError;
use leodos_libcfs::log;
use leodos_protocols::network::isl::address::Address;
use leodos_protocols::network::isl::shell::Shell;
use leodos_protocols::network::isl::torus::Point;
use leodos_protocols::transport::srspp::api::cfs::{EndpointError, SrsppEndpoint};
use leodos_protocols::transport::srspp::dtn::MessageStore;
use leodos_protocols::transport::srspp::dtn::Reachable;
use leodos_protocols::transport::srspp::machine::receiver::ReceiverBackend;
use zerocopy::IntoBytes;

use crate::SpaceCompError;

const MAX_SATELLITES: usize = 64;

async fn send_assignment<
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
    local_messages: &mut Vec<LocalMessage<LOCAL_BYTES>, MAX_LOCAL>,
    target: Address,
    message: &[u8],
) -> Result<(), SpaceCompError> {
    if target == local_addr {
        local_messages
            .push(LocalMessage::new(local_addr, message)?)
            .map_err(|_| SpaceCompError::QueueFull)?;
        return Ok(());
    }

    let mut tx = endpoint.sender(target).map_err(|e| match e {
        EndpointError::TargetBound(_) => SpaceCompError::Plan("target sender already bound"),
        EndpointError::NoTxSlots => SpaceCompError::Plan("endpoint sender allocation failed"),
        _ => SpaceCompError::Plan("endpoint sender setup failed"),
    })?;
    tx.send(message).await?;
    tx.send_eos().await?;
    tx.flush().await?;
    drop(tx);
    Ok(())
}

/// Runs the coordinator role for a submitted job.
pub async fn run<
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
    local_messages: &mut Vec<LocalMessage<LOCAL_BYTES>, MAX_LOCAL>,
    job_id: u16,
    job: Job,
) -> Result<(), SpaceCompError> {
    let plan: Plan<MAX_SATELLITES> = job
        .plan(shell, ReducerPlacement::CenterOfAoi, local_point)
        .map_err(SpaceCompError::Plan)?;
    log!(
        "SpaceCoMP plan job={} collectors={} mappers={} reducer=({}, {})",
        job_id,
        plan.collectors.len(),
        plan.mappers.len(),
        plan.reducer.orb,
        plan.reducer.sat
    )?;

    let payload = AssignReducerPayload::builder()
        .los_addr(local_point)
        .mapper_count(plan.mappers.len() as u8)
        .build();
    let m = SpaceCompMessage::builder()
        .buffer(buf)
        .op_code(OpCode::AssignReducer)
        .channel(Channel::Control)
        .job_id(job_id)
        .payload_len(size_of::<AssignReducerPayload>())
        .build()?;
    m.payload_mut().copy_from_slice(payload.as_bytes());
    send_assignment(
        endpoint,
        local_addr,
        local_messages,
        Address::Satellite(plan.reducer),
        m.as_bytes(),
    )
    .await?;

    for (j, pt) in plan.mappers.iter().enumerate() {
        let count = plan.assignment.iter().filter(|&&a| a == j).count() as u8;
        let payload = AssignMapperPayload::builder()
            .reducer_addr(plan.reducer)
            .collector_count(count)
            .build();
        let m = SpaceCompMessage::builder()
            .buffer(buf)
            .op_code(OpCode::AssignMapper)
            .channel(Channel::Control)
            .job_id(job_id)
            .payload_len(size_of::<AssignMapperPayload>())
            .build()?;
        m.payload_mut().copy_from_slice(payload.as_bytes());
        send_assignment(
            endpoint,
            local_addr,
            local_messages,
            Address::Satellite(*pt),
            m.as_bytes(),
        )
        .await?;
    }

    for (i, pt) in plan.collectors.iter().enumerate() {
        let payload = AssignCollectorPayload::builder()
            .mapper_addr(plan.mappers[plan.assignment[i]])
            .partition_id(i as u8)
            .build();
        let m = SpaceCompMessage::builder()
            .buffer(buf)
            .op_code(OpCode::AssignCollector)
            .channel(Channel::Control)
            .job_id(job_id)
            .payload_len(size_of::<AssignCollectorPayload>())
            .build()?;
        m.payload_mut().copy_from_slice(payload.as_bytes());
        send_assignment(
            endpoint,
            local_addr,
            local_messages,
            Address::Satellite(*pt),
            m.as_bytes(),
        )
        .await?;
    }

    Ok(())
}
