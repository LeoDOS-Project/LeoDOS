//! SpaceCoMP message format.
//!
//! Used to submit jobs, assign roles, exchange role data, report failures,
//! and return results.

use bon::bon;
use core::mem::size_of;

use zerocopy::network_endian::U16;
use zerocopy::network_endian::U32;
use zerocopy::FromBytes;
use zerocopy::Immutable;
use zerocopy::IntoBytes;
use zerocopy::KnownLayout;
use zerocopy::Unaligned;

use leodos_protocols::network::isl::address::Address;
use leodos_protocols::network::isl::address::RawAddress;
use leodos_protocols::network::isl::geo::GeoAoi;
use leodos_protocols::network::isl::geo::LatLon;

/// Payload for [`SpaceCompMessageType::SubmitJob`].
pub type SubmitJobPayload = crate::job::Job;

/// Message types for the SpaceCoMP MapReduce protocol.
///
/// A job proceeds in phases: the coordinator assigns roles to
/// satellites, collectors send data chunks to mappers, mappers
/// forward intermediate results to the reducer, and the reducer
/// sends the final result to ground.
///
/// ```text
///  Coordinator             Collector         Mapper         Reducer       Ground
///      │                       │                │               │             │
///      ├─ AssignCollector ────►│                │               │             │
///      ├─ AssignMapper ────────┼───────────────►│               │             │
///      ├─ AssignReducer ───────┼────────────────┼──────────────►│             │
///      │                       │                │               │             │
///      │                       ├─ CollectData ─►│               │             │
///      │                       │                ├─ MapData ───►│             │
///      │                       │                │               ├─ JobResult ►│
/// ```
#[repr(u8)]
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum SpaceCompMessageType {
    /// Ground station submits a new MapReduce job to the coordinator.
    SubmitJob = 0x00,
    /// Coordinator assigns the collector role to a satellite.
    AssignCollector = 0x01,
    /// Coordinator assigns the mapper role to a satellite.
    AssignMapper = 0x02,
    /// Coordinator assigns the reducer role to a satellite.
    AssignReducer = 0x03,
    /// An assigned mapper is ready to receive collector output.
    MapperReady = 0x04,
    /// The assigned reducer is ready to receive mapper output.
    ReducerReady = 0x05,
    /// Collector output consumed by mapper roles.
    CollectData = 0x10,
    /// Mapper output consumed by reducer roles.
    MapData = 0x11,
    /// Application code failed while executing an assigned role.
    RoleFailure = 0x20,
    /// Reducer output returned to ground.
    JobResult = 0x30,
}

impl TryFrom<u8> for SpaceCompMessageType {
    type Error = ();
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0x00 => Ok(Self::SubmitJob),
            0x01 => Ok(Self::AssignCollector),
            0x02 => Ok(Self::AssignMapper),
            0x03 => Ok(Self::AssignReducer),
            0x04 => Ok(Self::MapperReady),
            0x05 => Ok(Self::ReducerReady),
            0x10 => Ok(Self::CollectData),
            0x11 => Ok(Self::MapData),
            0x20 => Ok(Self::RoleFailure),
            0x30 => Ok(Self::JobResult),
            _ => Err(()),
        }
    }
}

/// Application-level SpaceCoMP message: header + variable payload.
///
/// This is a zero-copy view over the data delivered by the transport
/// layer (SRSPP). Lower-layer headers (SPP, SRSPP, ISL) have already
/// been stripped; only the SpaceCoMP header and role-specific payload
/// remain.
///
/// ```text
/// +------------------------------------+---------+
/// | Field Name                         | Size    |
/// +------------------------------------+---------+
/// | Message type                       | 8 bits  |
/// | Reserved                           | 8 bits  |
/// | Job ID                             | 16 bits |
/// | -- Payload (Variable) ------------ | ------- |
/// | Role-specific payload              | 0-N     |
/// |                                    | bytes   |
/// +------------------------------------+---------+
/// ```
#[repr(C, packed)]
#[derive(FromBytes, IntoBytes, Unaligned, KnownLayout, Immutable)]
pub struct SpaceCompMessage {
    header: SpaceCompHeader,
    payload: [u8],
}

const fn const_max(sizes: &[usize]) -> usize {
    let mut max = 0;
    let mut i = 0;
    while i < sizes.len() {
        if sizes[i] > max {
            max = sizes[i];
        }
        i += 1;
    }
    max
}

