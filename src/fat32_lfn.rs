use alloc::{string::String, vec::Vec};

pub(crate) const MAX_LFN_ENTRIES: usize = 20;
const LFN_CHARS_PER_ENTRY: usize = 13;
const LFN_MAX_UTF16_UNITS: usize = MAX_LFN_ENTRIES * LFN_CHARS_PER_ENTRY;
const LFN_LAST_ENTRY: u8 = 0x40;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct DirectorySlot {
    pub sector_lba: u64,
    pub offset: usize,
}

impl DirectorySlot {
    pub const EMPTY: Self = Self {
        sector_lba: 0,
        offset: 0,
    };
}

#[derive(Clone, Copy)]
pub(crate) struct LongNameState {
    units: [u16; LFN_MAX_UTF16_UNITS],
    slots: [DirectorySlot; MAX_LFN_ENTRIES],
    slot_count: u8,
    total_entries: u8,
    expected_ordinal: u8,
    checksum: u8,
}

impl LongNameState {
    pub const fn new() -> Self {
        Self {
            units: [0xFFFF; LFN_MAX_UTF16_UNITS],
            slots: [DirectorySlot::EMPTY; MAX_LFN_ENTRIES],
            slot_count: 0,
            total_entries: 0,
            expected_ordinal: 0,
            checksum: 0,
        }
    }

    pub fn reset(&mut self) {
        self.units.fill(0xFFFF);
        self.slots.fill(DirectorySlot::EMPTY);
        self.slot_count = 0;
        self.total_entries = 0;
        self.expected_ordinal = 0;
        self.checksum = 0;
    }

    pub fn push(&mut self, slot: DirectorySlot, entry: &[u8]) -> bool {
        if entry.len() != 32
            || entry[11] != 0x0F
            || entry[12] != 0
            || entry[26] != 0
            || entry[27] != 0
        {
            self.reset();
            return false;
        }

        let ordinal_field = entry[0];
        let ordinal = ordinal_field & 0x1F;
        let is_last = ordinal_field & LFN_LAST_ENTRY != 0;
        if ordinal_field & 0xA0 != 0 || ordinal == 0 || ordinal as usize > MAX_LFN_ENTRIES {
            self.reset();
            return false;
        }

        if self.slot_count == 0 {
            if !is_last {
                self.reset();
                return false;
            }
            self.total_entries = ordinal;
            self.expected_ordinal = ordinal;
            self.checksum = entry[13];
        } else if is_last || ordinal != self.expected_ordinal || entry[13] != self.checksum {
            self.reset();
            return false;
        }

        if ordinal != self.expected_ordinal || self.slot_count as usize >= MAX_LFN_ENTRIES {
            self.reset();
            return false;
        }

        let name_offset = (ordinal as usize - 1) * LFN_CHARS_PER_ENTRY;
        const NAME_OFFSETS: [usize; LFN_CHARS_PER_ENTRY] =
            [1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30];
        for (index, offset) in NAME_OFFSETS.iter().copied().enumerate() {
            self.units[name_offset + index] =
                u16::from_le_bytes([entry[offset], entry[offset + 1]]);
        }

        self.slots[self.slot_count as usize] = slot;
        self.slot_count += 1;
        self.expected_ordinal = ordinal - 1;
        true
    }

    pub fn decode(&self, short_name: &[u8; 11]) -> Option<String> {
        if self.slot_count == 0
            || self.expected_ordinal != 0
            || self.slot_count != self.total_entries
            || self.checksum != short_name_checksum(short_name)
        {
            return None;
        }

        let maximum_units = self.total_entries as usize * LFN_CHARS_PER_ENTRY;
        let mut name_length = maximum_units;
        let mut terminated = false;

        for index in 0..maximum_units {
            match self.units[index] {
                0 => {
                    name_length = index;
                    terminated = true;
                    break;
                }
                0xFFFF => return None,
                _ => {}
            }
        }

        if terminated
            && self.units[name_length + 1..maximum_units]
                .iter()
                .any(|unit| *unit != 0xFFFF)
        {
            return None;
        }
        if name_length == 0 || name_length > crate::directory_abi::MAX_UTF16_NAME_UNITS {
            return None;
        }

        let mut name = String::new();
        for decoded in core::char::decode_utf16(self.units[..name_length].iter().copied()) {
            let character = decoded.ok()?;
            if !is_valid_name_character(character) {
                return None;
            }
            name.push(character);
        }

        is_valid_name(&name).then_some(name)
    }

