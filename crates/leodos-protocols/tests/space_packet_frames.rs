use std::cell::RefCell;
use std::collections::VecDeque;
use std::convert::Infallible;
use std::mem::size_of;
use std::rc::Rc;

use futures::executor::block_on;
use leodos_protocols::coding::{CodingRead, CodingWrite};
use leodos_protocols::datalink::framing::sdlp::tc::{
    BypassFlag, ControlFlag, TcFrameReader, TcFrameWriter, TcFrameWriterConfig,
    TelecommandTransferFrame,
};
use leodos_protocols::datalink::framing::sdlp::tm::{TmFrameWriter, TmFrameWriterConfig};
use leodos_protocols::datalink::link::framed::{DatalinkError, DatalinkReader, DatalinkWriter};
use leodos_protocols::datalink::security::sdls::{AesGcmCrypto, SecurityAssociation, ServiceType};
use leodos_protocols::datalink::security::{NoSecurity, SdlsFrameLayout, SdlsProcessor};
use leodos_protocols::datalink::spp::{
    Apid, PacketType, PrimaryHeader, SecondaryHeaderFlag, SequenceCount, SequenceFlag, SpacePacket,
};
use leodos_protocols::datalink::{DatalinkRead, DatalinkWrite};
use leodos_protocols::ids::{Scid, Vcid};

#[derive(Clone)]
struct CapturedFrames(Rc<RefCell<VecDeque<Vec<u8>>>>);

impl CapturedFrames {
    fn new() -> Self {
        Self(Rc::new(RefCell::new(VecDeque::new())))
    }

    fn take(&self) -> Vec<Vec<u8>> {
        self.0.borrow_mut().drain(..).collect()
    }
}

impl CodingWrite for CapturedFrames {
    type Error = Infallible;

    async fn write(&mut self, data: &[u8]) -> Result<(), Self::Error> {
        self.0.borrow_mut().push_back(data.to_vec());
        Ok(())
    }
}

impl CodingRead for CapturedFrames {
    type Error = Infallible;

    async fn read(&mut self, buffer: &mut [u8]) -> Result<usize, Self::Error> {
        let Some(frame) = self.0.borrow_mut().pop_front() else {
            return Ok(0);
        };
        buffer[..frame.len()].copy_from_slice(&frame);
        Ok(frame.len())
    }
}

fn packet(payload: &[u8], sequence: u16) -> Vec<u8> {
    let mut bytes = vec![0; size_of::<PrimaryHeader>() + payload.len()];
    let packet = SpacePacket::builder()
        .buffer(&mut bytes)
        .apid(Apid::new(1).unwrap())
        .packet_type(PacketType::Telecommand)
        .sequence_count(SequenceCount::from(sequence))
        .secondary_header(SecondaryHeaderFlag::Absent)
        .sequence_flag(SequenceFlag::Unsegmented)
        .data_len(payload.len())
        .build()
        .unwrap();
    packet.data_field_mut().copy_from_slice(payload);
    bytes
}

fn writer(
    max_data_field_len: usize,
    output: CapturedFrames,
) -> DatalinkWriter<TcFrameWriter<128>, CapturedFrames, NoSecurity> {
    let frame_writer = TcFrameWriter::new(TcFrameWriterConfig {
        scid: Scid::new(1),
        vcid: Vcid::new(0),
        bypass: BypassFlag::TypeA,
        control: ControlFlag::TypeD,
        max_data_field_len,
    });
    DatalinkWriter::builder()
        .frame_writer(frame_writer)
        .coding_writer(output)
        .security(NoSecurity)
        .build()
}

#[test]
fn several_complete_packets_share_one_transfer_frame() {
    block_on(async {
        let first = packet(b"one", 0);
        let second = packet(b"two", 1);
        let output = CapturedFrames::new();
        let mut writer = writer(first.len() + second.len(), output.clone());

        writer.write(&first).await.unwrap();
        writer.write(&second).await.unwrap();
        writer.flush().await.unwrap();

        let frames = output.take();
        assert_eq!(frames.len(), 1);
        let frame = TelecommandTransferFrame::parse(&frames[0]).unwrap();
        assert_eq!(frame.data_field(), [first, second].concat());
    });
}

#[test]
fn packet_that_does_not_fit_starts_the_next_transfer_frame() {
    block_on(async {
        let first = packet(b"first", 0);
        let second = packet(b"second", 1);
        let output = CapturedFrames::new();
        let mut writer = writer(first.len().max(second.len()), output.clone());

        writer.write(&first).await.unwrap();
        writer.write(&second).await.unwrap();
        writer.flush().await.unwrap();

        let frames = output.take();
        assert_eq!(frames.len(), 2);
        assert_eq!(
            TelecommandTransferFrame::parse(&frames[0])
                .unwrap()
                .data_field(),
            first
        );
        assert_eq!(
            TelecommandTransferFrame::parse(&frames[1])
                .unwrap()
                .data_field(),
            second
        );
    });
}

