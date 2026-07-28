//! Frame-level encryption and authentication for the datalink layer.
//!
//! Provides the [`SecurityProcessor`] trait, [`SdlsProcessor`] for
//! CCSDS 355.0-B-2 frame-level crypto, and [`NoSecurity`] as a
//! passthrough.

use core::convert::Infallible;

use sdls::{CryptoProvider, SecurityAssociation};

/// Space Data Link Security (CCSDS 355.0-B-2).
pub mod sdls;

/// Applies or removes security (encryption/authentication) on frames.
pub trait SecurityProcessor {
    /// Error type for security operations.
    type Error;
    /// Returns the number of bytes added to a protected frame.
    fn overhead(&self) -> usize;
    /// Applies security to the first `frame_len` bytes of a larger buffer.
    fn apply(
        &mut self,
        frame: &mut [u8],
        frame_len: usize,
    ) -> Result<usize, Self::Error>;
    /// Removes security (decrypt/verify) from a frame in-place.
    fn process(
        &mut self,
        frame: &mut [u8],
    ) -> Result<usize, Self::Error>;
}

#[derive(Debug, Clone, Copy)]
enum FrameLengthField {
    None,
    MinusOneU16 { offset: usize, mask: u16 },
}

/// Location of the SDLS fields within a transfer frame.
#[derive(Debug, Clone, Copy)]
pub struct SdlsFrameLayout {
    header_end: usize,
    frame_trailer_len: usize,
    frame_length: FrameLengthField,
}

impl SdlsFrameLayout {
    /// Layout for a TC transfer frame.
    pub const fn telecommand(frame_trailer_len: usize) -> Self {
        Self {
            header_end: 5,
            frame_trailer_len,
            frame_length: FrameLengthField::MinusOneU16 {
                offset: 2,
                mask: 0x03ff,
            },
        }
    }

    /// Layout for a TM transfer frame.
    pub const fn telemetry(frame_trailer_len: usize) -> Self {
        Self {
            header_end: 6,
            frame_trailer_len,
            frame_length: FrameLengthField::None,
        }
    }

    /// Layout for an AOS transfer frame.
    pub const fn aos(frame_trailer_len: usize) -> Self {
        Self {
            header_end: 6,
            frame_trailer_len,
            frame_length: FrameLengthField::None,
        }
    }

    /// Layout for a USLP transfer frame.
    pub const fn uslp(
        header_end: usize,
        frame_trailer_len: usize,
    ) -> Self {
        Self {
            header_end,
            frame_trailer_len,
            frame_length: FrameLengthField::MinusOneU16 {
                offset: 4,
                mask: u16::MAX,
            },
        }
    }

    fn set_frame_len(
        &self,
        frame: &mut [u8],
        frame_len: usize,
    ) -> Result<(), sdls::Error> {
        let FrameLengthField::MinusOneU16 { offset, mask } =
            self.frame_length
        else {
            return Ok(());
        };
        let value = frame_len
            .checked_sub(1)
            .ok_or(sdls::Error::FrameTooShort)?;
        if value > mask as usize {
            return Err(sdls::Error::FrameTooLong {
                maximum: mask as usize + 1,
                actual: frame_len,
            });
        }
        let field = frame
            .get_mut(offset..offset + 2)
            .ok_or(sdls::Error::FrameTooShort)?;
        let current = u16::from_be_bytes([field[0], field[1]]);
        field.copy_from_slice(
            &((current & !mask) | value as u16).to_be_bytes(),
        );
        Ok(())
    }
}

/// SDLS-based security processor (CCSDS 355.0-B-2).
///
/// Wraps a [`SecurityAssociation`] and [`CryptoProvider`] to
/// implement in-place frame encryption and authentication.
///
/// [`SdlsFrameLayout`] identifies where the security header and
/// trailer belong in the selected transfer-frame format.
pub struct SdlsProcessor<C> {
    sa: SecurityAssociation,
    crypto: C,
    layout: SdlsFrameLayout,
}

impl<C: CryptoProvider> SdlsProcessor<C> {
    /// Creates a new SDLS processor.
    pub fn new(
        sa: SecurityAssociation,
        crypto: C,
        layout: SdlsFrameLayout,
    ) -> Self {
        Self {
            sa,
            crypto,
            layout,
        }
    }

