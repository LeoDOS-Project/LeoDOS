#![cfg(feature = "cfs")]

use futures::executor::block_on;
use heapless::Vec as FixedVec;
use leodos_protocols::network::isl::address::Address;
use leodos_protocols::network::spp::Apid;
use leodos_spacecomp::packet::{
    AssignCollectorPayload, AssignMapperPayload, AssignReducerPayload, BuildError, ParseError,
    SpaceCompHeader, SpaceCompMessage, SpaceCompMessageType,
};
use leodos_spacecomp::transport::{LocalMessage, LocalSpaceCompTx, QueueRx, QueuedChunk, Rx, Tx};
use leodos_spacecomp::{SpaceCompConfig, SpaceCompError};
use zerocopy::{FromBytes, Immutable, IntoBytes, KnownLayout};

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, FromBytes, IntoBytes, KnownLayout, Immutable)]
struct Pair {
    left: u8,
    right: u8,
}

#[test]
fn message_builder_rejects_short_buffer() {
    let mut buf = [0u8; SpaceCompMessage::HEADER_SIZE - 1];
    let err = match SpaceCompMessage::builder()
        .buffer(&mut buf)
        .message_type(SpaceCompMessageType::CollectData)
        .job_id(1)
        .payload_len(0)
        .build()
    {
        Err(err) => err,
        Ok(_) => panic!("short buffer unexpectedly built a message"),
    };

    assert_eq!(err, BuildError::BufferTooSmall);
    assert_eq!(err.as_str(), "buffer too small");
}

#[test]
fn message_type_and_payload_errors_are_reported() {
    let invalid_type = [0xff, 0x00, 0x12, 0x34];
    let msg = SpaceCompMessage::parse(&invalid_type).unwrap();
    assert_eq!(msg.message_type(), Err(ParseError::InvalidMessageType));

    let err = msg
        .parse_payload::<AssignMapperPayload>(ParseError::AssignMapper)
        .unwrap_err();
    assert_eq!(err, ParseError::AssignMapper);
    assert_eq!(err.as_str(), "invalid mapper assignment");

    assert!(SpaceCompMessage::parse(&invalid_type[..3]).is_err());
}

#[test]
fn assignment_payload_accessors_decode_addresses() {
    let collector = AssignCollectorPayload::builder()
        .mapper_addr(Address::satellite(2, 3))
        .assignment_id(5)
        .partition_id(9)
        .build();
    assert_eq!(collector.mapper_addr(), Address::satellite(2, 3));
    assert_eq!(collector.assignment_id(), 5);
    assert_eq!(collector.partition_id(), 9);

    let mapper = AssignMapperPayload::builder()
        .reducer_addr(Address::ground(1))
        .assignment_id(6)
        .collector_count(4)
        .build();
    assert_eq!(mapper.reducer_addr(), Address::ground(1));
    assert_eq!(mapper.assignment_id(), 6);
    assert_eq!(mapper.collector_count(), 4);

    let reducer = AssignReducerPayload::builder()
        .ground_addr(Address::ground(7))
        .assignment_id(0)
        .mapper_count(2)
        .build();
    assert_eq!(reducer.ground_addr(), Address::ground(7));
    assert_eq!(reducer.assignment_id(), 0);
    assert_eq!(reducer.mapper_count(), 2);
}

#[test]
fn header_setters_and_completion_types_cover_edge_cases() {
    let mut header = SpaceCompHeader::new(SpaceCompMessageType::CollectData, 5);
    assert_eq!(header.message_type(), Ok(SpaceCompMessageType::CollectData));
    assert_eq!(header.reserved(), 0);
    assert_eq!(header.job_id(), 5);

    header.set_message_type(SpaceCompMessageType::JobResult);
    header.set_job_id(99);
    assert_eq!(header.message_type(), Ok(SpaceCompMessageType::JobResult));
    assert_eq!(header.job_id(), 99);

    assert_eq!(
        SpaceCompMessageType::CollectData.completion_type(),
        Some(SpaceCompMessageType::CollectDone)
    );
    assert_eq!(
        SpaceCompMessageType::MapData.completion_type(),
        Some(SpaceCompMessageType::MapDone)
    );
    assert_eq!(
        SpaceCompMessageType::JobResult.completion_type(),
        Some(SpaceCompMessageType::ResultDone)
    );
    assert_eq!(SpaceCompMessageType::SubmitJob.completion_type(), None);
    assert!(SpaceCompMessageType::try_from(0xfe).is_err());
}

