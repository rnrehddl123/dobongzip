use std::io;

use crate::lang::tr;

/// The system's own message without Rust's "(os error N)" suffix. The numbers are those of Windows.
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
