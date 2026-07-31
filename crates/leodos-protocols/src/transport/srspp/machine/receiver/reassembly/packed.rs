use crate::network::spp::SequenceCount;
use crate::network::spp::SequenceFlag;

use super::super::super::assert_valid_window_size;
use super::super::DataOutcome;
use super::super::GapOutcome;
use super::super::Reassembler;
use super::super::ReceiverError;
use super::super::base::ReceiverBase;
use super::super::utils::Bitset;
use super::super::utils::BumpSlab;

/// Metadata for a single buffered out-of-order segment.
#[derive(Clone, Copy, Default)]
struct SlotMeta {
    /// Byte offset into the bump slab.
    offset: usize,
    /// Length of the stored payload in bytes.
    len: usize,
    /// SPP sequence flag for this segment.
    flags: SequenceFlag,
}

/// Reassembler that stores out-of-order payloads contiguously.
///
/// Use when segments are typically much smaller than the MTU:
/// out-of-order payloads are bump-allocated at their actual
/// size, so `BUF` can be much smaller than `WIN × MTU`.
///
/// OOO insert is O(1) (bump append). Delivery copies each
/// buffered segment into the reassembly buffer — O(MSG) total.
///
/// Static memory: `BUF` (reorder slab) + `REASM` (reassembly).
///
/// * `WIN` — receive window (number of indexed slots)
/// * `MAX_PAYLOAD` — maximum payload size of one packet
/// * `BUF` — bump slab capacity in bytes
/// * `REASM` — reassembly buffer size
pub struct PackedReassembler<
    const WIN: usize,
    const MAX_PAYLOAD: usize,
    const BUF: usize,
    const REASM: usize,
> {
    /// Sequence tracking state.
    base: ReceiverBase,
    /// Bitset tracking which window slots hold buffered segments.
    occupied: Bitset<WIN>,
    /// Per-slot metadata (offset, length, flags) for buffered segments.
    slot_meta: [SlotMeta; WIN],
    /// Append-only bump allocator storing out-of-order payloads.
    slab: BumpSlab<BUF>,
    /// Buffer for reassembling segmented messages.
    reassembly: [u8; REASM],
    /// Current write position in the reassembly buffer.
    reassembly_len: usize,
    /// Whether a multi-segment reassembly is in progress.
    reassembly_in_progress: bool,
    /// Length of a fully reassembled message, if one is ready.
    complete_message_len: Option<usize>,
}

impl<const WIN: usize, const MAX_PAYLOAD: usize, const BUF: usize, const REASM: usize> Reassembler
    for PackedReassembler<WIN, MAX_PAYLOAD, BUF, REASM>
{
    fn new() -> Self {
        const { assert_valid_window_size::<WIN>() };
        Self {
            base: ReceiverBase::new(),
            occupied: Bitset::new(),
            slot_meta: [SlotMeta::default(); WIN],
            slab: BumpSlab::new(),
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
        if payload.len() > MAX_PAYLOAD {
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
        let has_gap = self.occupied.any();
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

        let has_gap = self.occupied.any();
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
                has_gap: self.occupied.any(),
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

impl<const WIN: usize, const MAX_PAYLOAD: usize, const BUF: usize, const REASM: usize>
    PackedReassembler<WIN, MAX_PAYLOAD, BUF, REASM>
{
    /// Maximum forward distance accepted for out-of-order packets.
    const MAX_AHEAD: u16 = WIN as u16;

    /// Map a raw sequence number to a window slot index.
    fn slot_idx(seq: u16) -> usize {
        seq as usize % WIN
    }

    /// Store an out-of-order segment in the slab and record its metadata.
    fn store_ooo(&mut self, seq: u16, flags: SequenceFlag, payload: &[u8]) -> bool {
        let idx = Self::slot_idx(seq);
        if self.occupied.is_set(idx) {
            return true;
        }
        let allocation = self.slab.alloc(payload).or_else(|| {
            self.compact_slab();
            self.slab.alloc(payload)
        });
        let Some((offset, len)) = allocation else {
            return false;
        };
        self.slot_meta[idx] = SlotMeta { offset, len, flags };
        self.occupied.set(idx);
        true
    }

    /// Deliver consecutive buffered segments starting from the expected sequence.
    fn deliver_buffered(&mut self) -> Result<(), ReceiverError> {
        while self.complete_message_len.is_none() {
            let seq = self.base.expected_seq_raw();
            let idx = Self::slot_idx(seq);
            if !self.occupied.is_set(idx) {
                break;
            }

            let meta = self.slot_meta[idx];

            let mut temp = [0u8; REASM];
            let len = meta.len.min(REASM);
            temp[..len].copy_from_slice(self.slab.get(meta.offset, meta.len));
            self.deliver_packet(meta.flags, &temp[..len])?;
            self.occupied.clear(idx);
            self.base.advance();
        }
        self.compact_slab();
        Ok(())
    }

    /// Reclaim bytes belonging to payloads that have already been delivered.
    fn compact_slab(&mut self) {
        if !self.occupied.any() {
            self.slab.clear();
            return;
        }

        let mut ordered: [Option<usize>; WIN] = [None; WIN];
        let mut count = 0;
        for idx in 0..WIN {
            if !self.occupied.is_set(idx) {
                continue;
            }
            let offset = self.slot_meta[idx].offset;
            let mut insert_at = count;
            for (position, entry) in ordered.iter().enumerate().take(count) {
                if entry.is_some_and(|other| self.slot_meta[other].offset > offset) {
                    insert_at = position;
                    break;
                }
            }
            for position in (insert_at..count).rev() {
                ordered[position + 1] = ordered[position];
            }
            ordered[insert_at] = Some(idx);
            count += 1;
        }

        let mut write_offset = 0;
        for idx in ordered.into_iter().take(count).flatten() {
            let meta = self.slot_meta[idx];
            if meta.offset != write_offset {
                self.slab
                    .copy_within(meta.offset..meta.offset + meta.len, write_offset);
                self.slot_meta[idx].offset = write_offset;
            }
            write_offset += meta.len;
        }
        self.slab.truncate(write_offset);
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
