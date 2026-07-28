//! CFE-specific telemetry packet definitions and builder.

use crate::misc::time::CucTime;
use crate::misc::time::cuc::CucConfig;
use crate::network::spp::Apid;
use crate::network::spp::PacketType;
use crate::network::spp::PrimaryHeader;
use crate::network::spp::SecondaryHeaderFlag;
use crate::network::spp::SequenceCount;
use crate::network::spp::SequenceFlag;
use crate::network::spp::SpacePacket;

use bon::bon;
use core::mem::size_of;
use core::ops::Deref;
use core::ops::DerefMut;
use zerocopy::FromBytes;
use zerocopy::Immutable;
use zerocopy::IntoBytes;
use zerocopy::KnownLayout;
use zerocopy::Unaligned;
use zerocopy::network_endian::U16;
use zerocopy::network_endian::U32;

/// A zero-copy view over a complete CFE telemetry packet (headers + payload).
/// This is the primary struct you will use to represent telemetry.
/// ```text
/// +------------------------------------+---------+
/// | Field Name                         | Size    |
/// +------------------------------------+---------+
/// + -- Primary Header (6 bytes) ------ | ------- |
/// |                                    |         |
/// | - Packet Type is always Telemetry  |         |
/// | - Sec. Hdr. Flag is always Present |         |
/// |                                    |         |
/// + -- cFE Secondary Header (6 bytes)  | ------- |
/// |                                    |         |
/// | Time                               | 6 bytes |
/// |                                    |         |
/// + -- User Data Field (Variable) ---- | ------- |
/// |                                    |         |
/// | Payload                            | 0-65530 |
/// |                                    | bytes   |
/// +------------------------------------+---------+
/// ```
#[repr(C)]
#[derive(Debug, FromBytes, IntoBytes, Unaligned, KnownLayout, Immutable)]
pub struct Telemetry {
    /// CCSDS SPP primary header.
    pub primary: PrimaryHeader,
    /// CFE telemetry secondary header containing timestamp.
    pub secondary: TelemetrySecondaryHeader,
    /// Variable-length telemetry payload.
    pub payload: [u8],
}

/// The CFE telemetry secondary header containing a six-byte timestamp.
#[repr(C)]
#[derive(IntoBytes, FromBytes, Unaligned, KnownLayout, Immutable, Default, Copy, Clone, Debug)]
pub struct TelemetrySecondaryHeader {
    seconds: U32,
    subseconds: U16,
}

/// An error that can occur when building a CFE telemetry packet.
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub enum TelemetryError {
    /// The provided buffer is too small to hold the packet.
    BufferTooSmall {
        /// Minimum number of bytes needed.
        required: usize,
        /// Actual buffer size provided.
        provided: usize,
    },
    /// The timestamp does not use the cFE four-byte coarse and two-byte fine format.
    InvalidTimeFormat,
    /// The underlying SPP builder returned an error.
    SpacePacketError(crate::network::spp::BuildError),
    /// The secondary header flag is not set to Present.
    MissingSecondaryHeader,
    /// The packet data field does not match the expected layout.
    PayloadMismatch,
    /// The packet type does not match (e.g. telecommand instead of telemetry).
    TypeMismatch,
}

impl Deref for Telemetry {
    type Target = SpacePacket;

    fn deref(&self) -> &Self::Target {
        SpacePacket::ref_from_bytes(self.as_bytes())
            .expect("Telemetry should always be a valid SpacePacket")
    }
}

impl DerefMut for Telemetry {
    fn deref_mut(&mut self) -> &mut Self::Target {
        SpacePacket::mut_from_bytes(self.as_mut_bytes())
            .expect("Telemetry should always be a valid SpacePacket")
    }
}

impl<'a> TryFrom<&'a SpacePacket> for &'a Telemetry {
    type Error = TelemetryError;

    fn try_from(sp: &'a SpacePacket) -> Result<Self, Self::Error> {
        if sp.secondary_header_flag() != SecondaryHeaderFlag::Present {
            return Err(TelemetryError::MissingSecondaryHeader);
        }

        let bytes = sp.as_bytes();

        match sp.packet_type() {
            PacketType::Telecommand => Err(TelemetryError::TypeMismatch),
            PacketType::Telemetry => {
                Telemetry::ref_from_bytes(bytes).map_err(|_| TelemetryError::PayloadMismatch)
            }
        }
    }
}

