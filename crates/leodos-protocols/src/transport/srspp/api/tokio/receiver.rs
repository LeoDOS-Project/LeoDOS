use crate::network::NetworkRead;
use crate::network::NetworkWrite;
use crate::network::isl::address::Address;
use crate::network::spp::Apid;
use crate::network::spp::SequenceCount;
use crate::transport::srspp::machine::receiver::AckState;
use crate::transport::srspp::machine::receiver::HandleResult;
use crate::transport::srspp::machine::receiver::ReceiverBackend;
use crate::transport::srspp::machine::receiver::ReceiverConfig;
use crate::transport::srspp::machine::receiver::ReceiverError;
use crate::transport::srspp::machine::receiver::TimerAction;
use crate::transport::srspp::packet::SrsppAckPacket;
use crate::transport::srspp::packet::SrsppDataPacket;
use crate::transport::srspp::packet::SrsppEosPacket;
use crate::transport::srspp::packet::SrsppPacket;
use crate::transport::srspp::packet::SrsppType;
use tokio::time::Instant;

use super::SrsppError;
use super::sleep_until;
use super::ticks_to_duration;

/// Distance, masked to the 14-bit SRSPP sequence space, that `seq` is
/// strictly past `target` going forward.
fn seq_strictly_past(seq: u16, target: u16) -> bool {
    let span: u16 = SequenceCount::MAX + 1;
    let half = span / 2;
    let delta = seq.wrapping_sub(target) & SequenceCount::MAX;
    delta > 0 && delta < half
}

/// Async srspp receiver.
///
/// Receives messages reliably over the link, handling reordering and reassembly.
/// Sends ACKs to the remote sender.
pub struct SrsppReceiver<
    L: NetworkWrite + NetworkRead<Error = <L as NetworkWrite>::Error>,
    R: ReceiverBackend,
    const MTU: usize,
> {
    /// Network link for receiving data and sending ACKs.
    link: L,
    /// Local address used as the source in outgoing ACKs.
    local_address: Address,
    /// APID used in outgoing ACK packets.
    apid: Apid,
    /// Function code used in outgoing ACK packets.
    function_code: u8,
    /// Receiver backend handling reordering and reassembly.
    machine: R,
    /// ACK and timer state.
    ack_state: AckState,
    /// Deadline for the delayed ACK timer.
    ack_timer: Option<Instant>,
    /// Deadline for the progress (inactivity) timer.
    progress_timer: Option<Instant>,
    /// Tick rate used to convert timer ticks to durations.
    ticks_per_sec: u32,
    /// Sequence number of the EOS packet observed at the protocol
    /// layer. `None` until an EOS arrives.
    eos_seq: Option<SequenceCount>,
    /// Whether the caller has already consumed the EOS event via recv.
    eos_observed: bool,
    /// Buffer for receiving data packets from the link.
    recv_buffer: [u8; MTU],
    /// Buffer for building outgoing ACK packets.
    ack_buffer: [u8; 32],
    /// Address of the sender accepted for this connection.
    sender_address: Option<Address>,
    /// Connection identifier copied from the first accepted packet.
    connection_id: Option<u8>,
}

impl<
    L: NetworkWrite + NetworkRead<Error = <L as NetworkWrite>::Error>,
    R: ReceiverBackend,
    const MTU: usize,
