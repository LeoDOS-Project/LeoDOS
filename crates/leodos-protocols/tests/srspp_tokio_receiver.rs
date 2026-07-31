#![cfg(feature = "tokio")]

use leodos_protocols::network::isl::address::Address;
use leodos_protocols::network::isl::routing::packet::IslRoutingTelecommand;
use leodos_protocols::network::isl::torus::Point;
use leodos_protocols::network::spp::Apid;
use leodos_protocols::network::spp::SequenceCount;
use leodos_protocols::network::spp::SequenceFlag;
use leodos_protocols::network::{NetworkRead, NetworkWrite};
use leodos_protocols::transport::srspp::api::tokio::SrsppReceiver;
use leodos_protocols::transport::srspp::machine::receiver::PackedReassembler;
use leodos_protocols::transport::srspp::machine::receiver::ReceiverConfig;
use leodos_protocols::transport::srspp::packet::SrsppDataPacket;
use std::collections::VecDeque;
use std::sync::Arc;
use tokio::sync::Mutex;
use zerocopy::IntoBytes;

const WINDOW_SIZE: usize = 8;
const RECEIVE_BUFFER_SIZE: usize = 4096;
const MAXIMUM_MESSAGE_SIZE: usize = 8192;
const MAXIMUM_PACKET_SIZE: usize = 512;
const TICKS_PER_SECOND: u32 = 1000;

const GROUND: Address = Address::Ground { station: 0 };
const REDUCER: Address = Address::Satellite(Point { orb: 1, sat: 2 });

struct TestLink {
    incoming: Arc<Mutex<VecDeque<Vec<u8>>>>,
    outgoing: Arc<Mutex<VecDeque<Vec<u8>>>>,
}

impl NetworkWrite for TestLink {
    type Error = std::io::Error;

    async fn write(&mut self, packet: &[u8]) -> Result<(), Self::Error> {
        self.outgoing.lock().await.push_back(packet.to_vec());
        Ok(())
    }
}

impl NetworkRead for TestLink {
    type Error = std::io::Error;

    async fn read(&mut self, buffer: &mut [u8]) -> Result<usize, Self::Error> {
        loop {
            if let Some(packet) = self.incoming.lock().await.pop_front() {
                let len = packet.len().min(buffer.len());
                buffer[..len].copy_from_slice(&packet[..len]);
                return Ok(len);
            }
            tokio::task::yield_now().await;
        }
    }
}

#[tokio::test]
async fn receiver_returns_ack_to_the_sender_of_the_first_packet() {
    let incoming = Arc::new(Mutex::new(VecDeque::new()));
    let outgoing = Arc::new(Mutex::new(VecDeque::new()));
    let link = TestLink {
        incoming: incoming.clone(),
        outgoing: outgoing.clone(),
    };

    let apid = Apid::new(0x42).unwrap();
    let mut packet_buffer = [0u8; MAXIMUM_PACKET_SIZE];
    let packet = SrsppDataPacket::builder()
        .buffer(&mut packet_buffer)
        .source_address(REDUCER)
        .connection_id(7)
        .target(GROUND)
        .apid(apid)
        .function_code(0)
        .sequence_count(SequenceCount::new())
        .sequence_flag(SequenceFlag::Unsegmented)
        .payload_len(5)
        .build()
        .unwrap();
    packet.payload.copy_from_slice(b"hello");
    incoming.lock().await.push_back(packet.as_bytes().to_vec());

    let config = ReceiverConfig::builder()
        .local_address(GROUND)
        .apid(apid)
        .function_code(0)
        .immediate_ack(true)
        .ack_delay_ticks(100)
        .build();
    let mut receiver: SrsppReceiver<
        _,
        PackedReassembler<
            WINDOW_SIZE,
            MAXIMUM_PACKET_SIZE,
            RECEIVE_BUFFER_SIZE,
            MAXIMUM_MESSAGE_SIZE,
        >,
        MAXIMUM_PACKET_SIZE,
    > = SrsppReceiver::accept_any_sender(config, link, TICKS_PER_SECOND);

    let mut message = [0u8; 32];
    let len = receiver.recv(&mut message).await.unwrap().unwrap();
    assert_eq!(&message[..len], b"hello");

    let ack = outgoing.lock().await.pop_front().expect("missing ACK");
    let routed_ack = IslRoutingTelecommand::parse(&ack).unwrap();
    assert_eq!(routed_ack.target(), REDUCER);
}
