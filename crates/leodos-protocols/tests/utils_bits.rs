use leodos_protocols::utils::{
    check_bits_u8, checksum_u8, get_bits_u8, get_bits_u16, get_bits_u32, min_len, set_bits_u8,
    set_bits_u16, set_bits_u32, validate_checksum_u8,
};
use zerocopy::network_endian::{U16, U32};

#[test]
fn bit_helpers_set_and_read_masked_fields() {
    let mut byte = 0b1010_0001;
    set_bits_u8(&mut byte, 0b0001_1100, 0b101);
    assert_eq!(byte, 0b1011_0101);
    assert!(check_bits_u8(byte, 0b1000_0000));
    assert_eq!(get_bits_u8(byte, 0b0001_1100), 0b101);

    let mut word = U16::new(0b1010_0000_0000_1111);
    set_bits_u16(&mut word, 0b0000_1111_0000_0000, 0b0101);
    assert_eq!(get_bits_u16(word, 0b0000_1111_0000_0000), 0b0101);
    assert_eq!(get_bits_u16(word, 0b0000_0000_0000_1111), 0b1111);

    let mut long = U32::new(0xff00_00ff);
    set_bits_u32(&mut long, 0x00ff_0000, 0x12);
    assert_eq!(get_bits_u32(long, 0x00ff_0000), 0x12);
    assert_eq!(get_bits_u32(long, 0x0000_00ff), 0xff);
}

#[test]
fn min_len_returns_the_shortest_byte_width_for_unsigned_values() {
    assert_eq!(min_len(0), 1);
    assert_eq!(min_len(0xff), 1);
    assert_eq!(min_len(0x100), 2);
    assert_eq!(min_len(0xffff), 2);
    assert_eq!(min_len(0x1_0000), 3);
    assert_eq!(min_len(u64::MAX), 8);
}

#[test]
fn xor_checksum_validates_when_all_bytes_xor_to_zero() {
    let mut packet = [0x12, 0x34, 0x56, 0x00];
    let checksum = checksum_u8(&packet[..3]);
    packet[3] = checksum;

    assert_eq!(checksum, 0x70);
    assert!(validate_checksum_u8(&packet));

    packet[0] ^= 0x01;
    assert!(!validate_checksum_u8(&packet));
}
