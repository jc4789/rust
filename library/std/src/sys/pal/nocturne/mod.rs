//! Nocturne OS の土台。
//!
//! Nocturne は自前のネイティブ ABI を持つ OS で、UNIX でも POSIX でもない。std は中核のライブラリー
//! `core.NLIB`（型付きノード・ハンドル・`NFrame`・チャンネル・`completion_queue`・プロセス・スレッド・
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
use crate::sync::{Arc, Mutex, OnceLock};
use crate::time::Duration;

pub mod stream;

// SAFETY: must be called only once during runtime initialization.
// NOTE: this is not guaranteed to run, for example when Rust code is called externally.
pub unsafe fn init(_argc: isize, _argv: *const *const u8, _sigpipe: u8) {
    // core.NLIB の n_process_start が主スレッドの TLS、構築子、起動フレームを入口の前に整える。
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

/// 形 `schema` のフレーム（`bytes` バイト）の中身の先頭の構造体。書いた側の構造体に無い欄は 0。
pub fn frame_record<T: Copy + Default>(
    frame: *const libc::n_frame,
    bytes: u64,
    schema: libc::n_schema,
) -> io::Result<T> {
    let mut out = T::default();
    let r = unsafe {
        libc::n_frame_read(frame, bytes, schema, (&raw mut out).cast(), size_of::<T>() as u64)
    };
    if r < 0 { Err(error_code(libc::N_ERR_CORRUPT)) } else { Ok(out) }
}

/// ハンドルへの問いの答えの、中身の先頭の構造体。答えた側の構造体に無い欄は 0。
pub fn query_record<T: Copy + Default>(
    handle: libc::n_handle,
    name: &[u8],
    schema: libc::n_schema,
) -> io::Result<T> {
    let mut out = T::default();
    cvt(unsafe {
        libc::n_handle_query_read(
            handle,
            n_text(name),
            schema,
            (&raw mut out).cast(),
            size_of::<T>() as u64,
        )
    })?;
    Ok(out)
}

/// ハンドルへの問いの答えのフレーム。落とす時に塊を返す。
pub struct Answer(*mut libc::n_frame);

impl Answer {
    pub fn frame(&self) -> *const libc::n_frame {
        self.0
    }
}

impl Drop for Answer {
    fn drop(&mut self) {
        unsafe { libc::n_free(self.0.cast()) };
    }
}

/// ハンドルへの問いの答えのフレームと、その中身の先頭の構造体。
pub fn query_frame<T: Copy + Default>(
    handle: libc::n_handle,
    name: &[u8],
    schema: libc::n_schema,
) -> io::Result<(Answer, T)> {
    let mut frame: *mut libc::n_frame = ptr::null_mut();
    let mut bytes = 0u64;
    cvt(unsafe { libc::n_handle_query_all(handle, n_text(name), &mut frame, &mut bytes) })?;
    let answer = Answer(frame);
    let record = frame_record(frame, bytes, schema)?;
    Ok((answer, record))
}

/// `n_frame_fits` に合うフレームの `n_frame_slice`（要素 1 byte）のバイト列を写す。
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
    let (answer, ty) = handle_type(handle)?;
    frame_slice_bytes(answer.frame(), ty.name)
}

/// ハンドルの権利：型の権利と、共通の権利（`N_ACCESS_*`）。
pub fn handle_access(handle: libc::n_handle) -> io::Result<u64> {
    Ok(handle_type(handle)?.1.access)
}

fn handle_type(handle: libc::n_handle) -> io::Result<(Answer, libc::n_type_answer)> {
    if handle <= 0 {
        return Err(error_code(libc::N_ERR_NO_HANDLE));
    }
    query_frame(handle, c_bytes(libc::N_QUERY_TYPE), libc::N_TYPE_SCHEMA)
}

/// 同じオブジェクトを指す、同じ権利のハンドル。
pub fn duplicate(handle: libc::n_handle) -> io::Result<OwnedHandle> {
    duplicate_with(handle, handle_access(handle)?)
}

/// 同じオブジェクトを指す、権利が `access` のハンドル。
pub fn duplicate_with(handle: libc::n_handle, access: u64) -> io::Result<OwnedHandle> {
    let mut out: libc::n_handle = 0;
    cvt(unsafe { libc::n_handle_duplicate(handle, access, &mut out) })?;
    // SAFETY: n_handle_duplicate が開いたハンドルで、ほかに持ち主は無い。
    Ok(unsafe { OwnedHandle::from_raw_handle(out) })
}

