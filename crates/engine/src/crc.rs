//! The checksum that ZIP and 7z files use.

/// The polynomial, with the highest power in the lowest bit.
const POLYNOMIAL: u32 = 0xEDB8_8320;

const TABLES: [[u32; 256]; 8] = tables();

const fn tables() -> [[u32; 256]; 8] {
    let mut tables = [[0; 256]; 8];
    let mut i = 0;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = if crc & 1 != 0 { crc >> 1 ^ POLYNOMIAL } else { crc >> 1 };
            bit += 1;
        }
        tables[0][i] = crc;
        i += 1;
    }
    let mut i = 256;
    while i < 8 * 256 {
        let before = tables[i / 256 - 1][i % 256];
        tables[i / 256][i % 256] = before >> 8 ^ tables[0][(before & 0xFF) as usize];
        i += 1;
    }
    tables
}

/// Adds up what comes in, one piece after the other.
#[derive(Clone, Copy, Default)]
pub struct Crc(u32);

impl Crc {
    pub fn update(&mut self, data: &[u8]) {
        let (crc, rest) = fold(!self.0, data);
        self.0 = !by_table(crc, rest);
    }

    pub fn value(self) -> u32 {
        self.0
    }

    /// Goes on where another one has ended.
    pub fn from_value(value: u32) -> Crc {
        Crc(value)
    }

    /// The checksum of two pieces in a row, from the checksums of both and the length of the second one.
    pub fn combine(first: u32, second: u32, second_len: u64) -> u32 {
        // Every byte that follows multiplies the first one by x^8.
        let (mut shift, mut power, mut left) = (1 << 31, 1 << 23, second_len);
        while left > 0 {
            if left & 1 != 0 {
                shift = multiply(shift, power);
            }
            power = multiply(power, power);
            left >>= 1;
        }
        multiply(shift, first) ^ second
    }
}

/// Multiplies two polynomials, without what is a multiple of the one above.
fn multiply(a: u32, mut b: u32) -> u32 {
    let mut product = 0;
    for bit in (0..32).rev() {
        if a >> bit & 1 != 0 {
            product ^= b;
        }
        b = if b & 1 != 0 { b >> 1 ^ POLYNOMIAL } else { b >> 1 };
    }
    product
}

/// Eight bytes at a time, for every processor.
fn by_table(mut crc: u32, data: &[u8]) -> u32 {
    let (chunks, rest) = data.as_chunks::<8>();
    for chunk in chunks {
        let low = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]) ^ crc;
        let at = |table: usize, value: u32| TABLES[table][(value & 0xFF) as usize];
        crc = at(7, low) ^ at(6, low >> 8) ^ at(5, low >> 16) ^ at(4, low >> 24)
            ^ at(3, chunk[4] as u32) ^ at(2, chunk[5] as u32) ^ at(1, chunk[6] as u32) ^ at(0, chunk[7] as u32);
    }
    for byte in rest {
        crc = crc >> 8 ^ TABLES[0][((crc ^ *byte as u32) & 0xFF) as usize];
    }
    crc
}

/// Goes through as much as the processor can do by itself, and hands back what is left over.
fn fold(crc: u32, data: &[u8]) -> (u32, &[u8]) {
    #[cfg(target_arch = "x86_64")]
    if data.len() >= 64 && std::is_x86_feature_detected!("pclmulqdq") && std::is_x86_feature_detected!("sse4.1") {
        let (blocks, rest) = data.as_chunks::<16>();
        return (unsafe { by_multiplying(crc, blocks) }, rest);
    }
    (crc, data)
}

