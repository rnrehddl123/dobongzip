#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use dz_engine::extract::{extract, ExtractOptions, Outcome, Progress};
use dz_engine::{Archive, OpenOptions, Result};

/// Fresh folder that disappears with the test.
pub struct TempDir(pub PathBuf);

impl TempDir {
    pub fn new(name: &str) -> TempDir {
        let path = std::env::temp_dir().join(format!("dz-test-{name}-{}", dz_engine::util::unique_id()));
        fs::create_dir_all(&path).unwrap();
        TempDir(path)
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }

    pub fn write(&self, name: &str, data: impl AsRef<[u8]>) -> PathBuf {
        let path = self.path(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, data).unwrap();
        path
    }

    /// Every file below, as "a/b.txt", sorted.
    pub fn files(&self) -> Vec<String> {
        list_files(&self.0)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = dz_engine::util::remove_tree(&self.0);
    }
}

pub fn list_files(root: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else {
                out.push(path.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/"));
            }
        }
    }
    out.sort();
    out
}

pub fn write_protect(path: &Path) {
    let mut permissions = fs::metadata(path).unwrap().permissions();
    permissions.set_readonly(true);
    fs::set_permissions(path, permissions).unwrap();
}

/// The "downloaded from the internet" mark.
pub fn mark_as_download(path: &Path) {
    fs::write(format!("{}:Zone.Identifier", path.display()), "[ZoneTransfer]\r\nZoneId=3\r\n").unwrap();
}

pub fn is_marked(path: &Path) -> bool {
    fs::read_to_string(format!("{}:Zone.Identifier", path.display())).is_ok_and(|mark| mark.contains("ZoneId=3"))
}

pub fn read(path: impl AsRef<Path>) -> String {
    let path = path.as_ref();
    String::from_utf8(fs::read(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))).unwrap()
}

pub fn open(path: &Path) -> Result<Archive> {
    Archive::open(path, &OpenOptions::default())
}

pub fn open_with(path: &Path, password: &str) -> Result<Archive> {
    Archive::open(path, &OpenOptions { password: Some(password.into()), ..Default::default() })
}

pub fn smart(path: &Path) -> Result<Outcome> {
    extract(&open(path)?, &ExtractOptions::smart(path.parent().unwrap()), &Arc::default())
}

pub fn run(archive: &Archive, options: &ExtractOptions) -> Result<Outcome> {
    extract(archive, options, &Arc::<Progress>::default())
}

/// Windows' own bsdtar, an implementation unrelated to 7-Zip. It turns all names into the code page of the user, and gives up or even
/// crashes if one of them has no place there. Korean ones only work in a Korean Windows, so nobody may give it any. For those, there
/// are `RawZip` and `long_tar_entry`.
pub fn bsdtar(dir: &Path, args: &[&str]) {
    let foreign: Vec<_> = args.iter().map(|arg| arg.to_string()).chain(list_files(dir)).filter(|name| !name.is_ascii()).collect();
    assert!(foreign.is_empty(), "tar would not understand this in another Windows: {foreign:?}");
    let tar = PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32").join("tar.exe");
    let output = Command::new(tar).current_dir(dir).args(args).output().unwrap();
    assert!(output.status.success(), "tar {args:?}: {}", String::from_utf8_lossy(&output.stderr));
}

pub fn crc32(data: &[u8]) -> u32 {
    !data.iter().fold(!0u32, |mut crc, byte| {
        crc ^= *byte as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 { crc >> 1 ^ 0xEDB8_8320 } else { crc >> 1 };
        }
        crc
    })
}

/// Writes ZIP files byte by byte, including ones no sane program would create.
#[derive(Default)]
pub struct RawZip {
    data: Vec<u8>,
    directory: Vec<u8>,
    count: u16,
}

pub struct RawEntry<'a> {
    pub name: &'a [u8],
    pub data: &'a [u8],
    pub flags: u16,
    /// Upper byte: host system (3 = Unix).
    pub made_by: u16,
    pub external: u32,
    pub bad_crc: bool,
    pub comment: &'a [u8],
    /// What `data` is without its encryption.
    pub plain: Option<&'a [u8]>,
    /// The sizes and the checksum are not known yet in front of the data. They come after it, as the flag 8 says.
    pub sizes_behind: bool,
}

