use std::collections::BTreeMap;

use crate::memory::{Memory, MemoryError};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ElfError {
    Truncated,
    Unsupported,
    InvalidSegment,
    InvalidEntry,
    Memory(MemoryError),
}

/// Map a static little-endian RV64 executable into zero-based RAM.
///
/// Uses virtual addresses as RAM addresses. Only non-overlapping PT_LOAD
/// segments are copied. No relocation, dynamic loader or page permissions.
pub fn load_elf(bytes: &[u8], memory_size: usize) -> Result<(Memory, u64), ElfError> {
    let header = bytes.get(..64).ok_or(ElfError::Truncated)?;
    if &header[..7] != b"\x7fELF\x02\x01\x01"
        || le16(header, 16) != 2
        || le16(header, 18) != 243
        || le32(header, 20) != 1
        || le32(header, 48) & 1 != 0
        || le16(header, 52) != 64
        || le16(header, 54) != 56
    {
        return Err(ElfError::Unsupported);
    }

    let entry = le64(header, 24);
    let start = usize::try_from(le64(header, 32)).map_err(|_| ElfError::Truncated)?;
    let count = usize::from(le16(header, 56));
    let end = start.checked_add(56 * count).ok_or(ElfError::Truncated)?;
    let table = bytes.get(start..end).ok_or(ElfError::Truncated)?;
    let mut ram = Memory::new(memory_size);
    let mut ranges = BTreeMap::<usize, usize>::new();
    let mut executable_entry = false;
    for row in table.as_chunks::<56>().0 {
        match le32(row, 0) {
            2 | 3 => return Err(ElfError::Unsupported), // PT_DYNAMIC, PT_INTERP
            1 => (),
            _ => continue,
        }
        let off = le64(row, 8);
        let address = le64(row, 16);
        let file_size = le64(row, 32);
        let mem_size = le64(row, 40);
        let alignment = le64(row, 48);
        if file_size > mem_size
            || (alignment > 1
                && (!alignment.is_power_of_two() || address % alignment != off % alignment))
        {
            return Err(ElfError::InvalidSegment);
        }
        let offset = usize::try_from(off).map_err(|_| ElfError::Truncated)?;
        let file_len = usize::try_from(file_size).map_err(|_| ElfError::Truncated)?;
        let file_end = offset.checked_add(file_len).ok_or(ElfError::Truncated)?;
        let data = bytes.get(offset..file_end).ok_or(ElfError::Truncated)?;
        let mem_len = usize::try_from(mem_size).map_err(|_| ElfError::InvalidSegment)?;
        let region = ram.range(address, mem_len).map_err(ElfError::Memory)?;
        if !region.is_empty() {
            let before_overlaps = ranges
                .range(..=region.start)
                .next_back()
                .is_some_and(|(_, &end)| end > region.start);
            let after_overlaps = ranges
                .range(region.start..)
                .next()
                .is_some_and(|(&start, _)| start < region.end);
            if before_overlaps || after_overlaps {
                return Err(ElfError::InvalidSegment);
            }
            ranges.insert(region.start, region.end);
        }
        if le32(row, 4) & 1 != 0
            && entry >= address
            && (entry - address)
                .checked_add(4)
                .is_some_and(|end| end <= file_size)
        {
            executable_entry = true;
        }
        ram.write(address, data).map_err(ElfError::Memory)?;
    }
    if entry & 3 != 0 || !executable_entry {
        return Err(ElfError::InvalidEntry);
    }
    Ok((ram, entry))
}

/// File offset of the loadable segment, one page in.
const SEGMENT_OFFSET: u64 = 0x1000;

