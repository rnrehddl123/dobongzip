//! The checksum that ZIP and 7z files use.

const TABLES: [[u32; 256]; 8] = tables();

const fn tables() -> [[u32; 256]; 8] {
    let mut tables = [[0; 256]; 8];
    let mut i = 0;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = if crc & 1 != 0 { crc >> 1 ^ 0xEDB8_8320 } else { crc >> 1 };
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
        let mut crc = !self.0;
        let (chunks, rest) = data.as_chunks::<8>();
        // Eight bytes at a time, because every byte of a large archive goes through here.
        for chunk in chunks {
            let low = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]) ^ crc;
            let at = |table: usize, value: u32| TABLES[table][(value & 0xFF) as usize];
            crc = at(7, low) ^ at(6, low >> 8) ^ at(5, low >> 16) ^ at(4, low >> 24)
                ^ at(3, chunk[4] as u32) ^ at(2, chunk[5] as u32) ^ at(1, chunk[6] as u32) ^ at(0, chunk[7] as u32);
        }
        for byte in rest {
            crc = crc >> 8 ^ TABLES[0][((crc ^ *byte as u32) & 0xFF) as usize];
        }
        self.0 = !crc;
    }

    pub fn value(self) -> u32 {
        self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_sums() {
        let sum = |pieces: &[&[u8]]| {
            let mut crc = Crc::default();
            pieces.iter().for_each(|piece| crc.update(piece));
            crc.value()
        };
        assert_eq!((sum(&[]), sum(&[b"123456789"])), (0, 0xCBF4_3926));
        let text = b"The quick brown fox jumps over the lazy dog";
        for cut in 0..text.len() {
            assert_eq!(sum(&[&text[..cut], &text[cut..]]), 0x414F_A339, "{cut}");
        }
    }
}