#[test]
fn record_iterator_reads_complete_records_only() {
    let records = [
        Pair { left: 1, right: 2 },
        Pair { left: 3, right: 4 },
        Pair { left: 5, right: 6 },
    ];
    let mut bytes = [0u8; 7];
    bytes[..6].copy_from_slice(records.as_bytes());
    bytes[6] = 0xff;

    let mut msg_buf = [0u8; 16];
    let msg = SpaceCompMessage::builder()
        .buffer(&mut msg_buf)
        .message_type(SpaceCompMessageType::MapData)
        .job_id(11)
        .payload_len(bytes.len())
        .build()
        .unwrap();
    msg.payload_mut().copy_from_slice(&bytes);

    let parsed: std::vec::Vec<Pair> = msg.records::<Pair>().copied().collect();
    assert_eq!(parsed, records);
}

struct CaptureTx {
    sent: std::vec::Vec<std::vec::Vec<u8>>,
    done_count: u8,
    partition_id: u8,
}

impl Tx for CaptureTx {
    async fn send(&mut self, data: &[u8]) -> Result<(), SpaceCompError> {
        self.sent.push(data.to_vec());
        Ok(())
    }

    async fn done(&mut self) -> Result<(), SpaceCompError> {
        self.done_count += 1;
        Ok(())
    }

    fn partition_id(&self) -> u8 {
        self.partition_id
    }
}

#[test]
fn batched_writer_flushes_when_buffer_is_full() {
    let mut tx = CaptureTx {
        sent: std::vec::Vec::new(),
        done_count: 0,
        partition_id: 3,
    };
    let mut buf = [0u8; 4];

    block_on(async {
        let mut writer = tx.batched::<Pair>(&mut buf);
        writer.write(&Pair { left: 1, right: 2 }).await.unwrap();
        writer.write(&Pair { left: 3, right: 4 }).await.unwrap();
        writer.write(&Pair { left: 5, right: 6 }).await.unwrap();
        writer.flush().await.unwrap();
        writer.flush().await.unwrap();
    });

    assert_eq!(tx.partition_id(), 3);
    assert_eq!(tx.sent, vec![vec![1, 2, 3, 4], vec![5, 6]]);
    block_on(tx.done()).unwrap();
    assert_eq!(tx.done_count, 1);
}

#[test]
fn local_transmit_channel_frames_data_and_completion() {
    let source = Address::satellite(1, 2);
    let mut queue: FixedVec<LocalMessage<64>, 4> = FixedVec::new();

    {
        let mut tx =
            LocalSpaceCompTx::new(&mut queue, source, 77, 6, SpaceCompMessageType::MapData);
        block_on(tx.send(b"mapped")).unwrap();
        block_on(tx.done()).unwrap();
        block_on(tx.flush()).unwrap();
        assert_eq!(tx.partition_id(), 6);
    }

    assert_eq!(queue.len(), 2);

    let data = SpaceCompMessage::parse(queue[0].as_slice()).unwrap();
    assert_eq!(data.message_type(), Ok(SpaceCompMessageType::MapData));
    assert_eq!(data.job_id(), 77);
    assert_eq!(data.payload(), b"mapped");

    let done = SpaceCompMessage::parse(queue[1].as_slice()).unwrap();
    assert_eq!(done.message_type(), Ok(SpaceCompMessageType::MapDone));
    assert!(done.payload().is_empty());
}

#[test]
fn local_transmit_channel_reports_queue_and_completion_errors() {
    let source = Address::satellite(0, 0);
    let mut queue: FixedVec<LocalMessage<16>, 1> = FixedVec::new();

    {
        let mut tx =
            LocalSpaceCompTx::new(&mut queue, source, 1, 0, SpaceCompMessageType::CollectData);
        block_on(tx.send(b"first")).unwrap();
        let err = block_on(tx.send(b"second")).unwrap_err();
        assert!(matches!(err, SpaceCompError::QueueFull));
    }

    let mut other_queue: FixedVec<LocalMessage<16>, 1> = FixedVec::new();
    let mut tx = LocalSpaceCompTx::new(
        &mut other_queue,
        source,
        1,
        0,
        SpaceCompMessageType::SubmitJob,
    );
    let err = block_on(tx.done()).unwrap_err();
    assert!(matches!(err, SpaceCompError::Plan(_)));
}