/// Build a static little-endian RV64 executable that [`load_elf`] accepts.
///
/// The file holds one read, write and execute `PT_LOAD` segment: `image`
/// loads at `base` and is followed by `bss_size` zero bytes.
pub fn executable(base: u64, entry: u64, image: &[u8], bss_size: u64) -> Vec<u8> {
    let offset = SEGMENT_OFFSET + base % SEGMENT_OFFSET;
    let mut bytes = vec![0; offset as usize];
    bytes[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
    bytes[16..18].copy_from_slice(&2_u16.to_le_bytes()); // ET_EXEC
    bytes[18..20].copy_from_slice(&243_u16.to_le_bytes()); // EM_RISCV
    bytes[20..24].copy_from_slice(&1_u32.to_le_bytes());
    bytes[24..32].copy_from_slice(&entry.to_le_bytes());
    bytes[32..40].copy_from_slice(&64_u64.to_le_bytes());
    bytes[52..54].copy_from_slice(&64_u16.to_le_bytes());
    bytes[54..56].copy_from_slice(&56_u16.to_le_bytes());
    bytes[56..58].copy_from_slice(&1_u16.to_le_bytes());
    let size = image.len() as u64;
    let header = &mut bytes[64..120];
    header[..4].copy_from_slice(&1_u32.to_le_bytes()); // PT_LOAD
    header[4..8].copy_from_slice(&7_u32.to_le_bytes()); // R W X
    for (at, value) in [
        (8, offset),
        (16, base),
        (24, base),
        (32, size),
        (40, size + bss_size),
        (48, SEGMENT_OFFSET),
    ] {
        header[at..at + 8].copy_from_slice(&u64::to_le_bytes(value));
    }
    bytes.extend_from_slice(image);
    bytes
}

fn le16(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes(bytes[offset..offset + 2].try_into().unwrap())
}

fn le32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

fn le64(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn elf(words: &[u32]) -> Vec<u8> {
        let mut bytes = vec![0; 120];
        bytes[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
        bytes[16..18].copy_from_slice(&2_u16.to_le_bytes());
        bytes[18..20].copy_from_slice(&243_u16.to_le_bytes());
        bytes[20..24].copy_from_slice(&1_u32.to_le_bytes());
        bytes[24..32].copy_from_slice(&32_u64.to_le_bytes());
        bytes[32..40].copy_from_slice(&64_u64.to_le_bytes());
        bytes[52..54].copy_from_slice(&64_u16.to_le_bytes());
        bytes[54..56].copy_from_slice(&56_u16.to_le_bytes());
        bytes[56..58].copy_from_slice(&1_u16.to_le_bytes());
        bytes[64..68].copy_from_slice(&1_u32.to_le_bytes());
        bytes[68..72].copy_from_slice(&5_u32.to_le_bytes());
        bytes[72..80].copy_from_slice(&120_u64.to_le_bytes());
        bytes[80..88].copy_from_slice(&32_u64.to_le_bytes());
        bytes[96..104].copy_from_slice(&((words.len() as u64) * 4).to_le_bytes());
        bytes[104..112].copy_from_slice(&((words.len() as u64) * 4 + 8).to_le_bytes());
        bytes.extend(words.iter().flat_map(|w| w.to_le_bytes()));
        bytes
    }

    #[test]
    fn written_executables_load_back_with_their_bss_zeroed() {
        for base in [0, 0x1000, 0x2344] {
            let image = [0x13, 0, 0, 0, 0x73, 0, 0x10, 0];
            let bytes = executable(base, base + 4, &image, 16);
            let (ram, entry) = load_elf(&bytes, 0x4000).unwrap();
            assert_eq!(entry, base + 4);
            assert_eq!(ram.read(base, 8).unwrap(), &image);
            assert_eq!(ram.read(base + 8, 16).unwrap(), &[0; 16]);
        }
        assert_eq!(
            load_elf(&executable(0, 8, &[0; 8], 0), 64).unwrap_err(),
            ElfError::InvalidEntry
        );
    }

    #[test]
    fn copies_file_bytes_and_zero_fills_the_memory_tail() {
        let (ram, entry) = load_elf(&elf(&[0x0010_0073]), 64).unwrap();
        assert_eq!(entry, 32);
        assert_eq!(
            ram.read(entry, 12).unwrap(),
            &[0x73, 0, 0x10, 0, 0, 0, 0, 0, 0, 0, 0, 0]
        );
    }

    #[test]
    fn rejects_out_of_range_truncated_and_non_executable_images() {
        let mut bytes = elf(&[0x0010_0073]);
        assert!(matches!(load_elf(&bytes, 40), Err(ElfError::Memory(_))));
        assert!(matches!(
            load_elf(&bytes[..123], 64),
            Err(ElfError::Truncated)
        ));
        bytes[68] = 4;
        assert!(matches!(load_elf(&bytes, 64), Err(ElfError::InvalidEntry)));
    }

    #[test]
    fn rejects_overlapping_load_segments_and_out_of_file_header_tables() {
        let source = elf(&[0x0010_0073]);
        let mut both = source[..120].to_vec();
        both[56..58].copy_from_slice(&2_u16.to_le_bytes());
        both[72..80].copy_from_slice(&176_u64.to_le_bytes());
        both.extend_from_within(64..120);
        both.extend_from_slice(&source[120..]);
        assert!(matches!(load_elf(&both, 64), Err(ElfError::InvalidSegment)));

        let mut invalid_table = source;
        invalid_table[32..40].copy_from_slice(&u64::MAX.to_le_bytes());
        assert!(matches!(
            load_elf(&invalid_table, 64),
            Err(ElfError::Truncated)
        ));
    }
}
