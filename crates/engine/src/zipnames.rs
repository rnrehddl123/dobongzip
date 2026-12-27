//! Reads the list of files in ZIP archives, and detects the character encoding of their names.
//!
//! ZIP files made on Japanese or Chinese Windows store names in the local code page without saying
//! which one. 7-Zip decodes them with the system code page, so they turn into garbage on a Korean PC.

use std::io::{Read, Seek, SeekFrom};

use windows::Win32::Globalization::{
    IsDBCSLeadByteEx, MultiByteToWideChar, MB_ERR_INVALID_CHARS, MULTI_BYTE_TO_WIDE_CHAR_FLAGS,
};

use crate::crc::Crc;

pub const UTF8: u32 = 65001;
pub const KOREAN: u32 = 949;
pub const JAPANESE: u32 = 932;
pub const CHINESE_SIMPLIFIED: u32 = 936;
pub const CHINESE_TRADITIONAL: u32 = 950;
pub const DOS_LATIN: u32 = 437;

/// The list of all files that a ZIP archive has at its end.
pub struct Directory {
    data: Vec<u8>,
    /// How much further back everything lies than the archive says, because it follows after a program.
    pub shift: u64,
    /// The list is as long as the archive says and holds as many files. Otherwise its numbers may not be the right ones,
    /// but it still tells something about the names.
    pub is_exact: bool,
    /// The volume that this one is, and the one that the list begins in. Both are 0 if there is only one.
    pub disks: (u32, u32),
}

/// What the list says about one file.
pub struct Entry<'a> {
    pub flags: u16,
    /// 0 for files that are not compressed.
    pub method: u16,
    pub crc: u32,
    pub packed: u64,
    pub size: u64,
    /// The volume that it begins in.
    pub disk: u32,
    /// Where it begins, before the shift.
    pub start: u64,
    pub name: &'a [u8],
    extra: &'a [u8],
}

fn u16_at(bytes: &[u8], at: usize) -> usize {
    u16::from_le_bytes([bytes[at], bytes[at + 1]]) as usize
}

fn u32_at(bytes: &[u8], at: usize) -> u64 {
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]) as u64
}

fn u64_at(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap())
}

