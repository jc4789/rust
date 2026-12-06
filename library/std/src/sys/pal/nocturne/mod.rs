//! Nocturne OS の土台。
//!
//! Nocturne は自前のネイティブ ABI を持つ OS で、UNIX でも POSIX でもない。std は中核のライブラリー
//! `core.NLIB`（型付きノード・ハンドル・`NFrame`・チャンネル・`io_ring`・`completion_queue`・プロセス・スレッド・
//! `n_wait_on_address`・時計・サービス）と ISO C のライブラリー `c.NLIB` を `libc` crate の Nocturne の項から呼ぶ。
//! ハンドルは 64 bit 整数（0 は「無い」、正が開いたハンドル）で、失敗は負の `n_result`（`-N_ERR_*`）、std の OS の
//! 誤りは正の `N_ERR_*` の番号。

#![deny(unsafe_op_in_unsafe_fn)]
#![allow(missing_docs, nonstandard_style)]

use crate::ffi::OsString;
use crate::io;
use crate::mem::size_of;
use crate::os::nocturne::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use crate::path::{Path, PathBuf};
use crate::ptr;
use crate::sync::{Mutex, OnceLock};
use crate::time::Duration;

pub mod stream;

// SAFETY: must be called only once during runtime initialization.
// NOTE: this is not guaranteed to run, for example when Rust code is called externally.
pub unsafe fn init(_argc: isize, _argv: *const *const u8, _sigpipe: u8) {
    // core.NLIB の n_process_start が主スレッドの TLS、構築子、起動フレームを入口の前に整える。
}

// SAFETY: must be called only once during runtime cleanup.
// NOTE: this is not guaranteed to run, for example when the program aborts.
pub unsafe fn cleanup() {
    send_command_done(0);
}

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
pub fn error_code(code: libc::n_error) -> io::Error {
    io::Error::from_raw_os_error(code as i32)
}

/// ネイティブの結果（負は `-N_ERR_*`、ほかは値）を `io::Result` にする。
#[inline]
pub fn cvt(r: libc::n_result) -> io::Result<u64> {
    if r < 0 { Err(error(r)) } else { Ok(r as u64) }
}

/// `r` が `-code` か。
#[inline]
pub fn failed_with(r: libc::n_result, code: libc::n_error) -> bool {
    r == -(code as libc::n_result)
}

/// バイト列から `n_text` を作る。
#[inline]
pub fn n_text(bytes: &[u8]) -> libc::n_text {
    libc::n_text {
        utf8_ptr: if bytes.is_empty() { ptr::null() } else { bytes.as_ptr() },
        byte_len: bytes.len() as u64,
    }
}

/// NUL 終端バイト定数（`N_TYPE_*`, `N_*_QUERY_*`）から NUL を除いたスライスを返す。
#[inline]
pub fn c_bytes(nul_terminated: &[u8]) -> &[u8] {
    match nul_terminated.strip_suffix(&[0]) {
        Some(s) => s,
        None => nul_terminated,
    }
}

/// 起動のフレーム（プロセスの終わりまで有効）。
#[inline]
pub fn startup() -> &'static libc::n_startup_frame {
    // SAFETY: core.NLIB は入口の前に起動フレームを据え、プロセスの終わりまで変えない。
    unsafe { &*libc::n_process_startup() }
}

/// 今から `timeout` 後の単調時計の期限（`None` と ns に収まらない長さは限りなし）。
pub fn deadline(timeout: Option<Duration>) -> u64 {
    match timeout.and_then(|t| u64::try_from(t.as_nanos()).ok()) {
        None => libc::N_CLOCK_NEVER,
        Some(ns) => unsafe { libc::n_clock_after(ns) },
    }
}

/// 8 の倍数へ切り上げる。
#[inline]
pub const fn align_up_8(n: usize) -> usize {
    (n + 7) & !7
}

/// ハンドルへの問い（`n_handle_query`）を 8 byte 揃えのバッファへ受け、`schema` と大きさを確かめて返す。
pub fn query_frame(
    handle: libc::n_handle,
    name: &[u8],
    schema: libc::n_schema,
) -> io::Result<(Vec<u64>, usize)> {
    let mut words = 64usize;
    loop {
        let mut buf = vec![0u64; words];
        let cap = buf.len() * size_of::<u64>();
        let r = unsafe {
            libc::n_handle_query(handle, n_text(name), buf.as_mut_ptr().cast::<libc::n_frame>(), cap as u64)
        };
        let got = cvt(r)? as usize;
        if got > cap {
            words = got.div_ceil(size_of::<u64>());
            continue;
        }
        let frame = buf.as_ptr().cast::<libc::n_frame>();
        let fits = unsafe { libc::n_frame_fits(frame, got as u64) };
        let matches = fits && unsafe { libc::n_frame_is(frame, schema) };
        if !matches {
            return Err(error_code(libc::N_ERR_CORRUPT));
        }
        return Ok((buf, got));
    }
}

