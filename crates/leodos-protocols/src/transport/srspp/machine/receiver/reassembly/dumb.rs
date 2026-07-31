use crate::network::spp::SequenceCount;
use crate::network::spp::SequenceFlag;

use super::super::DataOutcome;
use super::super::GapOutcome;
use super::super::Reassembler;
use super::super::ReceiverError;
use super::super::base::ReceiverBase;

/// Reassembles packets received in order without retaining later packets.
///
/// * `MAX_PAYLOAD` — maximum payload size of one packet
/// * `REASM` — reassembly buffer size
pub struct DumbReassembler<const MAX_PAYLOAD: usize, const REASM: usize> {
    base: ReceiverBase,
    reassembly: [u8; REASM],
    reassembly_len: usize,
    reassembly_in_progress: bool,
    complete_message_len: Option<usize>,
    gap_seen: bool,
}

impl<const MAX_PAYLOAD: usize, const REASM: usize> Reassembler
    for DumbReassembler<MAX_PAYLOAD, REASM>
{
    fn new() -> Self {
        Self {
            base: ReceiverBase::new(),
            reassembly: [0u8; REASM],
            reassembly_len: 0,
            reassembly_in_progress: false,
            complete_message_len: None,
            gap_seen: false,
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

        let progressed = if self.base.distance(seq) == 0 && self.complete_message_len.is_none() {
            self.deliver_packet(flags, payload)?;
            self.base.advance();
            self.gap_seen = false;
            true
        } else {
            if self.base.distance(seq) > 0 && self.base.distance(seq) < SequenceCount::HALF_RANGE {
                self.gap_seen = true;
            }
            false
        };

        Ok(DataOutcome {
            progressed,
            has_gap: self.gap_seen,
        })
    }

    fn skip_gap(&mut self) -> Result<GapOutcome, ReceiverError> {
        if self.complete_message_len.is_some() {
            return Ok(GapOutcome {
                has_gap: self.gap_seen,
            });
        }
        if self.reassembly_in_progress {
            self.reassembly_len = 0;
            self.reassembly_in_progress = false;
        }
        if self.gap_seen {
            self.base.advance();
            self.gap_seen = false;
        }
        Ok(GapOutcome { has_gap: false })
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
        Ok(Some((
            result,
            DataOutcome {
                progressed: false,
                has_gap: self.gap_seen,
            },
        )))
    }

    fn expected_seq(&self) -> SequenceCount {
        self.base.expected_seq()
    }

    fn recv_bitmap(&self) -> u16 {
        0
    }
}

impl<const MAX_PAYLOAD: usize, const REASM: usize> DumbReassembler<MAX_PAYLOAD, REASM> {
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
