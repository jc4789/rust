//! 名前付きの値（`std::env::var`）。
//!
//! OS に環境変数は無い。読めるのは、起動した側がこのプロセスのために明示した、名前付きの引数（`Command::env`）だけである。
//! `set_var` と `remove_var` が変えるのは、このプロセスの中の値だけで、起動するプロセスには引き継がれない。

pub use super::common::Env;
use crate::ffi::{OsStr, OsString};
use crate::io;
use crate::sync::Mutex;
use crate::sys::pal::startup_info;

static ENV: Mutex<Option<Vec<(OsString, OsString)>>> = Mutex::new(None);

fn load() -> Vec<(OsString, OsString)> {
    startup_info()
        .values
        .iter()
        .map(|(k, v)| unsafe {
            // SAFETY: 引数の文字列は UTF-8 で、OsString のバイトの列と同じ。
            (
                OsString::from_encoded_bytes_unchecked(k.clone()),
                OsString::from_encoded_bytes_unchecked(v.clone()),
            )
        })
        .collect()
}

fn with_env<T>(f: impl FnOnce(&mut Vec<(OsString, OsString)>) -> T) -> T {
    let mut guard = ENV.lock().unwrap_or_else(|e| e.into_inner());
    f(guard.get_or_insert_with(load))
}

/// 名前付きの値の全部。
pub fn env() -> Env {
    Env::new(with_env(|vars| vars.clone()))
}

pub fn getenv(k: &OsStr) -> Option<OsString> {
    with_env(|vars| vars.iter().find(|(name, _)| name == k).map(|(_, v)| v.clone()))
}

/// 名前の無い引数は値にならないので、名前は空にできない。
fn valid_name(k: &OsStr) -> io::Result<()> {
    if k.is_empty() { Err(io::const_error!(io::ErrorKind::InvalidInput, "the name is empty")) } else { Ok(()) }
}

pub unsafe fn setenv(k: &OsStr, v: &OsStr) -> io::Result<()> {
    valid_name(k)?;
    with_env(|vars| {
        match vars.iter_mut().find(|(name, _)| name == k) {
            Some((_, value)) => *value = v.to_os_string(),
            None => vars.push((k.to_os_string(), v.to_os_string())),
        }
        Ok(())
    })
}

pub unsafe fn unsetenv(k: &OsStr) -> io::Result<()> {
    valid_name(k)?;
    with_env(|vars| {
        vars.retain(|(name, _)| name != k);
        Ok(())
    })
}