#[test]
fn a_small_read_buffer_does_not_consume_the_packet() {
    block_on(async {
        let packet = packet(b"payload", 0);
        let wire = CapturedFrames::new();
        let mut writer = writer(packet.len(), wire.clone());
        writer.write(&packet).await.unwrap();
        writer.flush().await.unwrap();

        let mut reader = DatalinkReader::builder()
            .frame_reader(TcFrameReader::<128>::new())
            .coding_reader(wire)
            .security(NoSecurity)
            .build();
        let mut small = [0u8; 4];
        assert!(matches!(
            reader.read(&mut small).await,
            Err(DatalinkError::BufferTooSmall {
                required,
                available: 4
            }) if required == packet.len()
        ));

        let mut received = [0u8; 128];
        let len = reader.read(&mut received).await.unwrap();
        assert_eq!(&received[..len], packet);
    });
}

#[test]
fn incomplete_and_oversized_packets_are_rejected() {
    block_on(async {
        let complete = packet(b"payload", 0);
        let output = CapturedFrames::new();
        let mut writer = writer(complete.len() - 1, output.clone());

        assert!(matches!(
            writer.write(&complete[..complete.len() - 1]).await,
            Err(DatalinkError::InvalidPacket)
        ));
        assert!(matches!(
            writer.write(&complete).await,
            Err(DatalinkError::FrameTooLarge)
        ));
        assert!(output.take().is_empty());
    });
}

#[test]
fn frame_larger_than_the_link_scratch_buffer_is_rejected() {
    block_on(async {
        let packet = packet(&vec![0; 2040], 0);
        let output = CapturedFrames::new();
        let frame_writer = TmFrameWriter::<4096>::new(TmFrameWriterConfig {
            scid: Scid::new(1),
            vcid: Vcid::new(0),
            max_data_field_len: packet.len(),
        });
        let mut writer = DatalinkWriter::builder()
            .frame_writer(frame_writer)
            .coding_writer(output.clone())
            .security(NoSecurity)
            .build();

        writer.write(&packet).await.unwrap();
        assert!(matches!(
            writer.flush().await,
            Err(DatalinkError::FrameTooLarge)
        ));
        assert!(output.take().is_empty());
    });
}

#[test]
fn sdls_protects_and_recovers_a_tc_frame() {
    block_on(async {
        let packet = packet(b"protected payload", 0);
        let wire = CapturedFrames::new();
        let sa = SecurityAssociation {
            spi: 5,
            service_type: ServiceType::AuthenticatedEncryption,
            iv_len: 12,
            sn_len: 0,
            pl_len: 0,
            mac_len: 16,
            sequence_number: 1,
            sequence_window: 100,
            auth_mask: heapless::Vec::new(),
        };
        let key = [0xabu8; 16];
        let layout = SdlsFrameLayout::telecommand(0);

        let frame_writer = TcFrameWriter::<512>::new(TcFrameWriterConfig {
            scid: Scid::new(1),
            vcid: Vcid::new(0),
            bypass: BypassFlag::TypeA,
            control: ControlFlag::TypeD,
            max_data_field_len: 256,
        });
        let mut writer = DatalinkWriter::builder()
            .frame_writer(frame_writer)
            .coding_writer(wire.clone())
            .security(SdlsProcessor::new(
                sa.clone(),
                AesGcmCrypto::new_128(&key),
                layout,
            ))
            .build();

        writer.write(&packet).await.unwrap();
        writer.flush().await.unwrap();

        let protected = wire.0.borrow().front().unwrap().clone();
        let frame = TelecommandTransferFrame::parse(&protected).unwrap();
        assert_eq!(frame.frame_len(), protected.len());
        assert_eq!(protected.len(), 5 + packet.len() + sa.overhead());
        assert_ne!(&frame.data_field()[..packet.len()], packet);

        let mut reader = DatalinkReader::builder()
            .frame_reader(TcFrameReader::<512>::new())
            .coding_reader(wire)
            .security(SdlsProcessor::new(sa, AesGcmCrypto::new_128(&key), layout))
            .build();
        let mut received = [0u8; 128];
        let received_len = reader.read(&mut received).await.unwrap();

        assert_eq!(&received[..received_len], packet);
    });
}
