//! End-to-end tests for the cFS-side `SrsppEndpoint` using a mock
//! clock so the run loop never touches cFE FFI for time.
//!
//! Two paired endpoints share an in-memory link; assertions ride on
//! top of `endpoint.sender(...)` / `endpoint.mailbox()` views.

#![cfg(feature = "cfs-stubs")]

mod shims;

use core::cell::Cell;
use core::cell::RefCell;
use core::future::poll_fn;
use core::task::Poll;
use std::collections::VecDeque;
use std::rc::Rc;

use futures::FutureExt;
use futures::executor::block_on;
use futures::pin_mut;
use futures::select_biased;

use leodos_libcfs::cfe::duration::Duration;
use leodos_libcfs::cfe::time::SysTime;

use leodos_protocols::buffer_pool::HeapBufferPool;
use leodos_protocols::network::NetworkRead;
use leodos_protocols::network::NetworkWrite;
use leodos_protocols::network::isl::address::Address;
use leodos_protocols::network::spp::Apid;
use leodos_protocols::transport::srspp::api::cfs::Clock;
use leodos_protocols::transport::srspp::api::cfs::ReceiveDecision;
use leodos_protocols::transport::srspp::api::cfs::RecvKind;
use leodos_protocols::transport::srspp::api::cfs::SrsppEndpoint;
use leodos_protocols::transport::srspp::dtn::AlwaysReachable;
use leodos_protocols::transport::srspp::dtn::NoStore;
use leodos_protocols::transport::srspp::machine::receiver::PackedReassembler;
use leodos_protocols::transport::srspp::machine::receiver::ReceiverConfig;
use leodos_protocols::transport::srspp::machine::sender::SenderConfig;
use leodos_protocols::transport::srspp::packet::SrsppDataPacket;
use leodos_protocols::transport::srspp::rto::FixedRto;

// ── Mock clock ───────────────────────────────────────────────

/// Test clock that never blocks on real time. `now()` returns a
/// fixed value; `sleep()` yields to the executor *once* and then
/// resolves, so the endpoint's run loop returns `Pending` between
/// iterations and concurrently-joined run loops actually get polled.
#[derive(Copy, Clone)]
struct MockClock;

impl Clock for MockClock {
    fn now(&self) -> SysTime {
        SysTime::from(Duration::from_millis(0))
    }
    fn sleep(&self, _duration: Duration) -> impl core::future::Future<Output = ()> {
        let mut yielded = false;
        poll_fn(move |cx| {
            if yielded {
                Poll::Ready(())
            } else {
                yielded = true;
                cx.waker().wake_by_ref();
                Poll::Pending
            }
        })
    }
}

#[derive(Clone)]
struct AdjustableClock {
    millis: Rc<Cell<u32>>,
    now_calls: Rc<Cell<usize>>,
}

impl AdjustableClock {
    fn new() -> Self {
        Self {
            millis: Rc::new(Cell::new(0)),
            now_calls: Rc::new(Cell::new(0)),
        }
    }

    fn set_millis(&self, millis: u32) {
        self.millis.set(millis);
    }
}

impl Clock for AdjustableClock {
    fn now(&self) -> SysTime {
        self.now_calls.set(self.now_calls.get() + 1);
        SysTime::from(Duration::from_millis(self.millis.get()))
    }

    fn sleep(&self, _duration: Duration) -> impl core::future::Future<Output = ()> {
        let mut yielded = false;
        poll_fn(move |cx| {
            if yielded {
                Poll::Ready(())
            } else {
                yielded = true;
                cx.waker().wake_by_ref();
                Poll::Pending
            }
        })
    }
}

// ── Mock link ────────────────────────────────────────────────

/// In-memory paired byte mirror. `pair()` returns two endpoints whose
/// writes flow into each other's reads. Single-threaded only.
struct MockLink {
    send_queue: Rc<RefCell<VecDeque<Vec<u8>>>>,
    recv_queue: Rc<RefCell<VecDeque<Vec<u8>>>>,
    written_packets: Rc<RefCell<Vec<Vec<u8>>>>,
    reads: Rc<Cell<usize>>,
    writes: Rc<Cell<usize>>,
}