> SrsppReceiver<L, R, MTU>
{
    /// Create a new receiver for a specific remote sender.
    pub fn new(
        config: ReceiverConfig,
        remote_address: Address,
        link: L,
        ticks_per_sec: u32,
    ) -> Self {
        let ack_state = AckState::new(&config, remote_address);
        Self::new_inner(config, link, ticks_per_sec, ack_state, Some(remote_address))
    }

    /// Creates a receiver that binds to the sender of the first packet.
    pub fn accept_any_sender(config: ReceiverConfig, link: L, ticks_per_sec: u32) -> Self {
        let ack_state = AckState::unbound(&config);
        Self::new_inner(config, link, ticks_per_sec, ack_state, None)
    }

    fn new_inner(
        config: ReceiverConfig,
        link: L,
        ticks_per_sec: u32,
        ack_state: AckState,
        sender_address: Option<Address>,
    ) -> Self {
        let local_address = config.local_address;
        let apid = config.apid;
        let function_code = config.function_code;
        Self {
            link,
            local_address,
            apid,
            function_code,
            machine: R::new(),
            ack_state,
            ack_timer: None,
            progress_timer: None,
            ticks_per_sec,
            eos_seq: None,
            eos_observed: false,
            recv_buffer: [0u8; MTU],
            ack_buffer: [0u8; 32],
            sender_address,
            connection_id: None,
        }
    }

    /// Receive the next event from the stream.
    ///
    /// Returns:
    /// - `Ok(Some(n))` — a complete message of `n` payload bytes was
    ///   written into `buf`. `n` can be zero (an empty message is a
    ///   legitimate event because SRSPP frames its payloads — unlike
    ///   TCP, where the byte-stream has no concept of "empty
    ///   message").
    /// - `Ok(None)` — the peer's end-of-stream marker has been
    ///   observed at the protocol layer. After this, no further
    ///   events will arrive from this peer (subsequent `recv()` calls
    ///   will park forever unless the receiver is recreated).
    ///   Surfaced exactly once.
    /// - `Err(...)` — link or protocol error.
    ///
    /// `Ok(Some(0))` vs `Ok(None)` is the meaningful distinction the
    /// wire format makes: `SrsppType::Data` with empty payload is a
    /// 0-byte message; `SrsppType::Eos` is an end-of-stream marker.
    /// `recv()` preserves that distinction.
    pub async fn recv(&mut self, buf: &mut [u8]) -> Result<Option<usize>, SrsppError> {
        loop {
            if self.pending_eos_message() {
                self.discard_eos_message()?;
                self.eos_observed = true;
                return Ok(None);
            }

            if self.machine.has_message() {
                let Some((len, outcome)) = self.machine.consume_message(|message| {
                    let len = message.len().min(buf.len());
                    buf[..len].copy_from_slice(&message[..len]);
                    len
                })?
                else {
                    continue;
                };
                self.apply_consumption_outcome(outcome);
                return Ok(Some(len));
            }

            if !self.eos_observed && self.eos_reached() {
                self.eos_observed = true;
                return Ok(None);
            }

            self.poll().await?;
        }
    }

    /// True once the EOS sequence has been ACKed by the receiver state
    /// machine — i.e. expected_seq has advanced strictly past eos_seq.
    fn eos_reached(&self) -> bool {
        let Some(eos) = self.eos_seq else {
            return false;
        };
        seq_strictly_past(self.machine.expected_seq().value(), eos.value())
    }

    /// Try to receive a message without blocking.
    ///
    /// Returns `None` if no complete message is available.
    pub fn try_recv(&mut self, buf: &mut [u8]) -> Result<Option<usize>, SrsppError> {
        if !self.machine.has_message() || self.pending_eos_message() {
            return Ok(None);
        }
        let consumed = self
            .machine
            .consume_message(|message| {
                let len = message.len().min(buf.len());
                buf[..len].copy_from_slice(&message[..len]);
                len
            })
            .map_err(SrsppError::from)?;
        let Some((len, outcome)) = consumed else {
            return Ok(None);
        };
        self.apply_consumption_outcome(outcome);
        Ok(Some(len))
    }

    /// Wait for a complete message to become available.
    ///
    /// Returns a [`DeliveryToken`] that borrows `&mut self`,
    /// preventing further receives while the token is held.
    /// Call [`DeliveryToken::consume`] with a synchronous closure
    /// to read the message data without an intermediate copy.
    pub async fn wait_for_message(&mut self) -> Result<DeliveryToken<'_, L, R, MTU>, SrsppError> {
        loop {
            if let Some(len) = self.machine.message_len() {
                return Ok(DeliveryToken {
                    rx: self,
                    msg_len: len,
                });
            }
            self.poll().await?;
        }
    }

    /// Wait for a message and process it in-place with a closure.
    ///
    /// Equivalent to `wait_for_message().await?.consume(f)` but
    /// more concise when you don't need the [`DeliveryToken`]
    /// metadata.
    pub async fn recv_with<F, Ret>(&mut self, f: F) -> Result<Ret, SrsppError>
    where
        F: FnOnce(&[u8]) -> Ret,
    {
        let token = self.wait_for_message().await?;
        token.consume(f)
    }

    /// Poll for incoming data and handle timers.
    pub async fn poll(&mut self) -> Result<(), SrsppError> {
        tokio::select! {
            biased;

            result = self.link.read(&mut self.recv_buffer) => {
                let len = result.map_err(|e| SrsppError::Network(e.to_string()))?;
                self.handle_incoming(&self.recv_buffer[..len].to_vec()).await?;
            }

            _ = sleep_until(self.ack_timer) => {
                self.handle_ack_timeout().await?;
            }

            _ = sleep_until(self.progress_timer) => {
                self.handle_progress_timeout().await?;
            }
        }

        Ok(())
    }

    /// Parses an incoming packet and processes it if it is a data packet.
    async fn handle_incoming(&mut self, packet: &[u8]) -> Result<(), SrsppError> {
        let parsed =
            SrsppPacket::parse(packet).map_err(|e| SrsppError::PacketError(format!("{:?}", e)))?;
        let srspp_type = parsed
            .srspp_type()
            .map_err(|e| SrsppError::PacketError(format!("{:?}", e)))?;

        match srspp_type {
            SrsppType::Data => {
                let data = SrsppDataPacket::parse(packet)
                    .map_err(|e| SrsppError::PacketError(format!("{:?}", e)))?;
                let source_address = data.srspp_header.source_address();
                let connection_id = data.srspp_header.connection_id();
                if !self.accept_connection(source_address, connection_id) {
                    return Ok(());
                }

                let outcome = self.machine.handle_data(
                    data.primary.sequence_count(),
                    data.primary.sequence_flag(),
                    &data.payload,
                )?;

                let result = self.ack_state.on_data(
                    outcome,
                    self.machine.expected_seq(),
                    self.machine.recv_bitmap(),
                );
                self.apply_result(result).await?;
            }
            SrsppType::Eos => {
                // EOS arrives as an empty Unsegmented payload at the
                // EOS seq. Feed it through the same path so the seq is
                // ACKed; if expected_seq just advanced past the EOS,
                // drain the synthetic 0-byte message the machine
                // produces so recv() surfaces the EOS exclusively via
                // eos_reached and never as a 0-byte Data event.
                let eos = SrsppEosPacket::parse(packet)
                    .map_err(|e| SrsppError::PacketError(format!("{:?}", e)))?;
                let source_address = eos.srspp_header.source_address();
                let connection_id = eos.srspp_header.connection_id();
                if !self.accept_connection(source_address, connection_id) {
                    return Ok(());
                }

                let seq = eos.primary.sequence_count();
                if self.eos_seq.is_none() {
                    self.eos_seq = Some(seq);
                }

                let before = self.machine.expected_seq().value();
                let outcome = self
                    .machine
                    .handle_data(seq, eos.primary.sequence_flag(), &[])?;
                let after = self.machine.expected_seq().value();

                if let Some(eos_seq) = self.eos_seq {
                    let was_past = seq_strictly_past(before, eos_seq.value());
                    let now_past = seq_strictly_past(after, eos_seq.value());
                    if !was_past && now_past && self.machine.message_len() == Some(0) {
                        if let Some((_, outcome)) = self.machine.consume_message(|_| ())? {
                            self.apply_consumption_outcome(outcome);
                        }
                    }
                }

                let result = self.ack_state.on_data(
                    outcome,
                    self.machine.expected_seq(),
                    self.machine.recv_bitmap(),
                );
                self.apply_result(result).await?;
            }
            _ => {}
        }

        Ok(())
    }

    fn accept_connection(&mut self, source_address: Address, connection_id: u8) -> bool {
        if self
            .sender_address
            .is_some_and(|expected| expected != source_address)
            || self
                .connection_id
                .is_some_and(|expected| expected != connection_id)
        {
            return false;
        }

        if self.sender_address.is_none() {
            self.sender_address = Some(source_address);
            self.ack_state.bind_remote(source_address);
        }
        self.connection_id = Some(connection_id);
        true
    }

    /// Fires when the delayed ACK timer expires and sends an ACK.
    async fn handle_ack_timeout(&mut self) -> Result<(), SrsppError> {
        self.ack_timer = None;
        let result = self
            .ack_state
            .on_ack_timeout(self.machine.expected_seq(), self.machine.recv_bitmap());
        self.apply_result(result).await
    }

    /// Fires when the progress timer expires due to sender inactivity.
    async fn handle_progress_timeout(&mut self) -> Result<(), SrsppError> {
        self.progress_timer = None;
        let outcome = self.machine.skip_gap()?;
        let result = self.ack_state.on_gap_skip(outcome);
        self.apply_result(result).await
    }

    /// Sends ACK and updates timers based on a state machine result.
    async fn apply_result(&mut self, result: HandleResult) -> Result<(), SrsppError> {
        if let Some(ack) = result.ack {
            let ack = SrsppAckPacket::builder()
                .buffer(&mut self.ack_buffer)
                .source_address(self.local_address)
                .connection_id(self.connection_id.unwrap_or(0))
                .target(ack.destination)
                .apid(self.apid)
                .function_code(self.function_code)
                .cumulative_ack(ack.cumulative_ack)
                .sequence_count(SequenceCount::new())
                .selective_bitmap(ack.selective_bitmap)
                .build()
                .map_err(|e| SrsppError::PacketError(format!("{:?}", e)))?;

            self.link
                .write(zerocopy::IntoBytes::as_bytes(ack))
                .await
                .map_err(|e| SrsppError::Network(e.to_string()))?;
        }

        if let Some(action) = result.ack_timer {
            self.ack_timer = match action {
                TimerAction::Start { ticks } => {
                    Some(Instant::now() + ticks_to_duration(ticks, self.ticks_per_sec))
                }
                TimerAction::Stop => None,
            };
        }

        if let Some(action) = result.progress_timer {
            self.progress_timer = match action {
                TimerAction::Start { ticks } => {
                    Some(Instant::now() + ticks_to_duration(ticks, self.ticks_per_sec))
                }
                TimerAction::Stop => None,
            };
        }

        Ok(())
    }

    fn pending_eos_message(&self) -> bool {
        !self.eos_observed && self.machine.message_len() == Some(0) && self.eos_reached()
    }

    fn discard_eos_message(&mut self) -> Result<(), SrsppError> {
        if self.pending_eos_message() {
            if let Some((_, outcome)) = self.machine.consume_message(|_| ())? {
                self.apply_consumption_outcome(outcome);
            }
        }
        Ok(())
    }

    fn apply_consumption_outcome(
        &mut self,
        outcome: crate::transport::srspp::machine::receiver::DataOutcome,
    ) {
        if !outcome.has_gap {
            self.progress_timer = None;
        }
    }
}

