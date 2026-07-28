use zerocopy::{Immutable, IntoBytes};

use crate::buffer_pool::BufferPool;
use crate::network::isl::address::Address;
use crate::network::spp::SequenceCount;
use crate::network::spp::SequenceFlag;
use crate::network::{NetworkRead, NetworkWrite};
use crate::transport::srspp::machine::sender::SenderAction;
use crate::transport::srspp::machine::sender::SenderActions;
use crate::transport::srspp::machine::sender::SenderConfig;
use crate::transport::srspp::machine::sender::SenderError;
use crate::transport::srspp::machine::sender::SenderEvent;
use crate::transport::srspp::machine::sender::SenderMachine;
use crate::transport::srspp::packet::SrsppAckPacket;
use crate::transport::srspp::packet::SrsppDataPacket;
use crate::transport::srspp::packet::SrsppEosPacket;
use crate::transport::srspp::packet::SrsppPacket;
use crate::transport::srspp::packet::SrsppType;
use crate::transport::srspp::rto::RtoPolicy;
use std::collections::HashMap;
use tokio::time::Instant;

use super::SrsppError;
use super::sleep_until;
use super::ticks_to_duration;

/// Async srspp sender.
///
/// Sends messages reliably over the link, handling segmentation and retransmission.
/// Receives ACKs from the remote receiver.
pub struct SrsppSender<
    'pool,
    L: NetworkWrite + NetworkRead<Error = <L as NetworkWrite>::Error>,
    Rto: RtoPolicy,
    P: BufferPool + 'pool,
    const WIN: usize,
    const MTU: usize,
> {
    /// Network link for sending data and receiving ACKs.
    link: L,
    /// Policy for computing retransmission timeouts.
    rto_policy: Rto,
    /// Sender state machine.
    machine: SenderMachine<'pool, P, WIN, MTU>,
    /// Pending actions from the state machine.
    actions: SenderActions,
    /// Per-packet retransmission deadlines keyed by sequence number.
    retransmit_timers: HashMap<u16, Instant>,
    /// Tick rate used to convert RTO ticks to durations.
    ticks_per_sec: u32,
    /// Instant when this sender was created, used for elapsed time.
    start_time: Instant,
    /// Buffer for receiving ACK packets from the link.
    recv_buffer: P::Buf<'pool>,
    /// Buffer for building outgoing data packets.
    tx_buffer: P::Buf<'pool>,
    /// Identifies this connection at the receiver.
    connection_id: u8,
}

impl<
    'pool,
    L: NetworkWrite + NetworkRead<Error = <L as NetworkWrite>::Error>,
    Rto: RtoPolicy,
    P: BufferPool + 'pool,
    const WIN: usize,
    const MTU: usize,
