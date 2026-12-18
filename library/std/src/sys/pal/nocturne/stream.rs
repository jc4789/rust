//! 一つのハンドルの上のバイトの流れ：標準の入出力、名の無い管、子のプロセスとのチャンネル。
//!
//! ハンドルの型（問い `"type"`）で読み書きを分ける（docs/nocturne-native-abi.md §3、§4）：
//! - ファイル（`"file"`）：位置はこちらが持つ。追記のファイルへは `N_STORE_APPEND` で原子的に末尾へ書く。
//! - チャンネル（`"channel"`）：一回の送信が `STD_STREAM_BYTES_SCHEMA` の `NFrame` 一つ。受信は
//!   `n_channel_take` で受け、読み出しバッファに入りきらなかった残りは次の読みに回す。相手が閉じて残りも
//!   無ければ終わり（0）。添え物のハンドルは閉じる。
//! - 起動フレームに標準出力・標準エラーのハンドルが無い時は、OS の `"systemlog"` へ `n_log` で書く。

use crate::io;
use crate::mem::size_of;
use crate::os::nocturne::io::{BorrowedHandle, IntoRawHandle, OwnedHandle, RawHandle};
use crate::ptr;
use crate::sync::Mutex;
use crate::sync::atomic::{AtomicU8, Ordering};
use crate::sys::pal::{
    align_up_8, c_bytes, cvt, error_code, failed_with, handle_type_name, io_call, n_text,
    startup_info, wait_handle,
};

/// 一回の送信の大きさの上限。
const SEND_MAX: usize = 1 << 20;

/// チャンネル上のバイト列フレームのスキーマ。
const STD_STREAM_BYTES_SCHEMA: libc::n_schema =
    libc::n_schema { lo: 0x7374645f73747265, hi: 0x616d5f6279746573 };

#[repr(C)]
struct StreamBytesHeader {
    len: u64,
}

/// アプリの標準の流れの一つ。
#[derive(Clone, Copy, Debug)]
pub enum Standard {
    Input,
    Output,
    Log,
}

/// 起動元が渡さなかった標準の流れの番号（開いたハンドルは正なので -1 は無効、かつ 0 ではない）。
pub const ABSENT: RawHandle = -1;

const KIND_UNSEEN: u8 = 0;
const KIND_FILE: u8 = 1;
const KIND_CHANNEL: u8 = 2;
const KIND_MISSING: u8 = 3;

impl Standard {
    /// その流れのハンドル。渡されなかった流れは [`ABSENT`]。
    pub fn raw(self) -> RawHandle {
        let info = startup_info();
        let h = match self {
            Standard::Input => info.stdin,
            Standard::Output => info.stdout,
            Standard::Log => info.stderr,
        };
        h.unwrap_or(ABSENT)
    }
}

enum Source {
    Handle(RawHandle),
    Standard(Standard),
}

pub struct Stream {
    source: Source,
    /// 落とす時に閉じるか（標準の入出力は閉じない）。
    owned: bool,
    /// ファイルへ書く時に末尾へ足すか。
    append: bool,
    /// `KIND_*` のどれか。
    kind: AtomicU8,
    state: Mutex<State>,
}

struct State {
    /// ファイルの中の位置。
    pos: u64,
    /// 読む側の場所に入らなかったメッセージの残り。
    carry: Vec<u8>,
    carry_at: usize,
}

impl Stream {
    /// 標準の流れ（閉じない）。出力と記録のファイルへは末尾に足す。
    pub const fn stdio(which: Standard) -> Stream {
        Stream::new(Source::Standard(which), false, !matches!(which, Standard::Input))
    }

    const fn new(source: Source, owned: bool, append: bool) -> Stream {
        Stream {
            source,
            owned,
            append,
            kind: AtomicU8::new(KIND_UNSEEN),
            state: Mutex::new(State { pos: 0, carry: Vec::new(), carry_at: 0 }),
        }
    }

    /// 持っているハンドルの流れ。
    pub fn owned(handle: OwnedHandle) -> Stream {
        Stream::new(Source::Handle(handle.into_raw_handle()), true, false)
    }

    fn handle(&self) -> RawHandle {
        match self.source {
            Source::Handle(h) => h,
            Source::Standard(which) => which.raw(),
        }
    }

    pub fn raw(&self) -> RawHandle {
        self.handle()
    }

    fn kind(&self) -> u8 {
        let k = self.kind.load(Ordering::Relaxed);
        if k != KIND_UNSEEN {
            return k;
        }
        let h = self.handle();
        let k = if h <= 0 {
            KIND_MISSING
        } else {
            match handle_type_name(h) {
                Ok(ref ty) if ty.as_slice() == c_bytes(libc::N_TYPE_FILE) => KIND_FILE,
                Ok(ref ty) if ty.as_slice() == c_bytes(libc::N_TYPE_CHANNEL) => KIND_CHANNEL,
                Ok(_) => KIND_CHANNEL,
                Err(_) => KIND_MISSING,
            }
        };
        self.kind.store(k, Ordering::Relaxed);
        k
    }