/// ストアのノード・ファイルの表示パス。名前の無いファイルと、ドライブ文字の無いボリュームの物は空。
pub fn handle_path(handle: libc::n_handle) -> io::Result<Vec<u8>> {
    if handle <= 0 {
        return Err(error_code(libc::N_ERR_NO_HANDLE));
    }
    let (answer, place) = query_frame::<libc::n_store_path>(
        handle,
        c_bytes(libc::N_STORE_QUERY_PATH),
        libc::N_STORE_PATH_SCHEMA,
    )?;
    let path = frame_slice_bytes(answer.frame(), place.path)?;
    if path.is_empty() && handle_type_name(handle)? != c_bytes(libc::N_TYPE_FILE) {
        return volume_root_path(handle);
    }
    Ok(path)
}

/// ボリュームの根のパス：そのボリュームのドライブ文字と `:\`。根は名前を持たないので、問い `"path"` の答えは空。
fn volume_root_path(root: libc::n_handle) -> io::Result<Vec<u8>> {
    let (answer, volume) = query_frame::<libc::n_store_volume>(
        root,
        c_bytes(libc::N_STORE_QUERY_VOLUME),
        libc::N_STORE_VOLUME_SCHEMA,
    )?;
    let mut path = frame_slice_bytes(answer.frame(), volume.letter)?;
    if !path.is_empty() {
        path.extend_from_slice(b":\\");
    }
    Ok(path)
}

/// `completion_queue` を作る。
pub fn create_cq() -> io::Result<OwnedHandle> {
    let mut cq: libc::n_handle = 0;
    cvt(unsafe { libc::n_cq_create(startup().job, 0, &mut cq) })?;
    // SAFETY: n_cq_create が開いたハンドル。
    Ok(unsafe { OwnedHandle::from_raw_handle(cq) })
}

/// 型の操作 `op` を引数の構造体 `args` で行い、終わるまで待つ。`(操作の答え, info)` を返す。
pub fn call_wait<T>(op: u64, handle: libc::n_handle, mut args: T) -> (libc::n_result, u64) {
    let mut info = 0u64;
    let bytes = size_of::<T>() as u64;
    let r = unsafe { libc::n_handle_call_wait(handle, op, (&raw mut args).cast(), bytes, &mut info) };
    (r, info)
}

/// ファイルの `offset` から `buf` へ読み、読んだ数を返す（終わりでは 0）。
pub fn store_read(handle: libc::n_handle, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
    let args = libc::n_store_read { offset, buffer: buf.as_mut_ptr().cast(), bytes: buf.len() as u64 };
    Ok(cvt(call_wait(libc::N_STORE_READ, handle, args).0)? as usize)
}

/// ファイルの `offset` へ `buf` を書き、書いた数を返す。
pub fn store_write(handle: libc::n_handle, offset: u64, buf: &[u8]) -> io::Result<usize> {
    let args = libc::n_store_write { offset, data: buf.as_ptr().cast(), bytes: buf.len() as u64 };
    Ok(cvt(call_wait(libc::N_STORE_WRITE, handle, args).0)? as usize)
}

/// ファイルの終わりへ `buf` の全部を足し、足した位置を返す。
pub fn store_append(handle: libc::n_handle, buf: &[u8]) -> io::Result<u64> {
    cvt(unsafe { libc::n_file_append(handle, buf.as_ptr().cast(), buf.len() as u64) })
}

/// バイトのパス。
pub fn path_from_bytes(bytes: Vec<u8>) -> PathBuf {
    // SAFETY: Nocturne のパスは UTF-8 バイト列で OsStr とそのまま行き来できる。
    PathBuf::from(unsafe { OsString::from_encoded_bytes_unchecked(bytes) })
}

// ==== 起動のフレーム ====

/// このプロセスが起動の時に受けた物。ハンドルは 0 なら「無い」。
pub struct StartupInfo {
    /// 引数。先頭は、このプログラムのファイル。
    pub args: Vec<Vec<u8>>,
    /// 環境変数。起こしたのが Rust のプロセスの時だけある（`Extra`）。
    pub env: Vec<(Vec<u8>, Vec<u8>)>,
    /// 作業ディレクトリーのパスとノード。
    pub cwd: Option<(Vec<u8>, libc::n_handle)>,
    /// コマンドの入力のチャンネル。
    pub input: libc::n_handle,
    /// コマンドの出力のチャンネル：標準出力と標準エラーの両方。
    pub output: libc::n_handle,
    /// ボリュームの根。
    pub volume: libc::n_handle,
    /// `CommandExt::pass_handle` で渡された `(番号, ハンドル)`。
    pub passed: Vec<(u32, libc::n_handle)>,
}