/// `query_frame` で受けたフレームの `n_frame_slice`（要素 1 byte）のバイト列を写す。
pub fn frame_slice_bytes(frame: *const libc::n_frame, slice: libc::n_frame_slice) -> io::Result<Vec<u8>> {
    if slice.count == 0 {
        return Ok(Vec::new());
    }
    if !unsafe { libc::n_frame_slice_fits(frame, slice, 1) } {
        return Err(error_code(libc::N_ERR_CORRUPT));
    }
    let t = unsafe { libc::n_frame_text(frame, slice) };
    if t.utf8_ptr.is_null() || t.byte_len == 0 {
        return Ok(Vec::new());
    }
    // SAFETY: n_frame_slice_fits でフレーム内に収まることを確かめた。
    let bytes = unsafe { crate::slice::from_raw_parts(t.utf8_ptr, t.byte_len as usize) };
    Ok(bytes.to_vec())
}

/// ハンドルの型の名前（問い `"type"`）。
pub fn handle_type_name(handle: libc::n_handle) -> io::Result<Vec<u8>> {
    if handle <= 0 {
        return Err(error_code(libc::N_ERR_NO_HANDLE));
    }
    let (buf, _got) = query_frame(handle, c_bytes(libc::N_QUERY_TYPE), libc::N_TYPE_SCHEMA)?;
    let frame = buf.as_ptr().cast::<libc::n_frame>();
    if unsafe { (*frame).payload_bytes } < size_of::<libc::n_type_answer>() as u64 {
        return Err(error_code(libc::N_ERR_CORRUPT));
    }
    let ans = unsafe { &*libc::n_frame_payload(frame).cast::<libc::n_type_answer>() };
    frame_slice_bytes(frame, ans.name)
}

/// ストアのノード・ファイルの表示パス（問い `"path"`）。
pub fn handle_path(handle: libc::n_handle) -> io::Result<Vec<u8>> {
    if handle <= 0 {
        return Err(error_code(libc::N_ERR_NO_HANDLE));
    }
    let (buf, _got) = query_frame(handle, c_bytes(libc::N_STORE_QUERY_PATH), libc::N_STORE_PATH_SCHEMA)?;
    let frame = buf.as_ptr().cast::<libc::n_frame>();
    if unsafe { (*frame).payload_bytes } < size_of::<libc::n_store_path>() as u64 {
        return Err(error_code(libc::N_ERR_CORRUPT));
    }
    let ans = unsafe { &*libc::n_frame_payload(frame).cast::<libc::n_store_path>() };
    frame_slice_bytes(frame, ans.path)
}

/// `completion_queue` を作る（返される添付の section ハンドルは使わないので閉じる）。
pub fn create_cq(entries: u64) -> io::Result<OwnedHandle> {
    #[repr(C)]
    struct CreateFrame {
        head: libc::n_frame,
        payload: libc::n_completion_queue_create,
    }
    #[repr(C)]
    struct ReplyFrame {
        head: libc::n_frame,
        handles: [libc::n_handle; 2],
    }
    let req = CreateFrame {
        head: unsafe {
            libc::n_frame_head(
                libc::N_COMPLETION_QUEUE_CREATE_SCHEMA,
                size_of::<libc::n_completion_queue_create>() as u64,
                0,
            )
        },
        payload: libc::n_completion_queue_create { entries, concurrency: 0 },
    };
    let mut reply = ReplyFrame { head: libc::n_frame::default(), handles: [0; 2] };
    let frames = libc::n_frames {
        params: &raw const req.head,
        params_bytes: size_of::<CreateFrame>() as u64,
        answer: &raw mut reply.head,
        answer_bytes: size_of::<ReplyFrame>() as u64,
    };
    let mut cq: libc::n_handle = 0;
    let r = unsafe {
        libc::n_object_create(
            n_text(c_bytes(libc::N_TYPE_COMPLETION_QUEUE)),
            startup().job,
            &frames,
            &mut cq,
        )
    };
    // 答えの添付（輪の section）は使わないので閉じる。
    unsafe { libc::n_frame_close(&reply.head, size_of::<ReplyFrame>() as u64) };
    cvt(r)?;
    // SAFETY: n_object_create が開いたハンドル。
    Ok(unsafe { OwnedHandle::from_raw_handle(cq) })
}

