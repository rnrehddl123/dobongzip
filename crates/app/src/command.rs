//! What can be done with a folder, an archive and whatever is chosen in there, and why something cannot be done right now. Buttons, menus
//! and keys all ask here, so none of them offers what another one refuses.

use std::borrow::Cow;

use dz_engine::lang::{many, tr, Text};
use dz_engine::trf;

pub const OPEN: u32 = 1;
pub const LOOK: u32 = 2;
/// In an archive all of it, or only what is chosen. In a folder the chosen archives.
pub const EXTRACT: u32 = 3;
pub const EXTRACT_DELETE: u32 = 4;
pub const EXTRACT_TO: u32 = 5;
pub const COPY: u32 = 6;
pub const REMOVE: u32 = 7;
pub const COMPRESS: u32 = 8;
pub const REVEAL: u32 = 9;
pub const ADD: u32 = 10;
pub const TEST: u32 = 11;
pub const COMMENT: u32 = 12;
pub const RELOAD: u32 = 13;
pub const SELECT_ALL: u32 = 14;
pub const UNLOCK: u32 = 15;
pub const READ: u32 = 16;
pub const ELSEWHERE: u32 = 17;
pub const PRIVATE: u32 = 18;
pub const WATCH: u32 = 19;
pub const BY_NAME: u32 = 20;
pub const BY_DATE: u32 = 21;
pub const BY_SIZE: u32 = 22;
pub const BY_PACKED: u32 = 23;
pub const BY_RATIO: u32 = 24;
pub const BY_METHOD: u32 = 25;
pub const BY_CRC: u32 = 26;
pub const OPEN_FILE: u32 = 27;
/// Whatever is chosen in an archive, all of it comes out.
pub const EXTRACT_ALL: u32 = 28;
/// A new archive that has nothing to do with what is shown.
pub const PACK_FILES: u32 = 29;
pub const PACK_FOLDER: u32 = 30;
pub const AS_LIST: u32 = 31;
pub const AS_GALLERY: u32 = 32;
pub const COPY_PATH: u32 = 33;
/// These open a menu instead of doing something.
pub const MENU_EXTRACT: u32 = 34;
pub const MENU_PACK: u32 = 35;
pub const MENU_VIEW: u32 = 36;
pub const MENU_ENCODING: u32 = 37;
/// Everything that is known about the archive.
pub const ARCHIVE_INFO: u32 = 38;
/// Gives an entry of an archive another name.
pub const RENAME: u32 = 39;
/// Shows or hides a column of the classic design. Followed by one for each of them.
pub const COLUMN: u32 = 40;
pub const RESET_COLUMNS: u32 = 50;
/// Makes files of another format out of the chosen ones. The first one that comes after the columns.
pub const CONVERT: u32 = 60;
/// Makes one film out of several.
pub const CONCAT: u32 = 61;
/// Followed by one for each of the encodings.
pub const ENCODING: u32 = 100;

/// What the window shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Where {
    Home,
    Folder,
    Archive,
}

/// What kind of files are to become others.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConvertKind {
    Photo,
    Video,
    Audio,
    /// Pictures by their names, but more like films. That is only known once somebody has looked into the files, so [`Facts`] never says it.
    AnimatedGif,
}

/// Everything that decides about the commands. It is put together in every frame, so nothing in here takes any time.
#[derive(Clone, Copy, Debug)]
pub struct Facts {
    pub at: Where,
    /// How many entries are chosen.
    pub chosen: usize,
    /// At least one archive is chosen, and nothing else.
    pub archives_only: bool,
    /// At least one file is chosen that can become another format, and nothing of another kind. Those in archives do not count.
    pub convert_kind: Option<ConvertKind>,
    /// The archive lies in another one.
    pub nested: bool,
    /// The archive is a book.
    pub book: bool,
    /// Why nothing can be added to the archive or deleted from it.
    pub fixed: Option<Text>,
    /// The password is not known yet.
    pub locked: bool,
    pub comment: bool,
    /// The names could be meant in another encoding.
    pub encoding: bool,
    pub pictures: bool,
    /// What the button for films and music says, or why there is nothing to play.
    pub films: Result<Text, Text>,
    /// There is a book to read.
    pub reads: bool,
    /// The one that is chosen opens in this program, although another one could do it as well.
    pub elsewhere: bool,
    /// The one that is chosen could be opened without any records.
    pub private: bool,
}

pub const NO_FILM: Text = Text("재생할 동영상이나 음악이 없습니다", "There are no videos or music to play");

