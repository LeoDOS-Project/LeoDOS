#![cfg(feature = "std")]

use core::cell::Cell;
use core::cell::RefCell;
use core::future::Future;
use core::task::Context;
use core::task::Poll;
use std::collections::VecDeque;
use std::rc::Rc;

use futures::executor::block_on;
use futures::future::poll_fn;
use futures::task::noop_waker;
use leodos_protocols::buffer_pool::HeapBufferPool;
use leodos_protocols::datalink::DatalinkRead;
use leodos_protocols::datalink::DatalinkWrite;
use leodos_protocols::network::NetworkRead;
use leodos_protocols::network::isl::address::Address;
use leodos_protocols::network::isl::routing::Router;
use leodos_protocols::network::isl::routing::RouterError;
use leodos_protocols::network::isl::routing::algorithm::RoutingAlgorithm;
use leodos_protocols::network::isl::routing::packet::IslRoutingTelecommand;
use leodos_protocols::network::isl::torus::Direction;
use leodos_protocols::network::isl::torus::Hop;
use leodos_protocols::network::isl::torus::Point;
use leodos_protocols::network::spp::Apid;
use leodos_protocols::utils::clock::FixedClock;
use zerocopy::IntoBytes;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct MockError;

impl core::fmt::Display for MockError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("mock link error")
    }
}

impl core::error::Error for MockError {}

#[derive(Clone)]
struct MockReader {
    packets: Rc<RefCell<VecDeque<Vec<u8>>>>,
}

impl DatalinkRead for MockReader {
    type Error = MockError;

    async fn read(&mut self, buffer: &mut [u8]) -> Result<usize, Self::Error> {
        poll_fn(|_| {
            let Some(packet) = self.packets.borrow_mut().pop_front() else {
                return Poll::Pending;
            };
            buffer[..packet.len()].copy_from_slice(&packet);
            Poll::Ready(Ok(packet.len()))
        })
        .await
    }
}

#[derive(Clone)]
struct MockWriter {
    packets: Rc<RefCell<VecDeque<Vec<u8>>>>,
    blocked: Rc<Cell<bool>>,
    failed: Rc<Cell<bool>>,
}

impl DatalinkWrite for MockWriter {
    type Error = MockError;

    async fn write(&mut self, packet: &[u8]) -> Result<(), Self::Error> {
        poll_fn(|_| {
            if self.failed.get() {
                Poll::Ready(Err(MockError))
            } else if self.blocked.get() {
                Poll::Pending
            } else {
                self.packets.borrow_mut().push_back(packet.to_vec());
                Poll::Ready(Ok(()))
            }
        })
        .await
    }
}

type MockLink = (MockReader, MockWriter);

struct MockLinkHandle {
    input: Rc<RefCell<VecDeque<Vec<u8>>>>,
    output: Rc<RefCell<VecDeque<Vec<u8>>>>,
    blocked: Rc<Cell<bool>>,
    failed: Rc<Cell<bool>>,
}

fn mock_link() -> (MockLink, MockLinkHandle) {
    let input = Rc::new(RefCell::new(VecDeque::new()));
    let output = Rc::new(RefCell::new(VecDeque::new()));
    let blocked = Rc::new(Cell::new(false));
    let failed = Rc::new(Cell::new(false));
    (
        (
            MockReader {
                packets: input.clone(),
            },
            MockWriter {
                packets: output.clone(),
                blocked: blocked.clone(),
                failed: failed.clone(),
            },
        ),
        MockLinkHandle {
            input,
            output,
            blocked,
            failed,
        },
    )
}

struct RouteNorth;

impl RoutingAlgorithm for RouteNorth {
    fn route(&self, _current: Point, _target: Address, _time_s: u32) -> Hop {
        Hop::Isl(Direction::North)
    }
}

fn packet(payload: u8) -> Vec<u8> {
    let mut buffer = [0u8; 32];
    let packet = IslRoutingTelecommand::builder()
        .buffer(&mut buffer)
        .apid(Apid::new(0x42).unwrap())
        .function_code(0)
        .target(Address::satellite(0, 1))
        .payload_len(1)
        .build()
        .unwrap();
    packet.payload_mut()[0] = payload;
    packet.as_bytes().to_vec()
}

#[test]
fn router_overflow_drops_the_later_packet() {
    block_on(async {
        const MTU: usize = 64;
        const ROUTER_QUEUE_BYTES: usize = 16;

        let (north, north_handle) = mock_link();
        let (south, south_handle) = mock_link();
        let (east, _) = mock_link();
        let (west, _) = mock_link();
        let (ground, _) = mock_link();

        north_handle.blocked.set(true);
        let first = packet(1);
        let second = packet(2);
        south_handle.input.borrow_mut().push_back(first.clone());
        south_handle.input.borrow_mut().push_back(second);

        let pool = HeapBufferPool::new(10 * MTU);
        let mut router: Router<_, _, _, _, _, ROUTER_QUEUE_BYTES> = Router::builder()
            .pool(&pool)
            .mtu(MTU)
            .north(north)
            .south(south)
            .east(east)
            .west(west)
            .ground(ground)
            .address(Address::satellite(0, 0))
            .algorithm(RouteNorth)
            .clock(FixedClock::new(0))
            .build()
            .unwrap();

        let mut local = [0u8; MTU];
        let mut route = core::pin::pin!(router.read(&mut local));
        let waker = noop_waker();
        let mut context = Context::from_waker(&waker);

        assert!(matches!(route.as_mut().poll(&mut context), Poll::Pending));
        assert!(north_handle.output.borrow().is_empty());

        north_handle.blocked.set(false);
        assert!(matches!(route.as_mut().poll(&mut context), Poll::Pending));

        let output = north_handle.output.borrow();
        assert_eq!(output.len(), 1);
        assert_eq!(output.front().unwrap(), &first);
    });
}

#[test]
fn router_keeps_a_packet_queued_after_a_link_write_error() {
    block_on(async {
        const MTU: usize = 64;
        const ROUTER_QUEUE_BYTES: usize = 64;

        let (north, north_handle) = mock_link();
        let (south, south_handle) = mock_link();
        let (east, _) = mock_link();
        let (west, _) = mock_link();
        let (ground, _) = mock_link();

        let expected = packet(1);
        south_handle.input.borrow_mut().push_back(expected.clone());
        north_handle.failed.set(true);

        let pool = HeapBufferPool::new(10 * MTU);
        let mut router: Router<_, _, _, _, _, ROUTER_QUEUE_BYTES> = Router::builder()
            .pool(&pool)
            .mtu(MTU)
            .north(north)
            .south(south)
            .east(east)
            .west(west)
            .ground(ground)
            .address(Address::satellite(0, 0))
            .algorithm(RouteNorth)
            .clock(FixedClock::new(0))
            .build()
            .unwrap();

        let mut local = [0u8; MTU];
        let error = router.read(&mut local).await.unwrap_err();
        assert!(matches!(error, RouterError::NorthWrite(MockError)));
        assert!(north_handle.output.borrow().is_empty());

        north_handle.failed.set(false);
        let mut route = core::pin::pin!(router.read(&mut local));
        let waker = noop_waker();
        let mut context = Context::from_waker(&waker);
        assert!(matches!(route.as_mut().poll(&mut context), Poll::Pending));
        assert_eq!(north_handle.output.borrow().front(), Some(&expected));
    });
}