/// `handle` に `events` のどれかが起きるか `until` まで待つ。
pub fn wait_handle(handle: libc::n_handle, events: u64, until: u64) -> io::Result<libc::n_completion> {
    let cq = create_cq(4)?;
    cvt(unsafe { libc::n_handle_watch(handle, events, cq.as_raw_handle(), 0) })?;
    let mut comp = libc::n_completion::default();
    let got = cvt(unsafe { libc::n_cq_wait(cq.as_raw_handle(), &mut comp, 1, 1, until) })?;
    if got == 0 {
        return Err(error_code(libc::N_ERR_TIMEOUT));
    }
    Ok(comp)
}

/// 同期的に `n_io_call` を実行し、完了の `(result as u64, info)` を返す。
pub fn io_call(op: u64, handle: libc::n_handle, args: [u64; 4]) -> io::Result<(u64, u64)> {
    let sqe = libc::n_io_sqe { op, handle, key: 0, flags: 0, args };
    let mut info = 0u64;
    let res = cvt(unsafe { libc::n_io_call(&sqe, &mut info) })?;
    Ok((res, info))
}

/// バイトのパス。
pub fn path_from_bytes(bytes: Vec<u8>) -> PathBuf {
    // SAFETY: Nocturne のパスは UTF-8 バイト列で OsStr とそのまま行き来できる。
    PathBuf::from(unsafe { OsString::from_encoded_bytes_unchecked(bytes) })
}

// ==== 起動フレーム（`Command::spawn` で起動された子プロセスと共有するスキーマ） ====

/// std の `Command::spawn` が子プロセスへ渡す起動 NFrame のスキーマ。
pub const STD_LAUNCH_SCHEMA: libc::n_schema =
    libc::n_schema { lo: 0x7374645f6c61756e, hi: 0x63685f76315f6e6f };

/// `STD_LAUNCH_SCHEMA` の固定本体。
#[repr(C)]
#[derive(Copy, Clone, Default)]
pub struct StdLaunchPayload {
    /// NUL 区切りの引数バイト列。
    pub args: libc::n_frame_slice,
    /// NUL 区切りの `"名前=値"` 環境変数バイト列。
    pub env: libc::n_frame_slice,
    /// 初期作業ディレクトリーの完全パス（UTF-8）。空なら `program` のパス。
    pub cwd: libc::n_frame_slice,
    /// 1-based の添付ハンドル番号（0 は無し）。
    pub stdin_idx: u64,
    pub stdout_idx: u64,
    pub stderr_idx: u64,
    /// `[u64; 2]` の並び：`(子の番号, 1-based 添付ハンドル番号)`。
    pub passed: libc::n_frame_slice,
}

/// `user/runtime/include/nocturne/core/command.h` の起動・出力・完了スキーマ。
pub const N_COMMAND_START_SCHEMA: libc::n_schema =
    libc::n_schema { lo: 0x5a7e_3c91_d42b_8103, hi: 0x9c41_f20e_67a8_3d51 };
pub const N_COMMAND_TEXT_SCHEMA: libc::n_schema =
    libc::n_schema { lo: 0x6b8f_4da2_e53c_9214, hi: 0xad52_031f_78b9_4e62 };
pub const N_COMMAND_DONE_SCHEMA: libc::n_schema =
    libc::n_schema { lo: 0xd2f6_b419_5ca3_098b, hi: 0x14c9_7a86_ef20_b5d9 };

pub const N_COMMAND_TEXT_ERROR: u64 = 1 << 0;
pub const N_COMMAND_TEXT_NO_NEWLINE: u64 = 1 << 4;

const N_COMMAND_ARG_NUMBER: u64 = 2;
const N_COMMAND_ARG_FLAG: u64 = 5;