impl Facts {
    /// Nothing is open.
    pub const HOME: Facts = Facts { at: Where::Home, ..Facts::FOLDER };

    /// A folder with nothing special in it.
    pub const FOLDER: Facts = Facts {
        at: Where::Folder,
        chosen: 0,
        archives_only: false,
        convert_kind: None,
        nested: false,
        book: false,
        fixed: None,
        locked: false,
        comment: false,
        encoding: false,
        pictures: false,
        films: Err(NO_FILM),
        reads: false,
        elsewhere: false,
        private: false,
    };

    /// Why a command does nothing at the moment, in words for a tooltip. `None` if it can be used.
    pub fn why_not(&self, command: u32) -> Option<&'static str> {
        let unless = |is_possible: bool, why: Text| (!is_possible).then(|| why.get());
        let in_archive = self.at == Where::Archive;
        match command {
            OPEN_FILE | PACK_FILES | PACK_FOLDER | MENU_PACK => None,
            _ if self.at == Where::Home => Some(tr("먼저 폴더나 압축파일을 여세요", "Open a folder or an archive first")),
            EXTRACT | EXTRACT_TO | EXTRACT_ALL | MENU_EXTRACT => unless(in_archive || self.archives_only, Text("압축파일을 선택하세요", "Select archives")),
            EXTRACT_DELETE if in_archive && self.nested => Some(tr("다른 압축파일 안에 있어 원본을 지울 수 없습니다", "It is inside another archive, so the original cannot be deleted")),
            EXTRACT_DELETE if in_archive => unless(!self.book, Text("전자책에는 쓸 수 없습니다", "Not available for e-books")),
            EXTRACT_DELETE => unless(self.archives_only, Text("압축파일을 선택하세요", "Select archives")),
            COMPRESS => unless(!in_archive, Text("폴더에서만 쓸 수 있습니다", "Only available in folders")),
            CONVERT if in_archive => Some(tr("압축을 푼 뒤 폴더에서 쓸 수 있습니다", "Extract the files first, then use it in the folder")),
            CONVERT => unless(self.convert_kind.is_some(), Text("같은 종류의 사진·동영상·음악 파일만 선택하세요", "Select files of one kind: pictures, videos, or music")),
            CONCAT if in_archive => self.why_not(CONVERT),
            CONCAT => unless(self.chosen > 1 && self.convert_kind == Some(ConvertKind::Video), Text("동영상을 두 개 이상 선택하세요", "Select at least two videos")),
            ADD if in_archive => self.fixed.map(Text::get),
            ADD => Some(tr("압축파일에만 추가할 수 있습니다", "Files can only be added to archives")),
            REMOVE => match self.fixed.filter(|_| in_archive) {
                Some(why) => Some(why.get()),
                None => unless(self.chosen > 0, Text("삭제할 항목을 선택하세요", "Select what to delete")),
            },
            RENAME if !in_archive => Some(tr("압축파일에서만 쓸 수 있습니다", "Only available in archives")),
            RENAME => match self.fixed {
                Some(why) => Some(why.get()),
                None if self.locked => Some(tr("먼저 암호를 입력하세요", "Enter the password first")),
                None => unless(self.chosen == 1, Text("한 항목을 선택하세요", "Select one item")),
            },
            TEST => unless(in_archive, Text("압축파일에서만 검사할 수 있습니다", "Only archives can be tested")),
            LOOK => unless(self.pictures, Text("볼 사진이 없습니다", "There are no pictures to view")),
            WATCH => self.films.err().map(Text::get),
            READ => unless(self.reads, Text("읽을 책을 선택하세요", "Select a book to read")),
            ELSEWHERE => unless(self.elsewhere, Text("이 항목에는 쓸 수 없습니다", "Not available for this item")),
            PRIVATE => unless(self.private, Text("폴더에서 한 항목을 선택하세요", "Select one item in a folder")),
            UNLOCK => unless(in_archive && self.locked, Text("잠긴 압축파일이 아닙니다", "This archive is not locked")),
            COMMENT => unless(in_archive && self.comment, Text("설명이 없습니다", "There is no comment")),
            ARCHIVE_INFO => unless(in_archive, Text("압축파일에서만 볼 수 있습니다", "Only available for archives")),
            REVEAL => unless(!(in_archive && self.nested), Text("다른 압축파일 안에 있습니다", "It is inside another archive")),
            OPEN => unless(self.chosen == 1, Text("한 항목을 선택하세요", "Select one item")),
            COPY => unless(self.chosen > 0, Text("항목을 선택하세요", "Select something")),
            MENU_ENCODING => unless(in_archive && self.encoding, Text("이름 인코딩을 바꿀 필요가 없습니다", "The names need no other encoding")),
            _ if command >= ENCODING => self.why_not(MENU_ENCODING),
            _ => None,
        }
    }

    /// What a command is called in a menu of the classic design. Empty for those that are in none.
    pub fn label(&self, command: u32) -> Cow<'static, str> {
        let (in_archive, count) = (self.at == Where::Archive, self.chosen);
        let files = |count: usize| many(count as u64, "selected file");
        let short = match command {
            EXTRACT_ALL if !in_archive && count > 0 => return trf!("선택한 파일 {count}개 풀기"; "Extract {}", files(count)).into(),
            EXTRACT_DELETE if !in_archive && count > 0 => return trf!("선택한 파일 {count}개 풀고 원본 삭제"; "Extract {} and delete", files(count)).into(),
            EXTRACT if in_archive && count > 0 => return trf!("선택한 {count}개만 풀기"; "Extract only {}", many(count as u64, "selected item")).into(),
            EXTRACT_ALL => tr("전부 풀기", "Extract all"),
            EXTRACT => tr("선택한 것만 풀기", "Extract selected"),
            EXTRACT_DELETE => tr("전부 풀고 원본 삭제", "Extract all and delete the archive"),
            EXTRACT_TO => tr("다른 곳에 풀기…", "Extract to…"),
            OPEN_FILE => tr("파일 열기…", "Open file…"),
            OPEN => tr("열기", "Open"),
            COMPRESS if count > 0 => tr("압축하기…", "Compress…"),
            COMPRESS => tr("이 폴더 압축하기…", "Compress this folder…"),
            PACK_FILES => tr("파일 고르기…", "Choose files…"),
            PACK_FOLDER => tr("폴더 고르기…", "Choose folder…"),
            ADD => tr("파일 추가…", "Add files…"),
            REMOVE if in_archive => tr("압축파일에서 삭제", "Delete from archive"),
            REMOVE => tr("휴지통으로 보내기", "Move to Recycle Bin"),
            RENAME => tr("이름 바꾸기…", "Rename…"),
            CONVERT => tr("다른 형식으로 변환…", "Convert to another format…"),
            CONCAT => tr("동영상 이어 붙이기…", "Join videos…"),
            TEST => tr("이상 없는지 검사", "Test for errors"),
            LOOK => tr("사진 보기", "View pictures"),
            WATCH => self.films.map_or(tr("재생", "Play"), Text::get),
            READ => tr("책 읽기", "Read book"),
            ELSEWHERE => tr("기본 앱으로 열기", "Open in default app"),
            PRIVATE => tr("기록 없이 새 창에서 열기", "Open in new window without history"),
            UNLOCK => tr("암호 입력…", "Enter password…"),
            COMMENT => tr("설명 보기", "View comment"),
            ARCHIVE_INFO => tr("압축파일 정보", "Archive info"),
            REVEAL => tr("탐색기에서 보기", "Show in Explorer"),
            COPY => tr("복사", "Copy"),
            COPY_PATH => tr("경로 복사", "Copy path"),
            RELOAD => tr("새로 고침", "Refresh"),
            SELECT_ALL => tr("모두 선택", "Select all"),
            AS_LIST => tr("목록으로 보기", "View as list"),
            AS_GALLERY => tr("바둑판으로 보기", "View as grid"),
            MENU_EXTRACT => tr("풀기", "Extract"),
            MENU_PACK => tr("새로 압축", "New archive"),
            MENU_VIEW => tr("보기", "View"),
            MENU_ENCODING => tr("코드페이지", "Code page"),
            _ => "",
        };
        short.into()
    }
}