> SrsppSender<'pool, L, Rto, P, WIN, MTU>
{
    /// Create a new sender.
    pub fn new(
        config: SenderConfig,
        link: L,
        rto_policy: Rto,
        ticks_per_sec: u32,
        pool: &'pool P,
        buf_size: usize,
    ) -> Result<Self, P::Error> {
        Self::new_with_connection_id(config, link, rto_policy, ticks_per_sec, pool, buf_size, 0)
    }

    /// Creates a sender with an explicit connection identifier.
    pub fn new_with_connection_id(
        config: SenderConfig,
        link: L,
        rto_policy: Rto,
        ticks_per_sec: u32,
        pool: &'pool P,
        buf_size: usize,
        connection_id: u8,
    ) -> Result<Self, P::Error> {
        Ok(Self {
            link,
            rto_policy,
            machine: SenderMachine::new(config, pool, buf_size)?,
            actions: SenderActions::new(),
            retransmit_timers: HashMap::new(),
            ticks_per_sec,
            start_time: Instant::now(),
            recv_buffer: pool.alloc_bytes(MTU)?,
            tx_buffer: pool.alloc_bytes(MTU)?,
            connection_id,
        })
    }

    /// Send a message.
    ///
    /// The message is segmented if necessary and queued for transmission.
    /// This returns when all packets have been transmitted (but not necessarily ACKed).
    ///
    /// For guaranteed delivery, call `flush()` after sending.
    pub async fn send(
        &mut self,
        target: Address,
        data: &(impl IntoBytes + Immutable + ?Sized),
    ) -> Result<(), SrsppError> {
        let data = data.as_bytes();
        let segment_capacity = self.machine.segment_capacity();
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

            loop {
                match self.machine.handle(
                    SenderEvent::SendSegment {
                        target,
                        data: &data[offset..offset + segment_len],
                        sequence_flag,
                    },
                    &mut self.actions,
                ) {
                    Ok(()) => break,
                    Err(SenderError::BufferFull | SenderError::WindowFull) => self.poll().await?,
                }
            }

            self.process_actions().await?;
            if end {
                break;
            }
            offset += segment_len;
        }

        Ok(())
    }

    /// Send an end-of-stream packet to `target`. Allocates a window
    /// slot for an EOS packet (own seq, no payload) and queues it
    /// for transmission. Returns when the EOS has been transmitted
    /// once (not necessarily ACKed). Call [`flush`] afterwards to
    /// wait for the ACK that confirms peer-side stream teardown.
    pub async fn send_eos(&mut self, target: Address) -> Result<(), SrsppError> {
        self.machine
            .handle(SenderEvent::SendEos { target }, &mut self.actions)?;
        self.process_actions().await?;
        Ok(())
    }

    /// Wait for all sent data to be acknowledged.
    pub async fn flush(&mut self) -> Result<(), SrsppError> {
        while !self.machine.is_idle() {
            self.poll().await?;
        }
        Ok(())
    }

    /// Poll for incoming ACKs and handle timeouts.
    ///
    /// Call this periodically if you want to process ACKs without blocking on flush.
    pub async fn poll(&mut self) -> Result<(), SrsppError> {
        let next_deadline = self.next_timer_deadline();

        tokio::select! {
            biased;

            result = self.link.read(&mut self.recv_buffer[..]) => {
                let len = result.map_err(|e| SrsppError::Network(e.to_string()))?;
                self.handle_incoming(&self.recv_buffer[..len].to_vec()).await?;
            }

            _ = sleep_until(next_deadline) => {
                self.handle_timeouts().await?;
            }
        }

        Ok(())
    }

    /// Check if all data has been acknowledged.
    pub fn is_idle(&self) -> bool {
        self.machine.is_idle()
    }

    /// Available buffer space in bytes.
    pub fn available_bytes(&self) -> usize {
        self.machine.available_bytes()
    }

    /// Executes pending actions: transmits packets and manages timers.
    async fn process_actions(&mut self) -> Result<(), SrsppError> {
        // Drain the action queue via pop_front. machine.handle() appends
        // actions and we own draining; without this the deque would
        // accumulate stale Transmit entries and process_actions would
        // re-walk them every poll cycle.
        while let Some(action) = self.actions.pop_front() {
            match action {
                SenderAction::Transmit { seq, .. } => {
                    let cfg = self.machine.config();
                    let source_address = cfg.source_address;
                    let apid = cfg.apid;
                    let function_code = cfg.function_code;

                    let packet_len = if let Some(info) = self.machine.get_payload(seq) {
                        if info.is_eos {
                            SrsppEosPacket::builder()
                                .buffer(&mut self.tx_buffer[..])
                                .source_address(source_address)
                                .connection_id(self.connection_id)
                                .target(info.target)
                                .apid(apid)
                                .function_code(function_code)
                                .sequence_count(seq)
                                .build()
                                .map_err(|e| SrsppError::PacketError(format!("{:?}", e)))?;
                            Some(core::mem::size_of::<SrsppEosPacket>())
                        } else {
                            let pkt = SrsppDataPacket::builder()
                                .buffer(&mut self.tx_buffer[..])
                                .source_address(source_address)
                                .connection_id(self.connection_id)
                                .target(info.target)
                                .apid(apid)
                                .function_code(function_code)
                                .sequence_count(seq)
                                .sequence_flag(info.flags)
                                .payload_len(info.payload.len())
                                .build()
                                .map_err(|e| SrsppError::PacketError(format!("{:?}", e)))?;
                            pkt.payload.copy_from_slice(info.payload);
                            Some(SrsppDataPacket::HEADER_SIZE + info.payload.len())
                        }
                    } else {
                        None
                    };

                    if let Some(len) = packet_len {
                        self.link
                            .write(&self.tx_buffer[..len])
                            .await
                            .map_err(|e| SrsppError::Network(e.to_string()))?;

                        self.machine.mark_transmitted(seq);

                        let now = Instant::now();
                        let elapsed = now.duration_since(self.start_time);
                        let now_secs = elapsed.as_secs() as u32;
                        let rto = self.rto_policy.rto_ticks(now_secs);
                        let deadline = now + ticks_to_duration(rto, self.ticks_per_sec);
                        self.retransmit_timers.insert(seq.value(), deadline);
                    }
                }
                SenderAction::StopTimer { seq } => {
                    self.retransmit_timers.remove(&seq.value());
                }
                SenderAction::PacketLost { seq } => {
                    return Err(SrsppError::DeliveryFailed {
                        sequence: seq.value(),
                    });
                }
                SenderAction::SpaceAvailable { .. } => {}
                SenderAction::MessageLost => {
                    eprintln!("srspp: Segmented message lost");
                }
            }
        }
        Ok(())
    }

    /// Parses an incoming packet and processes it if it is an ACK.
    async fn handle_incoming(&mut self, packet: &[u8]) -> Result<(), SrsppError> {
        let parsed =
            SrsppPacket::parse(packet).map_err(|e| SrsppError::PacketError(format!("{:?}", e)))?;
        let srspp_type = parsed
            .srspp_type()
            .map_err(|e| SrsppError::PacketError(format!("{:?}", e)))?;

        if srspp_type == SrsppType::Ack {
            let ack = SrsppAckPacket::parse(packet)
                .map_err(|e| SrsppError::PacketError(format!("{:?}", e)))?;
            if ack.srspp_header.connection_id() != self.connection_id {
                return Ok(());
            }

            self.machine.handle(
                SenderEvent::AckReceived {
                    cumulative_ack: ack.ack_payload.cumulative_ack(),
                    selective_bitmap: ack.ack_payload.selective_ack_bitmap(),
                },
                &mut self.actions,
            )?;

            self.process_actions().await?;
        }

        Ok(())
    }

    /// Retransmits packets whose retransmission timers have expired.
    async fn handle_timeouts(&mut self) -> Result<(), SrsppError> {
        let now = Instant::now();

        let expired: Vec<u16> = self
            .retransmit_timers
            .iter()
            .filter(|(_, deadline)| **deadline <= now)
            .map(|(seq, _)| *seq)
            .collect();

        for seq_val in expired {
            self.retransmit_timers.remove(&seq_val);
            self.machine.handle(
                SenderEvent::RetransmitTimeout {
                    seq: SequenceCount::from(seq_val),
                },
                &mut self.actions,
            )?;
            self.process_actions().await?;
        }

        Ok(())
    }

    /// Returns the earliest retransmission deadline, if any.
    fn next_timer_deadline(&self) -> Option<Instant> {
        self.retransmit_timers.values().min().copied()
    }
}
