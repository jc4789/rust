//! Nocturne の OS の誤り：中核の契約の結果コードの正の `N_ERR_*` の番号。

use crate::fmt;
use crate::io::ErrorKind;

/// ISO C の関数が残した誤り（中核のライブラリーは `errno` に結果コードの正の値を入れる）。
pub fn errno() -> i32 {
    // SAFETY: C ライブラリーの errno はスレッドごと。
    unsafe { *libc::n_errno_slot() }
}

pub fn is_interrupted(code: i32) -> bool {
    code as u32 == libc::N_ERR_CANCELLED
}

pub fn decode_error_kind(code: i32) -> ErrorKind {
    match code as u32 {
        libc::N_ERR_NOT_FOUND | libc::N_ERR_NO_APP => ErrorKind::NotFound,
        libc::N_ERR_EXISTS => ErrorKind::AlreadyExists,
        libc::N_ERR_DENIED => ErrorKind::PermissionDenied,
        libc::N_ERR_READ_ONLY => ErrorKind::ReadOnlyFilesystem,
        libc::N_ERR_NO_MEMORY => ErrorKind::OutOfMemory,
        libc::N_ERR_INVALID
        | libc::N_ERR_BAD_ADDRESS
        | libc::N_ERR_WRONG_KIND
        | libc::N_ERR_NO_HANDLE => ErrorKind::InvalidInput,
        libc::N_ERR_NOT_PROGRAM | libc::N_ERR_WRONG_GENERATION => ErrorKind::ExecutableFileBusy,
        libc::N_ERR_PROTOCOL => ErrorKind::InvalidData,
        libc::N_ERR_BUSY => ErrorKind::ResourceBusy,
        libc::N_ERR_NOT_READY => ErrorKind::WouldBlock,
        libc::N_ERR_CLOSED => ErrorKind::BrokenPipe,
        libc::N_ERR_TIMEOUT => ErrorKind::TimedOut,
        libc::N_ERR_CANCELLED => ErrorKind::Interrupted,
        libc::N_ERR_STOPPED => ErrorKind::Other,
        libc::N_ERR_TOO_LARGE => ErrorKind::FileTooLarge,
        libc::N_ERR_NAME_TOO_LONG => ErrorKind::InvalidFilename,
        libc::N_ERR_TOO_MANY_ARGUMENTS => ErrorKind::ArgumentListTooLong,
        libc::N_ERR_NOT_EMPTY => ErrorKind::DirectoryNotEmpty,
        libc::N_ERR_IO => ErrorKind::Other,
        libc::N_ERR_UNSUPPORTED => ErrorKind::Unsupported,
        libc::N_ERR_NOT_FOLDER => ErrorKind::NotADirectory,
        libc::N_ERR_IS_FOLDER => ErrorKind::IsADirectory,
        libc::N_ERR_NO_SPACE => ErrorKind::StorageFull,
        libc::N_ERR_CONNECTION_RESET => ErrorKind::ConnectionReset,
        libc::N_ERR_CONNECTION_REFUSED => ErrorKind::ConnectionRefused,
        libc::N_ERR_ADDRESS_IN_USE => ErrorKind::AddrInUse,
        libc::N_ERR_NETWORK_DOWN => ErrorKind::NetworkDown,
        libc::N_ERR_NOT_CONNECTED => ErrorKind::NotConnected,
        libc::N_ERR_UNREACHABLE => ErrorKind::HostUnreachable,
        _ => ErrorKind::Uncategorized,
    }
}

pub fn format_error(code: i32, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    // n_result_text はどの値にも文を返す（言語の設定によらない）。
    let mut room = [0u8; 128];
    let n = unsafe { libc::n_result_text(code as i64, room.as_mut_ptr(), room.len()) };
    if n <= 0 {
        return write!(f, "N_ERR {code}");
    }
    f.write_str(&String::from_utf8_lossy(&room[..(n as usize).min(room.len())]))
}
