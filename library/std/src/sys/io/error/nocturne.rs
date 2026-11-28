//! Nocturne の OS の誤り：ネイティブ ABI の正の `KABI_ERR_*` の番号（docs/nocturne-native-abi.md §2）。

use crate::fmt;
use crate::io::ErrorKind;

/// ISO C の関数が残した誤り（C ライブラリーは `errno` に `KABI_ERR_*` の正の値を入れる）。
pub fn errno() -> i32 {
    // SAFETY: C ライブラリーの errno はスレッドごと。
    unsafe { *libc::n_errno_slot() }
}

pub fn is_interrupted(code: i32) -> bool {
    code as u32 == libc::KABI_ERR_CANCELLED
}

pub fn decode_error_kind(code: i32) -> ErrorKind {
    match code as u32 {
        libc::KABI_ERR_NOT_FOUND | libc::KABI_ERR_NO_APP => ErrorKind::NotFound,
        libc::KABI_ERR_EXISTS => ErrorKind::AlreadyExists,
        libc::KABI_ERR_DENIED => ErrorKind::PermissionDenied,
        libc::KABI_ERR_READ_ONLY => ErrorKind::ReadOnlyFilesystem,
        libc::KABI_ERR_NO_MEMORY => ErrorKind::OutOfMemory,
        libc::KABI_ERR_INVALID
        | libc::KABI_ERR_BAD_ADDRESS
        | libc::KABI_ERR_WRONG_KIND
        | libc::KABI_ERR_NO_HANDLE => ErrorKind::InvalidInput,
        libc::KABI_ERR_NOT_PROGRAM | libc::KABI_ERR_WRONG_GENERATION => ErrorKind::ExecutableFileBusy,
        libc::KABI_ERR_PROTOCOL => ErrorKind::InvalidData,
        libc::KABI_ERR_BUSY => ErrorKind::ResourceBusy,
        libc::KABI_ERR_NOT_READY => ErrorKind::WouldBlock,
        libc::KABI_ERR_CLOSED => ErrorKind::BrokenPipe,
        libc::KABI_ERR_TIMEOUT => ErrorKind::TimedOut,
        libc::KABI_ERR_CANCELLED => ErrorKind::Interrupted,
        libc::KABI_ERR_STOPPED => ErrorKind::Other,
        libc::KABI_ERR_TOO_LARGE => ErrorKind::FileTooLarge,
        libc::KABI_ERR_NAME_TOO_LONG => ErrorKind::InvalidFilename,
        libc::KABI_ERR_TOO_MANY_ARGUMENTS => ErrorKind::ArgumentListTooLong,
        libc::KABI_ERR_NOT_EMPTY => ErrorKind::DirectoryNotEmpty,
        libc::KABI_ERR_IO => ErrorKind::Other,
        libc::KABI_ERR_UNSUPPORTED => ErrorKind::Unsupported,
        libc::KABI_ERR_NOT_FOLDER => ErrorKind::NotADirectory,
        libc::KABI_ERR_IS_FOLDER => ErrorKind::IsADirectory,
        libc::KABI_ERR_NO_SPACE => ErrorKind::StorageFull,
        libc::KABI_ERR_CONNECTION_RESET => ErrorKind::ConnectionReset,
        libc::KABI_ERR_CONNECTION_REFUSED => ErrorKind::ConnectionRefused,
        libc::KABI_ERR_ADDRESS_IN_USE => ErrorKind::AddrInUse,
        libc::KABI_ERR_NETWORK_DOWN => ErrorKind::NetworkDown,
        libc::KABI_ERR_NOT_CONNECTED => ErrorKind::NotConnected,
        libc::KABI_ERR_UNREACHABLE => ErrorKind::HostUnreachable,
        _ => ErrorKind::Uncategorized,
    }
}

pub fn format_error(code: i32, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    // SAFETY: n_result_text はどの値にも静的な文を返す。
    let text = unsafe { libc::n_result_text(-(code as libc::n_result)) };
    if text.is_null() {
        return write!(f, "N_ERR {code}");
    }
    f.write_str(&unsafe { crate::ffi::CStr::from_ptr(text) }.to_string_lossy())
}
