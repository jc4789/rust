//! Nocturne のハンドル（docs/nocturne-native-abi.md §1）：カーネルの資源を指す型付きの番号。
//!
//! ノード、ファイル、チャンネル、プロセス、ソケットなどは全部ハンドル（`n_handle`、64 bit。0 は「無い」）で、
//! `n_handle_close` で閉じる。同じハンドルの複製は `n_handle_duplicate`。子のプロセスへは起動のフレームの添付
//! （`CommandExt::pass_handle`）で渡す。

#![stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
#![deny(unsafe_op_in_unsafe_fn)]

use crate::marker::PhantomData;
use crate::mem::ManuallyDrop;
use crate::num::NonZero;
use crate::sys::stream::Standard;
use crate::sys::{AsInner, FromInner, IntoInner};
use crate::{fmt, fs, io, net, process};

/// ネイティブのハンドルの番号（`n_handle`）。0 は「無い」。
#[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
pub type RawHandle = libc::n_handle;

type ValidRawHandle = NonZero<RawHandle>;

/// 借りたハンドル：持ち主が `'handle` の間は開いたまま。
#[derive(Copy, Clone)]
#[repr(transparent)]
#[rustc_nonnull_optimization_guaranteed]
#[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
pub struct BorrowedHandle<'handle> {
    handle: ValidRawHandle,
    _phantom: PhantomData<&'handle OwnedHandle>,
}

/// 持っているハンドル：落とすと `n_handle_close` で閉じる。
#[repr(transparent)]
#[rustc_nonnull_optimization_guaranteed]
#[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
pub struct OwnedHandle {
    handle: ValidRawHandle,
}

impl BorrowedHandle<'_> {
    /// # Safety
    ///
    /// `handle` は開いたハンドルで、返す値の寿命の間は開いたままでなければならない。0 であってはならない。
    #[inline]
    #[track_caller]
    #[rustc_const_stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
    #[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
    pub const unsafe fn borrow_raw(handle: RawHandle) -> Self {
        Self { handle: ValidRawHandle::new(handle).expect("handle != 0"), _phantom: PhantomData }
    }

    /// ハンドルの型の名前（問い `"type"`）。
    #[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
    pub fn type_name(&self) -> io::Result<crate::string::String> {
        let bytes = crate::sys::handle_type_name(self.as_raw_handle())?;
        Ok(crate::string::String::from_utf8_lossy(&bytes).into_owned())
    }
}

impl OwnedHandle {
    /// ハンドルの型の名前（問い `"type"`）。
    #[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
    pub fn type_name(&self) -> io::Result<crate::string::String> {
        self.as_handle().type_name()
    }
}

/// 番号を見せる。
#[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
pub trait AsRawHandle {
    #[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
    fn as_raw_handle(&self) -> RawHandle;
}

/// 番号から持ち主を作る。
#[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
pub trait FromRawHandle {
    /// # Safety
    ///
    /// `handle` は開いたハンドルで、持ち主はこの値だけになる。0 であってはならない。
    #[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
    unsafe fn from_raw_handle(handle: RawHandle) -> Self;
}

/// 持ち主を番号へ戻す：閉じる責任は呼ぶ側へ移る。
#[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
pub trait IntoRawHandle {
    #[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
    fn into_raw_handle(self) -> RawHandle;
}

/// ハンドルを借りる。
#[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
pub trait AsHandle {
    #[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
    fn as_handle(&self) -> BorrowedHandle<'_>;
}

#[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
impl<T: AsHandle + ?Sized> AsHandle for &T {
    #[inline]
    fn as_handle(&self) -> BorrowedHandle<'_> {
        T::as_handle(self)
    }
}

#[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
impl<T: AsHandle + ?Sized> AsHandle for &mut T {
    #[inline]
    fn as_handle(&self) -> BorrowedHandle<'_> {
        T::as_handle(self)
    }
}

#[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
impl<T: AsHandle + ?Sized> AsHandle for crate::sync::Arc<T> {
    #[inline]
    fn as_handle(&self) -> BorrowedHandle<'_> {
        (**self).as_handle()
    }
}

#[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
impl<T: AsHandle + ?Sized> AsHandle for Box<T> {
    #[inline]
    fn as_handle(&self) -> BorrowedHandle<'_> {
        (**self).as_handle()
    }
}

#[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
impl AsHandle for BorrowedHandle<'_> {
    #[inline]
    fn as_handle(&self) -> BorrowedHandle<'_> {
        *self
    }
}

#[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
impl AsRawHandle for BorrowedHandle<'_> {
    #[inline]
    fn as_raw_handle(&self) -> RawHandle {
        self.handle.get()
    }
}

#[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
impl AsHandle for OwnedHandle {
    #[inline]
    fn as_handle(&self) -> BorrowedHandle<'_> {
        BorrowedHandle { handle: self.handle, _phantom: PhantomData }
    }
}

#[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
impl AsRawHandle for OwnedHandle {
    #[inline]
    fn as_raw_handle(&self) -> RawHandle {
        self.handle.get()
    }
}

#[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
impl IntoRawHandle for OwnedHandle {
    #[inline]
    fn into_raw_handle(self) -> RawHandle {
        ManuallyDrop::new(self).handle.get()
    }
}

#[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
impl FromRawHandle for OwnedHandle {
    #[inline]
    #[track_caller]
    unsafe fn from_raw_handle(handle: RawHandle) -> Self {
        Self { handle: ValidRawHandle::new(handle).expect("handle != 0") }
    }
}