    fn lock(&self) -> crate::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 次のメッセージを丸ごと受ける。待たないなら無い時は `N_ERR_NOT_READY`、閉じて残りも無ければ `Ok(None)`。
    fn receive_whole(&self, wait: bool) -> io::Result<Option<Vec<u8>>> {
        let h = self.handle();
        let mut buf: *mut libc::n_frame = ptr::null_mut();
        let mut cap: u64 = 0;
        let r = unsafe { libc::n_channel_take(h, wait, ptr::null_mut(), &mut buf, &mut cap) };
        if failed_with(r, libc::N_ERR_CLOSED) {
            if !buf.is_null() {
                unsafe { libc::n_free(buf.cast()) };
            }
            return Ok(None);
        }
        if r < 0 {
            if !buf.is_null() {
                unsafe { libc::n_free(buf.cast()) };
            }
            return Err(crate::sys::pal::error(r));
        }
        let bytes = r as u64;
        let out = if !buf.is_null() && unsafe { libc::n_frame_fits(buf, bytes) } {
            let payload = unsafe { libc::n_frame_payload(buf).cast::<u8>() };
            let payload_len = unsafe { (*buf).payload_bytes } as usize;
            if unsafe { libc::n_frame_is(buf, STD_STREAM_BYTES_SCHEMA) }
                && payload_len >= size_of::<StreamBytesHeader>()
            {
                let hdr = unsafe { &*payload.cast::<StreamBytesHeader>() };
                let avail = payload_len - size_of::<StreamBytesHeader>();
                let len = (hdr.len as usize).min(avail);
                let data = unsafe {
                    crate::slice::from_raw_parts(payload.add(size_of::<StreamBytesHeader>()), len)
                };
                data.to_vec()
            } else {
                let data = unsafe { crate::slice::from_raw_parts(payload, payload_len) };
                data.to_vec()
            }
        } else {
            Vec::new()
        };
        if !buf.is_null() {
            unsafe {
                libc::n_frame_close(buf, bytes);
                libc::n_free(buf.cast());
            }
        }
        Ok(Some(out))
    }

