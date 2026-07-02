use leodos_protocols::network::isl::address::Address;
use leodos_protocols::transport::srspp::dtn::{
    AlwaysReachable, DiscardPolicy, DiscardReason, MessageStore, NoStore, Reachable, SilentDiscard,
    StoreResult,
};

#[test]
fn no_store_rejects_writes_and_has_no_pending_messages() {
    let mut store = NoStore;
    let target = Address::ground(3);

    assert_eq!(store.write(target, b"payload", 60, 100), StoreResult::Full);
    assert_eq!(store.read(target, &mut [0u8; 16]), None);
    assert_eq!(store.peek_size(target), None);
    assert_eq!(store.pending_targets(), 0);

    store.expire(200);
    assert_eq!(store.pending_targets(), 0);
}

#[test]
fn always_reachable_reports_every_target_reachable() {
    let reachable = AlwaysReachable;
    let origin = Address::satellite(0, 1);

    assert!(reachable.is_reachable(origin, Address::satellite(2, 3)));
    assert!(reachable.is_reachable(origin, Address::ground(0)));
    assert_eq!(
        reachable.seconds_until_contact(origin, Address::ground(0)),
        None
    );
}

#[test]
fn silent_discard_accepts_all_discard_reasons() {
    let mut discard = SilentDiscard;
    let target = Address::ground(1);

    discard.on_discard(target, b"expired", DiscardReason::Expired);
    discard.on_discard(target, b"late", DiscardReason::WontSurviveUntilContact);
    discard.on_discard(target, b"full", DiscardReason::StoreFull);
}
