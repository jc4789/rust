//! Nocturne OS だけの口：ハンドル、起動の引渡し、C: の項目の番号、網の値の待ち方。
//!
//! Nocturne は UNIX でも POSIX でもない。ここの口はネイティブ ABI（`common/abi.h`、
//! docs/nocturne-native-abi.md）の形をそのまま見せる。

#![stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
#![deny(unsafe_op_in_unsafe_fn)]

pub mod ffi;
pub mod fs;
pub mod io;
pub mod net;
pub mod process;

/// よく使う拡張の trait と型。
#[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
pub mod prelude {
    #[doc(no_inline)]
    #[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
    pub use super::ffi::{OsStrExt, OsStringExt};
    #[doc(no_inline)]
    #[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
    pub use super::fs::MetadataExt;
    #[doc(no_inline)]
    #[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
    pub use super::io::{
        AsHandle, AsRawHandle, BorrowedHandle, FromRawHandle, IntoRawHandle, OwnedHandle, RawHandle,
    };
    #[doc(no_inline)]
    #[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
    pub use super::net::NonblockingExt;
    #[doc(no_inline)]
    #[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
    pub use super::process::{AppEnd, CommandExt, ExitStatusExt};
}
