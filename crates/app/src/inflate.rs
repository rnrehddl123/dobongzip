//! Unpacks the small texts that PNG files have packed. Archives go through 7-Zip, which wants whole files.

/// What is packed like in PNG files. `None` if it is damaged or longer than `most`.
pub fn zlib(data: &[u8], most: usize) -> Option<Vec<u8>> {
    let [first, second, rest @ ..] = data else { return None };
    // Nobody knows the dictionary that one of them may ask for.
    let is_usual = first & 15 == 8 && u16::from_be_bytes([*first, *second]).is_multiple_of(31) && second & 0x20 == 0;
    if is_usual { raw(rest, most) } else { None }
}

/// The same for what "gzip" has packed.
pub fn gzip(data: &[u8], most: usize) -> Option<Vec<u8>> {
    let [0x1F, 0x8B, 8, flags, _, _, _, _, _, _, rest @ ..] = data else { return None };
    let mut rest = rest;
    if flags & 4 != 0 {
        let length = u16::from_le_bytes([*rest.first()?, *rest.get(1)?]) as usize;
        rest = rest.get(2 + length..)?;
    }
    // The name of the file, and a remark.
    for flag in [8, 16] {
        if flags & flag != 0 {
            rest = &rest[rest.iter().position(|b| *b == 0)? + 1..];
        }
    }
    raw(rest.get(if flags & 2 != 0 { 2 } else { 0 }..)?, most)
}

struct Bits<'a> {
    data: &'a [u8],
    held: u32,
    count: u32,
}

impl Bits<'_> {
    /// Up to 16 of them, the lowest one first.
    fn take(&mut self, count: u32) -> Option<u32> {
        while self.count < count {
            let (byte, rest) = self.data.split_first()?;
            self.held |= (*byte as u32) << self.count;
            (self.data, self.count) = (rest, self.count + 8);
        }
        let value = self.held & ((1 << count) - 1);
        (self.held, self.count) = (self.held >> count, self.count - count);
        Some(value)
    }

    /// What is left of the byte that was begun does not count.
    fn bytes(&mut self, count: usize) -> Option<&[u8]> {
        (self.held, self.count) = (0, 0);
        let (bytes, rest) = self.data.split_at_checked(count)?;
        self.data = rest;
        Some(bytes)
    }
}

/// Signs that are written with fewer bits the more often they come.
struct Code {
    /// How many there are of each length.
    counts: [u16; 16],
    /// In the order of their codes.
    signs: Vec<u16>,
}

impl Code {
    fn new(lengths: &[u8]) -> Code {
        let mut counts = [0; 16];
        lengths.iter().for_each(|length| counts[*length as usize] += 1);
        counts[0] = 0;
        // Where those of each length begin.
        let mut next = [0; 16];
        for length in 1..16 {
            next[length] = next[length - 1] + counts[length - 1] as usize;
        }
        let mut signs = vec![0; next[15] + counts[15] as usize];
        for (sign, length) in (0..).zip(lengths).filter(|(_, length)| **length > 0) {
            signs[next[*length as usize]] = sign;
            next[*length as usize] += 1;
        }
        Code { counts, signs }
    }

    fn read(&self, bits: &mut Bits) -> Option<usize> {
        // Codes of one length follow each other, and those of the next length begin where they end.
        let (mut code, mut first, mut index) = (0u32, 0u32, 0u32);
        for count in &self.counts[1..] {
            code |= bits.take(1)?;
            let count = *count as u32;
            if code < first + count {
                // Codes that are not used may lead below the first one.
                return self.signs.get((index + code.checked_sub(first)?) as usize).map(|sign| *sign as usize);
            }
            index += count;
            first = (first + count) << 1;
            code <<= 1;
        }
        None
    }
}

/// The shortest length for each sign from 257 on, and how many bits say how much longer it is.
const LENGTHS: [(u16, u32); 29] = [
    (3, 0), (4, 0), (5, 0), (6, 0), (7, 0), (8, 0), (9, 0), (10, 0), (11, 1), (13, 1), (15, 1), (17, 1), (19, 2), (23, 2), (27, 2), (31, 2),
    (35, 3), (43, 3), (51, 3), (59, 3), (67, 4), (83, 4), (99, 4), (115, 4), (131, 5), (163, 5), (195, 5), (227, 5), (258, 0),
];

/// The order in which the lengths of the codes for lengths are written.
const ORDER: [usize; 19] = [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15];