#[test]
fn local_message_rejects_oversized_payload() {
    let err = match LocalMessage::<4>::new(Address::ground(0), b"abcde") {
        Err(err) => err,
        Ok(_) => panic!("oversized local message unexpectedly succeeded"),
    };
    assert!(matches!(err, SpaceCompError::BufferTooSmall));

    let msg = LocalMessage::<4>::new(Address::ground(2), b"ok").unwrap();
    assert_eq!(msg.source, Address::ground(2));
    assert_eq!(msg.as_slice(), b"ok");
}

#[test]
fn simple_spacecomp_errors_have_stable_messages() {
    assert_eq!(
        SpaceCompError::Plan("bad plan").to_string(),
        "plan: bad plan"
    );
    assert_eq!(
        SpaceCompError::BufferTooSmall.to_string(),
        "buffer too small"
    );
    assert_eq!(SpaceCompError::QueueFull.to_string(), "queue full");
    assert_eq!(SpaceCompError::Init.to_string(), "init failed");

    let err: SpaceCompError = core::fmt::Error.into();
    assert!(matches!(err, SpaceCompError::Init));
}

#[test]
fn queue_rx_delivers_chunks_and_reports_small_buffers() {
    let mut chunks: FixedVec<QueuedChunk<8>, 3> = FixedVec::new();
    assert!(chunks.push(QueuedChunk::new(b"ab").unwrap()).is_ok());
    assert!(chunks.push(QueuedChunk::new(b"cdef").unwrap()).is_ok());
    assert!(chunks.push(QueuedChunk::new(b"gh").unwrap()).is_ok());

    let mut rx = QueueRx::<3, 8>::new(chunks);
    let mut buf = [0u8; 4];

    let first = block_on(rx.recv(&mut buf)).unwrap().unwrap();
    assert_eq!(first, 2);
    assert_eq!(&buf[..first], b"ab");

    let mapped = block_on(rx.recv_with(|data| data.len())).unwrap().unwrap();
    assert_eq!(mapped, 4);

    let mut small = [0u8; 1];
    let err = block_on(rx.recv(&mut small)).unwrap().unwrap_err();
    assert!(matches!(err, SpaceCompError::BufferTooSmall));

    let last = block_on(rx.recv(&mut buf)).unwrap().unwrap();
    assert_eq!(last, 2);
    assert_eq!(&buf[..last], b"gh");

    assert!(block_on(rx.recv(&mut buf)).is_none());
}

#[test]
fn queue_rx_can_return_record_batches() {
    let records = [
        Pair { left: 8, right: 9 },
        Pair {
            left: 10,
            right: 11,
        },
    ];
    let mut chunks: FixedVec<QueuedChunk<8>, 1> = FixedVec::new();
    assert!(chunks
        .push(QueuedChunk::new(records.as_bytes()).unwrap())
        .is_ok());

    let mut rx = QueueRx::<1, 8>::new(chunks);
    let mut buf = [0u8; 8];
    let parsed: std::vec::Vec<Pair> = block_on(rx.recv_batch::<Pair>(&mut buf))
        .unwrap()
        .unwrap()
        .copied()
        .collect();

    assert_eq!(parsed, records);
    assert!(block_on(rx.recv_batch::<Pair>(&mut buf)).is_none());
}

#[test]
fn config_builds_torus_and_shell() {
    let config = SpaceCompConfig::builder()
        .num_orbits(3)
        .num_sats(4)
        .altitude_m(550_000.0)
        .inclination_deg(53.0)
        .apid(Apid::new(0x42).unwrap())
        .rto_ms(250)
        .router_send_topic(0x1801)
        .router_recv_topic(0x1802)
        .build();

    let torus = config.torus();
    assert_eq!(torus.num_orbs, 3);
    assert_eq!(torus.num_sats, 4);

    let shell = config.shell();
    assert_eq!(shell.torus.num_orbs, 3);
    assert_eq!(shell.torus.num_sats, 4);
    assert_eq!(shell.altitude_m, 550_000.0);
    assert!((shell.inclination_rad - 53.0_f32.to_radians()).abs() < 0.001);
}
