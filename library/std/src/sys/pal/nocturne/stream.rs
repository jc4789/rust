//! 一つのハンドルの上のバイトの流れ：標準の入出力、名の無い管、子のプロセスとのチャンネル。
//!
//! ハンドルの型（問い `"type"`）で読み書きを分ける：
//! - ファイル（`"file"`）：位置はこちらが持つ。追記のファイルへは `N_STORE_APPEND` で原子的に末尾へ書く。
//! - チャンネル（`"channel"`）：OS のコマンドと同じ、`N_COMMAND_TEXT_SCHEMA` のメッセージ。一回の書き込みが一つのメッセージで、
//!   標準エラーの文字はフラグ `N_COMMAND_TEXT_ERROR` を持つ。読む時は、コマンドが送るほかの形（誤り、表）も文字にする。
//! - 出力のチャンネルが無いプロセス：標準出力と標準エラーは、OS の `"systemlog"` へ `n_log` で書く。

use crate::io;
use crate::mem::size_of;
use crate::os::nocturne::io::{BorrowedHandle, IntoRawHandle, OwnedHandle, RawHandle};
use crate::ptr;
use crate::sync::Mutex;
use crate::sync::atomic::{AtomicU8, Ordering};
use crate::sys::pal::{
    align_up_8, c_bytes, cvt, error, error_code, failed_with, frame_record, frame_slice_bytes,
    handle_type_name, n_text, startup_info, store_append, store_read, store_write,
};

/// 一回の送信の大きさの上限。
const SEND_MAX: usize = 1 << 20;

/// プロセスの標準の流れの一つ。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Standard {
    Input,
    Output,
    Log,
}

/// 起動した者が渡さなかった標準の流れのハンドル（開いたハンドルは正なので無効で、0 でもない）。
pub const ABSENT: RawHandle = -1;

const KIND_UNSEEN: u8 = 0;
const KIND_FILE: u8 = 1;
const KIND_CHANNEL: u8 = 2;
const KIND_MISSING: u8 = 3;

impl Standard {
    /// その流れのハンドル。渡されなかった流れは [`ABSENT`]。標準出力と標準エラーは、一つのチャンネル。
    pub fn raw(self) -> RawHandle {
        let info = startup_info();
        let handle = match self {
            Standard::Input => info.input,
            Standard::Output | Standard::Log => info.output,
        };
        if handle > 0 { handle } else { ABSENT }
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
    /// 読む流れ：受けたメッセージの、まだ渡していない残り。標準出力と標準エラー：まだ送っていない、文字の途中。
    carry: Vec<u8>,
    carry_at: usize,
    /// 相手が終わりを知らせた。
    ended: bool,
}

/// 受けたメッセージ一つ。
pub struct Message {
    pub bytes: Vec<u8>,
    /// 標準エラーの文字か。
    pub log: bool,
    /// 相手のコマンドが終わった。
    pub end: bool,
}

impl Stream {
    /// 標準の流れ（閉じない）。
    pub const fn stdio(which: Standard) -> Stream {
        Stream::new(Source::Standard(which), false, !matches!(which, Standard::Input))
    }

    const fn new(source: Source, owned: bool, append: bool) -> Stream {
        Stream {
            source,
            owned,
            append,
            kind: AtomicU8::new(KIND_UNSEEN),
            state: Mutex::new(State { pos: 0, carry: Vec::new(), carry_at: 0, ended: false }),
        }
    }

    /// 持っているハンドルの流れ。
    pub fn owned(handle: OwnedHandle) -> Stream {
        Stream::new(Source::Handle(handle.into_raw_handle()), true, false)
    }

    pub fn raw(&self) -> RawHandle {
        match self.source {
            Source::Handle(h) => h,
            Source::Standard(which) => which.raw(),
        }
    }

    fn kind(&self) -> u8 {
        let k = self.kind.load(Ordering::Relaxed);
        if k != KIND_UNSEEN {
            return k;
        }
        let k = match handle_type_name(self.raw()) {
            Ok(ty) if ty.as_slice() == c_bytes(libc::N_TYPE_FILE) => KIND_FILE,
            Ok(_) => KIND_CHANNEL,
            Err(_) => KIND_MISSING,
        };
        self.kind.store(k, Ordering::Relaxed);
        k
    }