#[repr(C)]
#[derive(Copy, Clone)]
struct CommandArg {
    kind: u64,
    name: libc::n_frame_slice,
    text: libc::n_frame_slice,
    number: i64,
    handle: u64,
    flags: u64,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct CommandStart {
    flags: u64,
    args: libc::n_frame_slice,
    cwd: u64,
    cwd_path: libc::n_frame_slice,
    out: u64,
    r#in: u64,
    ctrl: u64,
    volume: u64,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct CommandDone {
    status: i64,
}

pub struct StartupInfo {
    pub args: Vec<Vec<u8>>,
    pub env: Vec<(Vec<u8>, Vec<u8>)>,
    pub initial_cwd: Option<Vec<u8>>,
    pub stdin: Option<libc::n_handle>,
    pub stdout: Option<libc::n_handle>,
    pub stderr: Option<libc::n_handle>,
    pub command_out: Option<libc::n_handle>,
}

/// `N_COMMAND_START_SCHEMA` 起動時の出力チャンネルへ終了コード `N_COMMAND_DONE_SCHEMA` を送る。
pub fn send_command_done(code: i64) {
    let Some(ch) = startup_info().command_out else { return };
    #[repr(C)]
    struct DoneFrame {
        head: libc::n_frame,
        body: CommandDone,
    }
    let frame = DoneFrame {
        head: unsafe { libc::n_frame_head(N_COMMAND_DONE_SCHEMA, size_of::<CommandDone>() as u64, 0) },
        body: CommandDone { status: code },
    };
    let _ = unsafe { libc::n_channel_send(ch, &raw const frame.head, size_of::<DoneFrame>() as u64) };
}

fn split_nul_items(data: &[u8]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut start = 0usize;
    while start < data.len() {
        let end = data[start..].iter().position(|&b| b == 0).map_or(data.len(), |p| start + p);
        out.push(data[start..end].to_vec());
        start = end + 1;
    }
    out
}

fn parse_env_items(data: &[u8]) -> Vec<(Vec<u8>, Vec<u8>)> {
    let mut out = Vec::new();
    for item in split_nul_items(data) {
        if item.is_empty() {
            continue;
        }
        if let Some(pos) = item[1..].iter().position(|&b| b == b'=').map(|p| p + 1) {
            out.push((item[..pos].to_vec(), item[pos + 1..].to_vec()));
        }
    }
    out
}

fn attached_handle(start: &libc::n_startup_frame, one_based: u64) -> Option<libc::n_handle> {
    if one_based == 0 || start.handles.is_null() {
        return None;
    }
    let idx = (one_based - 1) as usize;
    if idx >= start.handle_count as usize {
        return None;
    }
    // SAFETY: idx < start.handle_count を確認済み。
    let h = unsafe { *start.handles.add(idx) };
    if h > 0 { Some(h) } else { None }
}

fn parse_startup_info() -> StartupInfo {
    let start = startup();
    let exe = handle_path(start.program).unwrap_or_default();
    let mut info = StartupInfo {
        args: Vec::new(),
        env: Vec::new(),
        initial_cwd: None,
        stdin: None,
        stdout: None,
        stderr: None,
        command_out: None,
    };

    if !start.frame.is_null() && unsafe { libc::n_frame_fits(start.frame, start.frame_bytes) } {
        let frame = start.frame;
        if unsafe { libc::n_frame_is(frame, STD_LAUNCH_SCHEMA) }
            && unsafe { (*frame).payload_bytes } >= size_of::<StdLaunchPayload>() as u64
        {
            let p = unsafe { &*libc::n_frame_payload(frame).cast::<StdLaunchPayload>() };
            if let Ok(raw_args) = frame_slice_bytes(frame, p.args) {
                info.args = split_nul_items(&raw_args);
            }
            if let Ok(raw_env) = frame_slice_bytes(frame, p.env) {
                info.env = parse_env_items(&raw_env);
            }
            if let Ok(cwd) = frame_slice_bytes(frame, p.cwd) {
                if !cwd.is_empty() {
                    info.initial_cwd = Some(cwd);
                }
            }
            info.stdin = attached_handle(start, p.stdin_idx);
            info.stdout = attached_handle(start, p.stdout_idx);
            info.stderr = attached_handle(start, p.stderr_idx);
        } else if unsafe { libc::n_frame_is(frame, N_COMMAND_START_SCHEMA) }
            && unsafe { (*frame).payload_bytes } >= size_of::<CommandStart>() as u64
        {
            if !exe.is_empty() {
                info.args.push(exe.clone());
            }
            let cs = unsafe { &*libc::n_frame_payload(frame).cast::<CommandStart>() };
            if let Ok(cwd) = frame_slice_bytes(frame, cs.cwd_path) {
                if !cwd.is_empty() {
                    info.initial_cwd = Some(cwd);
                }
            }
            if info.initial_cwd.is_none() {
                if let Some(h) = attached_handle(start, cs.cwd) {
                    if let Ok(p) = handle_path(h) {
                        if !p.is_empty() {
                            info.initial_cwd = Some(p);
                        }
                    }
                }
            }
            info.command_out = attached_handle(start, cs.out);
            let arr = unsafe {
                libc::n_frame_array(frame, cs.args, size_of::<CommandArg>() as u64)
            };
            if !arr.is_null() && cs.args.count > 0 {
                let items = unsafe {
                    crate::slice::from_raw_parts(arr.cast::<CommandArg>(), cs.args.count as usize)
                };
                for item in items {
                    if item.kind == N_COMMAND_ARG_FLAG {
                        if let Ok(name) = frame_slice_bytes(frame, item.name) {
                            if !name.is_empty() {
                                info.args.push(name);
                            }
                        }
                        if let Ok(val) = frame_slice_bytes(frame, item.text) {
                            if !val.is_empty() {
                                info.args.push(val);
                            }
                        }
                    } else if item.kind == N_COMMAND_ARG_NUMBER {
                        info.args.push(crate::format!("{}", item.number).into_bytes());
                    } else if let Ok(text) = frame_slice_bytes(frame, item.text) {
                        if !text.is_empty() {
                            info.args.push(text);
                        } else if let Some(h) = attached_handle(start, item.handle) {
                            if let Ok(p) = handle_path(h) {
                                if !p.is_empty() {
                                    info.args.push(p);
                                }
                            }
                        }
                    }
                }
            }
        } else if unsafe { libc::n_frame_is(frame, libc::N_PROGRAM_ACTION_SCHEMA) }
            && unsafe { (*frame).payload_bytes } >= size_of::<libc::n_program_action>() as u64
        {
            if !exe.is_empty() {
                info.args.push(exe.clone());
            }
            let p = unsafe { &*libc::n_frame_payload(frame).cast::<libc::n_program_action>() };
            if let Ok(action) = frame_slice_bytes(frame, p.action) {
                if !action.is_empty() {
                    info.args.push(action);
                }
            }
        } else if unsafe { libc::n_frame_is(frame, libc::N_PROGRAM_OPEN_SCHEMA) }
            && unsafe { (*frame).payload_bytes } >= size_of::<libc::n_program_open_items>() as u64
        {
            if !exe.is_empty() {
                info.args.push(exe.clone());
            }
            let p = unsafe { &*libc::n_frame_payload(frame).cast::<libc::n_program_open_items>() };
            let ptr = unsafe {
                libc::n_frame_array(frame, p.items, size_of::<libc::n_program_item>() as u64)
            };
            if !ptr.is_null() && p.items.count > 0 {
                let items = unsafe {
                    crate::slice::from_raw_parts(
                        ptr.cast::<libc::n_program_item>(),
                        p.items.count as usize,
                    )
                };
                for item in items {
                    if let Ok(path) = frame_slice_bytes(frame, item.path) {
                        if !path.is_empty() {
                            info.args.push(path);
                            continue;
                        }
                    }
                    if let Some(h) = attached_handle(start, item.handle) {
                        if let Ok(path) = handle_path(h) {
                            if !path.is_empty() {
                                info.args.push(path);
                                continue;
                            }
                        }
                    }
                    if let Ok(addr) = frame_slice_bytes(frame, item.address) {
                        if !addr.is_empty() {
                            info.args.push(addr);
                        }
                    }
                }
            }
        }
    }

    if info.args.is_empty() && !exe.is_empty() {
        info.args.push(exe);
    }
    info
}

pub fn startup_info() -> &'static StartupInfo {
    static INFO: OnceLock<StartupInfo> = OnceLock::new();
    INFO.get_or_init(parse_startup_info)
}

/// 起動したプログラムのノードの表示パス。
pub fn program_path() -> io::Result<Vec<u8>> {
    handle_path(startup().program)
}

// ==== パス正規化・作業ディレクトリー・型付きノード解決 ====

struct CwdState {
    path: Vec<u8>,
    /// `chdir` で開いたノードハンドル。初期状態（`startup().program`）では `None`。
    handle: Option<OwnedHandle>,
}

static CWD: Mutex<Option<CwdState>> = Mutex::new(None);

fn init_cwd() -> CwdState {
    if let Some(ref initial) = startup_info().initial_cwd {
        if let Ok(full) = normalize_path_bytes(initial, b"C:\\") {
            if let Ok(h) = open_store_with_cwd(None, &full, libc::N_STORE_ACCESS_READ, 0, None) {
                return CwdState { path: full, handle: Some(h) };
            }
            return CwdState { path: full, handle: None };
        }
    }
    let path = program_path().unwrap_or_else(|_| b"C:\\".to_vec());
    CwdState { path, handle: None }
}

/// 現在の作業ディレクトリーの完全パス。
pub fn cwd_bytes() -> io::Result<Vec<u8>> {
    let mut guard = CWD.lock().unwrap_or_else(|e| e.into_inner());
    let state = guard.get_or_insert_with(init_cwd);
    Ok(state.path.clone())
}

/// 作業ディレクトリーを変更する。ノードが開けることと、ファイルでないことを確かめる。
pub fn set_cwd(p: &Path) -> io::Result<()> {
    let full = complete_path(p)?;
    let handle = open_store(&full, libc::N_STORE_ACCESS_READ, 0, None)?;
    let ty = handle_type_name(handle.as_raw_handle())?;
    if ty == c_bytes(libc::N_TYPE_FILE) {
        return Err(error_code(libc::N_ERR_WRONG_TYPE));
    }
    let canonical = handle_path(handle.as_raw_handle()).unwrap_or(full);
    let mut guard = CWD.lock().unwrap_or_else(|e| e.into_inner());
    *guard = Some(CwdState { path: canonical, handle: Some(handle) });
    Ok(())
}

/// ドライブ接頭辞 `X:` の有無を調べる。
fn split_drive(bytes: &[u8]) -> Option<(u8, &[u8])> {
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        Some((bytes[0].to_ascii_uppercase(), &bytes[2..]))
    } else {
        None
    }
}

