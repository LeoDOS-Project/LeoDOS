//! Four backends behind the same [`ReceiverBackend`] trait:
//!
//! |                 | Dumb  | Fast             | Lite           | Packed      |
//! | --------------- | ----- | ---------------- | -------------- | ----------- |
//! | OOO insert      | Drop  | O(1)             | O(WIN)         | O(1)        |
//! | Delivery        | O(1)  | O(1) advance     | O(REASM) shift | O(MSG) copy |
//! | Per-segment use | None  | MTU (fixed)      | MTU (fixed)    | payload len |
//! | Static memory   | REASM | SLOTS×MTU+REASM | REASM          | BUF+REASM   |
//!
//! [`ReceiverMachine`] is a type alias for [`PackedReceiver`].
/// Reassembles in-order packets without retaining out-of-order packets.
pub mod dumb;
/// Fastest backend — O(1) insert and delivery.
pub mod fast;
/// Half-memory backend — single shared buffer.
pub mod lite;
/// Packed backend — efficient for small payloads.
pub mod packed;
