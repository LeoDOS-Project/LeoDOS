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

`RoleFailure` now carries an application error to the next assigned role.
Receiving application code decides whether the remaining input is sufficient
or whether to return another error. A Reducer error is sent to ground.

- [x] Add `RoleFailure` with the role, assignment identifier, 16-bit error code,
  and optional application-defined details.
- [x] Deliver an upstream `RoleFailure` through `Rx` as an error rather than
  application bytes.
- [x] Implement the documented forwarding behavior for Collector, Mapper, and
  Reducer errors, including delivery to ground when no result is produced.
- [x] Prevent a failed job from producing a partial result unless the receiving
  application explicitly decides that the available input is sufficient.

## Direct Result Routing

The document specifies that a reducer assignment contains the address of the
ground station that should receive the result. The Reducer sends its result to
that address, and ISL routing selects the satellite that forwards it to ground.

The Reducer now receives the submitting ground-station address and sends the
result there directly. A regression test verifies that the coordinator retains
this address for both reducer-placement policies.

- [x] Replace the reducer assignment's `los_addr` with the target ground-station
  address.
- [x] Pass the submitting ground address into plan assignment and send the
  reducer output directly to that address.
- [x] Remove the coordinator's result relay after direct routing is in place.
- [x] Return result acknowledgments to the Reducer that sent the result.
- [x] Test direct result delivery for both reducer-placement policies.

## Assignment Readiness

The coordinator assigns one submitted job at a time. Other submitted jobs wait
in a queue, while jobs whose assignments have finished continue running. For
the job being assigned, the coordinator assigns the Reducer and waits for
`ReducerReady`. It then assigns one Mapper and waits for its `MapperReady`
message before assigning the next. Collector assignments are sent after every
Mapper is ready. The plan is discarded after these assignments have been sent.

- [x] Add `MapperReady` and `ReducerReady`, each carrying its assignment
  identifier.
- [x] Assign one job at a time while allowing assigned jobs to run
  concurrently.
- [x] Close and reuse each SRSPP connection used for assignment or readiness.
- [x] Retain one plan while assigning a job and discard it after sending the
  Collector assignments.
- [x] Assign Mappers sequentially and wait for each `MapperReady` message
  before assigning the next Mapper.
- [x] Test assignments that arrive out of order on different routes.

## Collector Assignment Context

Each selected Collector contributes one partition: the data it acquires for the
job's geographic AOI. The coordinator does not divide the AOI into artificial
rectangles. A Collector assignment carries the complete AOI and a partition
identifier, and the Collect method receives both through
`CollectAssignment`.

- [x] Define the relation between Collectors, data partitions, and the job AOI.
- [x] Include the job AOI and partition identifier in each Collector assignment.
- [x] Expose the assignment through the Collect interface.
- [x] Test Collector assignments for ordinary and longitude-wrapping AOIs.

## Application State and Input Channels

The document specifies that one application instance is initialized when a node
starts. Collect, Map, and Reduce borrow that shared application through `&self`.
Each invocation keeps its own mutable state in its asynchronous computation.
Map and Reduce both receive an `Rx`, and each starts when its assignment arrives.

The node now initializes one application instance and runs role methods
concurrently. Each Mapper and Reducer starts when assigned and receives input
through an `Rx`.

- [x] Initialize one application instance when the node starts.
- [x] Change Collect, Map, and Reduce from `&mut self` to `&self`.
- [x] Call Map once for each Mapper assignment and pass it an `Rx` containing
  data from every assigned Collector.
- [x] Start Reduce when the Reducer receives its assignment.
- [x] Replace `ReducerState.chunks` and `QueueRx` with the receiving
  channel.
- [x] Close the Map input after every assigned Collector channel has completed.
- [x] Close the Reduce input after every assigned Mapper channel has completed.
- [x] Keep receiving and delivering messages while Map and Reduce wait for
  input.

## SpaceComp Message Layout

The appendix defines message codes, assignment identifiers, payload fields,
network byte order, address encoding, and the scope of job identifiers.
Assignment identifiers, readiness messages, and `RoleFailure` are implemented.
Ground-side job-identifier tracking and complete byte-level verification are
implemented.

- [x] Add assignment identifiers to all role assignments.
- [x] Use the message codes specified in the appendix.
- [x] Enforce job-identifier uniqueness among active jobs and allow reuse after
  completion.
- [x] Verify every fixed payload against the appendix with byte-level tests.

## Channels and Backpressure