impl<'a> RawEntry<'a> {
    pub fn new(name: &'a [u8], data: &'a [u8]) -> Self {
        RawEntry { name, data, flags: 0, made_by: 20, external: 0, bad_crc: false, comment: b"", plain: None, sizes_behind: false }
    }
}

impl RawZip {
    pub fn add(mut self, entry: RawEntry) -> Self {
        let offset = self.data.len() as u32;
        let plain = entry.plain.unwrap_or(entry.data);
        let crc = crc32(plain) ^ if entry.bad_crc { 0x55 } else { 0 };
        let sizes = [crc, entry.data.len() as u32, plain.len() as u32].map(u32::to_le_bytes).concat();
        let shared = |sizes: &[u8]| {
            let mut shared = Vec::new();
            shared.extend(20u16.to_le_bytes());
            shared.extend((entry.flags | (entry.sizes_behind as u16) << 3).to_le_bytes());
            shared.extend(0u16.to_le_bytes()); // stored
            shared.extend([0x00, 0x60, 0x99, 0x59]); // 2024-12-25 12:00
            shared.extend(sizes);
            shared.extend((entry.name.len() as u16).to_le_bytes());
            shared.extend(0u16.to_le_bytes());
            shared
        };

        self.data.extend(b"PK\x03\x04");
        self.data.extend(shared(if entry.sizes_behind { &[0; 12] } else { &sizes }));
        self.data.extend(entry.name);
        self.data.extend(entry.data);
        if entry.sizes_behind {
            self.data.extend(b"PK\x07\x08");
            self.data.extend(&sizes);
        }

        self.directory.extend(b"PK\x01\x02");
        self.directory.extend(entry.made_by.to_le_bytes());
        self.directory.extend(shared(&sizes));
        self.directory.extend((entry.comment.len() as u16).to_le_bytes());
        self.directory.extend([0; 4]); // disk, internal attributes
        self.directory.extend(entry.external.to_le_bytes());
        self.directory.extend(offset.to_le_bytes());
        self.directory.extend(entry.name);
        self.directory.extend(entry.comment);
        self.count += 1;
        self
    }

    pub fn file(self, name: &str, data: &str) -> Self {
        let entry = RawEntry { flags: 0x800, ..RawEntry::new(name.as_bytes(), data.as_bytes()) };
        self.add(entry)
    }

    /// Symbolic link, as Unix tools store it.
    pub fn link(self, name: &str, target: &str) -> Self {
        let entry = RawEntry { made_by: 0x031E, external: 0o120777 << 16, ..RawEntry::new(name.as_bytes(), target.as_bytes()) };
        self.add(entry)
    }

    pub fn build(mut self) -> Vec<u8> {
        let start = self.data.len() as u32;
        self.data.extend(&self.directory);
        self.data.extend(b"PK\x05\x06\0\0\0\0");
        self.data.extend(self.count.to_le_bytes());
        self.data.extend(self.count.to_le_bytes());
        self.data.extend((self.directory.len() as u32).to_le_bytes());
        self.data.extend(start.to_le_bytes());
        self.data.extend([0, 0]);
        self.data
    }
}

/// A cabinet with one file in it, stored as it is.
pub struct RawCab<'a> {
    /// Cabinets that belong together have the same.
    pub set: u16,
    /// Counted from zero.
    pub number: u16,
    pub previous: Option<&'a str>,
    pub next: Option<&'a str>,
}

