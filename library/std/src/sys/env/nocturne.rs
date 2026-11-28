//! Nocturne の環境変数。
//!
//! 環境は起動元が渡す `"名前=値"` の列（`struct kabi_launch` の `environment`。中核のライブラリーの
//! `n_environment`）。std は初めて使う時にそれを自分の表へ読み、`set_var`・`remove_var` はその表を
//! 変える。std が起こす子（`Command`）はこの表を受ける。同じプログラムの C のコードは `getenv` で起動時の
//! 列を読み、std の変更は見ない。

use core::slice::memchr;

pub use super::common::Env;
use crate::ffi::{CStr, OsStr, OsString};
use crate::io;
use crate::sync::Mutex;

static ENV: Mutex<Option<Vec<(OsString, OsString)>>> = Mutex::new(None);

fn parse(input: &[u8]) -> Option<(OsString, OsString)> {
    // 名前と値は '=' で分かれる。名前は空でないので、先頭の '=' は名前に入る。
    if input.is_empty() {
        return None;
    }
    let pos = memchr::memchr(b'=', &input[1..]).map(|p| p + 1)?;
    // SAFETY: 環境の文字列は OsString の符号のバイトと同じ、ただのバイト。
    unsafe {
        Some((
            OsString::from_encoded_bytes_unchecked(input[..pos].to_vec()),
            OsString::from_encoded_bytes_unchecked(input[pos + 1..].to_vec()),
        ))
    }
}

fn load() -> Vec<(OsString, OsString)> {
    let mut vars = Vec::new();
    // SAFETY: n_environment は中核のライブラリーがプロセスの始まりに受けた、NULL で終わる C の文字列の配列を
    // 返し、それは消えない。
    unsafe {
        let mut p = libc::n_environment();
        if !p.is_null() {
            while !(*p).is_null() {
                if let Some(kv) = parse(CStr::from_ptr(*p).to_bytes()) {
                    vars.push(kv);
                }
                p = p.add(1);
            }
        }
    }
    vars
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
