//! Nocturne の引数：起動元が渡した引数の列（最初はプログラムの名前）を、中核のライブラリーの `n_argument_count`・
//! `n_argument` で読む。

pub use super::common::Args;
use crate::ffi::OsString;
use crate::sys::pal::text;

/// 引数の全部。
pub fn args() -> Args {
    let count = unsafe { libc::n_argument_count() };
    let mut vec = Vec::with_capacity(count);
    for i in 0..count {
        // 起動の欄は消えないので、数より前の番号は読める。
        let Ok(bytes) = text(&mut |p, cap| unsafe { libc::n_argument(i, p, cap) }) else { break };
        // SAFETY: Nocturne の引数は OsString の符号のバイトと同じ、ただのバイト。
        vec.push(unsafe { OsString::from_encoded_bytes_unchecked(bytes) });
    }
    Args::new(vec)
}
