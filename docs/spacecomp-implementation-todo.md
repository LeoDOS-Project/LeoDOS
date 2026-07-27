# SpaceCoMP Implementation Alignment

This file tracks behavior specified by `spacecomp-system-description.tex` that
the implementation does not yet provide. Each entry must be implemented and
tested before it is marked complete.

## Job Failure Propagation

The document specifies that when application code in a Collector, Mapper, or
Reducer returns an error, that role sends a `RoleFailure` message to the same
destination that would have received its output. The receiving channel reports
the failure separately from application data. A Mapper or Reducer decides
whether it can still produce a valid result or must forward another failure.

The current node logs an error returned by application code and continues its
dispatch loop. It has no `RoleFailure` message or failure-handling state. This
can leave a later stage waiting for completion, or allow it to produce a result
without all expected data.

- [ ] Add `RoleFailure` with the role, assignment identifier, 16-bit error code,
  and optional application-defined details.
- [ ] Deliver an upstream `RoleFailure` through `Rx` as an error rather than
  application bytes.
- [ ] Implement the documented forwarding behavior for Collector, Mapper, and
  Reducer errors, including delivery to ground when no result is produced.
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

## Assignment Readiness

The document specifies that the coordinator assigns the Reducer first and waits
for `ReducerReady`, then assigns every Mapper and waits for one `MapperReady`
message from each assigned Mapper before assigning Collectors. Sending the
assignments in that order is not sufficient because messages to different
satellites can arrive in a different order.

- [ ] Add `MapperReady` and `ReducerReady`, each carrying its assignment
  identifier.
- [ ] Assign the Reducer and Mappers before the Collectors.
- [ ] Wait for `ReducerReady` and for one `MapperReady` from every assigned
  Mapper before sending Collector assignments.
- [ ] Test assignments that arrive out of order on different routes.

## Application State and Input Channels

The document specifies that one application instance is initialized when a node
starts. Collect, Map, and Reduce borrow that shared application through `&self`.
Each invocation keeps its own mutable state in its asynchronous computation.
Map and Reduce both receive an `Rx`, and each starts when its assignment arrives.

The current node keeps one application value and gives `&mut self` to each
role, so it cannot run role methods concurrently. Map is called once for each
input chunk instead of once for the assigned Mapper. The node also retains
every `MapData` message in `ReducerState` and calls Reduce only after every
Mapper has completed.

- [ ] Initialize one application instance when the node starts.
- [ ] Change Collect, Map, and Reduce from `&mut self` to `&self`.
- [ ] Call Map once for each Mapper assignment and pass it an `Rx` containing
  data from every assigned Collector.
- [ ] Start Reduce when the Reducer receives its assignment.
- [ ] Replace `ReducerState.chunks` and `QueueRx` with the receiving
  channel.
- [ ] Close the Map input after every assigned Collector channel has completed.
- [ ] Close the Reduce input after every assigned Mapper channel has completed.
- [ ] Keep receiving and delivering messages while Map and Reduce wait for
  input.

## SpaceComp Message Layout

The appendix defines message codes, assignment identifiers, payload fields,
network byte order, address encoding, and the scope of job identifiers. The
current messages do not contain assignment identifiers, `MapperReady`,
`ReducerReady`, or `RoleFailure`.

- [ ] Add assignment identifiers to all role assignments.
- [ ] Use the message codes specified in the appendix.
- [ ] Enforce job-identifier uniqueness among active jobs and allow reuse after
  completion.
- [ ] Verify every fixed payload against the appendix with byte-level tests.

## Channels and Backpressure

A local transmitting channel waits when its receiving queue is full. A message
that enters a receiving queue remains there until the receiver removes it.

SRSPP acknowledges a packet only after it has stored the packet in bounded
receive storage. The node must retain a received SpaceComp message until its
receiving channel accepts it. Once that storage is full, later packets remain
unacknowledged and SRSPP retransmits them.

- [ ] Replace the shared local-message vector with bounded receiving queues.
- [ ] Make local `Tx::send` wait for space instead of returning
  `QueueFull`.
- [ ] Remove `CollectDone`, `MapDone`, and `ResultDone` from
  the SpaceComp message types. Represent completion directly in channel state.
- [ ] Close a receiving channel after its local sender finishes or SRSPP
  reports end-of-stream, once all queued messages have been delivered.
- [ ] Add a receive operation that does not remove an SRSPP message until its
  receiving channel has accepted it.
- [ ] Test local waiting, remote retransmission, and router buffer overflow.

## Connection Identity

The current SRSPP header reserves one byte and the receiver identifies an
incoming connection only by its sender address. `StreamContext` uses the
same address-only key. An end-of-stream packet is therefore ambiguous when two
SpaceComp channels arrive from the same sender.

- [ ] Use the reserved byte as an 8-bit connection ID. Keep the four spare bits
  in the SRSPP control byte set to zero.
- [ ] Key SRSPP sender and receiver data by sender address and connection ID.
- [ ] Assign a connection ID when SpaceComp creates a remote channel, and use
  it to associate end-of-stream with the correct job and message type.
- [ ] Identify each connection by source address and connection ID.
- [ ] Retain closed receiver state long enough to acknowledge duplicate
  end-of-stream packets.
- [ ] Delay connection-ID reuse until end-of-stream is acknowledged and the
  configured reuse delay has elapsed.
- [ ] Test concurrent channels between the same two satellites.
- [ ] Test a delayed packet from an old connection after its ID becomes
  available for reuse.

## Capacity Configuration

The document specifies that each mission configures the amount of capacity that
SpaceCoMP reserves. The current `start()` method hard-codes the SRSPP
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

## Sequence Counts and End of Stream

The document specifies that SRSPP sequence counts advance modulo 16384, that a
window contains no more than 8192 counts, and that end-of-stream consumes the
next sequence count and is retransmitted until acknowledged.

- [ ] Apply modular sequence comparisons consistently in sender, receiver, and
  acknowledgment processing.
- [ ] Reject a configured window larger than 8192 packets.
- [ ] Process end-of-stream only after all preceding packets have arrived.
- [ ] Keep acknowledging duplicate end-of-stream packets after the receiving
  channel closes.
- [ ] Test sequence wraparound with data, acknowledgments, and end-of-stream.

## Plan Construction

Review of the planner found three differences from the design described in the
report.

- [x] Correct the AOI projection so orbital-plane and satellite indices use
  the axes described by the constellation grid.
- [x] Assign only Mapper satellites that receive at least one Collector
  assignment.
- [x] Include the Map and Reduce reduction factors in the estimated
  communication volume and job cost.

## Transfer Frames

The SpaceCoMP profile places complete Space Packets in TC, TM, and AOS transfer
frames. It does not split one Space Packet between frames.

- [ ] Enforce the complete-packet rule in the frame writers used by SpaceCoMP.
- [ ] Test several packets in one frame and rejection when the next complete
  packet does not fit.

## Coverage Scope

The coverage section says that the evaluation includes the LeoDOS protocol and
cFS code used by SpaceCoMP. The current coverage filter omits routing, the
router app, transfer-frame processing, and SDLS.

- [ ] Include every protocol and cFS path used by the intended SpaceCoMP
  communication stack.
- [ ] Regenerate the report after the implementation-alignment work is complete.

## End-to-End Demo

The implementation changes are complete only when the WordCount demo still
runs from job submission through result delivery.

- [ ] Run `make spacecomp-wordcount-smoke` after the implementation-alignment
  work is complete.
- [ ] Verify that the Collectors, Mappers, and Reducer finish and that the
  expected result returns to ground.
