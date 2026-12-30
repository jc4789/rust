//! Nocturne の引数：起動のフレーム（`N_COMMAND_START_SCHEMA`・`N_PROGRAM_ACTION_SCHEMA`・`N_PROGRAM_OPEN_SCHEMA`）から読む。

pub use super::common::Args;
use crate::ffi::OsString;
use crate::sys::pal::startup_info;

/// 引数の全部。
pub fn args() -> Args {
    let vec = startup_info()
        .args
        .iter()
        .map(|b| {
            // SAFETY: Nocturne の引数は UTF-8 バイト列で OsString の符号と同じ。
            unsafe { OsString::from_encoded_bytes_unchecked(b.clone()) }
        })
        .collect();
    Args::new(vec)
}