impl RawCab<'_> {
    pub fn build(&self, name: &str, data: &[u8]) -> Vec<u8> {
        let mut links: Vec<u8> = Vec::new();
        for file in [self.previous, self.next].into_iter().flatten() {
            links.extend(file.as_bytes());
            links.extend(b"\0disk\0");
        }
        let folder = 36 + links.len();
        let file = folder + 8;
        let block = file + 16 + name.len() + 1;
        let total = block + 8 + data.len();
        let number = |n: usize| (n as u32).to_le_bytes();
        let mut out = b"MSCF".to_vec();
        for n in [0, total, 0, file, 0] {
            out.extend(number(n));
        }
        out.extend([3, 1]); // version
        let flags = self.previous.is_some() as u16 | (self.next.is_some() as u16) << 1;
        for n in [1, 1, flags, self.set, self.number] {
            out.extend(n.to_le_bytes());
        }
        out.extend(links);
        out.extend(number(block));
        out.extend([1, 0, 0, 0]); // one block, not compressed
        out.extend(number(data.len()));
        out.extend(number(0));
        out.extend([0, 0, 0x99, 0x59, 0x00, 0x60, 0x20, 0]);
        out.extend(name.as_bytes());
        out.push(0);
        out.extend(number(0)); // no checksum
        out.extend((data.len() as u16).to_le_bytes());
        out.extend((data.len() as u16).to_le_bytes());
        out.extend(data);
        out
    }
}

/// One file, folder or link in a tar, with 512 bytes for the header and as many as needed for the contents.
pub fn tar_entry(name: impl AsRef<[u8]>, kind: u8, target: &str, data: &[u8]) -> Vec<u8> {
    let mut block = vec![0u8; 512];
    let mut put = |at: usize, text: &[u8]| block[at..at + text.len()].copy_from_slice(text);
    put(0, name.as_ref());
    put(100, b"0000644\0");
    put(124, format!("{:011o}\0", data.len()).as_bytes());
    put(136, b"00000000000\0");
    put(148, b"        ");
    put(156, &[kind]);
    put(157, target.as_bytes());
    put(257, b"ustar\x0000");
    let sum: u32 = block.iter().map(|b| *b as u32).sum();
    block[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    block.extend(data);
    block.resize(block.len().next_multiple_of(512), 0);
    block
}

/// What a pax header says about the next file, such as `path=a.txt`. It begins with its own length.
pub fn pax_record(text: &str) -> String {
    let len = (text.len() + 4..).find(|len| len.to_string().len() + text.len() + 2 == *len).unwrap_or(0);
    format!("{len} {text}\n")
}

/// The two ways to give a file in a tar a name of any length and in any language.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum LongName {
    Pax,
    Gnu,
}

/// What comes right before `entry`, so that it is called `name`.
pub fn long_tar_entry(way: LongName, name: &str, entry: &[u8]) -> Vec<u8> {
    let before = match way {
        LongName::Pax => tar_entry("pax", b'x', "", pax_record(&format!("path={name}")).as_bytes()),
        LongName::Gnu => tar_entry("././@LongLink", b'L', "", format!("{name}\0").as_bytes()),
    };
    [&before, entry].concat()
}

/// gzip without a stored name: header, stored deflate blocks, CRC and length.
pub fn gzip(data: &[u8]) -> Vec<u8> {
    let mut out = vec![0x1F, 0x8B, 8, 0, 0, 0, 0, 0, 0, 0xFF];
    let count = data.chunks(60_000).count();
    for (i, chunk) in data.chunks(60_000).enumerate() {
        out.push((i + 1 == count) as u8);
        out.extend((chunk.len() as u16).to_le_bytes());
        out.extend((!(chunk.len() as u16)).to_le_bytes());
        out.extend(chunk);
    }
    out.extend(crc32(data).to_le_bytes());
    out.extend((data.len() as u32).to_le_bytes());
    out
}

/// A folder that is really a link to another one. Needs no special rights.
pub fn junction(link: &Path, folder: &Path) {
    let made = Command::new("cmd").args(["/c", "mklink", "/j"]).arg(link).arg(folder).output().unwrap();
    assert!(made.status.success(), "{made:?}");
}

/// Pseudo-random bytes that do not compress.
pub fn noise(len: usize, seed: u64) -> Vec<u8> {
    let mut state = seed | 1;
    let mut out = Vec::with_capacity(len + 8);
    while out.len() < len {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        out.extend(state.to_le_bytes());
    }
    out.truncate(len);
    out
}