/// How far back something lies that comes again. The numbers grow like those of the lengths.
fn distance(sign: usize, bits: &mut Bits) -> Option<usize> {
    let extra = (sign as u32 / 2).saturating_sub(1);
    let base = if sign < 4 { sign } else { (2 + sign % 2) << extra };
    (sign < 30).then_some(())?;
    Some(base + 1 + bits.take(extra)? as usize)
}

fn raw(data: &[u8], most: usize) -> Option<Vec<u8>> {
    let mut bits = Bits { data, held: 0, count: 0 };
    let mut out = Vec::new();
    loop {
        let is_last = bits.take(1)? == 1;
        let (letters, distances) = match bits.take(2)? {
            0 => {
                let header = bits.bytes(4)?;
                let length = u16::from_le_bytes([header[0], header[1]]);
                if length != !u16::from_le_bytes([header[2], header[3]]) || out.len() + length as usize > most {
                    return None;
                }
                out.extend_from_slice(bits.bytes(length as usize)?);
                if is_last {
                    return Some(out);
                }
                continue;
            }
            1 => {
                let lengths: Vec<u8> = (0..288).map(|sign| match sign { 0..144 => 8, 144..256 => 9, 256..280 => 7, _ => 8 }).collect();
                (Code::new(&lengths), Code::new(&[5; 30]))
            }
            2 => codes(&mut bits)?,
            _ => return None,
        };
        loop {
            match letters.read(&mut bits)? {
                letter @ 0..256 if out.len() < most => out.push(letter as u8),
                256 => break,
                sign => {
                    let (shortest, extra) = *LENGTHS.get(sign.checked_sub(257)?)?;
                    let length = shortest as usize + bits.take(extra)? as usize;
                    let sign = distances.read(&mut bits)?;
                    let from = out.len().checked_sub(distance(sign, &mut bits)?)?;
                    if out.len() + length > most {
                        return None;
                    }
                    // It may go on into what is only being written.
                    for at in from..from + length {
                        out.push(out[at]);
                    }
                }
            }
        }
        if is_last {
            return Some(out);
        }
    }
}

