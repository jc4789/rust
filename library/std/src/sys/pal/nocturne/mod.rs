//! Nocturne OS の土台。
//!
//! Nocturne は自前のネイティブ ABI を持つ OS で、UNIX でも POSIX でもない。std は C ライブラリーの
//! ISO C の関数とネイティブの口（`n_*`：文書、フォルダー、ハンドル、channel、アプリ、`wait_on_address`、
//! スレッド、網）を `libc` crate の Nocturne の項（`nocturne-crates/libc-0.2.191/src/nocturne`、C の見出しから生成）
//! から呼ぶ。失敗は負の `n_result`（`-KABI_ERR_*`）で、std の OS の誤りは正の `KABI_ERR_*` の番号。

#![deny(unsafe_op_in_unsafe_fn)]
#![allow(missing_docs, nonstandard_style)]

use crate::ffi::{CStr, OsStr, c_char};
use crate::io;
use crate::path::{Path, PathBuf};
use crate::time::Duration;

pub mod stream;

// SAFETY: must be called only once during runtime initialization.
// NOTE: this is not guaranteed to run, for example when Rust code is called externally.
pub unsafe fn init(argc: isize, argv: *const *const u8, _sigpipe: u8) {
    // C ライブラリーの起動（__libc_start）が主スレッドの TLS、stdio、起動の欄を main の前に整える。
    unsafe { crate::sys::args::init(argc, argv) };
}

// SAFETY: must be called only once during runtime cleanup.
// NOTE: this is not guaranteed to run, for example when the program aborts.
pub unsafe fn cleanup() {}

pub fn unsupported<T>() -> io::Result<T> {
    Err(unsupported_err())
}

pub fn unsupported_err() -> io::Error {
    io::Error::from_raw_os_error(libc::KABI_ERR_UNSUPPORTED as i32)
}

pub fn abort_internal() -> ! {
    unsafe { libc::abort() }
}

/// 負の `n_result` が言う誤り。
pub fn error(r: libc::n_result) -> io::Error {
    io::Error::from_raw_os_error((-r).clamp(1, i32::MAX as i64) as i32)
}

/// ネイティブの結果（負は `-KABI_ERR_*`、ほかは値）を `io::Result` にする。
#[inline]
pub fn cvt(r: libc::n_result) -> io::Result<u64> {
    if r < 0 { Err(error(r)) } else { Ok(r as u64) }
}

/// `r` が `-code` か。
#[inline]
pub fn failed_with(r: libc::n_result, code: u32) -> bool {
    r == -(code as libc::n_result)
}

/// 今から `timeout` 後の単調時計の期限（`None` と ns に収まらない長さは限りなし）。
pub fn deadline(timeout: Option<Duration>) -> u64 {
    match timeout.and_then(|t| u64::try_from(t.as_nanos()).ok()) {
        None => libc::KABI_CLOCK_NEVER,
        Some(ns) => unsafe { libc::n_clock_after(ns) },
    }
}

/// `path` の完全な形（`n_path_complete`：`C:\...`、相対の名は今のフォルダーの中、`.` と `..` は名で
/// 解く）で `f` を呼ぶ。カーネルは完全なパスだけを受けるので、文書とフォルダーを名指す呼出しは全部ここを通る。
pub fn with_complete_path<T>(
    path: &Path,
    f: &dyn Fn(*const c_char) -> io::Result<T>,
) -> io::Result<T> {
    crate::sys::helpers::run_path_with_cstr(path, &|name| {
        let mut room = 1024;
        loop {
            let mut full: Vec<c_char> = vec![0; room];
            let r = unsafe { libc::n_path_complete(name.as_ptr(), full.as_mut_ptr(), full.len()) };
            if !failed_with(r, libc::KABI_ERR_TOO_LARGE) {
                cvt(r)?;
                return f(full.as_ptr());
            }
            // パスの長さに限りは無い。広げてもう一度。
            room *= 2;
        }
    })
}

/// C ライブラリーが渡す文字列のパス。
///
/// # Safety
///
/// `p` は NUL で終わる文字列を指す。
pub unsafe fn c_path(p: *const c_char) -> PathBuf {
    let bytes = unsafe { CStr::from_ptr(p) }.to_bytes();
    // SAFETY: Nocturne のパスは OsStr の符号のバイトと同じ、ただのバイト。
    PathBuf::from(unsafe { OsStr::from_encoded_bytes_unchecked(bytes) })
}
