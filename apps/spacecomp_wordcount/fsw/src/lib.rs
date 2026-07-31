#![no_std]
#![deny(unsafe_code)]

use leodos_libcfs::cfe::es::pool::MemPool;
use leodos_libcfs::cfe::es::pool::MemPoolStorage;
use leodos_libcfs::log;
use leodos_protocols::network::spp::Apid;
use leodos_spacecomp::node::SpaceComp;
use leodos_spacecomp::transport::Rx;
use leodos_spacecomp::transport::Tx;
use leodos_spacecomp::CollectAssignment;
use leodos_spacecomp::SpaceCompConfig;
use leodos_spacecomp::SpaceCompError;
use leodos_spacecomp::SpaceCompNode;

use heapless::index_map::FnvIndexMap;
use zerocopy::network_endian::U32;
use zerocopy::FromBytes;
use zerocopy::Immutable;
use zerocopy::IntoBytes;
use zerocopy::KnownLayout;
use zerocopy::Unaligned;

mod bindings {
    #![allow(non_upper_case_globals)]
    #![allow(non_camel_case_types)]
    #![allow(non_snake_case)]
    #![allow(dead_code)]
    include!(concat!(env!("OUT_DIR"), "/config.rs"));
}

// ── Data ────────────────────────────────────────────────────

#[repr(C)]
#[derive(Debug, Clone, Copy, FromBytes, IntoBytes, Unaligned, KnownLayout, Immutable)]
struct WordCount {
    word: [u8; 16],
    count: U32,
}

impl WordCount {
    fn new(word: &[u8], count: u32) -> Self {
        let mut buf = [0u8; 16];
        let len = word.len().min(16);
        buf[..len].copy_from_slice(&word[..len]);
        Self {
            word: buf,
            count: U32::new(count),
        }
    }
}

const SAMPLE_TEXT: &[u8] = b"\
the quick brown fox jumps over the lazy dog \
the fox runs fast and the dog sleeps well \
a brown dog and a quick fox met in the park \
the lazy fox did not jump over the brown dog \
quick quick quick the fox is very quick \
the dog is not lazy the dog is resting \
over the hill and through the woods \
the brown fox and the brown dog are friends \
jump jump the fox can jump very high \
the quick dog chased the lazy fox home";

const NUM_SATS: u8 = bindings::SPACECOMP_WORDCOUNT_NUM_SATS as u8;
const MAX_CHUNK: usize = 256;
const MAX_RECORD_BATCH: usize = 500;
type WordCounts = FnvIndexMap<[u8; 16], u32, 64>;

fn add_word(counts: &mut WordCounts, word: &[u8]) -> Result<(), SpaceCompError> {
    let key = WordCount::new(word, 1).word;
    counts
        .entry(key)
        .and_modify(|count| *count += 1)
        .or_insert(1)
        .map_err(|_| SpaceCompError::QueueFull)?;
    Ok(())
}

fn partition_text(partition_id: u8, partition_count: u8) -> &'static [u8] {
    if partition_count == 0 || partition_id >= partition_count {
        return &[];
    }

    fn boundary(partition: usize, partition_count: usize) -> usize {
        if partition == 0 {
            return 0;
        }
        if partition == partition_count {
            return SAMPLE_TEXT.len();
        }

        let mut offset = partition * SAMPLE_TEXT.len() / partition_count;
        while offset < SAMPLE_TEXT.len() && SAMPLE_TEXT[offset] != b' ' {
            offset += 1;
        }
        offset
    }

    let partition_count = partition_count as usize;
    let start = boundary(partition_id as usize, partition_count);
    let end = boundary(partition_id as usize + 1, partition_count);
    &SAMPLE_TEXT[start..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partitions_cover_the_sample_without_overlap() {
        for partition_count in 1..=NUM_SATS {
            let mut offset = 0;
            for partition_id in 0..partition_count {
                let partition = partition_text(partition_id, partition_count);
                assert_eq!(partition, &SAMPLE_TEXT[offset..offset + partition.len()]);
                offset += partition.len();
            }
            assert_eq!(offset, SAMPLE_TEXT.len());
        }
    }

    #[test]
    fn internal_partition_boundaries_are_spaces() {
        for partition_id in 1..NUM_SATS {
            let partition = partition_text(partition_id, NUM_SATS);
            assert_eq!(partition.first(), Some(&b' '));
        }
    }
}

// ── SpaceComp implementation ─────────────────────────────────

struct WordCount2;

impl SpaceComp for WordCount2 {
    async fn collect(
        &self,
        assignment: CollectAssignment,
        mut tx: impl Tx,
    ) -> Result<(), SpaceCompError> {
        let partition = partition_text(assignment.partition_id(), assignment.partition_count());
        let mut chunks = 0usize;
        for chunk in partition.chunks(MAX_CHUNK) {
            tx.send(chunk).await?;
            chunks += 1;
        }
        log!(
            "WordCount collect partition={} bytes={} chunks={}",
            assignment.partition_id(),
            partition.len(),
            chunks
        )?;
        Ok(())
    }