#[inline]
fn is_sep(b: u8) -> bool {
    b == b'\\' || b == b'/'
}

/// `input` を `base`（`X:\...`）の上で字句正規化し、完全パス `X:\a\b` にする。
pub fn normalize_path_bytes(input: &[u8], base: &[u8]) -> io::Result<Vec<u8>> {
    if input.is_empty() || input.contains(&0) {
        return Err(error_code(libc::N_ERR_INVALID));
    }
    let (base_drive, base_rest) = split_drive(base).unwrap_or((b'C', b"\\"));
    let (drive, rooted, tail) = match split_drive(input) {
        Some((d, rest)) => {
            if let Some(&first) = rest.first() {
                if is_sep(first) {
                    (d, true, &rest[1..])
                } else {
                    // `C:foo` は同じドライブの作業ディレクトリーからの相対パス
                    (d, false, rest)
                }
            } else {
                // `C:` はそのドライブの作業ディレクトリー（異なるドライブなら根）
                (d, d != base_drive, b"".as_slice())
            }
        }
        None => {
            if let Some(&first) = input.first() {
                if is_sep(first) {
                    (base_drive, true, &input[1..])
                } else {
                    (base_drive, false, input)
                }
            } else {
                (base_drive, false, b"".as_slice())
            }
        }
    };

    let mut comps: Vec<&[u8]> = Vec::new();
    if !rooted && drive == base_drive {
        for part in base_rest.split(|&b| is_sep(b)) {
            if !part.is_empty() && part != b"." {
                if part == b".." {
                    comps.pop();
                } else {
                    comps.push(part);
                }
            }
        }
    }
    for part in tail.split(|&b| is_sep(b)) {
        if part.is_empty() || part == b"." {
            continue;
        }
        if part == b".." {
            comps.pop();
        } else {
            comps.push(part);
        }
    }

    let mut out = Vec::with_capacity(3 + comps.iter().map(|c| c.len() + 1).sum::<usize>());
    out.push(drive);
    out.push(b':');
    out.push(b'\\');
    for (i, c) in comps.iter().enumerate() {
        if i > 0 {
            out.push(b'\\');
        }
        out.extend_from_slice(c);
    }
    Ok(out)
}