#[bon]
impl Telemetry {
    /// Creates a new telemetry packet view over the provided buffer.
    #[builder]
    pub fn new<'a>(
        buffer: &'a mut [u8],
        apid: Apid,
        sequence_count: SequenceCount,
        time: CucTime,
        payload_len: usize,
    ) -> Result<&'a mut Telemetry, TelemetryError> {
        let sp = SpacePacket::builder()
            .buffer(buffer)
            .apid(apid)
            .sequence_count(sequence_count)
            .packet_type(PacketType::Telemetry)
            .secondary_header(SecondaryHeaderFlag::Present)
            .sequence_flag(SequenceFlag::Unsegmented)
            .data_len(size_of::<TelemetrySecondaryHeader>() + payload_len)
            .build()
            .map_err(TelemetryError::SpacePacketError)?;

        let buffer = sp.as_mut_bytes();
        let provided_len = buffer.len();
        let required_len = payload_len;

        let tm = Telemetry::mut_from_bytes_with_elems(buffer, required_len).map_err(|_| {
            TelemetryError::BufferTooSmall {
                required: required_len,
                provided: provided_len,
            }
        })?;

        tm.set_time(time)?;

        Ok(tm)
    }

    /// Returns the six-byte CUC timestamp from the telemetry secondary header.
    pub fn time(&self) -> CucTime {
        CucTime::new(
            CucConfig::AGENCY_4_2,
            self.secondary.seconds.get(),
            (self.secondary.subseconds.get() as u32) << 16,
        )
    }

    /// Sets the six-byte CUC timestamp in the telemetry secondary header.
    pub fn set_time(&mut self, time: CucTime) -> Result<(), TelemetryError> {
        if time.config != CucConfig::AGENCY_4_2 {
            return Err(TelemetryError::InvalidTimeFormat);
        }
        self.secondary.seconds.set(time.coarse);
        self.secondary.subseconds.set((time.fine >> 16) as u16);
        Ok(())
    }

    /// Returns the telemetry payload bytes.
    pub fn payload(&self) -> &[u8] {
        self.payload.as_bytes()
    }
    /// Returns a mutable reference to the telemetry payload bytes.
    pub fn payload_mut(&mut self) -> &mut [u8] {
        self.payload.as_mut_bytes()
    }

    /// Parses a byte slice as a CFE telemetry packet.
    pub fn parse<'a>(bytes: &'a [u8]) -> Result<&'a Telemetry, TelemetryError> {
        let sp = SpacePacket::ref_from_bytes(bytes).map_err(|_| TelemetryError::PayloadMismatch)?;
        <&Telemetry>::try_from(sp)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn telemetry_secondary_header_is_six_bytes() {
        assert_eq!(size_of::<TelemetrySecondaryHeader>(), 6);
    }

    #[test]
    fn telemetry_time_uses_six_big_endian_bytes() {
        let mut buffer = [0u8; 13];
        let time = CucTime::new(CucConfig::AGENCY_4_2, 0x0102_0304, 0x0506_0000);
        let telemetry = Telemetry::builder()
            .buffer(&mut buffer)
            .apid(Apid::new(1).unwrap())
            .sequence_count(SequenceCount::from(2))
            .time(time)
            .payload_len(1)
            .build()
            .unwrap();

        assert_eq!(telemetry.time(), time);
        assert_eq!(&telemetry.as_bytes()[6..12], &[1, 2, 3, 4, 5, 6]);
        assert_eq!(telemetry.payload().len(), 1);
    }

    #[test]
    fn telemetry_rejects_a_different_time_format() {
        let mut buffer = [0u8; 12];
        let result = Telemetry::builder()
            .buffer(&mut buffer)
            .apid(Apid::new(1).unwrap())
            .sequence_count(SequenceCount::from(2))
            .time(CucTime::new(CucConfig::CCSDS_4_0, 0, 0))
            .payload_len(0)
            .build();

        assert_eq!(result.unwrap_err(), TelemetryError::InvalidTimeFormat);
    }
}