    fn lock(&self) -> crate::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 次のメッセージを受ける。待たないなら、無い時は `N_ERR_NOT_READY`。相手が閉じて残りも無ければ `None`。
    pub fn receive(&self, wait: bool) -> io::Result<Option<Message>> {
        let mut frame: *mut libc::n_frame = ptr::null_mut();
        let mut capacity: u64 = 0;
        let r = unsafe {
            libc::n_channel_take(self.raw(), wait, ptr::null_mut(), &mut frame, &mut capacity)
        };
        let message = if r >= 0 { Ok(Some(read_message(frame, r as u64))) } else { Err(error(r)) };
        if !frame.is_null() {
            unsafe {
                if r >= 0 {
                    libc::n_frame_close(frame, r as u64);
                }
                libc::n_free(frame.cast());
            }
        }
        if failed_with(r, libc::N_ERR_CLOSED) { Ok(None) } else { message }
    }

    /// 読む流れの次の部分を `st.carry` に置く。終わりなら false。
    fn fill(&self, st: &mut State, wait: bool) -> io::Result<bool> {
        while st.carry_at == st.carry.len() {
            if st.ended {
                return Ok(false);
            }
            match self.receive(wait)? {
                Some(message) => {
                    st.carry = message.bytes;
                    st.carry_at = 0;
                    st.ended = message.end;
                }
                None => st.ended = true,
            }
        }
        Ok(true)
    }

    pub fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let mut st = self.lock();
        match self.kind() {
            KIND_FILE => {
                let n = store_read(self.raw(), st.pos, buf)?;
                st.pos += n as u64;
                Ok(n)
            }
            KIND_MISSING => Ok(0),
            _ => {
                if !self.fill(&mut st, true)? {
                    return Ok(0);
                }
                let n = buf.len().min(st.carry.len() - st.carry_at);
                buf[..n].copy_from_slice(&st.carry[st.carry_at..st.carry_at + n]);
                st.carry_at += n;
                Ok(n)
            }
        }
    }

    /// 終わりまで読む。
    pub fn read_to_end(&self, buf: &mut Vec<u8>) -> io::Result<usize> {
        let start = buf.len();
        if self.kind() == KIND_CHANNEL {
            let mut st = self.lock();
            while self.fill(&mut st, true)? {
                buf.extend_from_slice(&st.carry[st.carry_at..]);
                st.carry_at = st.carry.len();
            }
            return Ok(buf.len() - start);
        }
        let mut chunk = [0u8; 8192];
        loop {
            let n = self.read(&mut chunk)?;
            if n == 0 {
                return Ok(buf.len() - start);
            }
            buf.extend_from_slice(&chunk[..n]);
        }
    }

    /// 今届いているメッセージを全部 `buf` に足し、待たずに戻る。終わりなら false。
    pub fn read_available(&self, buf: &mut Vec<u8>) -> io::Result<bool> {
        let mut st = self.lock();
        loop {
            match self.fill(&mut st, false) {
                Ok(true) => {
                    buf.extend_from_slice(&st.carry[st.carry_at..]);
                    st.carry_at = st.carry.len();
                }
                Ok(false) => return Ok(false),
                Err(e) if e.raw_os_error() == Some(libc::N_ERR_NOT_READY as i32) => return Ok(true),
                Err(e) => return Err(e),
            }
        }
    }

    pub fn write(&self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let mut st = self.lock();
        match (self.kind(), &self.source) {
            (KIND_FILE, _) if self.append => {
                st.pos = store_append(self.raw(), buf)? + buf.len() as u64;
                Ok(buf.len())
            }
            (KIND_FILE, _) => {
                let n = store_write(self.raw(), st.pos, buf)?;
                st.pos += n as u64;
                Ok(n)
            }
            (_, Source::Standard(Standard::Input)) => Err(error_code(libc::N_ERR_DENIED)),
            (KIND_MISSING, Source::Handle(_)) => Err(error_code(libc::N_ERR_NO_HANDLE)),
            (_, Source::Handle(handle)) => {
                let piece = &buf[..buf.len().min(SEND_MAX)];
                send_text(*handle, 0, piece)?;
                Ok(piece.len())
            }
            // 一つのメッセージは、文字の途中で切れない。
            (_, Source::Standard(which)) => {
                let piece = &buf[..buf.len().min(SEND_MAX)];
                st.carry.extend_from_slice(piece);
                let whole = whole_characters(&st.carry);
                self.send_standard(*which, &st.carry[..whole])?;
                st.carry.drain(..whole);
                Ok(piece.len())
            }
        }
    }

    /// まだ送っていない、文字の途中も送る。
    pub fn flush(&self) -> io::Result<()> {
        if let Source::Standard(which @ (Standard::Output | Standard::Log)) = self.source {
            let rest = crate::mem::take(&mut self.lock().carry);
            self.send_standard(which, &rest)?;
        }
        Ok(())
    }

