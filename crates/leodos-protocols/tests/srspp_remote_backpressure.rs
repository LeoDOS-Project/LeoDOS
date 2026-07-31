#![cfg(feature = "tokio")]

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use leodos_protocols::buffer_pool::HeapBufferPool;
use leodos_protocols::network::NetworkRead;
use leodos_protocols::network::NetworkWrite;
use leodos_protocols::network::isl::address::Address;
use leodos_protocols::network::isl::torus::Point;
use leodos_protocols::network::spp::Apid;
use leodos_protocols::transport::srspp::api::tokio::SrsppReceiver;
use leodos_protocols::transport::srspp::api::tokio::SrsppSender;
use leodos_protocols::transport::srspp::machine::receiver::PackedReassembler;
use leodos_protocols::transport::srspp::machine::receiver::ReceiverConfig;
use leodos_protocols::transport::srspp::machine::sender::SenderConfig;
use leodos_protocols::transport::srspp::packet::SrsppDataPacket;
use leodos_protocols::transport::srspp::rto::FixedRto;
use tokio::sync::Mutex;
use tokio::time::Duration;

const WINDOW_SIZE: usize = 8;
const MAXIMUM_PACKET_SIZE: usize = 512;
const SEND_BUFFER_SIZE: usize = 4096;
const REASSEMBLY_BUFFER_SIZE: usize = 8192;
const TICKS_PER_SECOND: u32 = 1000;
const RETRANSMISSION_TIMEOUT: u32 = 1;

const SENDER: Address = Address::Satellite(Point { orb: 0, sat: 1 });
const RECEIVER: Address = Address::Satellite(Point { orb: 0, sat: 2 });

struct MockLink {
    send_queue: Arc<Mutex<VecDeque<Vec<u8>>>>,
    recv_queue: Arc<Mutex<VecDeque<Vec<u8>>>>,
    writes: Arc<AtomicUsize>,
    writes_to_drop: Arc<AtomicUsize>,
}

impl MockLink {
    fn pair() -> (Self, Self) {
        let a_to_b = Arc::new(Mutex::new(VecDeque::new()));
        let b_to_a = Arc::new(Mutex::new(VecDeque::new()));
        (
            Self {
                send_queue: a_to_b.clone(),
                recv_queue: b_to_a.clone(),
                writes: Arc::new(AtomicUsize::new(0)),
                writes_to_drop: Arc::new(AtomicUsize::new(0)),
            },
            Self {
                send_queue: b_to_a,
                recv_queue: a_to_b,
                writes: Arc::new(AtomicUsize::new(0)),
                writes_to_drop: Arc::new(AtomicUsize::new(0)),
            },
        )
    }
}

impl NetworkWrite for MockLink {
    type Error = std::io::Error;

    async fn write(&mut self, packet: &[u8]) -> Result<(), Self::Error> {
        self.writes.fetch_add(1, Ordering::Relaxed);
        if self
            .writes_to_drop
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |remaining| {
                remaining.checked_sub(1)
            })
            .is_ok()
        {
            return Ok(());
        }
        self.send_queue.lock().await.push_back(packet.to_vec());
        Ok(())
    }
}

impl NetworkRead for MockLink {
    type Error = std::io::Error;

    async fn read(&mut self, buffer: &mut [u8]) -> Result<usize, Self::Error> {
        loop {
            if let Some(packet) = self.recv_queue.lock().await.pop_front() {
                buffer[..packet.len()].copy_from_slice(&packet);
                return Ok(packet.len());
            }
            tokio::task::yield_now().await;
        }
    }
}

#[tokio::test]
async fn sender_retransmits_after_an_acknowledgment_is_lost() {
    let (sender_link, receiver_link) = MockLink::pair();
    let data_writes = sender_link.writes.clone();
    let acknowledgments_to_drop = receiver_link.writes_to_drop.clone();
    let pool = HeapBufferPool::new(64 * 1024);
    let sender_config = SenderConfig::builder()
        .source_address(SENDER)
        .apid(Apid::new(0x42).unwrap())
        .function_code(0)
        .rto_ticks(RETRANSMISSION_TIMEOUT)
        .max_retransmits(3)
        .header_overhead(SrsppDataPacket::HEADER_SIZE)
        .build();
    let receiver_config = ReceiverConfig::builder()
        .local_address(RECEIVER)
        .apid(Apid::new(0x42).unwrap())
        .function_code(0)
        .immediate_ack(true)
        .ack_delay_ticks(100)
        .build();
    let mut sender: SrsppSender<_, _, _, WINDOW_SIZE, MAXIMUM_PACKET_SIZE> = SrsppSender::new(
        sender_config,
        sender_link,
        FixedRto::new(RETRANSMISSION_TIMEOUT),
        TICKS_PER_SECOND,
        &pool,
        SEND_BUFFER_SIZE,
    )
    .unwrap();
    let mut receiver: SrsppReceiver<
        _,
        PackedReassembler<
            WINDOW_SIZE,
            MAXIMUM_PACKET_SIZE,
            SEND_BUFFER_SIZE,
            REASSEMBLY_BUFFER_SIZE,
        >,
        MAXIMUM_PACKET_SIZE,
    > = SrsppReceiver::new(receiver_config, SENDER, receiver_link, TICKS_PER_SECOND);

    sender.send(RECEIVER, b"first").await.unwrap();
    receiver.poll().await.unwrap();
    sender.flush().await.unwrap();

    sender.send(RECEIVER, b"second").await.unwrap();
    acknowledgments_to_drop.fetch_add(1, Ordering::Relaxed);
    receiver.poll().await.unwrap();
    assert_eq!(data_writes.load(Ordering::Relaxed), 2);
    assert!(!sender.is_idle());

    let mut message = [0u8; 16];
    assert_eq!(receiver.try_recv(&mut message).unwrap(), Some(5));
    assert_eq!(&message[..5], b"first");
    assert_eq!(receiver.try_recv(&mut message).unwrap(), Some(6));
    assert_eq!(&message[..6], b"second");

    tokio::time::timeout(Duration::from_secs(1), async {
        tokio::join!(sender.flush(), receiver.poll()).0.unwrap();
    })
    .await
    .expect("sender did not recover after retransmission");
    assert!(data_writes.load(Ordering::Relaxed) >= 3);
}