impl SpaceCompMessage {
    /// Size of the fixed SpaceCoMP header in bytes.
    pub const HEADER_SIZE: usize = size_of::<SpaceCompHeader>();

    /// Max message size for dispatch (header + largest receivable payload).
    pub const MAX_DISPATCH_SIZE: usize = Self::HEADER_SIZE
        + const_max(&[
            size_of::<SubmitJobPayload>(),
            size_of::<AssignCollectorPayload>(),
            size_of::<AssignMapperPayload>(),
            size_of::<AssignReducerPayload>(),
        ]);

    /// Max message size for assignment commands (header + largest assignment payload).
    pub const MAX_ASSIGN_SIZE: usize = Self::HEADER_SIZE
        + const_max(&[
            size_of::<AssignCollectorPayload>(),
            size_of::<AssignMapperPayload>(),
            size_of::<AssignReducerPayload>(),
        ]);

    /// Parses a SpaceCoMP message from a byte slice.
    pub fn parse(bytes: &[u8]) -> Result<&Self, ParseError> {
        Self::ref_from_bytes(bytes).map_err(|_| ParseError::Message)
    }

    /// Returns the message type from the header.
    pub fn message_type(&self) -> Result<SpaceCompMessageType, ParseError> {
        self.header
            .message_type()
            .map_err(|_| ParseError::InvalidMessageType)
    }

    /// Returns the job identifier from the header.
    pub fn job_id(&self) -> u16 {
        self.header.job_id()
    }

    /// Returns the variable-length payload following the header.
    pub fn payload(&self) -> &[u8] {
        &self.payload
    }

    /// Returns a mutable reference to the payload.
    pub fn payload_mut(&mut self) -> &mut [u8] {
        &mut self.payload
    }

    /// Returns the entire message (header + payload) as a byte slice.
    pub fn as_bytes(&self) -> &[u8] {
        zerocopy::IntoBytes::as_bytes(self)
    }

    /// Parses a fixed-size payload from the message.
    pub fn parse_payload<T: FromBytes + KnownLayout + Immutable>(
        &self,
        err: ParseError,
    ) -> Result<T, ParseError> {
        let (val, _) = T::read_from_prefix(&self.payload).map_err(|_| err)?;
        Ok(val)
    }

    /// Iterates over fixed-size `T` records in the payload.
    pub fn records<'a, T: FromBytes + Immutable + KnownLayout + 'a>(
        &'a self,
    ) -> crate::reader::RecordIter<'a, T> {
        crate::reader::RecordIter::new(&self.payload)
    }

    /// Returns a reference to the message header.
    pub fn header(&self) -> &SpaceCompHeader {
        &self.header
    }
}

#[bon]
impl SpaceCompMessage {
    #[builder]
    /// Constructs a new SpaceCoMP message in the provided buffer.
    ///
    /// Returns a mutable reference so the caller can write directly
    /// into the payload, avoiding an extra copy.
    pub fn new<'a>(
        buffer: &'a mut [u8],
        message_type: SpaceCompMessageType,
        job_id: u16,
        payload_len: usize,
    ) -> Result<&'a mut SpaceCompMessage, BuildError> {
        let (msg, _) = Self::mut_from_prefix_with_elems(buffer, payload_len)
            .map_err(|_| BuildError::BufferTooSmall)?;
        msg.header = SpaceCompHeader::new(message_type, job_id);
        Ok(msg)
    }
}

/// The 4-byte SpaceCoMP header present in every SpaceCoMP message.
///
/// ```text
/// +------------------------------------+---------+
/// | Field Name                         | Size    |
/// +------------------------------------+---------+
/// | Message type                       | 8 bits  |
/// | Reserved                           | 8 bits  |
/// | Job ID                             | 16 bits |
/// +------------------------------------+---------+
/// ```
#[repr(C)]
#[derive(Debug, FromBytes, IntoBytes, Unaligned, KnownLayout, Immutable, Clone, Copy)]
pub struct SpaceCompHeader {
    message_type: u8,
    reserved: u8,
    job_id: U16,
}

impl SpaceCompHeader {
    /// Creates a new SpaceCoMP header with the given message type and job ID.
    pub fn new(message_type: SpaceCompMessageType, job_id: u16) -> Self {
        Self {
            message_type: message_type as u8,
            reserved: 0,
            job_id: U16::new(job_id),
        }
    }

