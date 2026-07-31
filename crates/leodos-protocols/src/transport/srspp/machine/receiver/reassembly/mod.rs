//! Four implementations of the [`Reassembler`] trait:
//!
//! |                 | Dumb  | Fast             | Lite           | Packed      |
//! | --------------- | ----- | ---------------- | -------------- | ----------- |
//! | OOO insert      | Drop  | O(1)             | O(WIN)         | O(1)        |
//! | Delivery        | O(1)  | O(1) advance     | O(REASM) shift | O(MSG) copy |
//! | Per-segment use | None  | MTU (fixed)      | MTU (fixed)    | payload len |
//! | Static memory   | REASM | SLOTS×MTU+REASM | REASM          | BUF+REASM   |
//!
/// Reassembles in-order packets without retaining out-of-order packets.
pub mod dumb;
/// Fastest reassembler — O(1) insert and delivery.
pub mod fast;
/// Reassembler that uses one shared buffer.
pub mod lite;
/// Reassembler that stores out-of-order payloads contiguously.
pub mod packed;