    /// Returns a reference to the security association.
    pub fn sa(&self) -> &SecurityAssociation {
        &self.sa
    }

    /// Returns a mutable reference to the security association.
    pub fn sa_mut(&mut self) -> &mut SecurityAssociation {
        &mut self.sa
    }
}

impl<C: CryptoProvider> SecurityProcessor for SdlsProcessor<C> {
    type Error = sdls::Error;

    fn overhead(&self) -> usize {
        self.sa.overhead()
    }

    fn apply(
        &mut self,
        frame: &mut [u8],
        frame_len: usize,
    ) -> Result<usize, Self::Error> {
        let header_end = self.layout.header_end;
        let frame_trailer_len = self.layout.frame_trailer_len;
        if frame_len < header_end + frame_trailer_len {
            return Err(sdls::Error::FrameTooShort);
        }

        let secured_len = frame_len + self.overhead();
        if frame.len() < secured_len {
            return Err(sdls::Error::BufferTooSmall {
                required: secured_len,
                available: frame.len(),
            });
        }

        let original_data_end = frame_len - frame_trailer_len;
        let data_len = original_data_end - header_end;
        let data_start = header_end + self.sa.header_size();
        let data_end = data_start + data_len;
        let secured_data_end = data_end + self.sa.trailer_size();

        frame.copy_within(
            original_data_end..frame_len,
            secured_data_end,
        );
        frame.copy_within(
            header_end..original_data_end,
            data_start,
        );
        self.layout.set_frame_len(frame, secured_len)?;

        sdls::apply_security(
            &mut self.sa,
            &self.crypto,
            &mut frame[..secured_data_end],
            header_end,
            data_start,
            data_end,
        )?;
        Ok(secured_len)
    }

    fn process(
        &mut self,
        frame: &mut [u8],
    ) -> Result<usize, Self::Error> {
        let header_end = self.layout.header_end;
        let frame_trailer_len = self.layout.frame_trailer_len;
        let overhead = self.overhead();
        if frame.len() < header_end + frame_trailer_len + overhead {
            return Err(sdls::Error::FrameTooShort);
        }

        let secured_data_end = frame.len() - frame_trailer_len;
        let data_start = header_end + self.sa.header_size();
        let data_end = secured_data_end - self.sa.trailer_size();
        sdls::process_security(
            &mut self.sa,
            &self.crypto,
            &mut frame[..secured_data_end],
            header_end,
            data_start,
            data_end,
        )?;

        let data_len = data_end - data_start;
        let frame_len = frame.len() - overhead;
        let frame_trailer_start = header_end + data_len;
        frame.copy_within(data_start..data_end, header_end);
        frame.copy_within(
            secured_data_end..,
            frame_trailer_start,
        );
        self.layout.set_frame_len(frame, frame_len)?;
        Ok(frame_len)
    }
}

/// No-op security processor (passthrough).
///
/// Leaves frames untouched. Use when SDLS is not configured.
pub struct NoSecurity;

impl SecurityProcessor for NoSecurity {
    type Error = Infallible;

    fn overhead(&self) -> usize {
        0
    }

    fn apply(
        &mut self,
        _frame: &mut [u8],
        frame_len: usize,
    ) -> Result<usize, Self::Error> {
        Ok(frame_len)
    }

