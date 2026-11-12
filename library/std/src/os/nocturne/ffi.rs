//! `OsStr` と `OsString` のバイト：Nocturne のパス、引数、環境はただのバイトの列。

#![stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]

#[path = "../unix/ffi/os_str.rs"]
mod os_str;

#[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
pub use self::os_str::{OsStrExt, OsStringExt};