impl MockLink {
    fn pair() -> (Self, Self) {
        let a_to_b: Rc<RefCell<VecDeque<Vec<u8>>>> = Rc::new(RefCell::new(VecDeque::new()));
        let b_to_a: Rc<RefCell<VecDeque<Vec<u8>>>> = Rc::new(RefCell::new(VecDeque::new()));
        let a = MockLink {
            send_queue: a_to_b.clone(),
            recv_queue: b_to_a.clone(),
            written_packets: Rc::new(RefCell::new(Vec::new())),
            reads: Rc::new(Cell::new(0)),
            writes: Rc::new(Cell::new(0)),
        };
        let b = MockLink {
            send_queue: b_to_a,
            recv_queue: a_to_b,
            written_packets: Rc::new(RefCell::new(Vec::new())),
            reads: Rc::new(Cell::new(0)),
            writes: Rc::new(Cell::new(0)),
        };
        (a, b)
    }
}

#[derive(Debug, Clone, thiserror::Error)]
#[error("mock link error")]
struct MockLinkError;

impl NetworkWrite for MockLink {
    type Error = MockLinkError;
    async fn write(&mut self, packet: &[u8]) -> Result<(), Self::Error> {
        self.writes.set(self.writes.get() + 1);
        self.written_packets.borrow_mut().push(packet.to_vec());
        self.send_queue.borrow_mut().push_back(packet.to_vec());
        Ok(())
    }
}

impl NetworkRead for MockLink {
    type Error = MockLinkError;
    async fn read(&mut self, buffer: &mut [u8]) -> Result<usize, Self::Error> {
        poll_fn(|cx| {
            let mut q = self.recv_queue.borrow_mut();
            if let Some(packet) = q.pop_front() {
                self.reads.set(self.reads.get() + 1);
                let len = packet.len().min(buffer.len());
                buffer[..len].copy_from_slice(&packet[..len]);
                Poll::Ready(Ok(len))
            } else {
                // No data; ask the executor to re-poll us so we make
                // progress alongside the other join'd futures.
                cx.waker().wake_by_ref();
                Poll::Pending
            }
        })
        .await
    }
}