    fn send_standard(&self, which: Standard, bytes: &[u8]) -> io::Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        if self.kind() == KIND_MISSING {
            return cvt(unsafe { libc::n_log(n_text(bytes)) }).map(|_| ());
        }
        let flags = if which == Standard::Log { libc::N_COMMAND_TEXT_ERROR } else { 0 };
        send_text(self.raw(), flags, bytes)
    }

    pub fn as_handle(&self) -> BorrowedHandle<'_> {
        // SAFETY: 持つハンドルは self の間、標準の入出力はプロセスの寿命の間ある（ABSENT は 0 でない）。
        unsafe { BorrowedHandle::borrow_raw(self.raw()) }
    }
}

/// `bytes` の終わりで切れている文字の、手前までの長さ。
fn whole_characters(bytes: &[u8]) -> usize {
    for back in 1..=bytes.len().min(3) {
        let at = bytes.len() - back;
        let need = match bytes[at] {
            0x80..=0xBF => continue,
            0xC2..=0xDF => 2,
            0xE0..=0xEF => 3,
            0xF0..=0xF4 => 4,
            _ => 1,
        };
        return if need > back { at } else { bytes.len() };
    }
    bytes.len()
}

/// チャンネルへ、改行を足さない文字のメッセージを送る。相手が受けられるようになるまで待つ。
fn send_text(channel: RawHandle, flags: u64, bytes: &[u8]) -> io::Result<()> {
    let head = size_of::<libc::n_frame>();
    let fixed = size_of::<libc::n_command_text>();
    let payload = align_up_8(fixed + bytes.len());
    let mut words = vec![0u64; (head + payload) / size_of::<u64>()];
    let frame = words.as_mut_ptr().cast::<u8>();
    // SAFETY: words は head + payload byte で、8 byte の境から始まる。
    unsafe {
        frame.cast::<libc::n_frame>().write(libc::n_frame_head(
            libc::N_COMMAND_TEXT_SCHEMA,
            fixed as u64,
            payload as u64,
            0,
        ));
        frame.add(head).cast::<libc::n_command_text>().write(libc::n_command_text {
            flags: flags | libc::N_COMMAND_TEXT_NO_NEWLINE,
            text: libc::n_frame_slice { at: (head + fixed) as u64, count: bytes.len() as u64 },
        });
        ptr::copy_nonoverlapping(bytes.as_ptr(), frame.add(head + fixed), bytes.len());
    }
    let total = (head + payload) as u64;
    cvt(unsafe { libc::n_channel_send_wait(channel, frame.cast(), total, libc::N_CLOCK_NEVER) })
        .map(|_| ())
}

/// 受けたメッセージを文字にする。知らない形のメッセージは、空の文字。
fn read_message(frame: *const libc::n_frame, bytes: u64) -> Message {
    let mut out = Message { bytes: Vec::new(), log: false, end: false };
    if !unsafe { libc::n_frame_fits(frame, bytes) } {
        return out;
    }
    let text_of = |slice| frame_slice_bytes(frame, slice).unwrap_or_default();
    if let Ok(text) = frame_record::<libc::n_command_text>(frame, bytes, libc::N_COMMAND_TEXT_SCHEMA)
    {
        out.bytes = text_of(text.text);
        out.log = text.flags & libc::N_COMMAND_TEXT_ERROR != 0;
        if text.flags & libc::N_COMMAND_TEXT_NO_NEWLINE == 0 {
            out.bytes.push(b'\n');
        }
    } else if let Ok(error) =
        frame_record::<libc::n_command_error>(frame, bytes, libc::N_COMMAND_ERROR_SCHEMA)
    {
        out.bytes = text_of(error.message);
        out.bytes.push(b'\n');
        out.log = true;
    } else if let Ok(table) =
        frame_record::<libc::n_command_table>(frame, bytes, libc::N_COMMAND_TABLE_SCHEMA)
    {
        let columns = table.columns.count;
        for index in 0..table.cells.count {
            let mut cell = libc::n_command_cell::default();
            let bytes = size_of::<libc::n_command_cell>() as u64;
            if !unsafe { libc::n_frame_item(frame, table.cells, index, (&raw mut cell).cast(), bytes) } {
                break;
            }
            out.bytes.extend_from_slice(&text_of(cell.text));
            out.bytes.push(if (index + 1).is_multiple_of(columns.max(1)) { b'\n' } else { b'\t' });
        }
    } else {
        out.end = unsafe { libc::n_frame_is(frame, libc::N_COMMAND_DONE_SCHEMA) };
    }
    out
}

impl Drop for Stream {
    fn drop(&mut self) {
        if self.owned {
            unsafe { libc::n_handle_close(self.raw()) };
        }
    }
}

impl crate::fmt::Debug for Stream {
    fn fmt(&self, f: &mut crate::fmt::Formatter<'_>) -> crate::fmt::Result {
        f.debug_struct("Stream").field("handle", &self.raw()).finish()
    }
}