    /// Returns the message type from the header.
    pub fn message_type(&self) -> Result<SpaceCompMessageType, ()> {
        self.message_type.try_into()
    }

    /// Sets the message type in the header.
    pub fn set_message_type(&mut self, message_type: SpaceCompMessageType) {
        self.message_type = message_type as u8;
    }

    /// Returns the reserved byte.
    pub fn reserved(&self) -> u8 {
        self.reserved
    }

    /// Returns the job identifier from the header.
    pub fn job_id(&self) -> u16 {
        self.job_id.get()
    }

    /// Sets the job identifier in the header.
    pub fn set_job_id(&mut self, job_id: u16) {
        self.job_id = U16::new(job_id);
    }
}

/// Payload for [`SpaceCompMessageType::AssignCollector`].
#[repr(C)]
#[derive(Debug, FromBytes, IntoBytes, Unaligned, KnownLayout, Immutable, Clone, Copy)]
pub struct AssignCollectorPayload {
    mapper_addr: RawAddress,
    assignment_id: u8,
    partition_id: u8,
    partition_count: u8,
    upper_left_lat: U32,
    upper_left_lon: U32,
    lower_right_lat: U32,
    lower_right_lon: U32,
}

#[bon]
impl AssignCollectorPayload {
    #[builder]
    /// Creates a new collector assignment payload.
    pub fn new(
        mapper_addr: impl Into<Address>,
        assignment_id: u8,
        partition_id: u8,
        partition_count: u8,
        geo_aoi: GeoAoi,
    ) -> Self {
        Self {
            mapper_addr: RawAddress::from(mapper_addr.into()),
            assignment_id,
            partition_id,
            partition_count,
            upper_left_lat: U32::new(geo_aoi.upper_left.lat_deg.to_bits()),
            upper_left_lon: U32::new(geo_aoi.upper_left.lon_deg.to_bits()),
            lower_right_lat: U32::new(geo_aoi.lower_right.lat_deg.to_bits()),
            lower_right_lon: U32::new(geo_aoi.lower_right.lon_deg.to_bits()),
        }
    }

    /// Returns the address of the mapper this collector should send data to.
    pub fn mapper_addr(&self) -> Address {
        self.mapper_addr.parse()
    }
    /// Returns the identifier of this collector assignment.
    pub fn assignment_id(&self) -> u8 {
        self.assignment_id
    }
    /// Returns the partition index assigned to this collector.
    pub fn partition_id(&self) -> u8 {
        self.partition_id
    }

    /// Returns the number of data partitions assigned for the job.
    pub fn partition_count(&self) -> u8 {
        self.partition_count
    }

    /// Returns the geographic area from which the collector acquires data.
    pub fn geo_aoi(&self) -> GeoAoi {
        GeoAoi::new(
            LatLon::new(
                f32::from_bits(self.upper_left_lat.get()),
                f32::from_bits(self.upper_left_lon.get()),
            ),
            LatLon::new(
                f32::from_bits(self.lower_right_lat.get()),
                f32::from_bits(self.lower_right_lon.get()),
            ),
        )
    }
}

/// Payload for [`SpaceCompMessageType::AssignMapper`].
#[repr(C)]
#[derive(Debug, FromBytes, IntoBytes, Unaligned, KnownLayout, Immutable, Clone, Copy)]
pub struct AssignMapperPayload {
    reducer_addr: RawAddress,
    assignment_id: u8,
    collector_count: u8,
}

#[bon]
impl AssignMapperPayload {
    #[builder]
    /// Creates a new mapper assignment payload.
    pub fn new(reducer_addr: impl Into<Address>, assignment_id: u8, collector_count: u8) -> Self {
        Self {
            reducer_addr: RawAddress::from(reducer_addr.into()),
            assignment_id,
            collector_count,
        }
    }

    /// Returns the address of the reducer this mapper should forward to.
    pub fn reducer_addr(&self) -> Address {
        self.reducer_addr.parse()
    }
    /// Returns the identifier of this mapper assignment.
    pub fn assignment_id(&self) -> u8 {
        self.assignment_id
    }
    /// Returns the number of collectors feeding data to this mapper.
    pub fn collector_count(&self) -> u8 {
        self.collector_count
    }
}