    pub fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let mut st = self.lock();
        match self.kind() {
            KIND_FILE => {
                let (n, _) = io_call(
                    libc::N_STORE_READ,
                    self.handle(),
                    [st.pos, buf.as_mut_ptr().addr() as u64, buf.len() as u64, 0],
                )?;
                st.pos += n;
                Ok(n as usize)
            }
            KIND_MISSING => Ok(0),
            _ => {
                if st.carry_at < st.carry.len() {
                    return Ok(take_carry(&mut st, buf));
                }
                loop {
                    let Some(msg) = self.receive_whole(true)? else {
                        return Ok(0);
                    };
                    if msg.is_empty() {
                        continue;
                    }
                    if msg.len() <= buf.len() {
                        buf[..msg.len()].copy_from_slice(&msg);
                        return Ok(msg.len());
                    }
                    st.carry = msg;
                    st.carry_at = 0;
                    return Ok(take_carry(&mut st, buf));
                }
            }
        }
    }

    /// 終わりまで読む。
    pub fn read_to_end(&self, buf: &mut Vec<u8>) -> io::Result<usize> {
        let start = buf.len();
        match self.kind() {
            KIND_FILE | KIND_MISSING => {
                let mut chunk = [0u8; 8192];
                loop {
                    let n = self.read(&mut chunk)?;
                    if n == 0 {
                        return Ok(buf.len() - start);
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
            }
            _ => {
                let mut st = self.lock();
                buf.extend_from_slice(&st.carry[st.carry_at..]);
                st.carry.clear();
                st.carry_at = 0;
                while let Some(message) = self.receive_whole(true)? {
                    buf.extend_from_slice(&message);
                }
                Ok(buf.len() - start)
            }
        }
    }

    /// 今届いているメッセージを全部 `buf` に足し、待たずに戻る。相手が閉じて残りも無ければ false。
    pub fn read_available(&self, buf: &mut Vec<u8>) -> io::Result<bool> {
        let mut st = self.lock();
        buf.extend_from_slice(&st.carry[st.carry_at..]);
        st.carry.clear();
        st.carry_at = 0;
        loop {
            match self.receive_whole(false) {
                Ok(Some(message)) => buf.extend_from_slice(&message),
                Ok(None) => return Ok(false),
                Err(e) if e.raw_os_error() == Some(libc::N_ERR_NOT_READY as i32) => return Ok(true),
                Err(e) => return Err(e),
            }
        }
    }

    pub fn write(&self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        match self.kind() {
            KIND_FILE => {
                let mut st = self.lock();
                if self.append {
                    let (written_at, _) = io_call(
                        libc::N_STORE_APPEND,
                        self.handle(),
                        [buf.as_ptr().addr() as u64, buf.len() as u64, 0, 0],
                    )?;
                    st.pos = written_at + buf.len() as u64;
                    Ok(buf.len())
                } else {
                    let (n, _) = io_call(
                        libc::N_STORE_WRITE,
                        self.handle(),
                        [st.pos, buf.as_ptr().addr() as u64, buf.len() as u64, 0],
                    )?;
                    st.pos += n;
                    Ok(n as usize)
                }
            }
            KIND_MISSING => match self.source {
                Source::Standard(which @ (Standard::Output | Standard::Log)) => {
                    if let Some(ch) = startup_info().command_out {
                        let piece = &buf[..buf.len().min(SEND_MAX)];
                        #[repr(C)]
                        struct CommandText {
                            flags: u64,
                            text: libc::n_frame_slice,
                        }
                        let head_len = size_of::<libc::n_frame>();
                        let fixed_len = size_of::<CommandText>();
                        let payload_len = align_up_8(fixed_len + piece.len());
                        let total_len = head_len + payload_len;
                        let mut words = vec![0u64; total_len / size_of::<u64>()];
                        let raw = words.as_mut_ptr().cast::<u8>();
                        let flags = crate::sys::pal::N_COMMAND_TEXT_NO_NEWLINE
                            | if matches!(which, Standard::Log) {
                                crate::sys::pal::N_COMMAND_TEXT_ERROR
                            } else {
                                0
                            };
                        unsafe {
                            ptr::write(
                                raw.cast::<libc::n_frame>(),
                                libc::n_frame_head(
                                    crate::sys::pal::N_COMMAND_TEXT_SCHEMA,
                                    payload_len as u64,
                                    0,
                                ),
                            );
                            ptr::write(
                                raw.add(head_len).cast::<CommandText>(),
                                CommandText {
                                    flags,
                                    text: libc::n_frame_slice {
                                        at: (head_len + fixed_len) as u64,
                                        count: piece.len() as u64,
                                    },
                                },
                            );
                            ptr::copy_nonoverlapping(
                                piece.as_ptr(),
                                raw.add(head_len + fixed_len),
                                piece.len(),
                            );
                        }
                        loop {
                            let r = unsafe {
                                libc::n_channel_send(ch, raw.cast::<libc::n_frame>(), total_len as u64)
                            };
                            if failed_with(r, libc::N_ERR_NO_MEMORY) {
                                wait_handle(
                                    ch,
                                    libc::N_CHANNEL_SENDABLE | libc::N_EVENT_CLOSED,
                                    libc::N_CLOCK_NEVER,
                                )?;
                                continue;
                            }
                            cvt(r)?;
                            return Ok(piece.len());
                        }
                    }
                    // 標準出力・エラーにハンドルが無い時は OS の systemlog へ書く。
                    let _ = unsafe { libc::n_log(n_text(buf)) };
                    Ok(buf.len())
                }
                _ => Err(error_code(libc::N_ERR_NO_HANDLE)),
            },
            _ => {
                let piece = &buf[..buf.len().min(SEND_MAX)];
                let head_len = size_of::<libc::n_frame>();
                let hdr_len = size_of::<StreamBytesHeader>();
                let payload_len = align_up_8(hdr_len + piece.len());
                let total_len = head_len + payload_len;
                let mut words = vec![0u64; total_len / size_of::<u64>()];
                let raw = words.as_mut_ptr().cast::<u8>();
                unsafe {
                    ptr::write(
                        raw.cast::<libc::n_frame>(),
                        libc::n_frame_head(STD_STREAM_BYTES_SCHEMA, payload_len as u64, 0),
                    );
                    ptr::write(
                        raw.add(head_len).cast::<StreamBytesHeader>(),
                        StreamBytesHeader { len: piece.len() as u64 },
                    );
                    ptr::copy_nonoverlapping(piece.as_ptr(), raw.add(head_len + hdr_len), piece.len());
                }
                let h = self.handle();
                loop {
                    let r = unsafe { libc::n_channel_send(h, raw.cast::<libc::n_frame>(), total_len as u64) };
                    if failed_with(r, libc::N_ERR_NO_MEMORY) {
                        wait_handle(
                            h,
                            libc::N_CHANNEL_SENDABLE | libc::N_EVENT_CLOSED,
                            libc::N_CLOCK_NEVER,
                        )?;
                        continue;
                    }
                    cvt(r)?;
                    return Ok(piece.len());
                }
            }
        }
    }
}

fn take_carry(st: &mut State, buf: &mut [u8]) -> usize {
    let n = buf.len().min(st.carry.len() - st.carry_at);
    buf[..n].copy_from_slice(&st.carry[st.carry_at..st.carry_at + n]);
    st.carry_at += n;
    if st.carry_at == st.carry.len() {
        st.carry.clear();
        st.carry_at = 0;
    }
    n
}

impl Stream {
    pub fn as_handle(&self) -> BorrowedHandle<'_> {
        // SAFETY: 持つハンドルは self の間、標準の入出力はプロセスの寿命の間ある（ABSENT = -1 は 0 でない）。
        unsafe { BorrowedHandle::borrow_raw(self.handle()) }
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        if self.owned {
            let h = self.handle();
            if h > 0 {
                unsafe { libc::n_handle_close(h) };
            }
        }
    }
}

impl crate::fmt::Debug for Stream {
    fn fmt(&self, f: &mut crate::fmt::Formatter<'_>) -> crate::fmt::Result {
        f.debug_struct("Stream").field("handle", &self.handle()).finish()
    }
}