/// Reads which signs are written how.
fn codes(bits: &mut Bits) -> Option<(Code, Code)> {
    let (letters, distances, count) = (bits.take(5)? as usize + 257, bits.take(5)? as usize + 1, bits.take(4)? as usize + 4);
    let mut lengths = [0; 19];
    for place in &ORDER[..count] {
        lengths[*place] = bits.take(3)? as u8;
    }
    let code = Code::new(&lengths);
    let mut lengths: Vec<u8> = Vec::with_capacity(320);
    while lengths.len() < letters + distances {
        let (length, times) = match code.read(bits)? {
            length @ 0..16 => (length as u8, 1),
            16 => (*lengths.last()?, 3 + bits.take(2)?),
            17 => (0, 3 + bits.take(3)?),
            _ => (0, 11 + bits.take(7)?),
        };
        lengths.extend(std::iter::repeat_n(length, times as usize));
    }
    (lengths.len() == letters + distances).then(|| (Code::new(&lengths[..letters]), Code::new(&lengths[letters..])))
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// The same as below, as a file of "gzip".
    pub fn gzipped(data: &[u8]) -> Vec<u8> {
        [b"\x1F\x8B\x08\0\0\0\0\0\0\0", &stored(data)[2..]].concat()
    }

    /// Without making anything smaller.
    pub fn stored(data: &[u8]) -> Vec<u8> {
        let mut packed = vec![0x78, 0x01];
        let count = data.chunks(60_000).count().max(1);
        for i in 0..count {
            let part = data.chunks(60_000).nth(i).unwrap_or(&[]);
            let length = part.len() as u16;
            packed.push((i + 1 == count) as u8);
            packed.extend(length.to_le_bytes().into_iter().chain((!length).to_le_bytes()));
            packed.extend(part);
        }
        packed.extend([0; 4]);
        packed
    }

    /// So many zeros in very few bytes.
    pub fn zeros(count: usize) -> Vec<u8> {
        let (mut bits, mut packed, mut held) = (0u32, vec![0x78, 0x01], 0u32);
        let mut put = |value: u32, count: u32| {
            held |= value << bits;
            bits += count;
            while bits >= 8 {
                packed.push(held as u8);
                (held, bits) = (held >> 8, bits - 8);
            }
        };
        // One block with the usual codes, whose first bit is the highest one: "0" is 0x30, and 285 repeats it 258 times.
        put(0b011, 3);
        let zero = 0x30u32.reverse_bits() >> 24;
        let (many, rest) = (count.saturating_sub(1) / 258, count.saturating_sub(1) % 258);
        put(zero, 8);
        for _ in 0..many {
            put(0b1100_0101u32.reverse_bits() >> 24, 8);
            put(0, 5);
        }
        (0..rest).for_each(|_| put(zero, 8));
        put(0, 7);
        put(0, 8);
        packed
    }

    #[test]
    fn unpacks_very_much() {
        for count in [1, 2, 259, 100_000] {
            assert_eq!(zlib(&zeros(count), count).map(|data| (data.len(), data.iter().all(|b| *b == 0))), Some((count, true)), "{count}");
            assert_eq!(zlib(&zeros(count), count - 1), None);
        }
    }

    fn bytes(digits: &str) -> Vec<u8> {
        (0..digits.len()).step_by(2).map(|i| u8::from_str_radix(&digits[i..i + 2], 16).unwrap()).collect()
    }

    /// Packed by zlib itself.
    #[test]
    fn unpacks_what_others_have_packed() {
        let most = 1 << 20;
        // Without the sign at the beginning, with a dictionary that nobody has, and with something from before the beginning.
        for wrong in ["4b4c4a4ea49a00", "78bb4b4c4a4e0400", "78014b4c4a4e04a200"] {
            assert_eq!(zlib(&bytes(wrong), most), None, "{wrong}");
        }
        for (packed, text) in SAMPLES {
            let text = text();
            assert_eq!(zlib(&bytes(packed), most).as_deref(), Some(text.as_bytes()));
            assert_eq!(zlib(&bytes(packed), text.len()).map(|t| t.len()), Some(text.len()));
            assert_eq!(zlib(&bytes(packed), text.len() - 1), None);
            // Without its end, or with something wrong in the middle, it is not read beyond what is there.
            for length in 0..packed.len() / 2 - 5 {
                assert_eq!(zlib(&bytes(packed)[..length], most), None, "{length}");
            }
            for at in 2..packed.len() / 2 {
                let mut damaged = bytes(packed);
                damaged[at] ^= 0x55;
                let _ = zlib(&damaged, most);
            }
        }
        assert_eq!(zlib(&stored(&[7; 130_000]), most).unwrap(), vec![7; 130_000]);
        assert_eq!(zlib(&stored(&[]), most).unwrap(), b"");
    }

    #[test]
    fn unpacks_gzip() {
        let body = &bytes(SAMPLES[0].0)[2..];
        let text = SAMPLES[0].1();
        let header = |flags: u8, more: &[u8]| [&[0x1F, 0x8B, 8, flags, 0, 0, 0, 0, 0, 3][..], more, body].concat();
        for (flags, more) in [(0, &b""[..]), (8, b"name\0"), (4 | 8 | 16, b"\x02\0xxname\0remark\0"), (2, b"\0\0")] {
            assert_eq!(gzip(&header(flags, more), 1 << 20).as_deref(), Some(text.as_bytes()), "{flags}");
        }
        assert_eq!((gzip(b"\x1F\x8B\x08\x08\0\0\0\0\0\x03no end", 100), gzip(b"\x1F\x8B", 100), gzip(b"", 100)), (None, None, None));
    }

    type Sample = (&'static str, fn() -> String);
    /// The first one with the usual codes, the second one with codes of its own.
    const SAMPLES: [Sample; 2] = [
        ("78014b4c4a4ec48174145ef7b7bcded2f9a669030025a610e7", || format!("{}, 도봉산", "abc".repeat(9))),
        (
            "78da7d935bae83300c44b7c21212c779787653a9fcb5baa874ffba46b40212bb5f8419c0333921609de7fbb4bee7659dd6db7379ccaf6979fd3d97f714e15a0ccf\
             11785f2bb00dca30f554608e16186a618c628b1863848041237db09398d1e7175c0529b8f4d022975a05a7bb26389a11e36819f16da6d13e2b8ed8178db15d33c9\
             0f50b9161f55d158aea72f3a56d5898ea3994ca3696af348682f4bde9a8f78abc12cd2c8ac4acf8cb875cc52ec9825a10b332ef5cc2c2bf5f3cea583590d07b3da\
             ea9759abf4612659766635623f2ff40319e5ec234b39b8c85837c83b06ecfd6265db5593a54e32516ef12c646420131e9151c803b2145b8f8c53ea90654d7416fe\
             0105b29c96",
            || (0..60).map(|i| format!("{}:{}", i * i % 977, &"seed steps sampler prompt"[i % 23..])).collect::<Vec<_>>().join(" "),
        ),
    ];
}