A local transmitting channel waits when its receiving queue is full. A message
that enters a receiving queue remains there until the receiver removes it.

SRSPP acknowledges a packet only after it has stored the packet in bounded
receive storage. The node must retain a received SpaceComp message until its
receiving channel accepts it. Once that storage is full, later packets remain
unacknowledged and SRSPP retransmits them.

- [x] Use bounded receiving queues for role data delivered locally.
- [x] Make local `Tx::send` wait for space instead of returning
  `QueueFull`.
- [x] Remove `CollectDone`, `MapDone`, and `ResultDone` from
  the SpaceComp message types. Represent completion directly in channel state.
- [x] Close a receiving channel after its local sender finishes or SRSPP
  reports end-of-stream, once all queued messages have been delivered.
- [x] Add a receive operation that does not remove an SRSPP message until its
  receiving channel has accepted it.
- [x] Test local waiting, remote retransmission, and router buffer overflow.

## Connection Identity

The SRSPP header contains an eight-bit connection ID. Sender and receiver state
is keyed by sender address and connection ID, which permits concurrent
connections between the same two addresses. Connection IDs are assigned
sequentially for each sender and receiver and wrap after 255. The protocol
assumes that packets from an earlier use have been delivered or discarded
before the same ID is assigned again.

- [x] Use the reserved byte as an 8-bit connection ID. Keep the four spare bits
  in the SRSPP control byte set to zero.
- [x] Key SRSPP sender and receiver data by sender address and connection ID.
- [x] Assign a connection ID when SpaceComp creates a remote channel, and use
  it to associate end-of-stream with the correct job and message type.
- [x] Identify each connection by source address and connection ID.
- [x] Assign connection IDs sequentially for each sender and receiver, wrapping
  from 255 to 0.
- [x] Remove the connection reuse delay from SRSPP and SpaceCoMP configuration.
- [x] Retain enough information about closed connections to reject delayed
  packets until their connection IDs wrap.
- [x] Test concurrent channels between the same two satellites.
- [x] Test that delayed Data, ACK, and end-of-stream packets are rejected before
  reuse and that delivery continues after connection-ID wraparound.

## Capacity Configuration

The document specifies that each mission configures the amount of capacity that
SpaceCoMP reserves. `start()` uses the documented defaults, while
`start_with_limits()` accepts the capacities selected by a mission.

- [x] Expose every SpaceCoMP and SRSPP capacity as mission configuration.
- [x] Reject a job plan before assignment when it would exceed the limits of a
  satellite selected for that job.

## Packed Reassembler Retention

`PackedReassembler::deliver_buffered()` previously cleared its temporary byte
storage after it processed an in-order packet, even when a later out-of-order
packet remained stored. A later packet could reuse those bytes and overwrite
the payload of the acknowledged packet.

- [x] Preserve every out-of-order payload until it has been appended to the
  reassembly buffer.
- [x] Compact the temporary buffer after payloads have been appended to the
  reassembly buffer.
- [x] Add a test with two missing packets, where a saved payload must survive
  the arrival of a later out-of-order packet.

## Reassembler Storage

The receive window limits the number of packets in flight, while each
reassembler independently determines how many out-of-order packets it retains.
A packet that cannot be retained remains unacknowledged and is retransmitted by
the sender.

- [x] Add a Dumb Receiver that discards every out-of-order packet.
- [x] Configure the Fast Receiver with a number of fixed-size temporary slots
  that may be smaller than the receive window.
- [x] Configure the Packed Receiver with a temporary byte capacity that may be
  smaller than one receive window.
- [x] Leave an out-of-order packet unacknowledged when the selected receiver has
  no storage available for it.
- [x] Test reassembly after a previously discarded packet is retransmitted.

## Selective ACK Bitmap

The selective bitmap represents the 16 sequence counts immediately after the
cumulative ACK. The receiver previously placed an out-of-order packet one bit
earlier than the sender expected, so the sender associated that bit with the
wrong sequence count.

- [x] Make the sender and receiver use the same sequence count for each bitmap
  position.
- [x] Test selective acknowledgments with one or more gaps before received
  packets.

## Completed Message Retention

One SRSPP connection may carry multiple messages. Packets from a later message
may therefore arrive before the receiving application has consumed an earlier
completed message. SRSPP retains the completed message and holds later packets
in the receive window until the application consumes it. Reassembly then
continues from the retained packets.

- [x] Retain a completed message until the receiving application consumes it.
- [x] Apply backpressure when no storage is available for later packets instead
  of acknowledging data that cannot be retained.