    pub const fn slots(&self) -> ([DirectorySlot; MAX_LFN_ENTRIES], u8) {
        (self.slots, self.slot_count)
    }
}

pub(crate) fn short_name_checksum(short_name: &[u8; 11]) -> u8 {
    short_name
        .iter()
        .copied()
        .fold(0u8, |sum, byte| sum.rotate_right(1).wrapping_add(byte))
}

pub(crate) fn encode(name: &str, short_name: &[u8; 11]) -> Option<Vec<[u8; 32]>> {
    if !is_valid_name(name) {
        return None;
    }

    let mut units = [0xFFFFu16; LFN_MAX_UTF16_UNITS];
    let mut length = 0usize;
    for unit in name.encode_utf16() {
        if length >= 255 {
            return None;
        }
        units[length] = unit;
        length += 1;
    }
    if length == 0 {
        return None;
    }

    let entry_count = (length + LFN_CHARS_PER_ENTRY - 1) / LFN_CHARS_PER_ENTRY;
    if length % LFN_CHARS_PER_ENTRY != 0 {
        units[length] = 0;
    }

    let checksum = short_name_checksum(short_name);
    let mut entries = Vec::with_capacity(entry_count);
    const NAME_OFFSETS: [usize; LFN_CHARS_PER_ENTRY] =
        [1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30];

    for physical_index in 0..entry_count {
        let ordinal = (entry_count - physical_index) as u8;
        let mut entry = [0u8; 32];
        entry[0] = ordinal
            | if physical_index == 0 {
                LFN_LAST_ENTRY
            } else {
                0
            };
        entry[11] = 0x0F;
        entry[12] = 0;
        entry[13] = checksum;
        entry[26..28].copy_from_slice(&0u16.to_le_bytes());

        let name_offset = (ordinal as usize - 1) * LFN_CHARS_PER_ENTRY;
        for (index, offset) in NAME_OFFSETS.iter().copied().enumerate() {
            entry[offset..offset + 2].copy_from_slice(&units[name_offset + index].to_le_bytes());
        }
        entries.push(entry);
    }

    Some(entries)
}

pub(crate) fn is_valid_name(name: &str) -> bool {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.starts_with(' ')
        || name.ends_with(' ')
        || name.ends_with('.')
        || name.encode_utf16().count() > 255
    {
        return false;
    }
    name.chars().all(is_valid_name_character)
}

fn is_valid_name_character(character: char) -> bool {
    !character.is_control()
        && !matches!(character, '"' | '*' | '/' | ':' | '<' | '>' | '?' | '|')
        && character as u32 != 92
}

pub(crate) fn format_short_name(short_name: &[u8; 11], nt_case: u8) -> String {
    let base_end = short_name[..8]
        .iter()
        .rposition(|byte| *byte != b' ')
        .map_or(0, |index| index + 1);
    let extension_end = short_name[8..]
        .iter()
        .rposition(|byte| *byte != b' ')
        .map_or(0, |index| index + 1);

    let mut name = String::new();
    for (index, byte) in short_name[..base_end].iter().copied().enumerate() {
        let byte = if index == 0 && byte == 0x05 {
            0xE5
        } else {
            byte
        };
        let mut character = if byte.is_ascii_graphic() {
            byte as char
        } else {
            '_'
        };
        if nt_case & 0x08 != 0 {
            character = character.to_ascii_lowercase();
        }
        name.push(character);
    }

    if extension_end > 0 {
        name.push('.');
        for byte in short_name[8..8 + extension_end].iter().copied() {
            let mut character = if byte.is_ascii_graphic() {
                byte as char
            } else {
                '_'
            };
            if nt_case & 0x10 != 0 {
                character = character.to_ascii_lowercase();
            }
            name.push(character);
        }
    }
    name
}

