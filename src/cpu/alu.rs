pub(super) fn immediate(i: u32, x: u64, imm: u64, word: bool) -> Option<u64> {
    let f3 = (i >> 12) & 7;
    let raw = i >> 20;
    if word {
        let x = x as u32;
        let shift = raw & 31;
        return Some(sext_word(match f3 {
            0 => x.wrapping_add(imm as u32),
            1 if raw >> 5 == 0 => x << shift,
            5 if raw >> 5 == 0 => x >> shift,
            5 if raw >> 5 == 0x20 => ((x as i32) >> shift) as u32,
            _ => return None,
        }));
    }
    let shift = raw & 63;
    Some(match f3 {
        0 => x.wrapping_add(imm),
        1 if raw >> 6 == 0 => x << shift,
        2 => u64::from((x as i64) < (imm as i64)),
        3 => u64::from(x < imm),
        4 => x ^ imm,
        5 if raw >> 6 == 0 => x >> shift,
        5 if raw >> 6 == 0x10 => ((x as i64) >> shift) as u64,
        6 => x | imm,
        7 => x & imm,
        _ => return None,
    })
}

pub(super) fn registers(i: u32, x: u64, y: u64, word: bool) -> Option<u64> {
    let f3 = (i >> 12) & 7;
    let f7 = i >> 25;
    if word {
        let x = x as u32;
        let y = y as u32;
        let shift = y & 31;
        return Some(sext_word(match (f7, f3) {
            (0, 0) => x.wrapping_add(y),
            (0x20, 0) => x.wrapping_sub(y),
            (0, 1) => x << shift,
            (0, 5) => x >> shift,
            (0x20, 5) => ((x as i32) >> shift) as u32,
            _ => return None,
        }));
    }
    let shift = (y & 63) as u32;
    Some(match (f7, f3) {
        (0, 0) => x.wrapping_add(y),
        (0x20, 0) => x.wrapping_sub(y),
        (0, 1) => x << shift,
        (0, 2) => u64::from((x as i64) < (y as i64)),
        (0, 3) => u64::from(x < y),
        (0, 4) => x ^ y,
        (0, 5) => x >> shift,
        (0x20, 5) => ((x as i64) >> shift) as u64,
        (0, 6) => x | y,
        (0, 7) => x & y,
        _ => return None,
    })
}

fn sext_word(x: u32) -> u64 {
    x as i32 as i64 as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn word_operations_sign_extend_and_shift_amounts_wrap() {
        assert_eq!(
            registers(0, 0x7fff_ffff, 1, true),
            Some(0xffff_ffff_8000_0000)
        );
        assert_eq!(registers(1 << 12, 1, 65, false), Some(2));
        assert_eq!(
            immediate((63 << 20) | (1 << 12), 1, 63, false),
            Some(1 << 63)
        );
        assert_eq!(immediate((32 << 20) | (1 << 12), 1, 32, true), None);
    }
}