/// Payload for [`SpaceCompMessageType::AssignReducer`].
#[repr(C)]
#[derive(Debug, FromBytes, IntoBytes, Unaligned, KnownLayout, Immutable, Clone, Copy)]
pub struct AssignReducerPayload {
    ground_addr: RawAddress,
    assignment_id: u8,
    mapper_count: u8,
}

#[bon]
impl AssignReducerPayload {
    #[builder]
    /// Creates a new reducer assignment payload.
    pub fn new(ground_addr: impl Into<Address>, assignment_id: u8, mapper_count: u8) -> Self {
        Self {
            ground_addr: RawAddress::from(ground_addr.into()),
            assignment_id,
            mapper_count,
        }
    }

    /// Returns the ground-station address for result delivery.
    pub fn ground_addr(&self) -> Address {
        self.ground_addr.parse()
    }
    /// Returns the identifier of this reducer assignment.
    pub fn assignment_id(&self) -> u8 {
        self.assignment_id
    }
    /// Returns the number of mappers feeding data to this reducer.
    pub fn mapper_count(&self) -> u8 {
        self.mapper_count
    }
}

#[cfg(any(feature = "cfs", test))]
pub(crate) fn encode_reducer_assignment<'a>(
    buffer: &'a mut [u8],
    job_id: u16,
    ground_addr: Address,
    mapper_count: u8,
) -> Result<&'a mut SpaceCompMessage, BuildError> {
    let payload = AssignReducerPayload::builder()
        .ground_addr(ground_addr)
        .assignment_id(0)
        .mapper_count(mapper_count)
        .build();
    let message = SpaceCompMessage::builder()
        .buffer(buffer)
        .message_type(SpaceCompMessageType::AssignReducer)
        .job_id(job_id)
        .payload_len(size_of::<AssignReducerPayload>())
        .build()?;
    message.payload_mut().copy_from_slice(payload.as_bytes());
    Ok(message)
}

/// Payload returned when an assigned Mapper or Reducer is ready.
#[repr(C)]
#[derive(Debug, FromBytes, IntoBytes, Unaligned, KnownLayout, Immutable, Clone, Copy)]
pub struct ReadyPayload {
    assignment_id: u8,
}

/// Role in which application code reported a failure.
#[repr(u8)]
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum Role {
    /// Collector application code.
    Collector = 0,
    /// Mapper application code.
    Mapper = 1,
    /// Reducer application code.
    Reducer = 2,
}

impl TryFrom<u8> for Role {
    type Error = ();

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::Collector),
            1 => Ok(Self::Mapper),
            2 => Ok(Self::Reducer),
            _ => Err(()),
        }
    }
}

/// Failure payload sent when application code returns an error from a role.
#[repr(C, packed)]
#[derive(FromBytes, IntoBytes, Unaligned, KnownLayout, Immutable)]
pub struct RoleFailurePayload {
    header: RoleFailureHeader,
    details: [u8],
}

#[repr(C)]
#[derive(Debug, FromBytes, IntoBytes, Unaligned, KnownLayout, Immutable, Clone, Copy)]
struct RoleFailureHeader {
    role: u8,
    assignment_id: u8,
    error_code: U16,
}

impl RoleFailurePayload {
    /// Size of the fixed fields before the optional details.
    pub const HEADER_SIZE: usize = size_of::<RoleFailureHeader>();

    /// Parses a failure payload.
    pub fn parse(bytes: &[u8]) -> Result<&Self, ParseError> {
        Self::ref_from_bytes(bytes).map_err(|_| ParseError::RoleFailure)
    }

    /// Returns the role whose application code failed.
    pub fn role(&self) -> Result<Role, ParseError> {
        self.header
            .role
            .try_into()
            .map_err(|_| ParseError::RoleFailure)
    }

    /// Returns the assignment in which the failure occurred.
    pub fn assignment_id(&self) -> u8 {
        self.header.assignment_id
    }

    /// Returns the mission-defined error code.
    pub fn error_code(&self) -> u16 {
        self.header.error_code.get()
    }

    /// Returns the optional application-defined details.
    pub fn details(&self) -> &[u8] {
        &self.details
    }

    /// Returns the optional application-defined details for writing.
    pub fn details_mut(&mut self) -> &mut [u8] {
        &mut self.details
    }

