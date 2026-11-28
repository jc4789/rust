//! 一つのハンドルの上のバイトの流れ：標準の入出力、名の無い管、子のアプリとの channel。
//!
//! 標準の入出力は、起動元が名付けた入力・出力・記録の流れ（`n_input`・`n_output`・`n_log`）。番号は 0・1・2 に決まっておらず、渡されなかった流れは無い（[`ABSENT`]）。
//!
//! ハンドルの種類で読み書きが違う（docs/nocturne-native-abi.md §3、§4）：
//! - 文書：位置はこちらが持つ（カーネルに共有の位置は無い）。出力の文書（シェルの `> 名`）へは、
//!   C の stdio と同じく、排他を取って末尾へ書く。
//! - コンソール：`n_console_receive` が押下を文字にする。押下が無ければイベントキューで待つ。書くのは
//!   `n_channel_send`。
//! - channel と文字装置：一回の送信が一つのメッセージ。メッセージが無ければ `n_channel_wait` で待つ。読む側の
//!   場所より大きなメッセージ（受けずに大きさだけが返る）は丸ごと受けて残りを次の読みに回す。長さ 0 のメッセージは
//!   何も運ばないので次を待つ。相手が閉じて残りも無ければ終わり（0）。添え物のハンドルは流れに要らないので閉じる。

use crate::io;
use crate::os::nocturne::io::{BorrowedHandle, OwnedHandle, RawHandle};
use crate::sync::Mutex;
use crate::sync::atomic::{AtomicU32, Ordering};
use crate::sys::pal::{cvt, error_code, failed_with, handle, wait_handle};

/// 一回の送信の大きさの上限。受け手が読まない量が 1 MiB に達すると送信は待つ（§4）。
const SEND_MAX: usize = 1 << 20;

/// アプリの標準の流れの一つ。
#[derive(Clone, Copy, Debug)]
pub enum Standard {
    Input,
    Output,
    Log,
}

/// 起動元が渡さなかった標準の流れの番号。ハンドルの番号は負でないので開いたハンドルではなく、
/// `BorrowedHandle` が持てない -1 でもない。読み書きは無いハンドル（`N_ERR_NO_HANDLE`）として扱い、
/// 起動に渡せば子のその流れも無い（負の値）。
pub const ABSENT: RawHandle = RawHandle::MIN;

const DOCUMENT: u32 = libc::N_KIND_DOCUMENT.0;
const CONSOLE: u32 = libc::N_KIND_CONSOLE.0;
/// 種類を見ていない。
const UNSEEN: u32 = 0;
/// 無いハンドル。
const MISSING: u32 = u32::MAX;

impl Standard {
    /// その流れのハンドル。渡されなかった流れは [`ABSENT`]。
    pub fn raw(self) -> RawHandle {
        let mut h = handle(-1);
        let r = unsafe {
            match self {
                Standard::Input => libc::n_input(&mut h),
                Standard::Output => libc::n_output(&mut h),
                Standard::Log => libc::n_log(&mut h),
            }
        };
        if r < 0 || h.handle < 0 { ABSENT } else { h.handle }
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
    /// 文書へ書く時に末尾へ足すか。
    append: bool,
    /// [`UNSEEN`]、`N_KIND_*` の値、[`MISSING`] のどれか。
    kind: AtomicU32,
    state: Mutex<State>,
}

struct State {
    /// 文書の中の位置。
    pos: u64,
    /// 読む側の場所に入らなかったメッセージの残り。
    carry: Vec<u8>,
    carry_at: usize,
}

impl Stream {
    /// 標準の流れ（閉じない）。出力と記録の文書へは末尾に足す。
    pub const fn stdio(which: Standard) -> Stream {
        Stream::new(Source::Standard(which), false, !matches!(which, Standard::Input))
    }