#[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
impl Drop for OwnedHandle {
    #[inline]
    fn drop(&mut self) {
        // 持つのは開いたハンドルだけなので、閉じる失敗は起きない。
        unsafe { libc::n_handle_close(self.handle.get()) };
    }
}

#[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
impl fmt::Debug for BorrowedHandle<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BorrowedHandle").field("handle", &self.as_raw_handle()).finish()
    }
}

#[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
impl fmt::Debug for OwnedHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OwnedHandle").field("handle", &self.as_raw_handle()).finish()
    }
}

#[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
impl io::IsTerminal for BorrowedHandle<'_> {
    fn is_terminal(&self) -> bool {
        crate::sys::io::is_terminal(self)
    }
}

#[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
impl io::IsTerminal for OwnedHandle {
    fn is_terminal(&self) -> bool {
        crate::sys::io::is_terminal(self)
    }
}

/// `AsHandle` と `AsRawHandle` を、ハンドルを借りる式で実装する。
macro_rules! borrows_handle {
    ($($t:ty => |$s:ident| $e:expr),* $(,)?) => {$(
        #[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
        impl AsHandle for $t {
            #[inline]
            fn as_handle(&self) -> BorrowedHandle<'_> {
                let $s = self;
                $e
            }
        }

        #[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
        impl AsRawHandle for $t {
            #[inline]
            fn as_raw_handle(&self) -> RawHandle {
                self.as_handle().as_raw_handle()
            }
        }
    )*};
}

borrows_handle! {
    fs::File => |f| f.as_inner().as_handle(),
    // 標準の入出力は起動フレームで渡された流れ。渡されなかった流れは `stream::ABSENT`（-1、開いたハンドルではない）。
    io::Stdin => |_s| unsafe { BorrowedHandle::borrow_raw(Standard::Input.raw()) },
    io::StdinLock<'_> => |_s| unsafe { BorrowedHandle::borrow_raw(Standard::Input.raw()) },
    io::Stdout => |_s| unsafe { BorrowedHandle::borrow_raw(Standard::Output.raw()) },
    io::StdoutLock<'_> => |_s| unsafe { BorrowedHandle::borrow_raw(Standard::Output.raw()) },
    io::Stderr => |_s| unsafe { BorrowedHandle::borrow_raw(Standard::Log.raw()) },
    io::StderrLock<'_> => |_s| unsafe { BorrowedHandle::borrow_raw(Standard::Log.raw()) },
    // 子のプロセスとのチャンネル、名の無い管、子のプロセス（型 process）。
    process::ChildStdin => |c| c.as_inner().as_handle(),
    process::ChildStdout => |c| c.as_inner().as_handle(),
    process::ChildStderr => |c| c.as_inner().as_handle(),
    process::Child => |c| c.as_inner().as_handle(),
    io::PipeReader => |p| p.0.as_handle(),
    io::PipeWriter => |p| p.0.as_handle(),
    net::TcpStream => |s| s.as_inner().as_handle(),
    net::TcpListener => |s| s.as_inner().as_handle(),
    net::UdpSocket => |s| s.as_inner().as_handle(),
}

/// 網の接続とハンドルの行き来（`IntoRawHandle`、`FromRawHandle`、`OwnedHandle` との `From`）。`try_clone` の写しが
/// 残っていれば、渡すのは同じハンドルの新しい番号。
macro_rules! owns_handle {
    ($($t:ty => $inner:ty),* $(,)?) => {$(
        #[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
        impl FromRawHandle for $t {
            #[inline]
            unsafe fn from_raw_handle(handle: RawHandle) -> $t {
                <$t>::from(unsafe { OwnedHandle::from_raw_handle(handle) })
            }
        }

        #[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
        impl IntoRawHandle for $t {
            #[inline]
            fn into_raw_handle(self) -> RawHandle {
                OwnedHandle::from(self).into_raw_handle()
            }
        }

        #[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
        impl From<$t> for OwnedHandle {
            #[inline]
            fn from(value: $t) -> OwnedHandle {
                value.into_inner().into_handle()
            }
        }

        #[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
        impl From<OwnedHandle> for $t {
            #[inline]
            fn from(handle: OwnedHandle) -> $t {
                <$t>::from_inner(<$inner>::from_handle(handle))
            }
        }
    )*};
}

owns_handle! {
    net::TcpStream => crate::sys::net::TcpStream,
    net::TcpListener => crate::sys::net::TcpListener,
    net::UdpSocket => crate::sys::net::UdpSocket,
}

#[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
impl FromRawHandle for fs::File {
    #[inline]
    unsafe fn from_raw_handle(handle: RawHandle) -> fs::File {
        fs::File::from(unsafe { OwnedHandle::from_raw_handle(handle) })
    }
}

#[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
impl IntoRawHandle for fs::File {
    #[inline]
    fn into_raw_handle(self) -> RawHandle {
        OwnedHandle::from(self).into_raw_handle()
    }
}

#[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
impl From<fs::File> for OwnedHandle {
    #[inline]
    fn from(file: fs::File) -> OwnedHandle {
        file.into_inner().into_handle()
    }
}

/// ファイルのハンドルを `File` にする（位置は 0 から）。
#[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
impl From<OwnedHandle> for fs::File {
    #[inline]
    fn from(handle: OwnedHandle) -> fs::File {
        fs::File::from_inner(crate::sys::fs::File::from_handle(handle))
    }
}