async fn wait_until(mut condition: impl FnMut() -> bool) {
    poll_fn(|cx| {
        if condition() {
            Poll::Ready(())
        } else {
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    })
    .await
}

// ── Test config ──────────────────────────────────────────────

const WIN: usize = 8;
const MTU: usize = 512;
const MAX_TX: usize = 4;
const MAX_STREAMS: usize = 4;
const SRSPP_BUF: usize = 4096;

fn addr_a() -> Address {
    Address::satellite(0, 1)
}
fn addr_b() -> Address {
    Address::satellite(0, 2)
}

fn sender_config(source: Address) -> SenderConfig {
    SenderConfig::builder()
        .source_address(source)
        .apid(Apid::new(0x42).unwrap())
        .function_code(0)
        .rto_ticks(1000)
        .max_retransmits(3)
        .header_overhead(SrsppDataPacket::HEADER_SIZE)
        .build()
}

fn receiver_config(local: Address) -> ReceiverConfig {
    ReceiverConfig::builder()
        .local_address(local)
        .apid(Apid::new(0x42).unwrap())
        .function_code(0)
        .immediate_ack(true)
        .ack_delay_ticks(100)
        .build()
}

// Tests run on cargo's default test-thread stack (~2 MB on Linux). The
// PackedReassembler carries its reassembly + message buffers inline as
// `[u8; N]`, so generous defaults like 4 KB / 8 KB × MAX_STREAMS would
// overflow the stack once two endpoints sit there. Tiny buffers are
// fine for these tests — payloads are dozens of bytes at most.
const TEST_REORDER_BUF: usize = WIN * MTU;
const TEST_REASM: usize = 256;

type TestEndpoint<'pool> = SrsppEndpoint<
    'pool,
    MockLinkError,
    HeapBufferPool,
    NoStore,
    AlwaysReachable,
    PackedReassembler<WIN, MTU, TEST_REORDER_BUF, TEST_REASM>,
    WIN,
    MTU,
    MAX_TX,
    MAX_STREAMS,
>;

// ── Tests ────────────────────────────────────────────────────

/// Sender-side `send()` lands as a `RecvKind::Data` event on the
/// mailbox side, with the right source address and payload bytes.
#[test]
fn endpoint_data_roundtrip() {
    let pool_a = HeapBufferPool::new(64 * 1024);
    let pool_b = HeapBufferPool::new(64 * 1024);
    let endpoint_a: TestEndpoint = SrsppEndpoint::new(
        &pool_a,
        SRSPP_BUF,
        sender_config(addr_a()),
        receiver_config(addr_a()),
        NoStore,
        AlwaysReachable,
    )
    .unwrap();
    let endpoint_b: TestEndpoint = SrsppEndpoint::new(
        &pool_b,
        SRSPP_BUF,
        sender_config(addr_b()),
        receiver_config(addr_b()),
        NoStore,
        AlwaysReachable,
    )
    .unwrap();

    let (link_a, link_b) = MockLink::pair();
    let mut tx = endpoint_a.sender(addr_b()).unwrap();
    let mut mailbox = endpoint_b.mailbox().unwrap();

    block_on(async {
        let test = async {
            tx.send(b"hello").await.unwrap();
            tx.flush().await.unwrap();
            let mut buf = [0u8; 64];
            let (source, kind) = mailbox.recv(&mut buf).await.unwrap();
            assert_eq!(source.sender(), addr_a());
            assert_eq!(kind, RecvKind::Data(5));
            assert_eq!(&buf[..5], b"hello");
        };
        let run_a = endpoint_a
            .run(link_a, FixedRto::new(1000), MockClock)
            .fuse();
        let run_b = endpoint_b
            .run(link_b, FixedRto::new(1000), MockClock)
            .fuse();
        pin_mut!(test, run_a, run_b);
        select_biased! {
            () = test.fuse() => {},
            r = run_a => panic!("endpoint_a.run exited: {:?}", r),
            r = run_b => panic!("endpoint_b.run exited: {:?}", r),
        }
    });
}

#[test]
fn mailbox_retries_a_message_without_consuming_it() {
    let pool_a = HeapBufferPool::new(64 * 1024);
    let pool_b = HeapBufferPool::new(64 * 1024);
    let endpoint_a: TestEndpoint = SrsppEndpoint::new(
        &pool_a,
        SRSPP_BUF,
        sender_config(addr_a()),
        receiver_config(addr_a()),
        NoStore,
        AlwaysReachable,
    )
    .unwrap();
    let endpoint_b: TestEndpoint = SrsppEndpoint::new(
        &pool_b,
        SRSPP_BUF,
        sender_config(addr_b()),
        receiver_config(addr_b()),
        NoStore,
        AlwaysReachable,
    )
    .unwrap();

    let (link_a, link_b) = MockLink::pair();
    let mut tx = endpoint_a.sender(addr_b()).unwrap();
    let mut mailbox = endpoint_b.mailbox().unwrap();
    let attempts = Cell::new(0);

    block_on(async {
        let test = async {
            tx.send(b"retained").await.unwrap();

            let (connection, message) = mailbox
                .recv_when(|_, data| {
                    let attempt = attempts.get() + 1;
                    attempts.set(attempt);
                    assert_eq!(data, b"retained");
                    if attempt == 1 {
                        ReceiveDecision::Retry
                    } else {
                        ReceiveDecision::Accept(data.to_vec())
                    }
                })
                .await
                .unwrap();

            assert_eq!(connection.sender(), addr_a());
            assert_eq!(message.unwrap(), b"retained");
            assert_eq!(attempts.get(), 2);
            tx.flush().await.unwrap();
        };
        let run_a = endpoint_a
            .run(link_a, FixedRto::new(1000), MockClock)
            .fuse();
        let run_b = endpoint_b
            .run(link_b, FixedRto::new(1000), MockClock)
            .fuse();
        pin_mut!(test, run_a, run_b);
        select_biased! {
            () = test.fuse() => {},
            r = run_a => panic!("endpoint_a.run exited: {:?}", r),
            r = run_b => panic!("endpoint_b.run exited: {:?}", r),
        }
    });
}

#[test]
fn endpoint_retains_back_to_back_messages_until_they_are_received() {
    let pool_a = HeapBufferPool::new(64 * 1024);
    let pool_b = HeapBufferPool::new(64 * 1024);
    let endpoint_a: TestEndpoint = SrsppEndpoint::new(
        &pool_a,
        SRSPP_BUF,
        sender_config(addr_a()),
        receiver_config(addr_a()),
        NoStore,
        AlwaysReachable,
    )
    .unwrap();
    let endpoint_b: TestEndpoint = SrsppEndpoint::new(
        &pool_b,
        SRSPP_BUF,
        sender_config(addr_b()),
        receiver_config(addr_b()),
        NoStore,
        AlwaysReachable,
    )
    .unwrap();

    let (link_a, link_b) = MockLink::pair();
    let mut tx = endpoint_a.sender(addr_b()).unwrap();
    let mut mailbox = endpoint_b.mailbox().unwrap();

    block_on(async {
        let test = async {
            tx.send(b"first").await.unwrap();
            tx.send(b"second").await.unwrap();
            tx.send_eos().await.unwrap();

            let receive = async {
                let mut buf = [0u8; 64];

                let (_, first) = mailbox.recv(&mut buf).await.unwrap();
                assert_eq!(first, RecvKind::Data(5));
                assert_eq!(&buf[..5], b"first");

                let (_, second) = mailbox.recv(&mut buf).await.unwrap();
                assert_eq!(second, RecvKind::Data(6));
                assert_eq!(&buf[..6], b"second");

                let (_, eos) = mailbox.recv(&mut buf).await.unwrap();
                assert_eq!(eos, RecvKind::Eos);
            };

            let ((), flush) = futures::future::join(receive, tx.flush()).await;
            flush.unwrap();
        };
        let run_a = endpoint_a
            .run(link_a, FixedRto::new(1000), MockClock)
            .fuse();
        let run_b = endpoint_b
            .run(link_b, FixedRto::new(1000), MockClock)
            .fuse();
        pin_mut!(test, run_a, run_b);
        select_biased! {
            () = test.fuse() => {},
            r = run_a => panic!("endpoint_a.run exited: {:?}", r),
            r = run_b => panic!("endpoint_b.run exited: {:?}", r),
        }
    });
}

#[test]
fn sender_does_not_retransmit_a_retained_message() {
    let pool_a = HeapBufferPool::new(64 * 1024);
    let pool_b = HeapBufferPool::new(64 * 1024);
    let endpoint_a: TestEndpoint = SrsppEndpoint::new(
        &pool_a,
        SRSPP_BUF,
        sender_config(addr_a()),
        receiver_config(addr_a()),
        NoStore,
        AlwaysReachable,
    )
    .unwrap();
    let endpoint_b: TestEndpoint = SrsppEndpoint::new(
        &pool_b,
        SRSPP_BUF,
        sender_config(addr_b()),
        receiver_config(addr_b()),
        NoStore,
        AlwaysReachable,
    )
    .unwrap();

    let (link_a, link_b) = MockLink::pair();
    let data_writes = link_a.writes.clone();
    let receiver_reads = link_b.reads.clone();
    let clock = AdjustableClock::new();
    let clock_a = clock.clone();
    let clock_b = clock.clone();
    let mut tx = endpoint_a.sender(addr_b()).unwrap();
    let mut mailbox = endpoint_b.mailbox().unwrap();

    block_on(async {
        let test = async {
            tx.send(b"first").await.unwrap();
            tx.flush().await.unwrap();

            tx.send(b"second").await.unwrap();
            wait_until(|| receiver_reads.get() >= 2).await;
            assert_eq!(data_writes.get(), 2);

            let mut buffer = [0u8; 16];
            let (_, first) = mailbox.recv(&mut buffer).await.unwrap();
            assert_eq!(first, RecvKind::Data(5));
            assert_eq!(&buffer[..5], b"first");
            let (_, second) = mailbox.recv(&mut buffer).await.unwrap();
            assert_eq!(second, RecvKind::Data(6));
            assert_eq!(&buffer[..6], b"second");

            clock.set_millis(1000);
            tx.flush().await.unwrap();
            assert_eq!(data_writes.get(), 2);
        };
        let run_a = endpoint_a.run(link_a, FixedRto::new(1000), clock_a).fuse();
        let run_b = endpoint_b.run(link_b, FixedRto::new(1000), clock_b).fuse();
        pin_mut!(test, run_a, run_b);
        select_biased! {
            () = test.fuse() => {},
            r = run_a => panic!("endpoint_a.run exited: {:?}", r),
            r = run_b => panic!("endpoint_b.run exited: {:?}", r),
        }
    });
}

#[test]
fn concurrent_connections_to_the_same_target_are_demultiplexed() {
    let pool_a = HeapBufferPool::new(64 * 1024);
    let pool_b = HeapBufferPool::new(64 * 1024);
    let endpoint_a: TestEndpoint = SrsppEndpoint::new(
        &pool_a,
        SRSPP_BUF,
        sender_config(addr_a()),
        receiver_config(addr_a()),
        NoStore,
        AlwaysReachable,
    )
    .unwrap();
    let endpoint_b: TestEndpoint = SrsppEndpoint::new(
        &pool_b,
        SRSPP_BUF,
        sender_config(addr_b()),
        receiver_config(addr_b()),
        NoStore,
        AlwaysReachable,
    )
    .unwrap();

    let (link_a, link_b) = MockLink::pair();
    let mut first = endpoint_a.sender(addr_b()).unwrap();
    let mut second = endpoint_a.sender(addr_b()).unwrap();
    assert_ne!(first.connection_id(), second.connection_id());
    let mut mailbox = endpoint_b.mailbox().unwrap();

    block_on(async {
        let test = async {
            first.send(b"first").await.unwrap();
            second.send(b"second").await.unwrap();

            let receive = async {
                let mut buf = [0u8; 64];
                let mut received = [(0u8, [0u8; 6], 0usize); 2];
                for item in &mut received {
                    let (connection, kind) = mailbox.recv(&mut buf).await.unwrap();
                    let RecvKind::Data(len) = kind else {
                        panic!("expected data");
                    };
                    item.0 = connection.id();
                    item.1[..len].copy_from_slice(&buf[..len]);
                    item.2 = len;
                }
                received
            };

            let flush = async { futures::future::join(first.flush(), second.flush()).await };
            let (received, (first_result, second_result)) =
                futures::future::join(receive, flush).await;
            first_result.unwrap();
            second_result.unwrap();

            assert!(
                received
                    .iter()
                    .any(|(_, data, len)| &data[..*len] == b"first")
            );
            assert!(
                received
                    .iter()
                    .any(|(_, data, len)| &data[..*len] == b"second")
            );
            assert_ne!(received[0].0, received[1].0);
        };
        let run_a = endpoint_a
            .run(link_a, FixedRto::new(1000), MockClock)
            .fuse();
        let run_b = endpoint_b
            .run(link_b, FixedRto::new(1000), MockClock)
            .fuse();
        pin_mut!(test, run_a, run_b);
        select_biased! {
            () = test.fuse() => {},
            r = run_a => panic!("endpoint_a.run exited: {:?}", r),
            r = run_b => panic!("endpoint_b.run exited: {:?}", r),
        }
    });
}

/// Empty payload (`send(&[])`) is a legitimate `RecvKind::Data(0)` —
/// not an EOS event. Guards against the bug we just fixed where EOS
/// detection was based on payload length.
#[test]
fn endpoint_empty_data_is_data_zero_not_eos() {
    let pool_a = HeapBufferPool::new(64 * 1024);
    let pool_b = HeapBufferPool::new(64 * 1024);
    let endpoint_a: TestEndpoint = SrsppEndpoint::new(
        &pool_a,
        SRSPP_BUF,
        sender_config(addr_a()),
        receiver_config(addr_a()),
        NoStore,
        AlwaysReachable,
    )
    .unwrap();
    let endpoint_b: TestEndpoint = SrsppEndpoint::new(
        &pool_b,
        SRSPP_BUF,
        sender_config(addr_b()),
        receiver_config(addr_b()),
        NoStore,
        AlwaysReachable,
    )
    .unwrap();

    let (link_a, link_b) = MockLink::pair();
    let mut tx = endpoint_a.sender(addr_b()).unwrap();
    let mut mailbox = endpoint_b.mailbox().unwrap();

    block_on(async {
        let test = async {
            tx.send(b"").await.unwrap();
            tx.flush().await.unwrap();
            let mut buf = [0u8; 64];
            let (source, kind) = mailbox.recv(&mut buf).await.unwrap();
            assert_eq!(source.sender(), addr_a());
            assert_eq!(
                kind,
                RecvKind::Data(0),
                "empty DATA must not surface as Eos"
            );
        };
        let run_a = endpoint_a
            .run(link_a, FixedRto::new(1000), MockClock)
            .fuse();
        let run_b = endpoint_b
            .run(link_b, FixedRto::new(1000), MockClock)
            .fuse();
        pin_mut!(test, run_a, run_b);
        select_biased! {
            () = test.fuse() => {},
            r = run_a => panic!("endpoint_a.run exited: {:?}", r),
            r = run_b => panic!("endpoint_b.run exited: {:?}", r),
        }
    });
}

/// `send_eos()` produces a `RecvKind::Eos` event on the mailbox side,
/// distinct from any data event.
#[test]
fn endpoint_eos_roundtrip() {
    let pool_a = HeapBufferPool::new(64 * 1024);
    let pool_b = HeapBufferPool::new(64 * 1024);
    let endpoint_a: TestEndpoint = SrsppEndpoint::new(
        &pool_a,
        SRSPP_BUF,
        sender_config(addr_a()),
        receiver_config(addr_a()),
        NoStore,
        AlwaysReachable,
    )
    .unwrap();
    let endpoint_b: TestEndpoint = SrsppEndpoint::new(
        &pool_b,
        SRSPP_BUF,
        sender_config(addr_b()),
        receiver_config(addr_b()),
        NoStore,
        AlwaysReachable,
    )
    .unwrap();

    let (link_a, link_b) = MockLink::pair();
    let mut tx = endpoint_a.sender(addr_b()).unwrap();
    let mut mailbox = endpoint_b.mailbox().unwrap();

    block_on(async {
        let test = async {
            // Sender FIFO (bug 1) is fixed, so send + send_eos can be
            // back-to-back without the first being clobbered. The
            // receiver's `complete_message_len` is still a single
            // slot (bug 2 in CLAUDE.md), so the consumer drains the
            // data event before letting EOS arrive — recv.await yields
            // to the run loops which deliver the data, then we recv
            // before queueing more.
            tx.send(b"data").await.unwrap();
            let mut buf = [0u8; 64];
            let (_src, k1) = mailbox.recv(&mut buf).await.unwrap();
            assert_eq!(k1, RecvKind::Data(4));
            tx.send_eos().await.unwrap();
            tx.flush().await.unwrap();
            let (_src, k2) = mailbox.recv(&mut buf).await.unwrap();
            assert_eq!(k2, RecvKind::Eos);
        };
        let run_a = endpoint_a
            .run(link_a, FixedRto::new(1000), MockClock)
            .fuse();
        let run_b = endpoint_b
            .run(link_b, FixedRto::new(1000), MockClock)
            .fuse();
        pin_mut!(test, run_a, run_b);
        select_biased! {
            () = test.fuse() => {},
            r = run_a => panic!("endpoint_a.run exited: {:?}", r),
            r = run_b => panic!("endpoint_b.run exited: {:?}", r),
        }
    });
}

/// Emulates the ping/pong demo: ground (A) opens a fresh per-ping
/// connection (new sender slot, seq starts at 0 again) and tears it
/// down with EOS; sat (B) replies with pong + EOS. Validates that the
/// receiver correctly reaps closed streams on DATA-after-EOS so the
/// second and subsequent cycles are not silently dropped as
/// duplicates.
#[tokio::test(flavor = "current_thread")]
async fn endpoint_multi_cycle_ping_pong() {
    let pool_ground = HeapBufferPool::new(64 * 1024);
    let pool_sat = HeapBufferPool::new(64 * 1024);
    let endpoint_ground: TestEndpoint = SrsppEndpoint::new(
        &pool_ground,
        SRSPP_BUF,
        sender_config(addr_a()),
        receiver_config(addr_a()),
        NoStore,
        AlwaysReachable,
    )
    .unwrap();
    let endpoint_sat: TestEndpoint = SrsppEndpoint::new(
        &pool_sat,
        SRSPP_BUF,
        sender_config(addr_b()),
        receiver_config(addr_b()),
        NoStore,
        AlwaysReachable,
    )
    .unwrap();

    let (link_ground, link_sat) = MockLink::pair();

    const CYCLES: usize = 3;

    // Each side fires DATA + EOS back-to-back, matching the real
    // ground tool / ping app flow. Bug 2 used to clobber DATA when
    // EOS landed at the receiver before the mailbox drained.
    let sat_serve = async {
        let mut buf = [0u8; 64];
        for cycle in 0..CYCLES {
            let mut mailbox = endpoint_sat.mailbox().unwrap();
            let (source, k1) = mailbox.recv(&mut buf).await.unwrap();
            assert!(matches!(k1, RecvKind::Data(_)), "cycle {} ping data", cycle);
            assert_eq!(&buf[..4], b"ping", "cycle {} ping payload", cycle);
            let (_, k2) = mailbox.recv(&mut buf).await.unwrap();
            assert_eq!(k2, RecvKind::Eos, "cycle {} ping eos", cycle);
            drop(mailbox);
            let mut tx = endpoint_sat.sender(source.sender()).unwrap();
            tx.send(b"pong").await.unwrap();
            tx.send_eos().await.unwrap();
            tx.flush().await.unwrap();
            drop(tx);
        }
    };

    let ground_loop = async {
        let mut buf = [0u8; 64];
        for cycle in 0..CYCLES {
            let mut tx = endpoint_ground.sender(addr_b()).unwrap();
            assert_eq!(tx.connection_id(), cycle as u8);
            tx.send(b"ping").await.unwrap();
            tx.send_eos().await.unwrap();
            tx.flush().await.unwrap();
            drop(tx);
            let mut mailbox = endpoint_ground.mailbox().unwrap();
            let (src, k1) = mailbox.recv(&mut buf).await.unwrap();
            assert_eq!(src.sender(), addr_b(), "cycle {} pong source", cycle);
            assert!(matches!(k1, RecvKind::Data(_)), "cycle {} pong data", cycle);
            assert_eq!(&buf[..4], b"pong", "cycle {} pong payload", cycle);
            let (_, k2) = mailbox.recv(&mut buf).await.unwrap();
            assert_eq!(k2, RecvKind::Eos, "cycle {} pong eos", cycle);
            drop(mailbox);
        }
    };

    let test = async {
        futures::future::join(ground_loop, sat_serve).await;
    };
    let run_g = endpoint_ground
        .run(link_ground, FixedRto::new(1000), MockClock)
        .fuse();
    let run_s = endpoint_sat
        .run(link_sat, FixedRto::new(1000), MockClock)
        .fuse();
    pin_mut!(test, run_g, run_s);
    select_biased! {
        () = test.fuse() => {},
        r = run_g => panic!("endpoint_ground.run exited: {:?}", r),
        r = run_s => panic!("endpoint_sat.run exited: {:?}", r),
    }
}

#[test]
fn delayed_packets_do_not_enter_the_next_connection() {
    let pool_a = HeapBufferPool::new(64 * 1024);
    let pool_b = HeapBufferPool::new(64 * 1024);
    let endpoint_a: TestEndpoint = SrsppEndpoint::new(
        &pool_a,
        SRSPP_BUF,
        sender_config(addr_a()),
        receiver_config(addr_a()),
        NoStore,
        AlwaysReachable,
    )
    .unwrap();
    let endpoint_b: TestEndpoint = SrsppEndpoint::new(
        &pool_b,
        SRSPP_BUF,
        sender_config(addr_b()),
        receiver_config(addr_b()),
        NoStore,
        AlwaysReachable,
    )
    .unwrap();

    let (link_a, link_b) = MockLink::pair();
    let delayed_at_receiver = link_b.recv_queue.clone();
    let delayed_at_sender = link_a.recv_queue.clone();
    let sent_by_a = link_a.written_packets.clone();
    let sent_by_b = link_b.written_packets.clone();
    let mut mailbox = endpoint_b.mailbox().unwrap();

    block_on(async {
        let test = async {
            let mut old = endpoint_a.sender(addr_b()).unwrap();
            assert_eq!(old.connection_id(), 0);
            old.send(b"old").await.unwrap();

            let mut buffer = [0u8; 16];
            let (_, data) = mailbox.recv(&mut buffer).await.unwrap();
            assert_eq!(data, RecvKind::Data(3));
            assert_eq!(&buffer[..3], b"old");

            old.send_eos().await.unwrap();
            let (_, eos) = mailbox.recv(&mut buffer).await.unwrap();
            assert_eq!(eos, RecvKind::Eos);
            old.flush().await.unwrap();
            drop(old);

            let old_data = sent_by_a.borrow()[0].clone();
            let old_eos = sent_by_a.borrow()[1].clone();
            let old_ack = sent_by_b.borrow()[0].clone();

            let mut next = endpoint_a.sender(addr_b()).unwrap();
            assert_eq!(next.connection_id(), 1);

            delayed_at_receiver.borrow_mut().push_back(old_data);
            delayed_at_receiver.borrow_mut().push_back(old_eos);
            delayed_at_sender.borrow_mut().push_back(old_ack);

            next.send(b"new").await.unwrap();

            let (_, data) = mailbox.recv(&mut buffer).await.unwrap();
            assert_eq!(data, RecvKind::Data(3));
            assert_eq!(&buffer[..3], b"new");

            next.send_eos().await.unwrap();
            let (_, eos) = mailbox.recv(&mut buffer).await.unwrap();
            assert_eq!(eos, RecvKind::Eos);
            next.flush().await.unwrap();
            drop(next);
        };
        let run_a = endpoint_a
            .run(link_a, FixedRto::new(1000), MockClock)
            .fuse();
        let run_b = endpoint_b
            .run(link_b, FixedRto::new(1000), MockClock)
            .fuse();
        pin_mut!(test, run_a, run_b);
        select_biased! {
            () = test.fuse() => {},
            r = run_a => panic!("endpoint_a.run exited: {:?}", r),
            r = run_b => panic!("endpoint_b.run exited: {:?}", r),
        }
    });
}

#[test]
fn connection_identifiers_wrap_after_a_complete_cycle() {
    let pool_a = HeapBufferPool::new(64 * 1024);
    let pool_b = HeapBufferPool::new(64 * 1024);
    let endpoint_a: TestEndpoint = SrsppEndpoint::new(
        &pool_a,
        SRSPP_BUF,
        sender_config(addr_a()),
        receiver_config(addr_a()),
        NoStore,
        AlwaysReachable,
    )
    .unwrap();
    let endpoint_b: TestEndpoint = SrsppEndpoint::new(
        &pool_b,
        SRSPP_BUF,
        sender_config(addr_b()),
        receiver_config(addr_b()),
        NoStore,
        AlwaysReachable,
    )
    .unwrap();

    let (link_a, link_b) = MockLink::pair();
    let mut mailbox = endpoint_b.mailbox().unwrap();

    block_on(async {
        let test = async {
            let mut buffer = [0u8; 1];
            for cycle in 0..=256u16 {
                let mut sender = endpoint_a.sender(addr_b()).unwrap();
                assert_eq!(sender.connection_id(), cycle as u8);
                sender.send(&[cycle as u8]).await.unwrap();
                sender.send_eos().await.unwrap();

                let (_, data) = mailbox.recv(&mut buffer).await.unwrap();
                assert_eq!(data, RecvKind::Data(1));
                assert_eq!(buffer[0], cycle as u8);
                let (_, eos) = mailbox.recv(&mut buffer).await.unwrap();
                assert_eq!(eos, RecvKind::Eos);

                sender.flush().await.unwrap();
                drop(sender);
            }
        };
        let run_a = endpoint_a
            .run(link_a, FixedRto::new(1000), MockClock)
            .fuse();
        let run_b = endpoint_b
            .run(link_b, FixedRto::new(1000), MockClock)
            .fuse();
        pin_mut!(test, run_a, run_b);
        select_biased! {
            () = test.fuse() => {},
            r = run_a => panic!("endpoint_a.run exited: {:?}", r),
            r = run_b => panic!("endpoint_b.run exited: {:?}", r),
        }
    });
}