/// Rust のプロセスが起こす時に、コマンドの起動のフレーム（`N_COMMAND_START_SCHEMA`）の中身の最後に置く続き：環境変数と、番号で
/// 渡すハンドル。フレームのどのフィールドも指さない部分なので、Rust でないプログラムは読まない。
#[repr(C)]
#[derive(Copy, Clone)]
pub struct Extra {
    /// 0 の byte で終わる `名前=値` の並び。
    pub environment: libc::n_frame_slice,
    /// `[u64; 2]` の並び：`(番号, 1 から数えた添付の番号)`。
    pub passed: libc::n_frame_slice,
    pub mark: [u64; 2],
}

pub const EXTRA_MARK: [u64; 2] = [0x7374_645f_6c61_756e, 0x6368_5f76_325f_6e6f];

/// `frame`（`n_frame_fits` に合うこと）の中身の最後の `Extra`。
fn frame_extra(frame: *const libc::n_frame) -> Option<Extra> {
    let payload = unsafe { (*frame).payload_bytes } as usize;
    if payload < size_of::<libc::n_command_start>() + size_of::<Extra>() {
        return None;
    }
    // SAFETY: 中身の payload byte の全部がフレームの中にあり、その最後の size_of::<Extra>() を読む。
    let extra = unsafe {
        let last = libc::n_frame_payload(frame).cast::<u8>().add(payload - size_of::<Extra>());
        last.cast::<Extra>().read_unaligned()
    };
    (extra.mark == EXTRA_MARK).then_some(extra)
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

/// 起動のフレームに添付されたハンドルの全部。
pub fn attached_handles() -> &'static [libc::n_handle] {
    let start = startup();
    if start.handles.is_null() {
        return &[];
    }
    // SAFETY: core.NLIB は handle_count 件の並びを、プロセスの終わりまで変えずに置く。
    unsafe { crate::slice::from_raw_parts(start.handles, start.handle_count as usize) }
}

/// 1 から数えた番号 `number` の添付のハンドル。0 と、範囲の外は 0。
fn attached(number: u64) -> libc::n_handle {
    let index = (number as usize).wrapping_sub(1);
    attached_handles().get(index).copied().unwrap_or(0)
}

/// コマンドの型付きの引数を、文字の引数に並べる。ファイルとノードは、表示のパス。
fn command_args(frame: *const libc::n_frame, list: libc::n_frame_slice, args: &mut Vec<Vec<u8>>) {
    let items = unsafe {
        libc::n_frame_array(frame, list, size_of::<libc::n_command_arg>() as u64)
    };
    if items.is_null() {
        return;
    }
    // SAFETY: n_frame_array は、count 件がフレームの中にあることを確かめる。
    let items = unsafe {
        crate::slice::from_raw_parts(items.cast::<libc::n_command_arg>(), list.count as usize)
    };
    for item in items {
        let name = frame_slice_bytes(frame, item.name).unwrap_or_default();
        let text = frame_slice_bytes(frame, item.text).unwrap_or_default();
        if !name.is_empty() {
            args.push(name);
        }
        if !text.is_empty() || item.kind == libc::N_COMMAND_ARG_TEXT {
            args.push(text);
        } else if item.kind == libc::N_COMMAND_ARG_NUMBER {
            args.push(crate::format!("{}", item.number).into_bytes());
        } else if let Ok(path) = handle_path(attached(item.handle)) {
            args.push(path);
        }
    }
}