    fn process(
        &mut self,
        frame: &mut [u8],
    ) -> Result<usize, Self::Error> {
        Ok(frame.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sdls::{
        AesGcmCrypto, ClearModeCrypto, SecurityAssociation,
        ServiceType,
    };

    fn auth_sa() -> SecurityAssociation {
        SecurityAssociation {
            spi: 1,
            service_type: ServiceType::Authentication,
            iv_len: 4,
            sn_len: 4,
            pl_len: 0,
            mac_len: 16,
            sequence_number: 0,
            sequence_window: 100,
            auth_mask: heapless::Vec::new(),
        }
    }

    fn aead_sa() -> SecurityAssociation {
        SecurityAssociation {
            spi: 5,
            service_type: ServiceType::AuthenticatedEncryption,
            iv_len: 12,
            sn_len: 0,
            pl_len: 0,
            mac_len: 16,
            sequence_number: 1,
            sequence_window: 100,
            auth_mask: heapless::Vec::new(),
        }
    }

    #[test]
    fn no_security_passthrough() {
        let mut processor = NoSecurity;
        let mut frame = [0xAA; 32];
        let len = processor.apply(&mut frame, 32).unwrap();
        assert_eq!(len, 32);
        assert!(frame.iter().all(|&b| b == 0xAA));
    }

    #[test]
    fn sdls_clear_mode_roundtrip() {
        let sa = auth_sa();
        let layout = SdlsFrameLayout::telecommand(0);
        let header_end = 5;
        let data_start = header_end + sa.header_size();
        let data_end = data_start + 10;
        let total = data_end + sa.trailer_size();

        let mut send =
            SdlsProcessor::new(sa.clone(), ClearModeCrypto, layout);
        let mut recv =
            SdlsProcessor::new(sa, ClearModeCrypto, layout);

        let mut frame = [0u8; 64];
        frame[0..5].copy_from_slice(&[0xC0, 0x00, 0x00, 0x00, 0x28]);
        frame[header_end..header_end + 10]
            .copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10]);

        let len = send.apply(&mut frame, header_end + 10).unwrap();
        assert_eq!(len, total);

        let len = recv.process(&mut frame[..total]).unwrap();
        assert_eq!(len, header_end + 10);
        assert_eq!(
            &frame[header_end..header_end + 10],
            &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10]
        );
    }

    #[test]
    fn sdls_aes_gcm_roundtrip() {
        let sa = aead_sa();
        let layout = SdlsFrameLayout::telecommand(0);
        let header_end = 5;
        let data_start = header_end + sa.header_size();
        let data_end = data_start + 8;
        let total = data_end + sa.trailer_size();

        let key = [0xABu8; 16];

        let mut send = SdlsProcessor::new(
            sa.clone(),
            AesGcmCrypto::new_128(&key),
            layout,
        );
        let mut recv = SdlsProcessor::new(
            sa,
            AesGcmCrypto::new_128(&key),
            layout,
        );

        let mut frame = [0u8; 64];
        frame[0..5].copy_from_slice(&[0xC0, 0x00, 0x00, 0x00, 0x28]);
        let original = [1u8, 2, 3, 4, 5, 6, 7, 8];
        frame[header_end..header_end + original.len()]
            .copy_from_slice(&original);

        let secured_len = send
            .apply(&mut frame, header_end + original.len())
            .unwrap();
        assert_eq!(secured_len, total);
        assert_ne!(&frame[data_start..data_end], &original);

        let plain_len = recv.process(&mut frame[..total]).unwrap();
        assert_eq!(plain_len, header_end + original.len());
        assert_eq!(&frame[header_end..plain_len], &original);
    }

    #[test]
    fn sdls_preserves_an_existing_frame_trailer() {
        let sa = aead_sa();
        let layout = SdlsFrameLayout::telecommand(2);
        let header_end = 5;
        let data = [1u8, 2, 3, 4, 5, 6, 7, 8];
        let frame_trailer = [0x12, 0x34];
        let plain_len =
            header_end + data.len() + frame_trailer.len();
        let secured_len = plain_len + sa.overhead();
        let key = [0xABu8; 16];

        let mut send = SdlsProcessor::new(
            sa.clone(),
            AesGcmCrypto::new_128(&key),
            layout,
        );
        let mut recv = SdlsProcessor::new(
            sa,
            AesGcmCrypto::new_128(&key),
            layout,
        );

        let mut frame = [0u8; 64];
        frame[0..5]
            .copy_from_slice(&[0xC0, 0x00, 0x00, 0x00, 0x28]);
        frame[header_end..header_end + data.len()]
            .copy_from_slice(&data);
        frame[header_end + data.len()..plain_len]
            .copy_from_slice(&frame_trailer);

        assert_eq!(
            send.apply(&mut frame, plain_len).unwrap(),
            secured_len
        );
        assert_eq!(
            &frame[secured_len - frame_trailer.len()..secured_len],
            &frame_trailer
        );

        assert_eq!(
            recv.process(&mut frame[..secured_len]).unwrap(),
            plain_len
        );
        assert_eq!(
            &frame[header_end..header_end + data.len()],
            &data
        );
        assert_eq!(
            &frame[plain_len - frame_trailer.len()..plain_len],
            &frame_trailer
        );
    }
}