    /// Returns the complete failure payload.
    pub fn as_bytes(&self) -> &[u8] {
        zerocopy::IntoBytes::as_bytes(self)
    }
}

#[bon]
impl RoleFailurePayload {
    #[builder]
    /// Constructs a failure payload in the provided buffer.
    pub fn new(
        buffer: &mut [u8],
        role: Role,
        assignment_id: u8,
        error_code: u16,
        details_len: usize,
    ) -> Result<&mut Self, BuildError> {
        let (payload, _) = Self::mut_from_prefix_with_elems(buffer, details_len)
            .map_err(|_| BuildError::BufferTooSmall)?;
        payload.header = RoleFailureHeader {
            role: role as u8,
            assignment_id,
            error_code: U16::new(error_code),
        };
        Ok(payload)
    }
}

impl ReadyPayload {
    /// Creates a readiness payload for an assignment.
    pub const fn new(assignment_id: u8) -> Self {
        Self { assignment_id }
    }

    /// Returns the assignment that is ready.
    pub const fn assignment_id(&self) -> u8 {
        self.assignment_id
    }
}

/// Errors that can occur when parsing a SpaceCoMP message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ParseError {
    /// The byte slice is not a valid [`SpaceCompMessage`].
    #[error("invalid message")]
    Message,
    /// The message type byte does not map to a known [`SpaceCompMessageType`].
    #[error("invalid message type")]
    InvalidMessageType,
    /// The payload is not a valid [`Job`].
    #[error("invalid submit job")]
    SubmitJob,
    /// The payload is not a valid [`AssignCollectorPayload`].
    #[error("invalid collector assignment")]
    AssignCollector,
    /// The payload is not a valid [`AssignMapperPayload`].
    #[error("invalid mapper assignment")]
    AssignMapper,
    /// The payload is not a valid [`AssignReducerPayload`].
    #[error("invalid reducer assignment")]
    AssignReducer,
    /// The payload is not a valid [`ReadyPayload`].
    #[error("invalid readiness message")]
    Ready,
    /// The payload is not a valid [`RoleFailurePayload`].
    #[error("invalid role failure")]
    RoleFailure,
    /// The message was valid but not the expected type.
    #[error("unexpected message")]
    UnexpectedMessage,
}

/// Errors that can occur when parsing a SpaceCoMP message.
impl ParseError {
    /// Returns a static string describing the error.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Message => "invalid message",
            Self::InvalidMessageType => "invalid message type",
            Self::SubmitJob => "invalid submit job",
            Self::AssignCollector => "invalid collector assignment",
            Self::AssignMapper => "invalid mapper assignment",
            Self::AssignReducer => "invalid reducer assignment",
            Self::Ready => "invalid readiness message",
            Self::RoleFailure => "invalid role failure",
            Self::UnexpectedMessage => "unexpected message",
        }
    }
}

/// Errors that can occur when constructing a SpaceCoMP message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum BuildError {
    /// A numeric value exceeded the valid `u8` range.
    #[error("value out of range")]
    OutOfRange,
    /// The provided buffer is too small for the message.
    #[error("buffer too small")]
    BufferTooSmall,
}

impl BuildError {
    /// Returns a static string describing the error.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::OutOfRange => "value out of range",
            Self::BufferTooSmall => "buffer too small",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::job::{AssignmentSolver, ReducerPlacement};
    use leodos_protocols::network::isl::geo::{GeoAoi, LatLon};
    use leodos_protocols::network::isl::shell::Shell;
    use leodos_protocols::network::isl::torus::{Point, Torus};
    use zerocopy::IntoBytes;

    #[test]
    fn common_header_matches_the_documented_layout() {
        let header = SpaceCompHeader::new(SpaceCompMessageType::MapData, 0x1234);

        assert_eq!(header.as_bytes(), &[0x11, 0x00, 0x12, 0x34]);
    }

