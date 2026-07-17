# SpaceCoMP Implementation Alignment

This file tracks behavior specified by `spacecomp-system-description.tex` that
the implementation does not yet provide. Each entry must be implemented and
tested before it is marked complete.

## Job Failure Propagation

The document specifies that when application code in a Collector, Mapper, or
Reducer returns an error, that role sends a failure indication to the same
destination that would have received its output. A Mapper or Reducer receiving
that indication decides whether it can still produce a valid result or must
forward the failure.

The current node logs an error returned by application code and continues its
dispatch loop. It has no failure message type or failure-handling state. This
can leave a later stage waiting for completion, or allow it to produce a result
without all expected data.

- [ ] Add a SpaceCoMP failure indication and implement the documented behavior
  for Collector, Mapper, and Reducer errors.
- [ ] Prevent a failed job from producing a partial result unless the receiving
  application explicitly decides that the available input is sufficient.

## Direct Result Routing

The document specifies that a reducer assignment contains the address of the
ground station that should receive the result. The Reducer sends its result to
that address, and ISL routing selects the satellite that forwards it to ground.

The current coordinator instead puts its own satellite address in
`AssignReducerPayload::los_addr`. The Reducer sends the result to the
coordinator, which relays it to the address from which the job was submitted.

- [ ] Replace the reducer assignment's `los_addr` with the target ground-station
  address.
- [ ] Pass the submitting ground address into plan assignment and send the
  reducer output directly to that address.
- [ ] Remove the coordinator's result relay after direct routing is in place.
- [ ] Test direct result delivery for both reducer-placement policies.

## Incremental Reducer Input

The node currently retains every \code{MapData} message in \code{ReducerState}
and calls \code{Reduce} only after every Mapper has completed. A Reducer should
start when it receives its assignment. Its receiving channel should deliver
mapper output as messages arrive and report completion only after every assigned
Mapper has completed its channel.

The node must continue receiving and delivering messages while a Reduce method
waits for input. Otherwise, a Mapper and Reducer assigned to the same satellite
can block each other.

- [ ] Start \code{Reduce} when the Reducer receives its assignment.
- [ ] Replace \code{ReducerState.chunks} and \code{QueueRx} with the receiving
  channel.
- [ ] Close that channel after every assigned Mapper has completed.
- [ ] Change SpaceComp role methods from \code{\&mut self} to \code{\&self}
  after initialization, so the dispatcher and role methods can run together.

## Channels and Backpressure

A local transmitting channel waits when its receiving queue is full. A message
that enters a receiving queue remains there until the receiver removes it.

SRSPP acknowledges a packet only after it has stored the packet in bounded
receive storage. The node must retain a received SpaceComp message until its
receiving channel accepts it. Once that storage is full, later packets remain
unacknowledged and SRSPP retransmits them.

- [ ] Replace the shared local-message vector with bounded receiving queues.
- [ ] Make local \code{Tx::send} wait for space instead of returning
  \code{QueueFull}.
- [ ] Add a receive operation that does not remove an SRSPP message until its
  receiving channel has accepted it.
- [ ] Test local waiting, remote retransmission, and router buffer overflow.

## Connection Identity

The current SRSPP header reserves one byte and the receiver identifies an
incoming connection only by its sender address. \code{StreamContext} uses the
same address-only key. An end-of-stream packet is therefore ambiguous when two
SpaceComp channels arrive from the same sender.

- [ ] Use the reserved byte as an 8-bit connection ID. Keep the four spare bits
  in the SRSPP control byte set to zero.
- [ ] Key SRSPP sender and receiver data by sender address and connection ID.
- [ ] Assign a connection ID when SpaceComp creates a remote channel, and use
  it to associate end-of-stream with the correct job and message type.
- [ ] Test concurrent channels between the same two satellites.

## Capacity Configuration

The document specifies that each mission configures the amount of capacity that
SpaceCoMP reserves. The current \code{start()} method hard-codes the SRSPP
defaults, and the limits for active roles and local messages are private
constants.

- [ ] Expose every SpaceCoMP and SRSPP capacity as mission configuration.
- [ ] Reject a job plan before assignment when it would exceed the limits of a
  satellite selected for that job.

## Packed Receiver Retention

`PackedReceiver::deliver_buffered()` clears its temporary byte storage after it
processes an in-order packet, even when a later out-of-order packet remains
stored. A later packet can reuse those bytes and overwrite the payload of the
acknowledged packet.

- [ ] Preserve every out-of-order payload until it has been appended to the
  reassembly buffer.
- [ ] Derive temporary storage capacity from the receive window and maximum
  packet payload.
- [ ] Add a test with two missing packets, where a saved payload must survive
  the arrival of a later out-of-order packet.

## Selective ACK Bitmap

The selective bitmap represents the 16 sequence counts immediately after the
cumulative ACK. The receiver currently places an out-of-order packet one bit
earlier than the sender expects, so the sender associates that bit with the
wrong sequence count.

- [ ] Make the sender and receiver use the same sequence count for each bitmap
  position.
- [ ] Test selective acknowledgments with one or more gaps before received
  packets.

## Completed Message Retention

One SRSPP connection may carry multiple messages. Packets from a later message
may therefore arrive before the receiving application has consumed an earlier
completed message. The current receivers retain only one completed message in
the reassembly buffer. Processing another complete message can overwrite the
first message before it is consumed.

- [ ] Retain every completed message until the receiving application consumes
  it.
- [ ] Apply backpressure when no storage is available for another completed
  message instead of acknowledging data that cannot be retained.
- [ ] Test two messages arriving before the first is consumed, including both
  unsegmented and segmented messages.

## Incremental Segmentation

The document specifies that SRSPP creates packets as sliding-window slots become
available. The current sender tries to create every packet for a message in one
operation. A message that requires more packets than the available slots can
therefore return `WindowFull` after its first packets have already been
queued.

- [ ] Continue segmenting a message as acknowledgments release window slots.
- [ ] Avoid leaving part of a message queued when segmentation returns an
  error.
- [ ] Test a message that requires more packets than the sliding window holds.

## Reliable Retransmission Default

The document specifies that SRSPP retransmits an unacknowledged packet until it
is acknowledged unless a mission configures a finite limit. The implementation
currently configures SpaceCoMP to stop after three retransmissions. Failure at
that limit is logged by one driver and ignored by the other instead of being
returned to the sender.

- [ ] Represent the retransmission limit as optional, with no limit by default.
- [ ] Remove the three-retransmission limit from the SpaceCoMP configuration.
- [ ] Prevent the retransmission counter from overflowing when no limit is set.
- [ ] Return a delivery error to the sender when a configured finite limit is
  reached.
- [ ] Test unlimited retransmissions and error propagation for a finite limit.
