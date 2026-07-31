use crate::network::spp::SequenceCount;
use crate::network::spp::SequenceFlag;
use heapless::Vec;

use super::super::super::assert_valid_window_size;
use super::super::DataOutcome;
use super::super::GapOutcome;
use super::super::Reassembler;
use super::super::ReceiverError;
use super::super::base::ReceiverBase;
use super::super::utils::SlotMap;

/// Fastest reassembler — O(1) insert and O(1) delivery.
///
/// Use when CPU budget is tight and you can afford the extra
/// memory: both buffering an out-of-order segment and delivering
/// a run of consecutive segments are constant-time per packet.
///
/// Stores out-of-order segments in `SLOTS` fixed MTU-sized slots.
/// Each slot reserves a full MTU even for shorter payloads.
///
/// Static memory: `SLOTS × MTU` (reorder) + `REASM` (reassembly).
///
/// * `WIN` — receive window
/// * `MTU` — maximum segment payload size
/// * `REASM` — reassembly buffer size
/// * `SLOTS` — number of out-of-order packet slots
pub struct FastReassembler<
    const WIN: usize,
    const MTU: usize,
    const REASM: usize,
    const SLOTS: usize,
> {
    /// Sequence tracking state.
    base: ReceiverBase,
    /// Maps sequence positions in the receive window to storage slots.
    slot_for_sequence: [Option<usize>; WIN],
    /// Slots available for newly received out-of-order packets.
    free_slots: Vec<usize, SLOTS>,
    /// Fixed-size slot storage for out-of-order payloads.
    slots: SlotMap<SLOTS, MTU>,
    /// Per-slot sequence flags for buffered segments.
    flags: [SequenceFlag; SLOTS],
    /// Buffer for reassembling segmented messages.
    reassembly: [u8; REASM],
    /// Current write position in the reassembly buffer.
    reassembly_len: usize,
    /// Whether a multi-segment reassembly is in progress.
    reassembly_in_progress: bool,
    /// Length of a fully reassembled message, if one is ready.
    complete_message_len: Option<usize>,
}

impl<const WIN: usize, const MTU: usize, const REASM: usize, const SLOTS: usize> Reassembler
    for FastReassembler<WIN, MTU, REASM, SLOTS>
{
    fn new() -> Self {
        const { assert_valid_window_size::<WIN>() };
        const {
            assert!(
                SLOTS <= WIN,
                "FastReassembler cannot use more slots than its receive window"
            )
        };
        let mut free_slots = Vec::new();
        for slot in (0..SLOTS).rev() {
            let _ = free_slots.push(slot);
        }
        Self {
            base: ReceiverBase::new(),
            slot_for_sequence: [None; WIN],
            free_slots,
            slots: SlotMap::new(),
            flags: [SequenceFlag::default(); SLOTS],
            reassembly: [0u8; REASM],
            reassembly_len: 0,
            reassembly_in_progress: false,
            complete_message_len: None,
        }
    }

    fn handle_data(
        &mut self,
        seq: SequenceCount,
        flags: SequenceFlag,
        payload: &[u8],
    ) -> Result<DataOutcome, ReceiverError> {
        if payload.len() > MTU {
            return Err(ReceiverError::PacketTooLarge);
        }
        let distance = self.base.distance(seq);
        let seq_before = self.base.expected_seq_raw();

        if distance == 0 {
            if self.complete_message_len.is_none() {
                self.deliver_packet(flags, payload)?;
                self.base.advance();
                self.deliver_buffered()?;
            } else if self.store_ooo(seq.value(), flags, payload) {
                self.base.record_buffered(distance);
            }
        } else if distance < Self::MAX_AHEAD {
            if !self.base.is_buffered(distance) && self.store_ooo(seq.value(), flags, payload) {
                self.base.record_buffered(distance);
            }
        }

        let progressed = self.base.expected_seq_raw() != seq_before;
        let has_gap = self.has_buffered();
        Ok(DataOutcome {
            progressed,
            has_gap,
        })
    }

    fn skip_gap(&mut self) -> Result<GapOutcome, ReceiverError> {
        if self.complete_message_len.is_some() {
            return Ok(GapOutcome { has_gap: true });
        }
        if self.reassembly_in_progress {
            self.reassembly_len = 0;
            self.reassembly_in_progress = false;
        }

        self.base.advance();
        self.deliver_buffered()?;

        let has_gap = self.has_buffered();
        Ok(GapOutcome { has_gap })
    }

    fn reassembly_data(&self, len: usize) -> &[u8] {
        &self.reassembly[..len]
    }

    fn has_message(&self) -> bool {
        self.complete_message_len.is_some()
    }

    fn message_len(&self) -> Option<usize> {
        self.complete_message_len
    }

    fn consume_message<Ret>(
        &mut self,
        f: impl FnOnce(&[u8]) -> Ret,
    ) -> Result<Option<(Ret, DataOutcome)>, ReceiverError> {
        let Some(len) = self.complete_message_len.take() else {
            return Ok(None);
        };
        let result = f(&self.reassembly[..len]);
        let seq_before = self.base.expected_seq_raw();
        self.deliver_buffered()?;
        Ok(Some((
            result,
            DataOutcome {
                progressed: self.base.expected_seq_raw() != seq_before,
                has_gap: self.has_buffered(),
            },
        )))
    }

    fn expected_seq(&self) -> SequenceCount {
        self.base.expected_seq()
    }

    fn recv_bitmap(&self) -> u16 {
        self.base.recv_bitmap()
    }
}

