//! Nocturne の環境変数。
//!
//! OS に環境変数は無い。Rust のプロセスが Rust のプロセスを起こす時だけ、`"名前=値"` の列を渡す（`sys::pal` の `Extra`）。初めて
//! 使う時に表へ読み込み、`set_var`・`remove_var` はその表を変える。std が起こす子（`Command`）はこの表を受ける。

pub use super::common::Env;
use crate::ffi::{OsStr, OsString};
use crate::io;
use crate::sync::Mutex;
use crate::sys::pal::startup_info;

static ENV: Mutex<Option<Vec<(OsString, OsString)>>> = Mutex::new(None);

fn load() -> Vec<(OsString, OsString)> {
    startup_info()
        .env
        .iter()
        .map(|(k, v)| unsafe {
            // SAFETY: 環境の文字列は UTF-8 バイト列で OsString の符号と同じ。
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

/// このプロセスの全部の環境変数。
pub fn env() -> Env {
    Env::new(with_env(|vars| vars.clone()))
}

pub fn getenv(k: &OsStr) -> Option<OsString> {
    with_env(|vars| vars.iter().find(|(name, _)| name == k).map(|(_, v)| v.clone()))
}

/// `k` が名前になれるか：空でなく、'=' と NUL を持たない。
fn valid_name(k: &OsStr) -> io::Result<()> {
    let k = k.as_encoded_bytes();
    if k.is_empty() || k.contains(&b'=') || k.contains(&0) {
        return Err(io::const_error!(io::ErrorKind::InvalidInput, "invalid environment variable name"));
    }
    Ok(())
}

pub unsafe fn setenv(k: &OsStr, v: &OsStr) -> io::Result<()> {
    valid_name(k)?;
    if v.as_encoded_bytes().contains(&0) {
        return Err(io::const_error!(io::ErrorKind::InvalidInput, "environment variable value contains NUL"));
    }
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
