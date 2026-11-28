//! Nocturne のフォルダーとパス。
//!
//! カーネルに今のフォルダーは無い。アプリの今のフォルダーは C ライブラリーのもの（`n_folder`）で、
//! `n_path_complete` が相対の名をその中で完全にし、起こすアプリへも渡る。利用者のフォルダーと一時
//! フォルダーは身元から accounts のサービスが引く。パスの並びは `;` で分ける（`\` と `:` がパスに入る）。

use crate::ffi::{OsStr, OsString};
use crate::io;
use crate::os::nocturne::ffi::{OsStrExt, OsStringExt};
use crate::path::{Path, PathBuf};
use crate::sys::pal::{c_path, cvt};
use crate::{fmt, iter, slice};

const PATH_SEPARATOR: u8 = b';';

pub fn getcwd() -> io::Result<PathBuf> {
    // SAFETY: アプリの寿命の間残る NUL で終わる完全なパス。
    Ok(unsafe { c_path(libc::n_folder()) })
}

pub fn chdir(p: &Path) -> io::Result<()> {
    crate::sys::helpers::run_path_with_cstr(p, &|name| {
        cvt(unsafe { libc::n_folder_set(name.as_ptr()) }).map(|_| ())
    })
}

// This can't just be `impl Iterator` because that requires `'a` to be live on
// drop (see #146045).
pub type SplitPaths<'a> = iter::Map<
    slice::Split<'a, u8, impl FnMut(&u8) -> bool + 'static>,
    impl FnMut(&[u8]) -> PathBuf + 'static,
>;

#[define_opaque(SplitPaths)]
pub fn split_paths(unparsed: &OsStr) -> SplitPaths<'_> {
    fn is_separator(&b: &u8) -> bool {
        b == PATH_SEPARATOR
    }

    fn into_pathbuf(part: &[u8]) -> PathBuf {
        PathBuf::from(OsStr::from_bytes(part))
    }

    unparsed.as_bytes().split(is_separator).map(into_pathbuf)
}

pub type SplitPathsRef<'a> = iter::Map<
    slice::Split<'a, u8, impl FnMut(&u8) -> bool + 'static>,
    impl FnMut(&[u8]) -> &'_ Path + 'static,
>;

pub fn split_paths_ref(unparsed: &OsStr) -> Option<SplitPathsRef<'_>> {
    #[define_opaque(SplitPathsRef)]
    fn split_paths_ref(unparsed: &OsStr) -> SplitPathsRef<'_> {
        fn is_separator(&b: &u8) -> bool {
            b == PATH_SEPARATOR
        }

        fn into_path(part: &[u8]) -> &Path {
            Path::new(OsStr::from_bytes(part))
        }

        unparsed.as_bytes().split(is_separator).map(into_path)
    }

    Some(split_paths_ref(unparsed))
}

#[derive(Debug)]
pub struct JoinPathsError;

pub fn join_paths<I, T>(paths: I) -> Result<OsString, JoinPathsError>
where
    I: Iterator<Item = T>,
    T: AsRef<OsStr>,
{
    let mut joined = Vec::new();
    for (i, path) in paths.enumerate() {
        let path = path.as_ref().as_bytes();
        if i > 0 {
            joined.push(PATH_SEPARATOR)
        }
        if path.contains(&PATH_SEPARATOR) {
            return Err(JoinPathsError);
        }
        joined.extend_from_slice(path);
    }
    Ok(OsStringExt::from_vec(joined))
}

impl fmt::Display for JoinPathsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "path segment contains separator `{}`", char::from(PATH_SEPARATOR))
    }
}

impl crate::error::Error for JoinPathsError {}

/// 走らせているプログラムの文書（カーネルが起動の時に `struct kabi_start` の `program` に置く）。
pub fn current_exe() -> io::Result<PathBuf> {
    let p = unsafe { libc::n_program_path() };
    if p.is_null() {
        return Err(io::const_error!(io::ErrorKind::NotFound, "this code was not started by a launch"));
    }
    // SAFETY: アプリの stack にある NUL で終わる完全なパスで、アプリの寿命の間残る。
    Ok(unsafe { c_path(p) })
}

pub fn temp_dir() -> PathBuf {
    // SAFETY: NUL で終わる完全なパス。
    unsafe { c_path(libc::n_temp_folder()) }
}

pub fn home_dir() -> Option<PathBuf> {
    // SAFETY: NUL で終わるパス（システムの身元には "C:\"）。
    Some(unsafe { c_path(libc::n_user_folder()) })
}
