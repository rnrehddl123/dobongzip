//! Encrypts files for ZIP archives in the way that WinZip calls AE-2, always with AES-256. Nearly every program knows it. The ciphers
//! are those of Windows.
//!
//! Every file has a salt of its own. Together with the password, that leads to one key for AES and to another one for the code at the
//! end, which tells whether anything has been changed. What AES encrypts are only the numbers of the blocks, and the data is added to
//! what comes out of that.

use std::ptr;

use crate::error::{Error, Result};
use crate::platform::crypto::{self, Aes, HmacSha1};
use crate::trf;

const SALT: usize = 16;
/// Tells nearly every wrong password from the right one before anything is decrypted.
const CHECK: usize = 2;
/// The first bytes of an HMAC-SHA1.
const CODE: usize = 10;
const KEY: usize = 32;
const ROUNDS: u64 = 1000;
const BLOCK: usize = 16;

fn failed(status: i32) -> Error {
    Error::Other(trf!("Windows의 암호화 기능을 쓰지 못했습니다 (0x{status:08X}).", "The encryption of Windows did not work (0x{status:08X})."))
}

/// Both keys, and what tells whether the password is right.
struct Keys([u8; 2 * KEY + CHECK]);

impl Drop for Keys {
    fn drop(&mut self) {
        // Nobody reads this any more, so the compiler would leave out anything simpler.
        self.0.iter_mut().for_each(|byte| unsafe { ptr::write_volatile(byte, 0) });
    }
}

/// Encrypts a single file from its beginning to its end.
pub(crate) struct Cipher {
    /// What comes before the data.
    pub head: [u8; SALT + CHECK],
    aes: Aes,
    hmac: HmacSha1,
    /// The number of the next block.
    next: u128,
    /// What the last number has become, and how much of that is used up.
    last: [u8; BLOCK],
    used: usize,
}

impl Cipher {
    /// How much longer a file gets.
    pub const OVERHEAD: u64 = (SALT + CHECK + CODE) as u64;

    /// This takes about a millisecond, because it is meant to.
    pub fn new(password: &str) -> Result<Cipher> {
        let mut salt = [0; SALT];
        crypto::random(&mut salt).map_err(failed)?;
        Cipher::with_salt(password, salt)
    }

    fn with_salt(password: &str, salt: [u8; SALT]) -> Result<Cipher> {
        let mut keys = Keys([0; _]);
        crypto::derive_key(password.as_bytes(), &salt, ROUNDS, &mut keys.0).map_err(failed)?;
        let (aes_key, rest) = keys.0.split_at(KEY);
        let (hmac_key, check) = rest.split_at(KEY);
        let aes = Aes::new(aes_key).map_err(failed)?;
        let hmac = HmacSha1::new(hmac_key).map_err(failed)?;
        let mut head = [0; SALT + CHECK];
        head[..SALT].copy_from_slice(&salt);
        head[SALT..].copy_from_slice(check);
        Ok(Cipher { head, aes, hmac, next: 1, last: [0; BLOCK], used: BLOCK })
    }

    /// Encrypts what comes next in the file. The result is exactly as long, and there should not be more than a few megabytes at once.
    pub fn encrypt(&mut self, data: &[u8], out: &mut [u8]) -> Result<()> {
        assert!(data.len() == out.len() && u32::try_from(data.len()).is_ok());
        let begun = data.len().min(BLOCK - self.used);
        out[..begun].copy_from_slice(&self.last[self.used..self.used + begun]);
        self.used += begun;
        let (blocks, end) = out[begun..].as_chunks_mut::<BLOCK>();
        self.fill(blocks)?;
        if !end.is_empty() {
            let mut last = [[0; BLOCK]];
            self.fill(&mut last)?;
            [self.last] = last;
            self.used = end.len();
            end.copy_from_slice(&self.last[..self.used]);
        }
        out.iter_mut().zip(data).for_each(|(out, byte)| *out ^= byte);
        self.hmac.update(out).map_err(failed)
    }

    /// What the next numbers become.
    fn fill(&mut self, blocks: &mut [[u8; BLOCK]]) -> Result<()> {
        if blocks.is_empty() {
            return Ok(());
        }
        for block in blocks.iter_mut() {
            *block = self.next.to_le_bytes();
            self.next += 1;
        }
        self.aes.encrypt(blocks).map_err(failed)
    }

    /// What comes behind the data.
    pub fn finish(self) -> Result<[u8; CODE]> {
        let sum = self.hmac.finish().map_err(failed)?;
        Ok(*sum.first_chunk().unwrap())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A file in the form that it has in an archive, encrypted in pieces of these lengths. The last one takes the rest.
    fn encrypt(data: &[u8], pieces: &[usize]) -> Vec<u8> {
        let mut cipher = Cipher::with_salt("p@ss word 1", *b"0123456789abcdef").unwrap();
        let mut result = cipher.head.to_vec();
        let mut rest = data;
        for len in pieces.iter().copied().chain([usize::MAX]) {
            let (piece, others) = rest.split_at(len.min(rest.len()));
            let mut out = vec![0xEE; piece.len()];
            cipher.encrypt(piece, &mut out).unwrap();
            result.extend(out);
            rest = others;
        }
        result.extend(cipher.finish().unwrap());
        result
    }

    /// Worked out with the hashlib of Python and the AES of OpenSSL.
    #[test]
    fn it_is_what_others_make_of_it() {
        let hex = |data: &[u8]| data.iter().map(|byte| format!("{byte:02x}")).collect::<String>();
        assert_eq!(hex(&encrypt(b"", &[])), "303132333435363738396162636465669a4b9eb5a7521a62772950d8");
        assert_eq!(hex(&encrypt("도봉산 is a mountain in Seoul, 740 m high.".as_bytes(), &[])), "303132333435363738396162636465669a4b904d408b273c13a28f70ccd2bd6d2485f2c32a56f504b2360e19875b2cab4698355128e5239c7dd55075999425517b517c52af15135c31");
    }

    #[test]
    fn it_does_not_matter_where_a_file_is_cut() {
        let data: Vec<u8> = (0..70_000u64).map(|i| ((i * i) >> 7) as u8).collect();
        for len in [0, 1, 15, 16, 17, 31, 32, 33, 1000, 65_536, data.len()] {
            let whole = encrypt(&data[..len], &[]);
            assert_eq!(whole.len() as u64, len as u64 + Cipher::OVERHEAD);
            for pieces in [&[1; 40][..], &[0, 15, 1, 0, 16, 17], &[16, 16], &[5, 6, 5, 32, 3], &[65_535, 2], &[65_536]] {
                assert!(encrypt(&data[..len], pieces) == whole, "{len} {pieces:?}");
            }
        }
    }

    #[test]
    fn no_two_files_have_the_same_salt() {
        let [a, b] = [(); 2].map(|_| Cipher::new("secret").unwrap().head);
        assert_ne!(a[..SALT], b[..SALT]);
    }
}