    #[test]
    fn test_message_roundtrip() {
        assert_eq!(SpaceCompMessage::HEADER_SIZE, 4);

        let payload_len = size_of::<AssignCollectorPayload>();
        let total = SpaceCompMessage::HEADER_SIZE + payload_len;
        let mut buf = [0u8; 32];

        let hdr = SpaceCompHeader::new(SpaceCompMessageType::AssignCollector, 0x1234);
        buf[..SpaceCompMessage::HEADER_SIZE].copy_from_slice(hdr.as_bytes());

        let assign = AssignCollectorPayload::builder()
            .mapper_addr(Address::satellite(1, 5))
            .assignment_id(2)
            .partition_id(3)
            .partition_count(4)
            .geo_aoi(GeoAoi::new(
                LatLon::new(10.0, 20.0),
                LatLon::new(-10.0, 30.0),
            ))
            .build();
        buf[SpaceCompMessage::HEADER_SIZE..total].copy_from_slice(assign.as_bytes());

        let msg = SpaceCompMessage::parse(&buf[..total]).unwrap();
        assert_eq!(
            msg.message_type(),
            Ok(SpaceCompMessageType::AssignCollector)
        );
        assert_eq!(msg.job_id(), 0x1234);

        let parsed_payload =
            AssignCollectorPayload::read_from_bytes(&msg.payload()[..payload_len]).unwrap();
        assert_eq!(parsed_payload.assignment_id(), 2);
        assert_eq!(parsed_payload.partition_id(), 3);
        assert_eq!(parsed_payload.partition_count(), 4);
        let aoi = parsed_payload.geo_aoi();
        assert_eq!(aoi.upper_left.lat_deg, 10.0);
        assert_eq!(aoi.upper_left.lon_deg, 20.0);
        assert_eq!(aoi.lower_right.lat_deg, -10.0);
        assert_eq!(aoi.lower_right.lon_deg, 30.0);
    }

    #[test]
    fn collector_assignment_preserves_a_longitude_wrapping_aoi() {
        let payload = AssignCollectorPayload::builder()
            .mapper_addr(Address::satellite(0, 0))
            .assignment_id(0)
            .partition_id(0)
            .partition_count(1)
            .geo_aoi(GeoAoi::new(
                LatLon::new(20.0, 170.0),
                LatLon::new(-20.0, -160.0),
            ))
            .build();

        let aoi = payload.geo_aoi();
        assert!(aoi.contains(LatLon::new(0.0, 175.0)));
        assert!(aoi.contains(LatLon::new(0.0, -170.0)));
        assert!(!aoi.contains(LatLon::new(0.0, 0.0)));
    }

    #[test]
    fn test_all_message_types_roundtrip() {
        for (code, expected) in [
            (SpaceCompMessageType::SubmitJob, 0x00),
            (SpaceCompMessageType::AssignCollector, 0x01),
            (SpaceCompMessageType::AssignMapper, 0x02),
            (SpaceCompMessageType::AssignReducer, 0x03),
            (SpaceCompMessageType::MapperReady, 0x04),
            (SpaceCompMessageType::ReducerReady, 0x05),
            (SpaceCompMessageType::CollectData, 0x10),
            (SpaceCompMessageType::MapData, 0x11),
            (SpaceCompMessageType::RoleFailure, 0x20),
            (SpaceCompMessageType::JobResult, 0x30),
        ] {
            let val = code as u8;
            assert_eq!(val, expected);
            assert_eq!(SpaceCompMessageType::try_from(val), Ok(code));
        }
    }

    #[test]
    fn job_payload_matches_the_documented_layout() {
        let job = crate::job::Job::builder()
            .geo_aoi(GeoAoi::new(LatLon::new(1.0, 2.0), LatLon::new(-1.0, -2.0)))
            .data_volume_bytes(0x0102_0304_0506_0708)
            .map_processing_factor(1.0)
            .reduce_processing_factor(2.0)
            .map_reduction_factor(4.0)
            .reduce_reduction_factor(8.0)
            .ascending_only(true)
            .solver(AssignmentSolver::JonkerVolgenant)
            .reducer_placement(ReducerPlacement::LineOfSight)
            .build();

        assert_eq!(
            job.as_bytes(),
            &[
                0x3f, 0x80, 0x00, 0x00, // upper-left latitude: 1.0
                0x40, 0x00, 0x00, 0x00, // upper-left longitude: 2.0
                0xbf, 0x80, 0x00, 0x00, // lower-right latitude: -1.0
                0xc0, 0x00, 0x00, 0x00, // lower-right longitude: -2.0
                0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, // data volume
                0x3f, 0x80, 0x00, 0x00, // Map processing factor: 1.0
                0x40, 0x00, 0x00, 0x00, // Reduce processing factor: 2.0
                0x40, 0x80, 0x00, 0x00, // Map reduction factor: 4.0
                0x41, 0x00, 0x00, 0x00, // Reduce reduction factor: 8.0
                0x0b, // ascending, Jonker-Volgenant, line-of-sight reducer
            ]
        );
    }