    const fn new(source: Source, owned: bool, append: bool) -> Stream {
        Stream {
            source,
            owned,
            append,
            kind: AtomicU32::new(UNSEEN),
            state: Mutex::new(State { pos: 0, carry: Vec::new(), carry_at: 0 }),
        }
    }

    /// 持っているハンドルの流れ。
    pub fn owned(handle: OwnedHandle) -> Stream {
        use crate::os::nocturne::io::IntoRawHandle;
        Stream::new(Source::Handle(handle.into_raw_handle()), true, false)
    }

    /// 流れのハンドル。標準の流れは起動元が名付けた番号で、アプリの寿命の間変わらない。
    fn handle(&self) -> RawHandle {
        match self.source {
            Source::Handle(h) => h,
            Source::Standard(which) => which.raw(),
        }
    }

    pub fn raw(&self) -> RawHandle {
        self.handle()
    }

    fn kind(&self) -> u32 {
        let k = self.kind.load(Ordering::Relaxed);
        if k != UNSEEN {
            return k;
        }
        let r = unsafe { libc::n_handle_kind(handle(self.handle())) };
        let k = if r <= 0 { MISSING } else { r as u32 };
        self.kind.store(k, Ordering::Relaxed);
        k
    }

    fn lock(&self) -> crate::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn channel(&self) -> libc::n_channel {
        libc::n_channel { handle: self.handle() }
    }

    /// 次のメッセージを、容量 `cap` の `data` へ受ける（`n_channel_receive`）。添え物は閉じる。
    fn receive(&self, data: *mut u8, cap: usize, options: libc::n_channel_receive_options) -> libc::n_result {
        let mut attached = handle(-1);
        let r = unsafe { libc::n_channel_receive(self.channel(), data, cap, &mut attached, options) };
        if attached.handle >= 0 {
            unsafe { libc::n_handle_close(attached) };
        }
        r
    }

    /// メッセージが来るか相手が閉じるまで待つ。閉じていれば false。
    fn wait_message(&self) -> io::Result<bool> {
        let r = unsafe { libc::n_channel_wait(self.channel(), libc::N_CLOCK_NEVER) };
        if failed_with(r, libc::N_ERR_CLOSED) {
            return Ok(false);
        }
        cvt(r).map(|_| true)
    }

    pub fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let mut st = self.lock();
        match self.kind() {
            DOCUMENT => {
                let document = libc::n_document { handle: self.handle() };
                let n = cvt(unsafe { libc::n_document_read_at(document, st.pos, buf.as_mut_ptr(), buf.len()) })?;
                st.pos += n;
                Ok(n as usize)
            }
            CONSOLE => loop {
                let console = libc::n_console { handle: self.handle() };
                let r = unsafe { libc::n_console_receive(console, buf.as_mut_ptr(), buf.len()) };
                if failed_with(r, libc::N_ERR_CLOSED) {
                    return Ok(0);
                }
                if failed_with(r, libc::N_ERR_NOT_READY) {
                    wait_handle(
                        self.handle(),
                        libc::N_EVENT_RECEIVABLE | libc::N_EVENT_CLOSED,
                        libc::N_CLOCK_NEVER,
                    )?;
                    continue;
                }
                return Ok(cvt(r)? as usize);
            },
            MISSING => Ok(0),
            _ => {
                if st.carry_at < st.carry.len() {
                    return Ok(take_carry(&mut st, buf));
                }
                loop {
                    let r = self.receive(buf.as_mut_ptr(), buf.len(), libc::n_channel_receive_options(0));
                    if failed_with(r, libc::N_ERR_CLOSED) {
                        return Ok(0);
                    }
                    if failed_with(r, libc::N_ERR_NOT_READY) {
                        if !self.wait_message()? {
                            return Ok(0);
                        }
                        continue;
                    }
                    let n = cvt(r)? as usize;
                    if n > buf.len() {
                        // 受けずに大きさだけが返った：丸ごと受けて残りを次の読みに回す。
                        st.carry = self.receive_whole(true)?.unwrap_or_default();
                        st.carry_at = 0;
                        return Ok(take_carry(&mut st, buf));
                    }
                    // 長さ 0 のメッセージは何も運ばない：次を待つ。
                    if n != 0 {
                        return Ok(n);
                    }
                }
            }
        }
    }