/// `path` を完全パス（`X:\...`）へ正規化する。
pub fn complete_path(path: &Path) -> io::Result<Vec<u8>> {
    let base = cwd_bytes()?;
    normalize_path_bytes(path.as_os_str().as_encoded_bytes(), &base)
}

/// `path` を完全な形にして `f` を呼ぶ。
pub fn with_complete_path<T>(path: &Path, f: &dyn Fn(&[u8]) -> io::Result<T>) -> io::Result<T> {
    let full = complete_path(path)?;
    f(&full)
}

/// 名前を大小畳み込みで比較する（UTF-8 の文字単位、ASCII・Unicode の簡易畳み込み）。
fn same_component(a: &[u8], b: &[u8]) -> bool {
    if a == b {
        return true;
    }
    if let (Ok(sa), Ok(sb)) = (crate::str::from_utf8(a), crate::str::from_utf8(b)) {
        let mut ia = sa.chars().flat_map(|c| c.to_lowercase());
        let mut ib = sb.chars().flat_map(|c| c.to_lowercase());
        loop {
            match (ia.next(), ib.next()) {
                (None, None) => return true,
                (Some(ca), Some(cb)) if ca == cb => continue,
                _ => return false,
            }
        }
    }
    a.eq_ignore_ascii_case(b)
}

