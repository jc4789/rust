//! Nocturne のフォルダーとパス。
//!
//! カーネルに今のフォルダーは無い。プロセスの作業ディレクトリーは std がノードハンドルとパスとして保持し
//! （初期値は起動したプログラムのノード）、パスの並びは `;` で分ける（`\` と `:` がパスに入る）。

use crate::ffi::{OsStr, OsString};
use crate::io;
use crate::path::{Path, PathBuf};
use crate::sys::pal::{
    cwd_bytes, handle_path, path_from_bytes, program_file_path, program_path, set_cwd, user_node,
};
use crate::{fmt, iter, slice};

const PATH_SEPARATOR: u8 = b';';

pub fn getcwd() -> io::Result<PathBuf> {
    cwd_bytes().map(path_from_bytes)
}

pub fn chdir(p: &Path) -> io::Result<()> {
    set_cwd(p)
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
        // SAFETY: OsStr のバイトの列を、ASCII の区切りで分けた物。
        PathBuf::from(unsafe { OsStr::from_encoded_bytes_unchecked(part) })
    }

    unparsed.as_encoded_bytes().split(is_separator).map(into_pathbuf)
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
            // SAFETY: OsStr のバイトの列を、ASCII の区切りで分けた物。
            Path::new(unsafe { OsStr::from_encoded_bytes_unchecked(part) })
        }

        unparsed.as_encoded_bytes().split(is_separator).map(into_path)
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
        let path = path.as_ref().as_encoded_bytes();
        if i > 0 {
            joined.push(PATH_SEPARATOR)
        }
        if path.contains(&PATH_SEPARATOR) {
            return Err(JoinPathsError);
        }
        joined.extend_from_slice(path);
    }
    // SAFETY: OsStr のバイトの列と、ASCII の区切りだけをつないだ物。
    Ok(unsafe { OsString::from_encoded_bytes_unchecked(joined) })
}

impl fmt::Display for JoinPathsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "path segment contains separator `{}`", char::from(PATH_SEPARATOR))
    }
}

impl crate::error::Error for JoinPathsError {}

/// 走らせているプログラムのファイルのパス：プログラムのノードと、その中の、このコードをマップしたファイル。
pub fn current_exe() -> io::Result<PathBuf> {
    program_file_path().map(path_from_bytes)
}

/// プログラムのノードの下の `tmp`。
pub fn temp_dir() -> PathBuf {
    let mut path = program_path().map(path_from_bytes).unwrap_or_default();
    path.push("tmp");
    path
}

/// 渡された、今の利用者のノード。無ければ、プログラムのノード。
pub fn home_dir() -> Option<PathBuf> {
    user_node()
        .and_then(|node| handle_path(node).ok())
        .or_else(|| program_path().ok())
        .filter(|path| !path.is_empty())
        .map(path_from_bytes)
}