/// Something is gone afterwards, so it keeps some distance from what is above it.
pub fn is_dangerous(command: u32) -> bool {
    matches!(command, EXTRACT_DELETE | REMOVE)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ARCHIVE: Facts = Facts { at: Where::Archive, ..Facts::FOLDER };
    const FIXED: Text = Text("분할", "Split");

    /// Every command there is.
    fn all() -> impl Iterator<Item = u32> {
        (OPEN..=RENAME).chain([CONVERT, CONCAT]).chain(ENCODING..ENCODING + 6)
    }

    fn usable(facts: Facts) -> Vec<u32> {
        all().filter(|command| facts.why_not(*command).is_none()).collect()
    }

    #[test]
    fn the_start_page_opens_and_makes_archives_and_nothing_else() {
        assert_eq!(usable(Facts::HOME), [OPEN_FILE, PACK_FILES, PACK_FOLDER, MENU_PACK]);
        // Nothing that is left over from another page changes that.
        let full = Facts { chosen: 3, archives_only: true, pictures: true, films: Ok(NO_FILM), reads: true, ..Facts::HOME };
        assert_eq!(usable(full), usable(Facts::HOME));
    }

    #[test]
    fn a_folder_only_extracts_archives() {
        const ALWAYS: [u32; 19] = [
            COMPRESS, REVEAL, RELOAD, SELECT_ALL, BY_NAME, BY_DATE, BY_SIZE, BY_PACKED, BY_RATIO, BY_METHOD, BY_CRC, OPEN_FILE, PACK_FILES, PACK_FOLDER, AS_LIST, AS_GALLERY,
            COPY_PATH, MENU_PACK, MENU_VIEW,
        ];
        let expect = |facts: Facts, more: &[u32]| {
            let mut expected: Vec<u32> = ALWAYS.iter().chain(more).copied().collect();
            expected.sort();
            assert_eq!(usable(facts), expected, "{facts:?}");
        };
        expect(Facts::FOLDER, &[]);
        expect(Facts { chosen: 1, ..Facts::FOLDER }, &[OPEN, COPY, REMOVE]);
        expect(Facts { chosen: 2, ..Facts::FOLDER }, &[COPY, REMOVE]);
        expect(Facts { chosen: 2, archives_only: true, ..Facts::FOLDER }, &[COPY, REMOVE, EXTRACT, EXTRACT_ALL, EXTRACT_DELETE, EXTRACT_TO, MENU_EXTRACT]);
        expect(Facts { pictures: true, films: Ok(NO_FILM), ..Facts::FOLDER }, &[LOOK, WATCH]);
        expect(Facts { chosen: 1, reads: true, elsewhere: true, private: true, ..Facts::FOLDER }, &[OPEN, COPY, REMOVE, READ, ELSEWHERE, PRIVATE]);
        expect(Facts { chosen: 2, pictures: true, convert_kind: Some(ConvertKind::Photo), ..Facts::FOLDER }, &[COPY, REMOVE, LOOK, CONVERT]);
        expect(Facts { chosen: 2, films: Ok(NO_FILM), convert_kind: Some(ConvertKind::Video), ..Facts::FOLDER }, &[COPY, REMOVE, WATCH, CONVERT, CONCAT]);
        expect(Facts { chosen: 1, films: Ok(NO_FILM), convert_kind: Some(ConvertKind::Video), ..Facts::FOLDER }, &[OPEN, COPY, REMOVE, WATCH, CONVERT]);
        // What only an archive has means nothing here.
        expect(Facts { locked: true, comment: true, encoding: true, nested: true, fixed: Some(FIXED), ..Facts::FOLDER }, &[]);
    }

    #[test]
    fn an_archive_says_what_it_does_not_allow() {
        let refused = |facts: Facts| [EXTRACT, EXTRACT_ALL, EXTRACT_TO, EXTRACT_DELETE, ADD, REMOVE, TEST, COMPRESS, REVEAL].map(|command| facts.why_not(command));
        let (free, pick, folder) = (None, Some("삭제할 항목을 선택하세요"), Some("폴더에서만 쓸 수 있습니다"));
        assert_eq!(refused(ARCHIVE), [free, free, free, free, free, pick, free, folder, free]);
        assert_eq!(refused(Facts { chosen: 2, ..ARCHIVE }), [free, free, free, free, free, free, free, folder, free]);
        let split = Some("분할");
        assert_eq!(refused(Facts { chosen: 2, fixed: Some(FIXED), ..ARCHIVE }), [free, free, free, free, split, split, free, folder, free]);
        let inner = Facts { nested: true, ..ARCHIVE };
        assert_eq!(inner.why_not(EXTRACT_DELETE), Some("다른 압축파일 안에 있어 원본을 지울 수 없습니다"));
        assert_eq!(inner.why_not(REVEAL), Some("다른 압축파일 안에 있습니다"));
        assert_eq!(Facts { book: true, ..ARCHIVE }.why_not(EXTRACT_DELETE), Some("전자책에는 쓸 수 없습니다"));
        // A password is asked for when it is needed, so nothing is refused for that.
        assert_eq!(refused(Facts { locked: true, ..ARCHIVE }), refused(ARCHIVE));
        // Even if there is nothing to read in it, there is something to say about it.
        for facts in [ARCHIVE, inner, Facts { locked: true, ..ARCHIVE }, Facts { book: true, fixed: Some(FIXED), ..ARCHIVE }] {
            assert_eq!(facts.why_not(ARCHIVE_INFO), None);
        }
        assert_eq!([Facts::FOLDER, Facts::HOME].map(|facts| facts.why_not(ARCHIVE_INFO).is_some()), [true, true]);
        assert_eq!((ARCHIVE.why_not(UNLOCK), Facts { locked: true, ..ARCHIVE }.why_not(UNLOCK)), (Some("잠긴 압축파일이 아닙니다"), None));
        for (facts, command) in [(Facts { comment: true, ..ARCHIVE }, COMMENT), (Facts { encoding: true, ..ARCHIVE }, MENU_ENCODING), (Facts { encoding: true, ..ARCHIVE }, ENCODING + 5)] {
            assert!(facts.why_not(command).is_none() && ARCHIVE.why_not(command).is_some(), "{command}");
        }
    }

    /// Names are only changed in archives, one at a time.
    #[test]
    fn a_new_name_needs_one_entry_of_an_open_archive() {
        let one = Facts { chosen: 1, ..ARCHIVE };
        assert_eq!(one.why_not(RENAME), None);
        for (facts, why) in [
            (Facts::HOME, "먼저 폴더나 압축파일을 여세요"),
            (Facts { chosen: 1, ..Facts::FOLDER }, "압축파일에서만 쓸 수 있습니다"),
            (ARCHIVE, "한 항목을 선택하세요"),
            (Facts { chosen: 2, ..ARCHIVE }, "한 항목을 선택하세요"),
            (Facts { fixed: Some(FIXED), ..one }, "분할"),
            (Facts { fixed: Some(FIXED), locked: true, ..one }, "분할"),
            (Facts { locked: true, ..one }, "먼저 암호를 입력하세요"),
        ] {
            assert_eq!(facts.why_not(RENAME), Some(why), "{facts:?}");
        }
    }

    /// A new file goes next to the old one, so there has to be a folder for it.
    #[test]
    fn only_files_of_one_kind_in_folders_become_other_formats() {
        for kind in [ConvertKind::Photo, ConvertKind::Video, ConvertKind::Audio, ConvertKind::AnimatedGif] {
            let files = Facts { chosen: 2, convert_kind: Some(kind), ..Facts::FOLDER };
            assert_eq!((files.why_not(CONVERT), files.label(CONVERT)), (None, "다른 형식으로 변환…".into()), "{kind:?}");
            assert_eq!(Facts { at: Where::Home, ..files }.why_not(CONVERT), Some("먼저 폴더나 압축파일을 여세요"));
            assert_eq!(Facts { at: Where::Archive, ..files }.why_not(CONVERT), Some("압축을 푼 뒤 폴더에서 쓸 수 있습니다"));
        }
        // Nothing at all, a folder, or files of several kinds. Whatever else is known about them does not matter.
        let mixed = Facts { chosen: 2, pictures: true, films: Ok(NO_FILM), ..Facts::FOLDER };
        for facts in [Facts::FOLDER, Facts { chosen: 1, ..Facts::FOLDER }, mixed, Facts { chosen: 1, archives_only: true, ..Facts::FOLDER }] {
            assert_eq!(facts.why_not(CONVERT), Some("같은 종류의 사진·동영상·음악 파일만 선택하세요"), "{facts:?}");
        }
        for (at, why) in [(Where::Home, "먼저 폴더나 압축파일을 여세요"), (Where::Archive, "압축을 푼 뒤 폴더에서 쓸 수 있습니다")] {
            assert_eq!(Facts { at, ..Facts::FOLDER }.why_not(CONVERT), Some(why));
        }
        assert!([CONVERT, CONCAT].iter().all(|own| !(COLUMN..=RESET_COLUMNS).contains(own) && *own < ENCODING));
    }

    #[test]
    fn what_deletes_something_says_how_much() {
        let chosen = Facts { chosen: 3, archives_only: true, ..Facts::FOLDER };
        assert_eq!(chosen.label(EXTRACT_DELETE), "선택한 파일 3개 풀고 원본 삭제");
        assert_eq!(chosen.label(EXTRACT_ALL), "선택한 파일 3개 풀기");
        // In an archive it takes all of it, whatever is chosen.
        assert_eq!(Facts { chosen: 3, ..ARCHIVE }.label(EXTRACT_DELETE), "전부 풀고 원본 삭제");
        assert_eq!([chosen, ARCHIVE].map(|facts| facts.label(REMOVE)), ["휴지통으로 보내기", "압축파일에서 삭제"]);
        assert_eq!(all().filter(|command| is_dangerous(*command)).collect::<Vec<_>>(), [EXTRACT_DELETE, REMOVE]);
    }
}
