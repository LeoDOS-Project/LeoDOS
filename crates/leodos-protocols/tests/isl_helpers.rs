use leodos_protocols::network::isl::address::{Address, GroundStationId, RawAddress, SpacecraftId};
use leodos_protocols::network::isl::torus::{Direction, Point, Torus};
use zerocopy::IntoBytes;

#[test]
fn spacecraft_and_ground_ids_decode_to_addresses() {
    let id = SpacecraftId::encode(2, 3, 8);

    assert_eq!(id.get(), 19);
    assert_eq!(id.to_address(4, 8), Some(Address::satellite(2, 3)));
    assert_eq!(SpacecraftId::new(32).to_address(4, 8), None);
    assert_eq!(GroundStationId(7).to_address(), Address::ground(7));
}

#[test]
fn raw_addresses_round_trip_satellite_and_ground_addresses() {
    let ground = RawAddress::from(Address::ground(5));
    assert_eq!(ground.as_bytes(), &[0, 5]);
    assert_eq!(ground.parse(), Address::ground(5));

    let satellite = RawAddress::from(Address::satellite(3, 9));
    assert_eq!(satellite.as_bytes(), &[4, 9]);
    assert_eq!(satellite.parse(), Address::satellite(3, 9));

    assert_eq!(Point::from(Address::satellite(6, 2)), Point::new(6, 2));
    assert_eq!(Point::from(Address::ground(0)), Point::new(0, 0));
    assert_eq!(Address::from(Point::new(1, 4)), Address::satellite(1, 4));
}

#[test]
fn torus_helpers_wrap_grid_positions() {
    let torus = Torus::new(3, 4);
    let point = Point::new(0, 0);

    assert_eq!(Torus::next(3, 4), 0);
    assert_eq!(Torus::prev(0, 4), 3);
    assert_eq!(Torus::distance(3, 1, 4), 2);
    assert_eq!(Torus::distance(1, 3, 4), 2);

    assert_eq!(torus.neighbor(point, Direction::North), Point::new(0, 3));
    assert_eq!(torus.neighbor(point, Direction::South), Point::new(0, 1));
    assert_eq!(torus.neighbor(point, Direction::East), Point::new(1, 0));
    assert_eq!(torus.neighbor(point, Direction::West), Point::new(2, 0));

    assert_eq!(torus.next_sat(Point::new(2, 3)), 0);
    assert_eq!(torus.prev_sat(point), 3);
    assert_eq!(torus.next_orb(Point::new(2, 3)), 0);
    assert_eq!(torus.prev_orb(point), 2);
    assert_eq!(torus.distance_sat(point, Point::new(0, 3)), 3);
    assert_eq!(torus.distance_orb(point, Point::new(2, 0)), 2);
}

#[test]
fn torus_direction_helpers_choose_shortest_wrapped_direction() {
    let torus = Torus::new(5, 6);

    assert_eq!(
        torus.direction_to_sat(Point::new(0, 0), Point::new(0, 5)),
        Direction::North,
    );
    assert_eq!(
        torus.direction_to_sat(Point::new(0, 5), Point::new(0, 1)),
        Direction::South,
    );
    assert_eq!(
        torus.direction_to_orb(Point::new(0, 0), Point::new(4, 0)),
        Direction::West,
    );
    assert_eq!(
        torus.direction_to_orb(Point::new(4, 0), Point::new(1, 0)),
        Direction::East,
    );

    assert_eq!(Direction::North.opposite(), Direction::South);
    assert_eq!(Direction::South.opposite(), Direction::North);
    assert_eq!(Direction::East.opposite(), Direction::West);
    assert_eq!(Direction::West.opposite(), Direction::East);
}