    /// 次のメッセージを丸ごと。待たないなら、無い時は None ではなく `N_ERR_NOT_READY`。閉じて残りも無ければ None。
    fn receive_whole(&self, wait: bool) -> io::Result<Option<Vec<u8>>> {
        loop {
            let size = self.receive(crate::ptr::NonNull::dangling().as_ptr(), 0, libc::N_CHANNEL_RECEIVE_OPTIONS_PEEK);
            if failed_with(size, libc::N_ERR_CLOSED) {
                return Ok(None);
            }
            if wait && failed_with(size, libc::N_ERR_NOT_READY) {
                if !self.wait_message()? {
                    return Ok(None);
                }
                continue;
            }
            let size = cvt(size)? as usize;
            let mut whole = vec![0u8; size];
            let r = self.receive(whole.as_mut_ptr(), size, libc::n_channel_receive_options(0));
            if failed_with(r, libc::N_ERR_NOT_READY) {
                // 測った後に別の読み手が先に取った。
                continue;
            }
            let n = cvt(r)? as usize;
            // 測った後に別の読み手が先に取り、次のメッセージの方が大きい：測り直す。
            if n > size {
                continue;
            }
            whole.truncate(n);
            return Ok(Some(whole));
        }
    }

    /// 終わりまで読む。channel はメッセージを丸ごと `buf` に足す。
    pub fn read_to_end(&self, buf: &mut Vec<u8>) -> io::Result<usize> {
        let start = buf.len();
        match self.kind() {
            DOCUMENT | CONSOLE | MISSING => {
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
            DOCUMENT => {
                let document = libc::n_document { handle: self.handle() };
                let mut st = self.lock();
                if self.append {
                    // 排他が、同じ文書へ足すほかのアプリと同じ末尾に書くのを防ぐ。
                    let claimed = unsafe {
                        libc::n_document_claim(document, 0, libc::N_DOCUMENT_WHOLE, libc::n_document_claim_kind::EXCLUSIVE, 1)
                    } >= 0;
                    let result = (|| {
                        let mut end = 0u64;
                        cvt(unsafe { libc::n_document_size(document, &mut end) })?;
                        cvt(unsafe { libc::n_document_write_at(document, end, buf.as_ptr(), buf.len()) })
                            .map(|n| (end, n))
                    })();
                    if claimed {
                        unsafe { libc::n_document_release(document, 0, libc::N_DOCUMENT_WHOLE) };
                    }
                    let (end, n) = result?;
                    st.pos = end + n;
                    Ok(n as usize)
                } else {
                    let n = cvt(unsafe { libc::n_document_write_at(document, st.pos, buf.as_ptr(), buf.len()) })?;
                    st.pos += n;
                    Ok(n as usize)
                }
            }
            MISSING => Err(error_code(libc::N_ERR_NO_HANDLE)),
            _ => {
                let piece = &buf[..buf.len().min(SEND_MAX)];
                cvt(unsafe { libc::n_channel_send(self.channel(), piece.as_ptr(), piece.len(), handle(-1)) })?;
                Ok(piece.len())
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
        // SAFETY: 持つハンドルは self の間、標準の入出力はアプリの寿命の間ある。
        unsafe { BorrowedHandle::borrow_raw(self.handle()) }
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        if self.owned {
            unsafe { libc::n_handle_close(handle(self.handle())) };
        }
    }
}

impl crate::fmt::Debug for Stream {
    fn fmt(&self, f: &mut crate::fmt::Formatter<'_>) -> crate::fmt::Result {
        f.debug_struct("Stream").field("handle", &self.handle()).finish()
    }
}
