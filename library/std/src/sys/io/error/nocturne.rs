//! Nocturne の OS の誤り：中核のライブラリーの結果コードの正の `N_ERR_*` の番号。

use crate::fmt;
use crate::io::ErrorKind;

/// ISO C の関数が残した誤り（C ライブラリーは `errno` に結果コードの正の値を入れる）。
pub fn errno() -> i32 {
    // SAFETY: C ライブラリーの errno はスレッドごと。
    unsafe { (*libc::n_errno_address()) as i32 }
}

pub fn is_interrupted(code: i32) -> bool {
    code as libc::n_error == libc::N_ERR_CANCELLED
}

pub fn decode_error_kind(code: i32) -> ErrorKind {
    match code as libc::n_error {
        libc::N_ERR_NOT_FOUND => ErrorKind::NotFound,
        libc::N_ERR_EXISTS => ErrorKind::AlreadyExists,
        libc::N_ERR_DENIED => ErrorKind::PermissionDenied,
        libc::N_ERR_NO_MEMORY => ErrorKind::OutOfMemory,
        libc::N_ERR_INVALID
        | libc::N_ERR_BAD_ADDRESS
        | libc::N_ERR_WRONG_TYPE
        | libc::N_ERR_NO_HANDLE => ErrorKind::InvalidInput,
        libc::N_ERR_BUSY => ErrorKind::ResourceBusy,
        libc::N_ERR_NOT_READY => ErrorKind::WouldBlock,
        libc::N_ERR_CLOSED => ErrorKind::BrokenPipe,
        libc::N_ERR_TIMEOUT => ErrorKind::TimedOut,
        libc::N_ERR_CANCELLED => ErrorKind::Interrupted,
        libc::N_ERR_TOO_LARGE => ErrorKind::FileTooLarge,
        libc::N_ERR_NOT_EMPTY => ErrorKind::DirectoryNotEmpty,
        libc::N_ERR_IO | libc::N_ERR_SUSPENDED | libc::N_ERR_STOPPED => ErrorKind::Other,
        libc::N_ERR_UNSUPPORTED => ErrorKind::Unsupported,
        libc::N_ERR_NO_SPACE => ErrorKind::StorageFull,
        libc::N_ERR_CORRUPT => ErrorKind::InvalidData,
        _ => ErrorKind::Uncategorized,
    }
}

pub fn format_error(code: i32, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    // n_result_text はどの値にも文を返す。
    let mut room = [0u8; 128];
    let n = unsafe { libc::n_result_text(code as libc::n_result, room.as_mut_ptr(), room.len() as u64) };
    if n <= 0 {
        return write!(f, "N_ERR {code}");
    }
    f.write_str(&String::from_utf8_lossy(&room[..(n as usize).min(room.len())]))
}
