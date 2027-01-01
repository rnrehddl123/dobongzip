//! What can go wrong, in words for people, and in codes for programs that do not change from one version to the next.

use std::io;
use std::path::Path;

use dz_engine::extract::Problem;
use dz_engine::lang::{tr, Text};
use dz_engine::Error;

use crate::fields;
use crate::json::{Fields, Json};

/// One kind of failure.
#[derive(Debug, PartialEq, Eq)]
pub struct Code {
    pub name: &'static str,
    /// What the program ends with.
    pub exit: i32,
    /// Whether the very same call may work a little later.
    pub is_retryable: bool,
    pub about: Text,
}

macro_rules! codes {
    ($($name:ident $exit:literal $retry:literal $about:expr;)*) => {
        $(pub const $name: &Code = &Code { name: stringify!($name), exit: $exit, is_retryable: $retry, about: $about };)*
        /// All of them, in the order of their exit codes.
        pub const ALL: &[&Code] = &[$($name),*];
    };
}

codes! {
    OPERATION_FAILED 1 false Text("그 밖의 오류", "Any other error");
    ACCESS_DENIED 1 false Text("접근할 권한이 없음", "Access was denied");
    FILE_IN_USE 1 true Text("다른 프로그램이 파일을 쓰고 있음", "Another program is using the file");
    FILE_CHANGED 1 true Text("일하는 동안 파일이 다른 곳에서 바뀜", "Something else changed the file in the meantime");
    NOT_CHANGEABLE 1 false Text("이 압축파일은 고칠 수 없음(분할, 읽기 전용, 손상)", "This archive cannot be changed (split, read-only or damaged)");
    NEEDS_UNPACKING 1 false Text("전부 풀어야 목록을 볼 수 있음", "It has to be decompressed completely before its list can be read");
    IN_CLOUD 1 false Text("클라우드에만 있는 파일", "The file is only in the cloud");
    CODEC_NOT_LOADED 1 false Text("--codec으로 지정한 코덱을 불러오지 못함", "The codec given with --codec could not be loaded");
    INTERNAL 1 false Text("프로그램의 버그", "A bug in this program");
    USAGE 2 false Text("명령이나 옵션이 잘못됨", "Wrong command, flag or value");
    INVALID_PASSWORD 2 false Text("이 형식에는 쓸 수 없는 암호", "The password cannot be used with this format");
    INVALID_NAME 2 false Text("Windows에서 쓸 수 없는 이름", "Windows does not allow this name");
    ENTRY_AMBIGUOUS 2 false Text("이 경로에 맞는 항목이 여럿임", "Several entries fit this path");
    ENTRY_IS_FOLDER 2 false Text("파일이 아니라 폴더임", "The entry is a folder, not a file");
    ENTRY_IS_LINK 2 false Text("파일이 아니라 다른 항목을 가리키는 링크임", "The entry is a link to another one");
    OUTPUT_TOO_LARGE 2 false Text("한도를 정하지 않고 읽기에는 너무 큼", "Too large to be written without an explicit limit");
    OUTPUT_INSIDE_INPUT 2 false Text("덮어쓸 압축파일이 넣을 폴더 안에 있음", "The archive to be overwritten is among the files to be packed");
    FILE_NOT_FOUND 3 false Text("파일이나 폴더가 없음", "There is no such file or folder");
    NOT_ARCHIVE 3 false Text("압축파일이 아니거나 지원하지 않는 형식", "Not an archive, or its format is not supported");
    ENTRY_NOT_FOUND 3 false Text("압축파일 안에 그런 항목이 없음", "There is no such entry in the archive");
    UNSUPPORTED_FORMAT 3 false Text("이 형식으로는 할 수 없는 일", "This cannot be done with this format");
    PASSWORD_REQUIRED 4 false Text("암호가 필요함", "A password is required");
    WRONG_PASSWORD 4 false Text("암호가 맞지 않음", "The password is wrong");
    CORRUPT_ARCHIVE 5 false Text("압축파일이 손상됨", "The archive is damaged");
    MISSING_VOLUME 5 false Text("분할 압축의 일부 파일이 없음", "A volume of a split archive is missing");
    CONFLICT 6 false Text("같은 이름의 파일이 이미 있음", "Files with the same names exist already");
    DESTINATION_EXISTS 6 false Text("만들 압축파일이 이미 있음", "The archive to be created exists already");
    NAME_TAKEN 6 false Text("같은 이름의 항목이 압축파일 안에 이미 있음", "Something else in the archive already has this name");
    NO_SPACE 7 false Text("디스크 공간이 부족함", "There is not enough disk space");
    OUT_OF_MEMORY 7 true Text("메모리가 부족함", "There is not enough memory");
    PARTIAL 8 false Text("일부만 됨", "Only a part of it worked");
    DEFECTS_FOUND 8 false Text("검사에서 손상된 항목을 찾음", "The test has found damaged entries");
    ARCHIVE_KEPT 8 false Text("다 풀었지만 원본은 지우지 않고 남김. 미리 보기에서는 그렇게 될 것이라는 뜻", "Everything was extracted, but the archive was not deleted. In a dry run, that is what would happen");
    CANCELLED 130 true Text("취소함", "Cancelled");
}

/// What every exit code stands for, for those who only look at that.
pub const EXITS: [(i32, Text); 10] = [
    (0, Text("성공", "Success")),
    (1, Text("그 밖의 오류", "General or unexpected error")),
    (2, Text("잘못된 명령이나 옵션", "Invalid usage or arguments")),
    (3, Text("파일이 없거나 지원하는 압축파일이 아님", "File or entry not found, or not a supported archive")),
    (4, Text("암호가 필요하거나 맞지 않음", "Password required or wrong")),
    (5, Text("손상된 압축파일이거나 분할 파일이 빠짐", "Corrupt archive or missing split volume")),
    (6, Text("이미 있는 파일과 겹침", "Conflict with something that exists already")),
    (7, Text("디스크나 메모리가 부족함", "Disk full or out of memory")),
    (8, Text("일부만 되었거나 손상된 항목을 찾음", "Partial success, or defects were found")),
    (130, Text("취소함", "Cancelled")),
];