- [x] Acknowledge a retained packet without waiting for the earlier message to
  be consumed.
- [x] Test two messages arriving before the first is consumed, including both
  unsegmented and segmented messages.

## Incremental Segmentation

The document specifies that SRSPP creates packets as sliding-window slots become
available. The current sender tries to create every packet for a message in one
operation. A message that requires more packets than the available slots can
therefore return `WindowFull` after its first packets have already been
queued.

- [x] Continue segmenting a message as acknowledgments release window slots.
- [x] Avoid leaving part of a message queued when segmentation returns an
  error.
- [x] Test a message that requires more packets than the sliding window holds.

## Reliable Retransmission Default

The document specifies that SRSPP retransmits an unacknowledged packet until it
is acknowledged unless a mission configures a finite limit. Unlimited
retransmission is now the default, and both drivers return an error when a
configured finite limit is reached.

- [x] Represent the retransmission limit as optional, with no limit by default.
- [x] Remove the three-retransmission limit from the SpaceCoMP configuration.
- [x] Prevent the retransmission counter from overflowing when no limit is set.
- [x] Return a delivery error to the sender when a configured finite limit is
  reached.
- [x] Test unlimited retransmissions and error propagation for a finite limit.

## Sequence Counts and End of Stream

The document specifies that SRSPP sequence counts advance modulo 16384, that a
window contains no more than 8192 counts, and that end-of-stream consumes the
next sequence count and is retransmitted until acknowledged.

- [x] Apply modular sequence comparisons consistently in sender, receiver, and
  acknowledgment processing.
- [x] Reject a configured window larger than 8192 packets.
- [x] Process end-of-stream only after all preceding packets have arrived.
- [x] Keep acknowledging duplicate end-of-stream packets after the receiving
  channel closes.
- [x] Test sequence wraparound with data, acknowledgments, and end-of-stream.

## Plan Construction

Review of the planner found three differences from the design described in the
report.

- [x] Correct the AOI projection so orbital-plane and satellite indices use
  the axes described by the constellation grid.
- [x] Assign only Mapper satellites that receive at least one Collector
  assignment.
- [x] Include the Map and Reduce reduction factors in the estimated
  communication volume and job cost.

## Constellation Configuration

The system description specifies one constellation configuration shared by
every satellite. It includes the orbital-plane count, satellites per plane,
altitude, inclination, phasing, initial RAAN, and a reference time. Planning and
routing use the current time relative to that reference.

`SpaceCompConfig` and `Shell` currently include only the orbital-plane count,
satellites per plane, altitude, and inclination. Projection assumes zero
phasing and zero initial RAAN, while plan construction projects the AOI using
the constellation position at time zero. The SpaceCoMP app and router also
construct their constellation descriptions separately.

- [ ] Add phasing, initial RAAN, and reference time to the constellation
  configuration.
- [ ] Supply the current synchronized time when planning a job.
- [ ] Project the AOI using the constellation position at that time.
- [ ] Use the same constellation configuration for planning and routing.
- [ ] Test nonzero phasing and initial RAAN at several times.

## Transfer Frames

The SpaceCoMP profile places complete Space Packets in TC, TM, and AOS transfer
frames. It does not split one Space Packet between frames.

- [x] Enforce the complete-packet rule in the frame writers used by SpaceCoMP.
- [x] Test several packets in one frame and rejection when the next complete
  packet does not fit.
- [x] Insert and remove SDLS fields around the frame data while preserving an
  existing frame trailer and updating variable-length frame headers.

## cFE Telemetry Secondary Header

cFE telemetry packets use a six-byte timestamp as their secondary header.
`TelemetrySecondaryHeader` now stores the timestamp in exactly six bytes.

- [x] Change `TelemetrySecondaryHeader` to the six-byte cFE format and update
  its tests.

## Coverage Scope

The coverage section says that the evaluation includes the LeoDOS protocol and
cFS code used by SpaceCoMP. The current coverage filter omits routing, the
router app, transfer-frame processing, and SDLS.

- [x] Include every protocol and cFS path used by the intended SpaceCoMP
  communication stack.
- [x] Regenerate the report after the implementation-alignment work is complete.

## End-to-End Demo

The implementation changes are complete only when the WordCount demo still
runs from job submission through result delivery.

- [x] Run `make spacecomp-wordcount-smoke` after the implementation-alignment
  work is complete.
- [x] Verify that the Collectors, Mappers, and Reducer finish and that the
  expected result returns to ground.
