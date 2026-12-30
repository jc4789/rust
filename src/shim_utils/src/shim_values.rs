//! Nocturne の bootstrap とラッパー（rustc と rustdoc）の間の、名前付きの値。
//!
//! Nocturne のプロセスは、起動した側が明示した値だけを受ける。crate のビルドスクリプトは、値を渡さずにラッパーを起動する。そのため、bootstrap は
//! cargo に渡す値を、自分とラッパーのあるフォルダーにも置き、ラッパーはそこから読む。

use std::ffi::OsStr;
use std::path::PathBuf;
use std::{env, fs, io};

fn file() -> io::Result<PathBuf> {
    Ok(env::current_exe()?.with_file_name("values"))
}

/// bootstrap が、次に起動する cargo に渡す値を置く。名前と値は、どれも NUL で終わる。
pub fn leave_shim_values<'a>(values: impl Iterator<Item = (&'a OsStr, &'a OsStr)>) -> io::Result<()> {
    let mut bytes = Vec::new();
    for part in values.flat_map(|(name, value)| [name, value]) {
        bytes.extend_from_slice(part.as_encoded_bytes());
        bytes.push(0);
    }
    fs::write(file()?, bytes)
}

/// ラッパーが、値を受けずに起動された時に、置かれた値を自分の値にする。
///
/// # Safety
///
/// ほかのスレッドが、名前付きの値を読み書きしていないこと。
pub unsafe fn take_shim_values() -> io::Result<()> {
    if env::var_os("RUSTC_STAGE").is_some() {
        return Ok(());
    }
    let text = fs::read_to_string(file()?)?;
    let mut parts = text.split_terminator('\0');
    while let (Some(name), Some(value)) = (parts.next(), parts.next()) {
        if env::var_os(name).is_none() {
            // SAFETY: 呼び出し元の約束による。
            unsafe { env::set_var(name, value) };
        }
    }
    Ok(())
}
