//! Nocturne OS の土台。
//!
//! Nocturne は自前のネイティブ ABI を持つ OS で、UNIX でも POSIX でもない。std は中核の契約 `nocturne.core` の口
//! （文書、フォルダー、ハンドル、channel、アプリ、`n_wait_on_address`、スレッド、網）と ISO C の関数を、`libc` crate の
//! Nocturne の項（`src/nocturne`：契約の生成器が作る生の層 `contract.rs` と、ISO C の見出しから作る `bindings.rs`）から
//! 呼ぶ。文字はポインターと byte の数の組で NUL を持たず、ハンドルは種類ごとの構造体。失敗は負の `n_result`
//! （`-N_ERR_*`）で、std の OS の誤りは正の `N_ERR_*` の番号。

#![deny(unsafe_op_in_unsafe_fn)]
#![allow(missing_docs, nonstandard_style)]

use crate::ffi::OsString;
use crate::io;
use crate::path::{Path, PathBuf};
use crate::time::Duration;

pub mod stream;

// SAFETY: must be called only once during runtime initialization.
// NOTE: this is not guaranteed to run, for example when Rust code is called externally.
pub unsafe fn init(_argc: isize, _argv: *const *const u8, _sigpipe: u8) {
    // 中核のライブラリーの起動（crt1 の _start）が主スレッドの TLS、stdio、起動の欄を main の前に整える。引数と環境は
    // 起動の欄から n_argument・n_environment で読む。
}

// SAFETY: must be called only once during runtime cleanup.
// NOTE: this is not guaranteed to run, for example when the program aborts.
pub unsafe fn cleanup() {}

pub fn unsupported<T>() -> io::Result<T> {
    Err(unsupported_err())
}

pub fn unsupported_err() -> io::Error {
    io::Error::from_raw_os_error(libc::N_ERR_UNSUPPORTED as i32)
}

pub fn abort_internal() -> ! {
    unsafe { libc::abort() }
}

/// 負の `n_result` が言う誤り。
pub fn error(r: libc::n_result) -> io::Error {
    io::Error::from_raw_os_error((-r).clamp(1, i32::MAX as i64) as i32)
}

/// 結果コード `code`（`N_ERR_*`）の誤り。
pub fn error_code(code: u32) -> io::Error {
    io::Error::from_raw_os_error(code as i32)
}

/// ネイティブの結果（負は `-N_ERR_*`、ほかは値）を `io::Result` にする。
#[inline]
pub fn cvt(r: libc::n_result) -> io::Result<u64> {
    if r < 0 { Err(error(r)) } else { Ok(r as u64) }
}

/// `r` が `-code` か。
#[inline]
pub fn failed_with(r: libc::n_result, code: u32) -> bool {
    r == -(code as libc::n_result)
}

/// 種類を問わないハンドルの番号を、種類つきの契約のハンドルにする。
#[inline]
pub const fn handle(raw: i32) -> libc::n_handle {
    libc::n_handle { handle: raw }
}

/// 今から `timeout` 後の単調時計の期限（`None` と ns に収まらない長さは限りなし）。
pub fn deadline(timeout: Option<Duration>) -> u64 {
    match timeout.and_then(|t| u64::try_from(t.as_nanos()).ok()) {
        None => libc::N_CLOCK_NEVER,
        Some(ns) => unsafe { libc::n_clock_after(ns) },
    }
}

/// 出力の文（契約の `out text`：容量まで書き、全部の byte の数を返す）を全部受ける。`fill(場所, 容量)` は足りなければ
/// 要る大きさを返すので、その大きさで呼び直す（呼ぶ間に長くなれば、もう一度）。
pub fn text(fill: &mut dyn FnMut(*mut u8, usize) -> libc::n_result) -> io::Result<Vec<u8>> {
    let mut small = [0u8; 256];
    let n = cvt(fill(small.as_mut_ptr(), small.len()))? as usize;
    if n <= small.len() {
        return Ok(small[..n].to_vec());
    }
    let mut room = n;
    loop {
        let mut v = vec![0u8; room];
        let n = cvt(fill(v.as_mut_ptr(), v.len()))? as usize;
        if n <= v.len() {
            v.truncate(n);
            return Ok(v);
        }
        room = n;
    }
}

/// バイトのパス。
pub fn path_from_bytes(bytes: Vec<u8>) -> PathBuf {
    // SAFETY: Nocturne のパスは OsStr の符号のバイトと同じ、ただのバイト。
    PathBuf::from(unsafe { OsString::from_encoded_bytes_unchecked(bytes) })
}

/// `path` の完全な形（`n_path_complete`：`C:\...`、相対の名は今のフォルダーの中、`.` と `..` は名で解く）で `f` を呼ぶ。
/// 文書とフォルダーの口は完全なパスだけを受けるので、パスを名指す呼出しは全部ここを通る。
pub fn with_complete_path<T>(path: &Path, f: &dyn Fn(&[u8]) -> io::Result<T>) -> io::Result<T> {
    let name = path.as_os_str().as_encoded_bytes();
    let full = text(&mut |p, cap| unsafe { libc::n_path_complete(name.as_ptr(), name.len(), p, cap) })?;
    f(&full)
}

/// `handle` に `events` のどれかが起きるか `until` まで待つ（イベントキューで待つ。channel は `n_channel_wait` の方が軽い）。
pub fn wait_handle(raw: i32, events: libc::n_event, until: u64) -> io::Result<()> {
    let mut queue = libc::n_events { handle: -1 };
    cvt(unsafe { libc::n_events_create(&mut queue) })?;
    let mut r = unsafe { libc::n_events_watch(queue, handle(raw), events, 0) };
    if r >= 0 {
        let mut got = libc::n_notification { token: 0, events: libc::n_event(0), reserved: 0, time: 0 };
        r = unsafe { libc::n_events_wait(queue, &mut got, 1, until) };
    }
    unsafe { libc::n_handle_close(handle(queue.handle)) };
    cvt(r).map(|_| ())
}