/// Zero-copy delivery token returned by
/// [`SrsppReceiver::wait_for_message`].
///
/// Holds `&mut SrsppReceiver`, preventing any I/O while the
/// token is alive.  Call [`consume`](Self::consume) with a
/// synchronous closure to read the message and release the
/// token in one step.
pub struct DeliveryToken<
    'a,
    L: NetworkWrite + NetworkRead<Error = <L as NetworkWrite>::Error>,
    R: ReceiverBackend,
    const MTU: usize,
> {
    rx: &'a mut SrsppReceiver<L, R, MTU>,
    msg_len: usize,
}

impl<
    'a,
    L: NetworkWrite + NetworkRead<Error = <L as NetworkWrite>::Error>,
    R: ReceiverBackend,
    const MTU: usize,
> DeliveryToken<'a, L, R, MTU>
{
    /// Byte length of the pending message.
    pub fn len(&self) -> usize {
        self.msg_len
    }

    /// Pass the message data to `f`, consume the token, and
    /// return whatever `f` returns.
    pub fn consume<F, Ret>(self, f: F) -> Result<Ret, SrsppError>
    where
        F: FnOnce(&[u8]) -> Ret,
    {
        let (result, outcome) = self
            .rx
            .machine
            .consume_message(f)?
            .ok_or(SrsppError::ReceiverError(ReceiverError::ReassemblyError))?;
        self.rx.apply_consumption_outcome(outcome);
        Ok(result)
    }
}
