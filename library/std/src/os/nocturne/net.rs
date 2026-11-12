//! 網の型の Nocturne の欄。

#![stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]

use crate::net::{TcpListener, TcpStream, UdpSocket};
use crate::sys::AsInner;

/// 待ち方（`set_nonblocking`）。カーネルの網の呼出しは一回ごとに期限を受け、ハンドルに待ち方は無いので、待ち方は
/// この値のもので、ハンドルにして別の値に移す（`os::nocturne::io`）時は移す側が渡す。
#[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
pub impl(self) trait NonblockingExt {
    /// `set_nonblocking(true)` の後なら真。
    #[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
    fn nonblocking(&self) -> bool;
}

macro_rules! nonblocking {
    ($($t:ty),*) => {$(
        #[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
        impl NonblockingExt for $t {
            fn nonblocking(&self) -> bool {
                self.as_inner().nonblocking()
            }
        }
    )*};
}

nonblocking!(TcpStream, TcpListener, UdpSocket);