impl Directory {
    /// `None` if there is no list, or one that cannot be true.
    pub fn read(file: &mut (impl Read + Seek)) -> std::io::Result<Option<Directory>> {
        let size = file.seek(SeekFrom::End(0))?;
        let tail_len = size.min(22 + 0xFFFF + 20);
        let mut tail = vec![0; tail_len as usize];
        file.seek(SeekFrom::Start(size - tail_len))?;
        file.read_exact(&mut tail)?;

        // The end record is followed by a comment and knows its length. The comment may contain the same four bytes.
        let records = || (0..tail.len().saturating_sub(21)).rev().filter(|i| tail[*i..].starts_with(b"PK\x05\x06"));
        let Some(end) = records().find(|i| i + 22 + u16_at(&tail, i + 20) == tail.len()).or_else(|| records().next()) else {
            return Ok(None);
        };
        let mut directory_end = size - tail_len + end as u64;
        let mut directory_size = u32_at(&tail, end + 12);
        let mut stored_start = u32_at(&tail, end + 16);
        let mut disks = (u16_at(&tail, end + 4) as u32, u16_at(&tail, end + 6) as u32);
        // Some programs do not care that there are more files than this number can count.
        let mut count = (u16_at(&tail, end + 10) as u64, 0xFFFF);
        // ZIP64 keeps the real sizes in a separate record that a locator points to. Behind a program, that is wrong as
        // well, but the record is usually right before the locator.
        if end >= 20 && tail[end - 20..].starts_with(b"PK\x06\x07") {
            for record in [Some(u64_at(&tail, end - 12)), directory_end.checked_sub(20 + 56)].into_iter().flatten() {
                let mut header = [0; 56];
                if file.seek(SeekFrom::Start(record)).is_ok() && file.read_exact(&mut header).is_ok() && header.starts_with(b"PK\x06\x06") {
                    disks = (u32_at(&header, 16) as u32, u32_at(&header, 20) as u32);
                    count = (u64_at(&header, 32), u64::MAX);
                    directory_size = u64_at(&header, 40);
                    stored_start = u64_at(&header, 48);
                    directory_end = record;
                    break;
                }
            }
        }
        // A file cannot hold more than itself, whatever it says.
        if directory_size > (256 << 20).min(size) {
            return Ok(None);
        }
        let mut data = Vec::new();
        // The stored position is wrong when the archive follows after a program. Usually nothing is between the directory
        // and the end record, which leads there as well.
        let mut likely = None;
        let before_end = directory_end.checked_sub(directory_size);
        for start in [before_end, Some(stored_start).filter(|start| before_end != Some(*start))].into_iter().flatten() {
            // The first place may have kept its data.
            if data.len() as u64 != directory_size {
                data = match crate::util::try_vec(directory_size as usize) {
                    Some(data) => data,
                    None if likely.is_some() => break,
                    None => return Err(std::io::ErrorKind::OutOfMemory.into()),
                };
            }
            if file.seek(SeekFrom::Start(start)).is_err() || file.read_exact(&mut data).is_err() || !data.starts_with(b"PK\x01\x02") {
                continue;
            }
            // With something between the two, the wrong place can begin with a file as well, only not with the first.
            let (mut found, mut end) = (0u64, 0);
            Directory::walk(&data).for_each(|(_, next)| (found, end) = (found + 1, next));
            let is_exact = end == data.len() && found & count.1 == count.0;
            match start.checked_sub(stored_start) {
                Some(shift) if is_exact => return Ok(Some(Directory { data, shift, is_exact, disks })),
                _ if likely.is_none() => likely = Some(Directory { data: std::mem::take(&mut data), shift: start.saturating_sub(stored_start), is_exact: false, disks }),
                _ => {}
            }
        }
        Ok(likely)
    }

    /// In the order in which 7-Zip counts them.
    pub fn entries(&self) -> impl Iterator<Item = Entry<'_>> {
        Directory::walk(&self.data).map(|(entry, _)| entry)
    }

    /// Names without anything that says how they are encoded.
    pub fn ambiguous_names(&self) -> Vec<Vec<u8>> {
        let is_ambiguous = |e: &Entry| e.flags & 0x800 == 0 && !e.name.is_ascii() && !has_unicode_name(e);
        self.entries().filter(is_ambiguous).map(|e| e.name.to_vec()).collect()
    }

    /// Each entry with where it ends.
    fn walk(data: &[u8]) -> impl Iterator<Item = (Entry<'_>, usize)> {
        let mut at = 0;
        std::iter::from_fn(move || {
            let entry = data.get(at..).filter(|e| e.len() >= 46 && e.starts_with(b"PK\x01\x02"))?;
            let (name_len, extra_len, comment_len) = (u16_at(entry, 28), u16_at(entry, 30), u16_at(entry, 32));
            let name = entry.get(46..46 + name_len)?;
            let extra = entry.get(46 + name_len..46 + name_len + extra_len).unwrap_or(&[]);
            at += 46 + name_len + extra_len + comment_len;
            let entry = Entry {
                flags: u16_at(entry, 8) as u16,
                method: u16_at(entry, 10) as u16,
                crc: u32_at(entry, 16) as u32,
                packed: u32_at(entry, 20),
                size: u32_at(entry, 24),
                disk: u16_at(entry, 34) as u32,
                start: u32_at(entry, 42),
                name,
                extra,
            }
            .with_large_numbers();
            Some((entry, at))
        })
    }
}

impl Entry<'_> {
    /// What does not fit into its field is in an extra field instead, in this order.
    fn with_large_numbers(mut self) -> Self {
        let Some(mut large) = extra_field(self.extra, 0x0001) else { return self };
        for number in [&mut self.size, &mut self.packed, &mut self.start] {
            if *number == u32::MAX as u64 && large.len() >= 8 {
                *number = u64_at(large, 0);
                large = &large[8..];
            }
        }
        if self.disk == u16::MAX as u32 && large.len() >= 4 {
            self.disk = u32_at(large, 0) as u32;
        }
        self
    }
}

