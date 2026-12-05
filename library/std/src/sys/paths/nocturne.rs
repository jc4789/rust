//! Nocturne のフォルダーとパス。
//!
//! カーネルに今のフォルダーは無い。プロセスの作業ディレクトリーは std がノードハンドルとパスとして保持し
//! （初期値は起動したプログラムのノード）、パスの並びは `;` で分ける（`\` と `:` がパスに入る）。

use crate::ffi::{OsStr, OsString};
use crate::io;
use crate::os::nocturne::ffi::{OsStrExt, OsStringExt};
use crate::path::{Path, PathBuf};
use crate::sys::pal::{cwd_bytes, handle_path, path_from_bytes, program_path, set_cwd, startup};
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

/// 走らせているプログラムのノードのパス（起動フレームの `program` ハンドルの問い `"path"`）。
pub fn current_exe() -> io::Result<PathBuf> {
    let bytes = program_path()?;
    if bytes.is_empty() {
        return Err(io::const_error!(io::ErrorKind::NotFound, "program node has no path"));
    }
    Ok(path_from_bytes(bytes))
}

pub fn temp_dir() -> PathBuf {
    // プログラム自身のノードの下の tmp（ノード木モデル）。取れなければ C:\。
    if let Ok(mut p) = program_path() {
        if !p.is_empty() {
            if !p.ends_with(b"\\") {
                p.push(b'\\');
            }
            p.extend_from_slice(b"tmp");
            return path_from_bytes(p);
        }
    }
    PathBuf::from("C:\\")
}

pub fn home_dir() -> Option<PathBuf> {
    // 起動時に渡されたハンドルの中に利用者のノード（`X:\Users\<名前>`）があればそれを返す。
    let start = startup();
    if !start.handles.is_null() {
        for i in 0..start.handle_count as usize {
            let h = unsafe { *start.handles.add(i) };
            if let Ok(p) = handle_path(h) {
                if p.len() > 9 && p[1..9].eq_ignore_ascii_case(b":\\Users\\") {
                    return Some(path_from_bytes(p));
                }
            }
        }
    }
    program_path().ok().filter(|p| !p.is_empty()).map(path_from_bytes)
}
