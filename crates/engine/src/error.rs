use std::fmt;
use std::io;
use std::path::Path;

use windows_core::HRESULT;

use crate::lang::tr;
use crate::trf;
use crate::sevenzip::{op_result, E_ABORT, E_NOTIMPL, E_OUTOFMEMORY, S_FALSE};
use crate::util::format_size;

pub type Result<T> = std::result::Result<T, Error>;

/// Messages are shown to the user as they are.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    Cancelled,
    NotArchive,
    PasswordRequired,
    WrongPassword,
    Corrupt,
    MissingVolume(String),
    /// It is not the file any more that was looked at before.
    Changed,
    NoSpace { needed: u64, free: u64 },
    OutOfMemory,
    Other(String),
}

impl Error {
    /// `what` completes "... 못했습니다" or "Could not ...", e.g. "파일을 열지" or "open the file".
    pub fn io(what: &str, path: &Path, error: &io::Error) -> Error {
        if matches!(error.raw_os_error(), Some(112 | 39)) {
            return Error::NoSpace { needed: 0, free: 0 };
        }
        Error::Other(trf!("{what} 못했습니다.\n{}\n{}", "Could not {what}.\n{}\n{}", path.display(), os_message(error)))
    }

    pub fn from_hresult(hr: HRESULT) -> Error {
        const FACILITY_WIN32: u32 = 0x8007_0000;
        let code = hr.0 as u32;
        match hr {
            E_ABORT => Error::Cancelled,
            S_FALSE => Error::Corrupt,
            E_NOTIMPL => Error::Other(tr("이 압축 방식은 지원하지 않습니다.", "This compression method is not supported.").into()),
            E_OUTOFMEMORY => Error::OutOfMemory,
            _ if code & 0xFFFF_0000 == FACILITY_WIN32 => {
                let error = io::Error::from_raw_os_error((code & 0xFFFF) as i32);
                if matches!(error.raw_os_error(), Some(112 | 39)) {
                    return Error::NoSpace { needed: 0, free: 0 };
                }
                Error::Other(os_message(&error))
            }
            _ => Error::Other(trf!("압축 엔진 오류 (0x{code:08X})", "Compression engine error (0x{code:08X})")),
        }
    }
}

impl std::error::Error for Error {}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Cancelled => f.write_str(tr("취소했습니다.", "Cancelled.")),
            Error::NotArchive => f.write_str(tr("압축파일이 아니거나 지원하지 않는 형식입니다.", "This is not an archive, or its format is not supported.")),
            Error::PasswordRequired => f.write_str(tr("암호가 필요합니다.", "A password is required.")),
            Error::WrongPassword => f.write_str(tr("암호가 맞지 않습니다.", "The password is wrong.")),
            Error::Corrupt => f.write_str(tr("압축파일이 손상되었습니다. 다운로드가 끝까지 되었는지 확인하세요.", "The archive is damaged. Check whether the download was complete.")),
            Error::MissingVolume(name) => f.write_str(&trf!("분할 압축의 다음 파일이 없습니다: {name}", "The next volume is missing: {name}")),
            Error::Changed => f.write_str(tr("파일이 그동안 다른 곳에서 바뀌었습니다. 바뀐 내용을 확인하고 다시 시도하세요.", "Something else changed the file in the meantime. Check the changes and try again.")),
            Error::NoSpace { needed: 0, .. } => f.write_str(tr("디스크 공간이 부족합니다.", "There is not enough disk space.")),
            Error::NoSpace { needed, free } => {
                let (needed, free) = (format_size(*needed), format_size(*free));
                f.write_str(&trf!(
                    "디스크 공간이 부족합니다. {needed} 필요하지만 {free} 남았습니다.",
                    "There is not enough disk space. {needed} needed, but only {free} free."
                ))
            }
            Error::OutOfMemory => f.write_str(tr("메모리가 부족해서 압축을 풀 수 없습니다.", "There is not enough memory to extract this.")),
            Error::Other(message) => f.write_str(message),
        }
    }
}

/// The system's own message without Rust's "(os error N)" suffix.
pub fn os_message(error: &io::Error) -> String {
    match error.raw_os_error() {
        Some(5) => tr("접근이 거부되었습니다. 이 위치에 쓸 권한이 있는지 확인하세요.", "Access was denied. Check whether you may write to this location.").into(),
        Some(32 | 33) => tr("다른 프로그램이 이 파일을 쓰고 있습니다. 다운로드 중이라면 끝난 뒤 다시 시도하세요.", "Another program is using this file. If it is being downloaded, try again when that is done.").into(),
        _ => {
            let text = error.to_string();
            text.split(" (os error").next().unwrap_or(&text).trim().to_string()
        }
    }
}

/// Why a single file could not be extracted.
pub fn describe_result(result: i32) -> &'static str {
    match result {
        op_result::UNSUPPORTED_METHOD => tr("지원하지 않는 압축 방식", "Compression method not supported"),
        op_result::DATA_ERROR => tr("데이터 손상", "Data is damaged"),
        op_result::CRC_ERROR => tr("데이터 손상 (CRC 불일치)", "Data is damaged (CRC mismatch)"),
        op_result::UNAVAILABLE => tr("데이터 없음 (분할 파일이 빠졌을 수 있음)", "Data is missing (a volume may be missing)"),
        op_result::UNEXPECTED_END => tr("파일이 중간에 끊김", "The file ends too early"),
        op_result::DATA_AFTER_END => tr("끝난 뒤에 알 수 없는 데이터가 있음", "There is unknown data after the end"),
        op_result::IS_NOT_ARC => tr("압축 데이터가 아님", "Not compressed data"),
        op_result::HEADERS_ERROR => tr("헤더 손상", "Header is damaged"),
        op_result::WRONG_PASSWORD => tr("암호가 맞지 않음", "Wrong password"),
        _ => tr("알 수 없는 오류", "Unknown error"),
    }
}