impl<const WIN: usize, const MTU: usize, const REASM: usize, const SLOTS: usize>
    FastReassembler<WIN, MTU, REASM, SLOTS>
{
    /// Maximum forward distance accepted for out-of-order packets.
    const MAX_AHEAD: u16 = WIN as u16;

    /// Map a raw sequence number to its logical position in the receive window.
    fn sequence_idx(seq: u16) -> usize {
        seq as usize % WIN
    }

    /// Store an out-of-order segment into a fixed slot.
    fn store_ooo(&mut self, seq: u16, flags: SequenceFlag, payload: &[u8]) -> bool {
        let sequence_idx = Self::sequence_idx(seq);
        if self.slot_for_sequence[sequence_idx].is_some() {
            return true;
        }
        let Some(slot) = self.free_slots.pop() else {
            return false;
        };
        self.slots.write(slot, payload);
        self.flags[slot] = flags;
        self.slot_for_sequence[sequence_idx] = Some(slot);
        true
    }

    /// Deliver consecutive buffered segments starting from the expected sequence.
    fn deliver_buffered(&mut self) -> Result<(), ReceiverError> {
        let mut temp = [0u8; MTU];
        while self.complete_message_len.is_none() {
            let seq = self.base.expected_seq_raw();
            let sequence_idx = Self::sequence_idx(seq);
            let Some(slot) = self.slot_for_sequence[sequence_idx] else {
                break;
            };

            let flags = self.flags[slot];
            let len = self.slots.read(slot, &mut temp);
            self.deliver_packet(flags, &temp[..len])?;
            self.slot_for_sequence[sequence_idx] = None;
            let _ = self.free_slots.push(slot);
            self.base.advance();
        }
        Ok(())
    }

    fn has_buffered(&self) -> bool {
        self.free_slots.len() < SLOTS
    }

    /// Append or complete a packet into the reassembly buffer based on its flags.
    fn deliver_packet(&mut self, flags: SequenceFlag, payload: &[u8]) -> Result<(), ReceiverError> {
        match flags {
            SequenceFlag::Unsegmented => {
                if payload.len() > REASM {
                    return Err(ReceiverError::MessageTooLarge);
                }
                self.reassembly[..payload.len()].copy_from_slice(payload);
                self.complete_message_len = Some(payload.len());
                self.reassembly_in_progress = false;
            }
            SequenceFlag::First => {
                if payload.len() > REASM {
                    return Err(ReceiverError::MessageTooLarge);
                }
                self.reassembly[..payload.len()].copy_from_slice(payload);
                self.reassembly_len = payload.len();
                self.reassembly_in_progress = true;
                self.complete_message_len = None;
            }
            SequenceFlag::Continuation | SequenceFlag::Last => {
                if !self.reassembly_in_progress {
                    return Err(ReceiverError::ReassemblyError);
                }
                let new_len = self.reassembly_len + payload.len();
                if new_len > REASM {
                    return Err(ReceiverError::MessageTooLarge);
                }
                self.reassembly[self.reassembly_len..new_len].copy_from_slice(payload);
                self.reassembly_len = new_len;

                if flags == SequenceFlag::Last {
                    self.complete_message_len = Some(self.reassembly_len);
                    self.reassembly_in_progress = false;
                }
            }
        }
        Ok(())
    }
}