    async fn map(&self, mut rx: impl Rx, mut tx: impl Tx) -> Result<(), SpaceCompError> {
        let mut counts = WordCounts::new();
        let mut recv_buf = [0u8; 512];
        let mut pending_word = [0u8; 16];
        let mut pending_len = 0usize;
        let mut word_too_long = false;
        let mut words = 0usize;
        let mut bytes = 0usize;
        while let Some(item) = rx.recv(&mut recv_buf).await {
            let len = item?;
            bytes += len;
            for &byte in &recv_buf[..len] {
                if byte.is_ascii_whitespace() {
                    if pending_len != 0 && !word_too_long {
                        add_word(&mut counts, &pending_word[..pending_len])?;
                        words += 1;
                    }
                    pending_len = 0;
                    word_too_long = false;
                } else if pending_len < pending_word.len() {
                    pending_word[pending_len] = byte;
                    pending_len += 1;
                } else {
                    word_too_long = true;
                }
            }
        }
        if pending_len != 0 && !word_too_long {
            add_word(&mut counts, &pending_word[..pending_len])?;
            words += 1;
        }
        let mut output_buf = [0u8; MAX_RECORD_BATCH];
        let mut writer = tx.batched::<WordCount>(&mut output_buf);
        for (word, &count) in counts.iter() {
            writer.write(&WordCount::new(word, count)).await?;
        }
        writer.flush().await?;
        log!(
            "WordCount map bytes={} words={} unique_words={}",
            bytes,
            words,
            counts.len()
        )?;
        Ok(())
    }

    async fn reduce(&self, mut rx: impl Rx, mut tx: impl Tx) -> Result<(), SpaceCompError> {
        let mut counts: FnvIndexMap<[u8; 16], u32, 64> = FnvIndexMap::new();
        let mut recv_buf = [0u8; 512];

        while let Some(item) = rx.recv(&mut recv_buf).await {
            let len = item?;
            let rec_size = core::mem::size_of::<WordCount>();
            for wc_bytes in recv_buf[..len].chunks_exact(rec_size) {
                let Ok(wc) = WordCount::read_from_bytes(wc_bytes) else {
                    continue;
                };
                counts
                    .entry(wc.word)
                    .and_modify(|c| *c += wc.count.get())
                    .or_insert_with(|| wc.count.get())
                    .ok();
            }
        }

        let mut writer = tx.batched::<WordCount>(&mut recv_buf);
        for (word, &count) in counts.iter() {
            writer.write(&WordCount::new(word, count)).await?;
        }
        writer.flush().await?;
        log!("WordCount reduce unique_words={}", counts.len())?;
        Ok(())
    }
}

/// Backing memory for the wordcount SpaceCompNode's SRSPP pool.
/// SpaceCompNode::start preallocates four 4096-byte sender slots.
const POOL_BYTES: usize = 4 * 4096 + 4096;
static POOL_STORAGE: MemPoolStorage<POOL_BYTES> = MemPoolStorage::new();

#[allow(unsafe_code)]
#[unsafe(no_mangle)]
pub extern "C" fn SCWC_AppMain() {
    run_app()
}

fn run_app() -> ! {
    let pool = POOL_STORAGE
        .take()
        .and_then(|buf| MemPool::new(buf, false))
        .expect("SPACECOMP_WORDCOUNT: pool init failed");

    SpaceCompNode::builder()
        .app_fn(|| Ok(WordCount2))
        .config(
            SpaceCompConfig::builder()
                .num_orbits(bindings::SPACECOMP_WORDCOUNT_NUM_ORBITS as u8)
                .num_sats(NUM_SATS)
                .altitude_m(bindings::SPACECOMP_WORDCOUNT_ALTITUDE_M as f32)
                .inclination_deg(bindings::SPACECOMP_WORDCOUNT_INCLINATION_DEG as f32)
                .phasing(bindings::SPACECOMP_WORDCOUNT_PHASING as f32)
                .initial_raan_deg(bindings::SPACECOMP_WORDCOUNT_INITIAL_RAAN_DEG as f32)
                .reference_time_s(bindings::SPACECOMP_WORDCOUNT_REFERENCE_TIME_S)
                .apid(Apid::new(bindings::SPACECOMP_WORDCOUNT_APID as u16).unwrap())
                .rto_ms(1000)
                .router_send_topic(bindings::ROUTER_SEND_TOPICID as u16)
                .router_recv_topic(bindings::ROUTER_RECV_TOPICID as u16)
                .build(),
        )
        .pool(pool)
        .store(leodos_protocols::transport::srspp::dtn::NoStore)
        .reachable(leodos_protocols::transport::srspp::dtn::AlwaysReachable)
        .build()
        .start();
}

#[cfg(not(test))]
#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    leodos_libcfs::cfe::es::app::default_panic_handler(info)
}