/// Every byte of a large archive goes through here. See "Fast CRC Computation for Generic Polynomials Using PCLMULQDQ
/// Instruction" by Intel, where the numbers come from as well. There have to be at least four blocks.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "pclmulqdq,sse4.1")]
unsafe fn by_multiplying(crc: u32, blocks: &[[u8; 16]]) -> u32 {
    use std::arch::x86_64::*;

    let load = |block: &[u8; 16]| unsafe { _mm_loadu_si128(block.as_ptr() as *const __m128i) };
    // Moves a number forward by the distance that the keys stand for, and adds what is there.
    let step = |sum: __m128i, keys: __m128i, next: __m128i| {
        let (low, high) = (_mm_clmulepi64_si128::<0x00>(sum, keys), _mm_clmulepi64_si128::<0x11>(sum, keys));
        _mm_xor_si128(_mm_xor_si128(low, high), next)
    };
    let (by_64, by_16) = (_mm_set_epi64x(0x1_C6E4_1596, 0x1_5444_2BD4), _mm_set_epi64x(0x0_CCAA_009E, 0x1_7519_97D0));

    let (first, rest) = blocks.split_at(4);
    let mut sums = [load(&first[0]), load(&first[1]), load(&first[2]), load(&first[3])];
    sums[0] = _mm_xor_si128(sums[0], _mm_cvtsi32_si128(crc as i32));
    let (fours, rest) = rest.as_chunks::<4>();
    for four in fours {
        for (sum, block) in sums.iter_mut().zip(four) {
            *sum = step(*sum, by_64, load(block));
        }
    }
    let mut sum = sums[0];
    for next in &sums[1..] {
        sum = step(sum, by_16, *next);
    }
    for block in rest {
        sum = step(sum, by_16, load(block));
    }

    // From 128 bits to 64, and then to 32.
    let half = _mm_set_epi32(0, !0, 0, !0);
    let sum = _mm_xor_si128(_mm_srli_si128::<8>(sum), _mm_clmulepi64_si128::<0x10>(sum, by_16));
    let sum = _mm_xor_si128(_mm_srli_si128::<4>(sum), _mm_clmulepi64_si128::<0x00>(_mm_and_si128(sum, half), _mm_set_epi64x(0, 0x1_63CD_6124)));
    let keys = _mm_set_epi64x(0x1_F701_1641, 0x1_DB71_0641);
    let quotient = _mm_and_si128(_mm_clmulepi64_si128::<0x10>(_mm_and_si128(sum, half), keys), half);
    _mm_extract_epi32::<1>(_mm_xor_si128(sum, _mm_clmulepi64_si128::<0x00>(quotient, keys))) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    fn noise(len: usize) -> Vec<u8> {
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        (0..len)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state as u8
            })
            .collect()
    }

    fn sum(pieces: &[&[u8]]) -> u32 {
        let mut crc = Crc::default();
        pieces.iter().for_each(|piece| crc.update(piece));
        crc.value()
    }

    fn software(data: &[u8]) -> u32 {
        !by_table(!0, data)
    }

    #[test]
    fn known_sums() {
        assert_eq!((sum(&[]), sum(&[b"123456789"])), (0, 0xCBF4_3926));
        assert_eq!((software(&[]), software(b"123456789")), (0, 0xCBF4_3926));
        let text = b"The quick brown fox jumps over the lazy dog";
        for cut in 0..text.len() {
            assert_eq!(sum(&[&text[..cut], &text[cut..]]), 0x414F_A339, "{cut}");
        }
    }

    /// On a processor without the instructions, both are the same way.
    #[test]
    fn both_ways_come_to_the_same() {
        let data = noise((1 << 20) + 300);
        // Every length and every start, so that nothing depends on where the data lies.
        for len in 0..700 {
            let part = &data[len % 17..][..len];
            assert_eq!(sum(&[part]), software(part), "{len}");
        }
        for len in [4095, 4096, 4097, 65_535, 65_536, 65_537, (1 << 20) - 1, 1 << 20, (1 << 20) + 1, data.len()] {
            assert_eq!(sum(&[&data[..len]]), software(&data[..len]), "{len}");
        }
        for (value, len) in [(0u8, 100_000), (0xFF, 100_000), (0, 64), (0xFF, 64)] {
            let same = vec![value; len];
            assert_eq!(sum(&[&same]), software(&same), "{value} x {len}");
        }
        let whole = software(&data[..5000]);
        for cut in (0..=5000).step_by(7).chain([15, 16, 63, 64, 65, 128, 4999]) {
            assert_eq!(sum(&[&data[..cut], &data[cut..5000]]), whole, "{cut}");
        }
        let pieces: Vec<&[u8]> = data.chunks(777).collect();
        assert_eq!(sum(&pieces), software(&data));
    }

    #[test]
    fn sums_of_pieces_are_put_together() {
        let data = noise(300_000);
        let whole = software(&data);
        for cut in [0, 1, 7, 8, 9, 255, 65_535, 65_536, 150_001, 299_999, 300_000] {
            let (first, second) = data.split_at(cut);
            assert_eq!(Crc::combine(software(first), software(second), second.len() as u64), whole, "{cut}");
        }
        // Eight gigabytes of zeros that nobody has to go through, with a few more before or behind them.
        let few = software(&vec![0; 1 << 20]);
        let many = (20..33).fold(few, |sum, bits| Crc::combine(sum, sum, 1 << bits));
        assert_eq!(Crc::combine(many, few, 1 << 20), Crc::combine(few, many, 1 << 33));
        assert_ne!(many, few);
    }
}