fn parse_startup_info() -> StartupInfo {
    let start = startup();
    let mut info = StartupInfo {
        args: vec![program_file_path().unwrap_or_default()],
        env: Vec::new(),
        cwd: None,
        input: 0,
        output: 0,
        volume: 0,
        passed: Vec::new(),
    };
    let (frame, bytes) = (start.frame, start.frame_bytes);
    if frame.is_null() || !unsafe { libc::n_frame_fits(frame, bytes) } {
        return info;
    }
    if let Ok(command) =
        frame_record::<libc::n_command_start>(frame, bytes, libc::N_COMMAND_START_SCHEMA)
    {
        command_args(frame, command.args, &mut info.args);
        let folder = attached(command.cwd);
        let path = frame_slice_bytes(frame, command.cwd_path).unwrap_or_default();
        let path = if path.is_empty() { handle_path(folder).unwrap_or_default() } else { path };
        info.cwd = (!path.is_empty()).then_some((path, folder));
        info.input = attached(command.in_);
        info.output = attached(command.out);
        info.volume = attached(command.volume);
        if let Some(extra) = frame_extra(frame) {
            info.env = parse_env_items(&frame_slice_bytes(frame, extra.environment).unwrap_or_default());
            let pairs = unsafe {
                libc::n_frame_array(frame, extra.passed, size_of::<[u64; 2]>() as u64)
            };
            if !pairs.is_null() {
                // SAFETY: n_frame_array は、count 件がフレームの中にあることを確かめる。
                let pairs = unsafe {
                    crate::slice::from_raw_parts(pairs.cast::<[u64; 2]>(), extra.passed.count as usize)
                };
                info.passed = pairs.iter().map(|&[number, at]| (number as u32, attached(at))).collect();
            }
        }
    } else if let Ok(p) =
        frame_record::<libc::n_program_action>(frame, bytes, libc::N_PROGRAM_ACTION_SCHEMA)
    {
        if let Ok(action) = frame_slice_bytes(frame, p.action) {
            if !action.is_empty() {
                info.args.push(action);
            }
        }
    } else if let Ok(p) =
        frame_record::<libc::n_program_open_items>(frame, bytes, libc::N_PROGRAM_OPEN_SCHEMA)
    {
        for i in 0..p.items.count {
            let mut item = libc::n_program_item::default();
            let bytes = size_of::<libc::n_program_item>() as u64;
            if !unsafe { libc::n_frame_item(frame, p.items, i, (&raw mut item).cast(), bytes) } {
                break;
            }
            let shown = [
                frame_slice_bytes(frame, item.path).unwrap_or_default(),
                handle_path(attached(item.handle)).unwrap_or_default(),
                frame_slice_bytes(frame, item.address).unwrap_or_default(),
            ];
            info.args.extend(shown.into_iter().find(|text| !text.is_empty()));
        }
    }
    info
}

pub fn startup_info() -> &'static StartupInfo {
    static INFO: OnceLock<StartupInfo> = OnceLock::new();
    INFO.get_or_init(parse_startup_info)
}

/// 起動の時に番号 `number` で渡されたハンドル。
pub fn passed_handle(number: u32) -> Option<libc::n_handle> {
    startup_info().passed.iter().find(|&&(n, handle)| n == number && handle > 0).map(|&(_, handle)| handle)
}

/// 走らせているプログラムのファイルのパス：プログラムのノードと、その中の、このコードを写したファイル。
pub fn program_file_path() -> io::Result<Vec<u8>> {
    let code = program_file_path as fn() -> io::Result<Vec<u8>>;
    let name = program_file(code as usize as u64)?;
    let mut path = program_path()?;
    if !path.ends_with(b"\\") {
        path.push(b'\\');
    }
    path.extend_from_slice(&name);
    Ok(path)
}

/// 起動したプログラムのノードの表示パス。
pub fn program_path() -> io::Result<Vec<u8>> {
    handle_path(startup().program)
}

/// 起動したプログラムのノードが直に持つファイルのうち、番地 `address` のコードを写した物の名前。
fn program_file(address: u64) -> io::Result<Vec<u8>> {
    let image = image_at(address)?;
    let program = startup().program;
    let (_, node) = query_frame::<libc::n_store_info>(
        program,
        c_bytes(libc::N_STORE_QUERY_INFO),
        libc::N_STORE_INFO_SCHEMA,
    )?;
    if node.volume_id != image.volume_id {
        return Err(error_code(libc::N_ERR_NOT_FOUND));
    }
    let mut entries: *mut libc::n_store_entry = ptr::null_mut();
    let count = cvt(unsafe {
        libc::n_store_children(program, size_of::<libc::n_store_entry>() as u64, &mut entries)
    })? as usize;
    // SAFETY: n_store_children は count 件の並びを書く。0 件なら読まない。
    let found = (0..count)
        .map(|i| unsafe { &*entries.add(i) })
        .find(|entry| entry.node_id == image.node_id)
        .map(|entry| unsafe {
            crate::slice::from_raw_parts(entry.name.utf8_ptr, entry.name.byte_len as usize).to_vec()
        });
    // SAFETY: entries は n_store_children が n_alloc で取った塊か NULL。
    unsafe { libc::n_free(entries.cast()) };
    found.ok_or_else(|| error_code(libc::N_ERR_NOT_FOUND))
}