/// Raw names that carry no encoding information. Empty when every name is ASCII or marked as UTF-8.
pub fn read_ambiguous_names(file: &mut (impl Read + Seek)) -> std::io::Result<Vec<Vec<u8>>> {
    Ok(Directory::read(file)?.map_or_else(Vec::new, |directory| directory.ambiguous_names()))
}

/// The contents of an additional field of this kind, as far as they are there.
fn extra_field(mut extra: &[u8], kind: usize) -> Option<&[u8]> {
    while extra.len() >= 4 {
        let end = 4 + u16_at(extra, 2);
        if u16_at(extra, 0) == kind {
            return Some(&extra[4..end.min(extra.len())]);
        }
        extra = extra.get(end..).unwrap_or(&[]);
    }
    None
}

/// Info-ZIP keeps a UTF-8 copy of the name in a field of its own: a version, the checksum of the name that it is a copy of,
/// and the copy. A program that does not know the field leaves it behind when it changes the name, so the checksum decides.
///
/// Whatever 7-Zip refuses has to be refused here as well, or it would read the name in a code page that nobody has looked
/// for. That is why only the first of several fields counts, and why nothing behind one that is cut off does.
fn has_unicode_name(entry: &Entry) -> bool {
    let mut extra = entry.extra;
    while extra.len() >= 4 {
        let end = 4 + u16_at(extra, 2);
        let Some(field) = extra.get(4..end) else { return false };
        if u16_at(extra, 0) == 0x7075 {
            let Some((&[1, a, b, c, d], copy)) = field.split_first_chunk::<5>() else { return false };
            let mut crc = Crc::default();
            crc.update(entry.name);
            return crc.value() == u32::from_le_bytes([a, b, c, d]) && !copy.contains(&0) && std::str::from_utf8(copy).is_ok();
        }
        extra = &extra[end..];
    }
    false
}

/// Picks the most plausible code page for raw names.
pub fn detect(names: &[Vec<u8>]) -> u32 {
    // A long listing repeats the same words; a sample decides just as well.
    let step = (names.len() / 400).max(1);
    let sample: Vec<&[u8]> = names.iter().step_by(step).map(|n| n.as_slice()).collect();
    if sample.iter().all(|n| std::str::from_utf8(n).is_ok()) {
        return UTF8;
    }
    let mut best = (DOS_LATIN, 0.0);
    // Korean comes first and wins ties: this is what people here receive most.
    for page in [KOREAN, JAPANESE, CHINESE_SIMPLIFIED, CHINESE_TRADITIONAL] {
        let score: f64 = sample.iter().map(|n| score(page, n)).sum();
        if score > best.1 {
            best = (page, score);
        }
    }
    best.0
}

pub fn decode(page: u32, bytes: &[u8]) -> Option<String> {
    if bytes.is_empty() {
        return Some(String::new());
    }
    unsafe {
        let len = MultiByteToWideChar(page, MB_ERR_INVALID_CHARS, bytes, None);
        if len <= 0 {
            return None;
        }
        let mut wide = vec![0; len as usize];
        MultiByteToWideChar(page, MULTI_BYTE_TO_WIDE_CHAR_FLAGS(0), bytes, Some(&mut wide));
        String::from_utf16(&wide).ok()
    }
}

/// The same for a text that may be damaged. Something else stands in the place of what cannot be read.
pub fn decode_damaged(page: u32, bytes: &[u8]) -> String {
    let flags = MULTI_BYTE_TO_WIDE_CHAR_FLAGS(0);
    let mut wide = vec![0; unsafe { MultiByteToWideChar(page, flags, bytes, None) }.max(0) as usize];
    let count = unsafe { MultiByteToWideChar(page, flags, bytes, Some(&mut wide)) }.max(0) as usize;
    String::from_utf16_lossy(&wide[..count.min(wide.len())])
}

