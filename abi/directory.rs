//! Shared Shinu directory-record ABI (kernel and freestanding userland).
//!
//! All integer fields are little-endian. Records begin with a 12-byte header:
//! record_length @ 0 (u16), name_length @ 2 (u16), file_type @ 4 (u8),
//! reserved @ 5..8 (zero), size @ 8 (u32), UTF-8 name @ 12 followed by NUL.
//! Each record is padded with zeroes to an 8-byte boundary. Type values are
//! stable Shinu ABI values: 0 unknown, 1 regular file, 2 directory.
//! This is not a Linux dirent layout.

// The complete ABI surface is shared with separately compiled userland.
#![allow(dead_code)]
pub const HEADER_SIZE: usize = 12;
pub const RECORD_ALIGNMENT: usize = 8;
pub const MAX_BUFFER_SIZE: usize = 1024;
pub const MAX_UTF16_NAME_UNITS: usize = 255;
// A valid scalar represented by one UTF-16 code unit needs at most 3 UTF-8
// bytes. Supplementary scalars use two UTF-16 units for four UTF-8 bytes.
pub const MAX_UTF8_NAME_BYTES: usize = MAX_UTF16_NAME_UNITS * 3;
pub const TYPE_UNKNOWN: u8 = 0;
pub const TYPE_REGULAR: u8 = 1;
pub const TYPE_DIRECTORY: u8 = 2;
pub const RECORD_LENGTH_OFFSET: usize = 0;
pub const NAME_LENGTH_OFFSET: usize = 2;
pub const FILE_TYPE_OFFSET: usize = 4;
pub const RESERVED_OFFSET: usize = 5;
pub const SIZE_OFFSET: usize = 8;
pub const NAME_OFFSET: usize = HEADER_SIZE;

pub const fn aligned_record_length(name_length: usize) -> Option<usize> {
    if name_length > MAX_UTF8_NAME_BYTES {
        return None;
    }
    let header_and_name = match HEADER_SIZE.checked_add(name_length) {
        Some(value) => value,
        None => return None,
    };
    let unpadded = match header_and_name.checked_add(1) {
        Some(value) => value,
        None => return None,
    };
    let aligned = match unpadded.checked_add(RECORD_ALIGNMENT - 1) {
        Some(value) => value,
        None => return None,
    };
    Some(aligned & !(RECORD_ALIGNMENT - 1))
}

const _: () = assert!(match aligned_record_length(MAX_UTF8_NAME_BYTES) {
    Some(length) => length <= MAX_BUFFER_SIZE,
    None => false,
});