/// このプロセスに写したイメージのうち、番地 `address` を含む物。
fn image_at(address: u64) -> io::Result<libc::n_process_image> {
    let mut frame: *mut libc::n_frame = ptr::null_mut();
    let mut bytes = 0u64;
    cvt(unsafe {
        libc::n_handle_query_all(
            startup().process,
            n_text(c_bytes(libc::N_PROCESS_QUERY_IMAGES)),
            &mut frame,
            &mut bytes,
        )
    })?;
    let answer = Answer(frame);
    if !unsafe { libc::n_frame_is(answer.frame(), libc::N_PROCESS_IMAGES_SCHEMA) } {
        return Err(error_code(libc::N_ERR_CORRUPT));
    }
    // SAFETY: 中身は struct n_process_image の並びで、n_handle_query_all が形を確かめた。
    let images = unsafe {
        crate::slice::from_raw_parts(
            libc::n_frame_payload(answer.frame()).cast::<libc::n_process_image>(),
            (*answer.frame()).payload_bytes as usize / size_of::<libc::n_process_image>(),
        )
    };
    images
        .iter()
        .find(|image| address >= image.base && address - image.base < image.span)
        .copied()
        .ok_or_else(|| error_code(libc::N_ERR_NOT_FOUND))
}

// ==== パス正規化・作業ディレクトリー・型付きノード解決 ====

/// パスを開く元になるハンドル。
struct Base {
    handle: libc::n_handle,
    path: Vec<u8>,
    access: u64,
    /// このプロセスが開いた物なら、その持ち主。
    _owned: Option<OwnedHandle>,
}

/// 起動の時に受けたノードとファイル。
fn given_bases() -> &'static [Base] {
    static BASES: OnceLock<Vec<Base>> = OnceLock::new();
    BASES.get_or_init(|| {
        let start = startup();
        [start.program, start.system]
            .iter()
            .chain(attached_handles())
            .filter_map(|&handle| {
                let path = handle_path(handle).ok().filter(|path| !path.is_empty())?;
                Some(Base { handle, path, access: handle_access(handle).ok()?, _owned: None })
            })
            .collect()
    })
}

/// 起動の時に借りたノードとファイルのうち、子のプロセスに貸せる物。
pub fn lendable_nodes() -> impl Iterator<Item = libc::n_handle> {
    let start = startup();
    given_bases()
        .iter()
        .filter(|base| base.access & libc::N_ACCESS_TRANSFER != 0)
        .map(|base| base.handle)
        .filter(|&handle| handle != start.program && handle != start.system)
}

/// 起動の時に渡されたノードのうち、今の利用者のノード。
pub fn user_node() -> Option<libc::n_handle> {
    let mut accounts: *mut libc::n_account = ptr::null_mut();
    let this_user = n_text(c_bytes(libc::N_ACCOUNTS_QUERY_SELF));
    let bytes = size_of::<libc::n_account>() as u64;
    if unsafe { libc::n_accounts_query(0, this_user, bytes, &mut accounts) } < 1 {
        return None;
    }
    // SAFETY: n_accounts_query は、返した件数の並びを n_alloc の塊に書く。
    let user = unsafe { *accounts };
    unsafe { libc::n_free(accounts.cast()) };
    attached_handles().iter().copied().find(|&handle| {
        query_record::<libc::n_store_info>(handle, c_bytes(libc::N_STORE_QUERY_INFO), libc::N_STORE_INFO_SCHEMA)
            .is_ok_and(|node| (node.volume_id, node.node_id) == (user.volume_id, user.node_id))
    })
}

/// 作業ディレクトリー。
static CWD: Mutex<Option<Arc<Base>>> = Mutex::new(None);

/// 起動の時の作業ディレクトリー。渡されなければ、プログラムのノード。
fn first_cwd() -> Base {
    let start = startup();
    let program = program_path().unwrap_or_default();
    let given = startup_info().cwd.as_ref();
    let path = given
        .and_then(|(path, _)| normalize_path_bytes(path, &program).ok())
        .unwrap_or(program);
    let handle = given.map_or(start.program, |&(_, folder)| folder);
    Base { handle, path, access: handle_access(handle).unwrap_or(0), _owned: None }
}

fn cwd() -> Arc<Base> {
    let mut guard = CWD.lock().unwrap_or_else(|e| e.into_inner());
    guard.get_or_insert_with(|| Arc::new(first_cwd())).clone()
}