/// How much `bytes` looks like real text in `page`. Negative means "unlikely".
fn score(page: u32, bytes: &[u8]) -> f64 {
    let Some(text) = decode(page, bytes) else { return -60.0 };
    let mut total = 0.0;
    let (mut hangul, mut hanja, mut kana) = (0, 0, 0);
    let mut i = 0;
    for c in text.chars() {
        let lead = bytes.get(i).copied().unwrap_or(0);
        let trail = bytes.get(i + 1).copied().unwrap_or(0);
        let code = c as u32;
        if lead < 0x80 {
            i += 1;
            continue;
        }
        let half_width_kana = (0xFF61..=0xFF9F).contains(&code);
        // Some stand alone, such as these kana and the euro sign.
        i += if unsafe { IsDBCSLeadByteEx(page, lead) }.is_ok() { 2 } else { 1 };
        let is_kana = (0x3041..=0x30FF).contains(&code);
        let is_hangul = (0xAC00..=0xD7A3).contains(&code);
        let is_ideograph = (0x4E00..=0x9FFF).contains(&code);
        kana += is_kana as u32;
        hangul += is_hangul as u32;
        hanja += is_ideograph as u32;
        let private_use = (0xE000..=0xF8FF).contains(&code);
        total += if private_use {
            -20.0
        } else if half_width_kana {
            -6.0
        } else {
            match page {
                KOREAN if is_hangul => {
                    if COMMON_HANGUL.contains(c) {
                        10.0
                    } else if lead >= 0xB0 && trail >= 0xA1 {
                        -1.0 // Chinese read as Korean is full of these.
                    } else {
                        -6.0 // Syllables outside KS X 1001 hardly occur in real words.
                    }
                }
                KOREAN if is_kana => 6.0,
                KOREAN if is_ideograph => 0.1, // Says nothing, but is still better than no page at all.
                KOREAN => 2.0,
                JAPANESE if is_kana => 10.0,
                JAPANESE if is_ideograph => {
                    if lead < 0x98 {
                        5.0 // JIS level 1
                    } else {
                        -2.0
                    }
                }
                JAPANESE => 2.0,
                CHINESE_SIMPLIFIED if is_ideograph => {
                    if (0xB0..=0xD7).contains(&lead) && trail >= 0xA1 {
                        5.0 // GB 2312 level 1
                    } else if (0xD8..=0xF7).contains(&lead) && trail >= 0xA1 {
                        0.0
                    } else {
                        -5.0
                    }
                }
                CHINESE_SIMPLIFIED if is_kana => 3.0,
                CHINESE_SIMPLIFIED => 1.0,
                CHINESE_TRADITIONAL if is_ideograph => {
                    if (0xA4..=0xC6).contains(&lead) {
                        4.5 // frequently used characters
                    } else {
                        -2.0
                    }
                }
                _ => 0.5,
            }
        };
    }
    // Hangul mixed with many ideographs is the typical look of Chinese read as Korean.
    if page == KOREAN && hangul > 0 && kana == 0 {
        total -= 8.0 * hanja as f64;
    }
    total
}