#[derive(Debug, Clone, PartialEq)]
pub struct Failure {
    pub code: &'static Code,
    pub message: String,
    /// What to do about it.
    pub hint: Option<String>,
    /// More about it for programs.
    pub details: Fields,
}

impl Failure {
    pub fn new(code: &'static Code, message: impl Into<String>) -> Failure {
        Failure { code, message: message.into(), hint: None, details: Vec::new() }
    }

    pub fn usage(message: impl Into<String>) -> Failure {
        Failure::new(USAGE, message)
    }

    pub fn hint(mut self, hint: impl Into<String>) -> Failure {
        self.hint = Some(hint.into());
        self
    }

    pub fn with(mut self, name: &'static str, value: impl Into<Json>) -> Failure {
        self.details.push((name, value.into()));
        self
    }

    /// Like [`Error::io`], but it can still tell what kind of error that was.
    pub fn io(what: &str, path: &Path, error: &io::Error) -> Failure {
        let code = match error.raw_os_error() {
            Some(5) => ACCESS_DENIED,
            Some(32 | 33) => FILE_IN_USE,
            Some(39 | 112) => NO_SPACE,
            _ if matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::InvalidFilename | io::ErrorKind::NotADirectory) => FILE_NOT_FOUND,
            _ => OPERATION_FAILED,
        };
        let failure = Failure::new(code, Error::io(what, path, error).to_string()).with("path", path);
        if code == FILE_NOT_FOUND && path.to_string_lossy().contains(['*', '?']) {
            failure.hint(tr("* 와 ? 는 풀어 쓰지 않습니다. 이름을 그대로 쓰거나 폴더를 지정하세요.", "Wildcards are not expanded here. Name the files themselves, or their folder."))
        } else {
            failure
        }
    }

    /// As it looks like in the output.
    pub fn json(&self) -> Json {
        let mut fields = fields! {
            "code" => self.code.name,
            "message" => self.message.as_str(),
            "retryable" => self.code.is_retryable,
            "exit_code" => self.code.exit as u32,
            "hint" => self.hint.as_deref(),
        };
        fields.extend(self.details.iter().cloned());
        fields.into()
    }
}

impl From<Error> for Failure {
    fn from(error: Error) -> Failure {
        let message = error.to_string();
        let new = |code| Failure::new(code, message);
        match error {
            Error::Cancelled => new(CANCELLED),
            Error::NotArchive => new(NOT_ARCHIVE),
            Error::PasswordRequired => new(PASSWORD_REQUIRED).hint(password_hint()),
            Error::WrongPassword => new(WRONG_PASSWORD),
            Error::Corrupt => new(CORRUPT_ARCHIVE),
            Error::MissingVolume(name) => new(MISSING_VOLUME).with("volume", name).hint(tr("모든 분할 파일을 같은 폴더에 두고 다시 시도하세요.", "Put all volumes into the same folder and try again.")),
            Error::Changed => new(FILE_CHANGED),
            // Zero means that nobody knows.
            Error::NoSpace { needed: 0, .. } => new(NO_SPACE),
            Error::NoSpace { needed, free } => new(NO_SPACE).with("needed_bytes", needed).with("free_bytes", free),
            Error::OutOfMemory => new(OUT_OF_MEMORY),
            Error::Other(_) => new(OPERATION_FAILED),
        }
    }
}

pub fn password_hint() -> String {
    tr("암호를 환경 변수에 넣고 --password-env 변수이름 을 주세요. --password-file과 --password-stdin도 됩니다.", "Put the password into an environment variable and pass --password-env NAME. --password-file and --password-stdin work as well.").into()
}

/// Nobody reads more than that, and all of it may end up in front of a language model.
const MOST_PROBLEMS: usize = 100;

/// A list in the output that could be of any length: the beginning of it, how many there are altogether, and whether that is not all of them.
pub fn add_capped(fields: &mut Fields, [name, total, truncated]: [&'static str; 3], list: impl ExactSizeIterator<Item = Json>) {
    let count = list.len();
    fields.push((name, list.take(MOST_PROBLEMS).collect::<Vec<_>>().into()));
    fields.push((total, count.into()));
    fields.push((truncated, (count > MOST_PROBLEMS).into()));
}

pub fn problem_json(problem: &Problem) -> Json {
    fields! { "path" => problem.path.as_str(), "reason" => problem.reason.as_str() }.into()
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_code_has_an_exit_that_is_explained() {
        assert!(ALL.is_sorted_by_key(|code| code.exit));
        for code in ALL {
            assert!(EXITS.iter().any(|(exit, _)| *exit == code.exit), "{}", code.name);
            assert_eq!(ALL.iter().filter(|other| other.name == code.name).count(), 1, "{}", code.name);
        }
    }

    #[test]
    fn errors_of_windows_are_told_apart() {
        for (error, code) in [(2, FILE_NOT_FOUND), (3, FILE_NOT_FOUND), (123, FILE_NOT_FOUND), (5, ACCESS_DENIED), (32, FILE_IN_USE), (112, NO_SPACE), (1117, OPERATION_FAILED)] {
            assert_eq!(Failure::io("x", Path::new("a.zip"), &io::Error::from_raw_os_error(error)).code, code, "{error}");
        }
        assert!(Failure::io("x", Path::new("*.zip"), &io::Error::from_raw_os_error(123)).hint.is_some());
    }
}
