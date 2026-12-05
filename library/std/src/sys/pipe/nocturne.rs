//! 名の無い管：チャンネルの対（`n_channel_create`）の上のバイトの流れ。
//!
//! 一回の書込みが一つのメッセージになり、読む側はメッセージを流れとして読む（`sys::pal::stream`）。
//! `try_clone` は同じ流れを共有する。

use crate::fmt;
use crate::io::{self, BorrowedCursor, IoSlice, IoSliceMut};
use crate::os::nocturne::io::{BorrowedHandle, FromRawHandle, OwnedHandle};
use crate::sync::Arc;
use crate::sys::pal::{cvt, startup};
use crate::sys::pal::stream::Stream;

pub struct Pipe(Arc<Stream>);

pub fn pipe() -> io::Result<(Pipe, Pipe)> {
    let mut a: libc::n_handle = 0;
    let mut b: libc::n_handle = 0;
    cvt(unsafe { libc::n_channel_create(startup().job, &mut a, &mut b) })?;
    // SAFETY: n_channel_create が開いた二つのハンドルで、ほかに持ち主は無い。
    let (ha, hb) = unsafe { (OwnedHandle::from_raw_handle(a), OwnedHandle::from_raw_handle(b)) };
    Ok((Pipe::from_handle(ha), Pipe::from_handle(hb)))
}

impl Pipe {
    pub fn from_handle(handle: OwnedHandle) -> Pipe {
        Pipe(Arc::new(Stream::owned(handle)))
    }

    pub fn as_handle(&self) -> BorrowedHandle<'_> {
        self.0.as_handle()
    }

    /// 子へ渡すための共有の持ち分：起動の後に落とす。
    pub fn share(&self) -> Arc<Stream> {
        self.0.clone()
    }

    pub fn try_clone(&self) -> io::Result<Self> {
        Ok(Pipe(self.0.clone()))
    }

    pub fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }

    pub fn read_buf(&self, cursor: BorrowedCursor<'_, u8>) -> io::Result<()> {
        io::default_read_buf(|b| self.read(b), cursor)
    }

    pub fn read_vectored(&self, bufs: &mut [IoSliceMut<'_>]) -> io::Result<usize> {
        io::default_read_vectored(|b| self.read(b), bufs)
    }

    pub fn is_read_vectored(&self) -> bool {
        false
    }

    pub fn read_to_end(&self, buf: &mut Vec<u8>) -> io::Result<usize> {
        self.0.read_to_end(buf)
    }

    /// 今届いている分を足し、待たずに戻る。相手が閉じて残りも無ければ false。
    pub fn read_available(&self, buf: &mut Vec<u8>) -> io::Result<bool> {
        self.0.read_available(buf)
    }

    pub fn write(&self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }

    pub fn write_vectored(&self, bufs: &[IoSlice<'_>]) -> io::Result<usize> {
        io::default_write_vectored(|b| self.write(b), bufs)
    }

    pub fn is_write_vectored(&self) -> bool {
        false
    }
}

impl fmt::Debug for Pipe {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Pipe").field(&self.0.raw()).finish()
    }
}