/// 正規化済みのノードパス `base_path` が完全パス `full` の接頭辞なら、そこからの相対パスを返す。
fn relative_below<'a>(base_path: &[u8], full: &'a [u8]) -> Option<&'a [u8]> {
    let (bd, brest) = split_drive(base_path)?;
    let (fd, frest) = split_drive(full)?;
    if bd != fd {
        return None;
    }
    let brest = brest.strip_prefix(b"\\").unwrap_or(brest);
    let frest = frest.strip_prefix(b"\\").unwrap_or(frest);
    if brest.is_empty() {
        return Some(frest);
    }
    let mut bi = 0usize;
    let mut fi = 0usize;
    loop {
        let b_end = brest[bi..].iter().position(|&b| b == b'\\').map_or(brest.len(), |p| bi + p);
        let f_end = frest[fi..].iter().position(|&b| b == b'\\').map_or(frest.len(), |p| fi + p);
        if !same_component(&brest[bi..b_end], &frest[fi..f_end]) {
            return None;
        }
        if b_end == brest.len() {
            return if f_end == frest.len() {
                Some(b"")
            } else {
                Some(&frest[f_end + 1..])
            };
        }
        if f_end == frest.len() {
            return None;
        }
        bi = b_end + 1;
        fi = f_end + 1;
    }
}

/// 完全パス `full` に最長一致する保持ノードハンドルと相対パスを探す。
fn resolve_base(
    cwd_handle: Option<libc::n_handle>,
    full: &[u8],
) -> io::Result<(libc::n_handle, Vec<u8>)> {
    let start = startup();
    let mut candidates: Vec<libc::n_handle> = Vec::with_capacity(4 + start.handle_count as usize);
    if let Some(h) = cwd_handle {
        if h > 0 {
            candidates.push(h);
        }
    }
    if start.program > 0 {
        candidates.push(start.program);
    }
    if start.system > 0 {
        candidates.push(start.system);
    }
    if !start.handles.is_null() {
        for i in 0..start.handle_count as usize {
            let h = unsafe { *start.handles.add(i) };
            if h > 0 {
                candidates.push(h);
            }
        }
    }

    let mut best: Option<(usize, libc::n_handle, Vec<u8>)> = None;
    for h in candidates {
        let Ok(p) = handle_path(h) else { continue };
        if p.is_empty() {
            continue;
        }
        if let Some(rel) = relative_below(&p, full) {
            let score = p.len();
            if best.as_ref().is_none_or(|&(b, _, _)| score > b) {
                best = Some((score, h, rel.to_vec()));
            }
        }
    }
    match best {
        Some((_, h, rel)) => Ok((h, rel)),
        None => Err(error_code(libc::N_ERR_NOT_FOUND)),
    }
}