/// 現在の作業ディレクトリーの完全パス。
pub fn cwd_bytes() -> io::Result<Vec<u8>> {
    let path = cwd().path.clone();
    if path.is_empty() { Err(error_code(libc::N_ERR_NOT_FOUND)) } else { Ok(path) }
}

/// 作業ディレクトリーを変更する。ノードが開けることと、ファイルでないことを確かめる。
pub fn set_cwd(p: &Path) -> io::Result<()> {
    let full = complete_path(p)?;
    let folder = open_folder(&full)?;
    let handle = folder.as_raw_handle();
    if handle_type_name(handle)? == c_bytes(libc::N_TYPE_FILE) {
        return Err(error_code(libc::N_ERR_WRONG_TYPE));
    }
    let path = handle_path(handle).ok().filter(|path| !path.is_empty()).unwrap_or(full);
    let base = Base { handle, path, access: handle_access(handle)?, _owned: Some(folder) };
    *CWD.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(base));
    Ok(())
}

/// 完全パス `full` のノードを、書けるなら書けるように開く。
pub fn open_folder(full: &[u8]) -> io::Result<OwnedHandle> {
    open_store(full, libc::N_STORE_ACCESS_READ | libc::N_STORE_ACCESS_WRITE, 0, None)
        .or_else(|_| open_store(full, libc::N_STORE_ACCESS_READ, 0, None))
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

/// `input` を `base`（`X:\...`）の上で字句正規化し、完全パス `X:\a\b` にする。`base` が空なら、`input` はドライブ文字を持つこと。
pub fn normalize_path_bytes(input: &[u8], base: &[u8]) -> io::Result<Vec<u8>> {
    if input.is_empty() || input.contains(&0) {
        return Err(error_code(libc::N_ERR_INVALID));
    }
    let own = split_drive(input);
    let (base_drive, base_rest) = split_drive(base)
        .or(own.map(|(drive, _)| (drive, b"\\".as_slice())))
        .ok_or_else(|| error_code(libc::N_ERR_NOT_FOUND))?;
    let (drive, rooted, tail) = match own {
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
    normalize_path_bytes(path.as_os_str().as_encoded_bytes(), &cwd().path)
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

/// `base` から相対パス `rel` を開く（`rel` が空なら `base` を複製する）。開いたハンドルは、`base` の共通の権利も持つ。
fn open_store_at(
    base: &Base,
    rel: &[u8],
    access: u64,
    flags: u64,
    create_type: Option<&[u8]>,
) -> io::Result<OwnedHandle> {
    if rel.is_empty() {
        if flags & libc::N_STORE_OPEN_NEW != 0 {
            return Err(error_code(libc::N_ERR_EXISTS));
        }
        return duplicate_with(base.handle, access | base.access & libc::N_ACCESS_COMMON);
    }
    let mut out: libc::n_handle = 0;
    let ty = n_text(create_type.unwrap_or(b""));
    cvt(unsafe { libc::n_path_open(base.handle, n_text(rel), access, flags, ty, &mut out) })?;
    // SAFETY: n_path_open が開いたハンドルで、ほかに持ち主は無い。
    Ok(unsafe { OwnedHandle::from_raw_handle(out) })
}

/// 完全パス `full` のノードまたはファイルを、持っているハンドルから開く。元にするのは、権利 `access` を持ち、パスが一番長く
/// 一致する物。その先がほかのプログラムのノードで断られたら、次の物。
pub fn open_store(
    full: &[u8],
    access: u64,
    flags: u64,
    create_type: Option<&[u8]>,
) -> io::Result<OwnedHandle> {
    let cwd = cwd();
    let mut bases: Vec<(bool, usize, &Base, &[u8])> = crate::iter::once(&*cwd)
        .chain(given_bases())
        .filter_map(|base| {
            let rel = relative_below(&base.path, full)?;
            Some((access & !base.access == 0, base.path.len(), base, rel))
        })
        .collect();
    bases.sort_by_key(|&(able, length, ..)| crate::cmp::Reverse((able, length)));
    let mut refused = None;
    for (_, _, base, rel) in bases {
        match open_store_at(base, rel, access, flags, create_type) {
            Err(e) if e.raw_os_error() == Some(libc::N_ERR_DENIED as i32) => {
                refused.get_or_insert(e);
            }
            result => return result,
        }
    }
    Err(refused.unwrap_or_else(|| error_code(libc::N_ERR_NOT_FOUND)))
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