pub(crate) fn alias_candidate(name: &str, serial: u32) -> [u8; 11] {
    let (base, extension) = name.rsplit_once('.').unwrap_or((name, ""));
    let mut normalized_base = Vec::new();
    for character in base.chars() {
        if character == ' ' || character == '.' {
            continue;
        }
        if character.is_ascii_alphanumeric() || is_short_name_punctuation(character) {
            normalized_base.push(character.to_ascii_uppercase() as u8);
        } else {
            normalized_base.push(b'_');
        }
    }
    if normalized_base.is_empty() {
        normalized_base.push(b'_');
    }

    let mut digits = [0u8; 10];
    let mut value = serial;
    let mut digit_count = 0usize;
    loop {
        digits[digit_count] = b'0' + (value % 10) as u8;
        digit_count += 1;
        value /= 10;
        if value == 0 {
            break;
        }
    }

    let suffix_length = digit_count + 1;
    let prefix_length = 8usize.saturating_sub(suffix_length);
    let mut alias = [b' '; 11];
    let mut base_length = 0usize;
    for byte in normalized_base.iter().copied().take(prefix_length) {
        alias[base_length] = byte;
        base_length += 1;
    }
    alias[base_length] = b'~';
    base_length += 1;
    for digit in digits[..digit_count].iter().rev().copied() {
        alias[base_length] = digit;
        base_length += 1;
    }

    let mut extension_length = 0usize;
    for character in extension.chars() {
        if character == ' ' || character == '.' {
            continue;
        }
        if extension_length == 3 {
            break;
        }
        alias[8 + extension_length] =
            if character.is_ascii_alphanumeric() || is_short_name_punctuation(character) {
                character.to_ascii_uppercase() as u8
            } else {
                b'_'
            };
        extension_length += 1;
    }

    alias
}

fn is_short_name_punctuation(character: char) -> bool {
    matches!(
        character,
        '$' | '%' | '-' | '_' | '@' | '~' | '!' | '(' | ')' | '{' | '}' | '^' | '#' | '&'
    ) || character as u32 == 39
}

pub(crate) fn self_test() -> bool {
    let names = [
        "ThirteenChars",
        "FourteenChars!!",
        "VFAT UTF-16 Пример 😀.txt",
    ];
    let short_name = *b"TESTNA~1TXT";

    for name in names {
        let Some(entries) = encode(name, &short_name) else {
            return false;
        };
        let mut state = LongNameState::new();
        for (index, entry) in entries.iter().enumerate() {
            if !state.push(
                DirectorySlot {
                    sector_lba: 1,
                    offset: index * 32,
                },
                entry,
            ) {
                return false;
            }
        }
        if state.decode(&short_name).as_deref() != Some(name) {
            return false;
        }

        let mut corrupted_alias = short_name;
        corrupted_alias[0] ^= 1;
        if state.decode(&corrupted_alias).is_some() {
            return false;
        }

        if entries.len() > 1 {
            let mut incomplete = LongNameState::new();
            if !incomplete.push(
                DirectorySlot {
                    sector_lba: 1,
                    offset: 0,
                },
                &entries[0],
            ) || incomplete.decode(&short_name).is_some()
            {
                return false;
            }
        }

        let mut corrupted_entry = entries[0];
        corrupted_entry[13] ^= 0x80;
        let mut corrupted_state = LongNameState::new();
        let _ = corrupted_state.push(
            DirectorySlot {
                sector_lba: 1,
                offset: 0,
            },
            &corrupted_entry,
        );
        for (index, entry) in entries.iter().enumerate().skip(1) {
            let _ = corrupted_state.push(
                DirectorySlot {
                    sector_lba: 1,
                    offset: (index + 1) * 32,
                },
                entry,
            );
        }
        if corrupted_state.decode(&short_name).is_some() {
            return false;
        }
    }

    let mut maximum_name = String::new();
    for _ in 0..255 {
        maximum_name.push('x');
    }
    let Some(maximum_entries) = encode(&maximum_name, &short_name) else {
        return false;
    };
    if maximum_entries.len() != MAX_LFN_ENTRIES {
        return false;
    }
    let mut maximum_state = LongNameState::new();
    for (index, entry) in maximum_entries.iter().enumerate() {
        if !maximum_state.push(
            DirectorySlot {
                sector_lba: 2,
                offset: index * 32,
            },
            entry,
        ) {
            return false;
        }
    }
    if maximum_state.decode(&short_name).as_deref() != Some(maximum_name.as_str()) {
        return false;
    }
    maximum_name.push('x');
    if encode(&maximum_name, &short_name).is_some() {
        return false;
    }

    !is_valid_name("")
        && !is_valid_name(" trailing")
        && !is_valid_name("trailing ")
        && !is_valid_name("bad/name")
        && is_valid_name("valid long name.txt")
}