/// `base` から相対パス `rel` を開く（`rel` が空なら `base` を複製する）。
pub fn open_store_at(
    base: libc::n_handle,
    rel: &[u8],
    access: u64,
    flags: u64,
    create_type: Option<&[u8]>,
) -> io::Result<OwnedHandle> {
    if rel.is_empty() {
        if flags & libc::N_STORE_OPEN_NEW != 0 {
            return Err(error_code(libc::N_ERR_EXISTS));
        }
        let mut dup: libc::n_handle = 0;
        cvt(unsafe { libc::n_handle_duplicate(base, access, &mut dup) })?;
        return Ok(unsafe { OwnedHandle::from_raw_handle(dup) });
    }
    let mut out: libc::n_handle = 0;
    if flags == 0 && create_type.is_none() {
        cvt(unsafe { libc::n_handle_open(base, n_text(rel), access, ptr::null(), &mut out) })?;
        return Ok(unsafe { OwnedHandle::from_raw_handle(out) });
    }
    let ty = create_type.unwrap_or(b"");
    let head_len = size_of::<libc::n_frame>();
    let fixed_len = size_of::<libc::n_store_open>();
    let payload_len = align_up_8(fixed_len + ty.len());
    let total_len = head_len + payload_len;
    let mut words = vec![0u64; total_len / size_of::<u64>()];
    let raw = words.as_mut_ptr().cast::<u8>();
    unsafe {
        ptr::write(
            raw.cast::<libc::n_frame>(),
            libc::n_frame_head(libc::N_STORE_OPEN_SCHEMA, payload_len as u64, 0),
        );
        ptr::write(
            raw.add(head_len).cast::<libc::n_store_open>(),
            libc::n_store_open {
                flags,
                type_: libc::n_frame_slice {
                    at: if ty.is_empty() { 0 } else { (head_len + fixed_len) as u64 },
                    count: ty.len() as u64,
                },
                lifetime: 0,
                id: 0,
            },
        );
        if !ty.is_empty() {
            ptr::copy_nonoverlapping(ty.as_ptr(), raw.add(head_len + fixed_len), ty.len());
        }
    }
    let frames = libc::n_frames {
        params: raw.cast::<libc::n_frame>(),
        params_bytes: total_len as u64,
        answer: ptr::null_mut(),
        answer_bytes: 0,
    };
    cvt(unsafe { libc::n_handle_open(base, n_text(rel), access, &frames, &mut out) })?;
    Ok(unsafe { OwnedHandle::from_raw_handle(out) })
}

fn open_store_with_cwd(
    cwd_handle: Option<libc::n_handle>,
    full: &[u8],
    access: u64,
    flags: u64,
    create_type: Option<&[u8]>,
) -> io::Result<OwnedHandle> {
    let (base, rel) = resolve_base(cwd_handle, full)?;
    open_store_at(base, &rel, access, flags, create_type)
}

/// 完全パス `full` のノードまたはファイルを開く。
pub fn open_store(
    full: &[u8],
    access: u64,
    flags: u64,
    create_type: Option<&[u8]>,
) -> io::Result<OwnedHandle> {
    // ロックを保持したまま open しないよう、cwd ハンドルがあれば一旦複製して使う。
    let held: Option<OwnedHandle> = {
        let mut guard = CWD.lock().unwrap_or_else(|e| e.into_inner());
        let state = guard.get_or_insert_with(init_cwd);
        state.handle.as_ref().and_then(|h| {
            let mut dup: libc::n_handle = 0;
            if unsafe { libc::n_handle_duplicate(h.as_raw_handle(), 0, &mut dup) } >= 0 && dup > 0 {
                Some(unsafe { OwnedHandle::from_raw_handle(dup) })
            } else {
                None
            }
        })
    };
    open_store_with_cwd(held.as_ref().map(|h| h.as_raw_handle()), full, access, flags, create_type)
}

/// 完全パス `full` を `(親ノードのハンドル, 子の名前)` へ解決する。
pub fn resolve_parent(full: &[u8], write: bool) -> io::Result<(OwnedHandle, Vec<u8>)> {
    let (drive, rest) = split_drive(full).ok_or_else(|| error_code(libc::N_ERR_INVALID))?;
    let rest = rest.strip_prefix(b"\\").unwrap_or(rest);
    if rest.is_empty() {
        return Err(error_code(libc::N_ERR_INVALID));
    }
    let (parent_full, leaf) = match rest.iter().rposition(|&b| b == b'\\') {
        Some(pos) => {
            let mut p = Vec::with_capacity(3 + pos);
            p.push(drive);
            p.push(b':');
            p.push(b'\\');
            p.extend_from_slice(&rest[..pos]);
            (p, rest[pos + 1..].to_vec())
        }
        None => (vec![drive, b':', b'\\'], rest.to_vec()),
    };
    if leaf.is_empty() {
        return Err(error_code(libc::N_ERR_INVALID));
    }
    let access = if write {
        libc::N_STORE_ACCESS_READ | libc::N_STORE_ACCESS_WRITE
    } else {
        libc::N_STORE_ACCESS_READ
    };
    let parent = open_store(&parent_full, access, 0, None)?;
    Ok((parent, leaf))
}