    #[test]
    fn assignment_payloads_match_the_documented_layout() {
        let collector = AssignCollectorPayload::builder()
            .mapper_addr(Address::satellite(1, 5))
            .assignment_id(7)
            .partition_id(9)
            .partition_count(10)
            .geo_aoi(GeoAoi::new(LatLon::new(1.0, 2.0), LatLon::new(-1.0, -2.0)))
            .build();
        assert_eq!(
            collector.as_bytes(),
            &[
                2, 5, 7, 9, 10, // address, assignment, partition, and partition count
                0x3f, 0x80, 0x00, 0x00, // upper-left latitude: 1.0
                0x40, 0x00, 0x00, 0x00, // upper-left longitude: 2.0
                0xbf, 0x80, 0x00, 0x00, // lower-right latitude: -1.0
                0xc0, 0x00, 0x00, 0x00, // lower-right longitude: -2.0
            ]
        );

        let mapper = AssignMapperPayload::builder()
            .reducer_addr(Address::satellite(3, 4))
            .assignment_id(6)
            .collector_count(2)
            .build();
        assert_eq!(mapper.as_bytes(), &[4, 4, 6, 2]);

        let reducer = AssignReducerPayload::builder()
            .ground_addr(Address::ground(3))
            .assignment_id(0)
            .mapper_count(5)
            .build();
        assert_eq!(reducer.as_bytes(), &[0, 3, 0, 5]);
    }

    #[test]
    fn reducer_assignments_keep_the_ground_result_address_for_both_placement_policies() {
        let shell = Shell::new(Torus::new(20, 72), 550_000.0, 87.0);
        let line_of_sight = Point::new(0, 36);
        let ground_addr = Address::ground(7);
        let mut reducers = [Point::new(0, 0); 2];

        for (index, placement) in [
            ReducerPlacement::CenterOfAoi,
            ReducerPlacement::LineOfSight,
        ]
        .into_iter()
        .enumerate()
        {
            let job = crate::job::Job::builder()
                .geo_aoi(GeoAoi::new(
                    LatLon::new(10.0, -5.0),
                    LatLon::new(-10.0, 5.0),
                ))
                .data_volume_bytes(1_000_000)
                .reducer_placement(placement)
                .build();
            let plan = job.plan::<64>(shell, line_of_sight).unwrap();
            reducers[index] = plan.reducer;

            let mut buffer = [0u8; SpaceCompMessage::MAX_ASSIGN_SIZE];
            let message = encode_reducer_assignment(
                &mut buffer,
                42,
                ground_addr,
                plan.mappers.len() as u8,
            )
            .unwrap();
            let payload: AssignReducerPayload =
                message.parse_payload(ParseError::AssignReducer).unwrap();

            assert_eq!(payload.ground_addr(), ground_addr);
            assert_eq!(payload.mapper_count(), plan.mappers.len() as u8);
        }

        assert_ne!(reducers[0], reducers[1]);
        assert_eq!(reducers[1], line_of_sight);
    }

    #[test]
    fn readiness_payload_identifies_the_assignment() {
        let payload = ReadyPayload::new(12);
        assert_eq!(payload.as_bytes(), &[12]);
        assert_eq!(payload.assignment_id(), 12);
    }

    #[test]
    fn role_failure_payload_matches_the_documented_layout() {
        let mut buf = [0u8; 8];
        let payload = RoleFailurePayload::builder()
            .buffer(&mut buf)
            .role(Role::Mapper)
            .assignment_id(7)
            .error_code(0x1234)
            .details_len(3)
            .build()
            .unwrap();
        payload.details.copy_from_slice(&[9, 8, 7]);

        assert_eq!(payload.as_bytes(), &[1, 7, 0x12, 0x34, 9, 8, 7]);

        let parsed = RoleFailurePayload::parse(payload.as_bytes()).unwrap();
        assert_eq!(parsed.role(), Ok(Role::Mapper));
        assert_eq!(parsed.assignment_id(), 7);
        assert_eq!(parsed.error_code(), 0x1234);
        assert_eq!(parsed.details(), &[9, 8, 7]);
    }
}