/// Syllables that make up nearly all running Korean text.
const COMMON_HANGUL: &str = "\
가각간갈감갑값갔강갖같개객갤갱거걱건걸검것게겠겨격견결겸경계고곡곤골곰곳공과관광괜괴교구국군굴굿궁권귀규균그극근글금급기긴길김깊까깔깨꺼께꼬꽃\
꾸꿀꿈끄끝끼나낙난날남납낭내낸너넌널넓넘네넷녀년념녕노녹논놀농높놓누눈뉴느는늘능니님다닥단달담답당대댓더던덕데델도독돈돌동돼되된두둘뒤드든들듣듯등\
디딩따딸땅때떠떤떨또똑뚜뛰뜨뜻띄라락란람랑래랙랜램랩랭략량러런럼럽렀렇레렉렌려력련렬렴령례로록론롤롬롭료루룩룹류륙률륨르른를름릇릉리릭린릴림립링\
마막만많말맑맛망맞맡매맥맨머먹먼멀멈메멘멜멤며면멸명몇모목몬몰몸못몽묘무묵문물뭐뮤므미민믿밀밑바박밖반받발밝밤밥방밭배백밴버번벌범법벗베벤벨벽변별\
병보복본볼봄봇봉부북분불붉붙뷰브블비빈빌빛빠빨빼뻐뿌뿐쁘사삭산살삶삼상새색샌샘생샤서석선설섬섭성세섹센셀셈션셔셨셰소속손솔송쇄쇼수숙순술숨쉬슈스슨슬슴습승시\
식신실심십싱싸쌍써쓰쓴씀씨씩아악안않알암압앙앞애액앤앨앱야약양어억언얼엄업없엇었엉에엑엔엘여역연열염영예옛오옥온올옮옵옷와완왕왜외요욕용우욱운울움웃웅워원월웨\
웹위윈유육윤율융으은을음응의이익인일임입있잉잎자작잔잘잠잡장재쟁저적전절점접정젖제젝젠져졌조족존졸종좋좌죄주죽준줄중즈즉즌즐즘증지직진질짐집징짜짝째쪽찌\
차착찬찮찰참창찾채책챌처척천철첨첩청체첸초촉촌총촬최추축춘출춤충취측층치칙친칠침칭카칸칼캐캔캠커컨컬컴컵케켓켜코콘콜콤콩쿠쿨퀴큐크큰클키킨킬킹타탁탄탈탐탑탕태택\
탱터턴털테텍텐텔템토톡톤톨통퇴투튜트특튼틀틈티틱틴틸팀팅파판팔패팩팬퍼펀펌페펙펜펼편평폐포폭폰폴표푸품풀풍퓨프픈플피픽핀필핑하학한할함합항해핵핸했행향허헌험헤헨\
혁현혈협형혜호혹혼홀홈홍화확환활황회획횟효후훈훨휘휴흐흑흔흘흥희흰히힌힐힘힙";

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Globalization::WideCharToMultiByte;

    fn encode(page: u32, text: &str) -> Vec<u8> {
        let wide: Vec<u16> = text.encode_utf16().collect();
        unsafe {
            let len = WideCharToMultiByte(page, 0, &wide, None, None, None);
            let mut out = vec![0; len as usize];
            WideCharToMultiByte(page, 0, &wide, Some(&mut out), None, None);
            assert_eq!(decode(page, &out).as_deref(), Some(text), "not representable in {page}");
            out
        }
    }

    #[test]
    fn picks_the_right_page_for_single_names() {
        for (page, names) in [
            (KOREAN, &["새 폴더/사진 모음.jpg", "한글.txt", "도봉산 등산 (1).png", "가.txt", "압축 테스트 ㅋㅋㅋ.zip", "보고서_최종_진짜최종.hwp", "뷁스러운 파일.txt"][..]),
            (KOREAN, &["東方Project - 紅魔鄕ぬえ.mp3", "영수증★2024.pdf", "이력서(홍길동).doc", "엑셀 파일.xls"][..]),
            (KOREAN, &["永遠.txt", "大韓民國憲法.hwp"][..]),
            (JAPANESE, &["新しいフォルダー/画像01.jpg", "ソフトウェア説明書.txt", "第１話 「はじまり」.mp4", "立ち絵素材.png", "歌ってみた.wav", "データ", "背景_夜.png"][..]),
            (CHINESE_SIMPLIFIED, &["新建文件夹/图片.jpg", "说明.txt", "第01话.mp4", "报告.doc", "使用说明.txt", "游戏汉化补丁.exe", "€说明.txt"][..]),
            (CHINESE_TRADITIONAL, &["新增資料夾/圖片.jpg", "說明文件.txt", "繁體中文.txt"][..]),
        ] {
            for name in names {
                assert_eq!(detect(&[encode(page, name)]), page, "{name}");
            }
        }
    }

    /// An archive with one name that is not marked, which says this about its list of files.
    fn tiny(directory_size: u32, start: u32) -> Vec<u8> {
        let name = encode(KOREAN, "한글.txt");
        let mut data = b"PK\x01\x02".to_vec();
        data.resize(46, 0);
        data[28] = name.len() as u8;
        data.extend(&name);
        data.extend(b"PK\x05\x06\0\0\0\0\x01\0\x01\0");
        data.extend(directory_size.to_le_bytes());
        data.extend(start.to_le_bytes());
        data.extend([0, 0]);
        data
    }

    #[test]
    fn a_tiny_file_cannot_claim_a_huge_list() {
        let read = |data: Vec<u8>| read_ambiguous_names(&mut std::io::Cursor::new(data)).unwrap();
        let honest = tiny(0, 0).len() as u32 - 22;
        assert_eq!(read(tiny(honest, 0)), [encode(KOREAN, "한글.txt")]);
        // The rest of the list is missing, however much of it there would have to be.
        for size in [honest + 23, 200 << 20, u32::MAX] {
            assert!(read(tiny(size, 0)).is_empty(), "{size}");
        }
        // It would fit, but is in neither of the two places.
        assert!(read(tiny(honest + 1, 30)).is_empty());
    }

    /// Only a copy of the name that belongs to it says what it is called.
    #[test]
    fn copies_of_names_have_to_be_right() {
        let name = encode(KOREAN, "한글.txt");
        let crc_of = |name: &[u8]| {
            let mut crc = Crc::default();
            crc.update(name);
            crc.value()
        };
        let extra = |kind: u16, data: &[u8]| [&kind.to_le_bytes()[..], &(data.len() as u16).to_le_bytes(), data].concat();
        let copy = |version: u8, crc: u32, text: &[u8]| extra(0x7075, &[&[version][..], &crc.to_le_bytes(), text].concat());
        let is_ambiguous = |flags: u16, extra: &[u8]| {
            let mut data = b"PK\x01\x02".to_vec();
            data.resize(46, 0);
            data[8..10].copy_from_slice(&flags.to_le_bytes());
            data[28] = name.len() as u8;
            data[30] = extra.len() as u8;
            data.extend(&name);
            data.extend(extra);
            let names = Directory { data, shift: 0, is_exact: true, disks: (0, 0) }.ambiguous_names();
            assert!(names.is_empty() || names == [name.clone()]);
            !names.is_empty()
        };
        let (crc, text) = (crc_of(&name), "한글.txt".as_bytes());
        let good = copy(1, crc, text);
        let time = extra(0x5455, &[1, 0, 0, 0, 0]);
        let stale = copy(1, crc_of(b"old.txt"), b"old.txt");
        for (what, extra, expected) in [
            ("nothing", vec![], true),
            ("something else", time.clone(), true),
            ("a copy", good.clone(), false),
            ("a copy behind something else", [&time[..], &good].concat(), false),
            ("a copy with a few bytes behind it", [&good[..], &[0; 3]].concat(), false),
            ("a copy of another name", stale.clone(), true),
            ("another version", copy(2, crc, text), true),
            ("no version", copy(0, crc, text), true),
            ("nothing in the field", extra(0x7075, &[]), true),
            ("half of a checksum", extra(0x7075, &[1, 0, 0, 0]), true),
            ("no UTF-8", copy(1, crc, &name), true),
            ("a zero", copy(1, crc, b"a\0b"), true),
            // 7-Zip only looks at the first one.
            ("two copies", [&good[..], &stale].concat(), false),
            ("two copies, the wrong one first", [&stale[..], &good].concat(), true),
            // What is left of it would still be a name.
            ("a copy that is cut off", good[..good.len() - 4].to_vec(), true),
            ("a copy behind a field that is too long", [&[0x55, 0x54, 0xFF, 0xFF][..], &good].concat(), true),
            ("half of a header", good[..3].to_vec(), true),
        ] {
            assert_eq!(is_ambiguous(0, &extra), expected, "{what}");
            // Names that are marked need no copy.
            assert!(!is_ambiguous(0x800, &extra), "{what}");
        }
    }

    /// Two files whose entries are equally long, with something between the list and its end.
    fn padded(gap: usize) -> Vec<u8> {
        let mut entry = b"PK\x01\x02".to_vec();
        entry.resize(46, 0);
        entry[28] = 1;
        let mut data = [entry.as_slice(), b"a", &entry, b"b"].concat();
        let size = data.len() as u32;
        data.resize(data.len() + gap, 0);
        data.extend(b"PK\x05\x06\0\0\0\0\x02\0\x02\0");
        data.extend(size.to_le_bytes());
        data.extend(0u32.to_le_bytes());
        data.extend([0, 0]);
        data
    }

    #[test]
    fn a_list_is_not_read_from_its_second_file_on() {
        let read = |data: Vec<u8>| Directory::read(&mut std::io::Cursor::new(data)).unwrap().unwrap();
        for gap in [0, 5, 47, 94] {
            let directory = read(padded(gap));
            let names: Vec<Vec<u8>> = directory.entries().map(|e| e.name.to_vec()).collect();
            assert_eq!((names, directory.shift, directory.is_exact), (vec![b"a".to_vec(), b"b".to_vec()], 0, true), "{gap}");
        }
        // Behind a program, everything lies further back.
        let directory = read([vec![b'x'; 300], padded(0)].concat());
        assert_eq!((directory.shift, directory.is_exact), (300, true));
        // Another number of files than the end says.
        let mut wrong = padded(0);
        let at = wrong.len() - 12;
        wrong[at] = 3;
        assert!(!read(wrong).is_exact);
    }

    #[test]
    fn large_archives_can_follow_after_a_program() {
        let mut entry = b"PK\x01\x02".to_vec();
        entry.resize(46, 0);
        entry[28] = 1;
        entry.push(b'a');
        let archive = |program: usize| {
            let mut data = [vec![b'x'; program], entry.clone()].concat();
            data.extend(b"PK\x06\x06");
            data.extend(44u64.to_le_bytes());
            data.extend([45, 0, 45, 0]);
            data.extend([0; 8]);
            for number in [1, 1, entry.len() as u64, 0] {
                data.extend(number.to_le_bytes());
            }
            data.extend(b"PK\x06\x07\0\0\0\0");
            data.extend((entry.len() as u64).to_le_bytes());
            data.extend(1u32.to_le_bytes());
            data.extend(b"PK\x05\x06\0\0\0\0");
            data.extend([0xFF; 12]);
            data.extend([0, 0]);
            data
        };
        for program in [0, 1000] {
            let directory = Directory::read(&mut std::io::Cursor::new(archive(program))).unwrap().unwrap();
            assert_eq!((directory.shift, directory.is_exact, directory.disks), (program as u64, true, (0, 0)));
        }
    }

    #[test]
    fn utf8_without_the_flag() {
        for name in ["한글 파일.txt", "日本語.txt", "é.txt"] {
            assert_eq!(detect(&[name.as_bytes().to_vec()]), UTF8, "{name}");
        }
    }

    #[test]
    fn falls_back_to_dos_latin() {
        assert_eq!(detect(&[b"caf\x82".to_vec()]), DOS_LATIN);
        assert_eq!(decode(DOS_LATIN, b"caf\x82").as_deref(), Some("café"));
    }

    #[test]
    fn damaged_text_can_be_read_all_the_same() {
        let text = [&encode(KOREAN, "산에 "), &[0xFF][..], &encode(KOREAN, " 오른다")].concat();
        assert_eq!(decode(KOREAN, &text), None);
        let read = decode_damaged(KOREAN, &text);
        assert!(read.starts_with("산에 ") && read.ends_with(" 오른다"), "{read}");
        assert_eq!((decode_damaged(KOREAN, b""), decode_damaged(KOREAN, b"a")), (String::new(), "a".to_string()));
    }

    #[test]
    fn one_odd_name_does_not_outvote_the_rest() {
        let mut names: Vec<_> = (0..50).map(|i| encode(JAPANESE, &format!("画像データ_{i}.png"))).collect();
        names.push(vec![0xB0, 0xA1, 0xFF]);
        assert_eq!(detect(&names), JAPANESE);
    }
}
