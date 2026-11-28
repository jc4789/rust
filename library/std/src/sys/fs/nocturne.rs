//! C: の文書とフォルダー（docs/nocturne-native-abi.md §3）。
//!
//! `File` は文書のハンドル（`n_document_open`）。カーネルに共有の位置は無いので、`File` が自分の位置を
//! 持つ。末尾へ足す `File` は、書くたびに排他を取って末尾に書く。パスはカーネルへ渡す前に今の
//! フォルダーで完全にする。権限の bit、記号のリンク、ハードリンクは無い：権限はいつも書ける形で、
//! リンクは作れない。時刻は C: の更新時刻（秒とその中の ns）。

use crate::ffi::{CStr, OsString, c_char};
use crate::fmt;
use crate::fs::TryLockError;
use crate::hash::Hash;
use crate::io::{self, BorrowedCursor, IoSlice, IoSliceMut, SeekFrom};
use crate::os::nocturne::io::{AsRawHandle, BorrowedHandle, FromRawHandle, OwnedHandle};
use crate::path::{Path, PathBuf};
use crate::sync::atomic::{AtomicU64, Ordering};
pub use crate::sys::fs::common::{Dir, ExtraHomeDirs, ExtraMediaDirs, copy, exists, remove_dir_all};
use crate::sys::pal::{c_path, cvt, error, failed_with, unsupported, with_complete_path};
use crate::sys::time::SystemTime;

pub struct File {
    handle: OwnedHandle,
    pos: AtomicU64,
    writable: bool,
    append: bool,
    /// 開いた時の完全なパス（NUL で終わる）。ハンドルから作った `File` には無い。
    path: Option<Vec<u8>>,
}

#[derive(Clone)]
pub struct FileAttr {
    size: u64,
    kind: u32,
    modified: i64,
    modified_ns: u32,
    id: u64,
    owner: u32,
}

pub struct ReadDir {
    root: PathBuf,
    entries: crate::vec::IntoIter<DirEntry>,
}

pub struct DirEntry {
    root: PathBuf,
    name: OsString,
    attr: FileAttr,
}

#[derive(Clone, Debug)]
pub struct OpenOptions {
    read: bool,
    write: bool,
    append: bool,
    truncate: bool,
    create: bool,
    create_new: bool,
}

/// C: の項目が持つ時刻は更新時刻だけ（読んだ時刻として見えるのも同じ値）。
#[derive(Copy, Clone, Debug, Default)]
pub struct FileTimes {
    modified: Option<SystemTime>,
}

/// C: に権限の bit は無い：どの項目も書ける形として見える。
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct FilePermissions {
    readonly: bool,
}

#[derive(Copy, Clone, PartialEq, Eq, Hash, Debug)]
pub struct FileType {
    kind: u32,
}

#[derive(Debug)]
pub struct DirBuilder {}

fn invalid(msg: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg)
}

fn info(path: *const c_char) -> io::Result<FileAttr> {
    let mut e = libc::kabi_entry::default();
    cvt(unsafe { libc::n_entry_info(path, &mut e) })?;
    Ok(FileAttr::from_entry(&e))
}

impl FileAttr {
    fn from_entry(e: &libc::kabi_entry) -> FileAttr {
        FileAttr {
            size: e.size,
            kind: e.kind,
            modified: e.modified,
            modified_ns: e.modified_ns,
            id: e.id,
            owner: e.owner,
        }
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    pub fn perm(&self) -> FilePermissions {
        FilePermissions { readonly: false }
    }

    pub fn file_type(&self) -> FileType {
        FileType { kind: self.kind }
    }

    pub fn modified(&self) -> io::Result<SystemTime> {
        Ok(SystemTime::from_store(self.modified, self.modified_ns))
    }

    /// C: は読んだ時刻を持たない。
    pub fn accessed(&self) -> io::Result<SystemTime> {
        Err(io::const_error!(io::ErrorKind::Unsupported, "C: does not keep access times"))
    }

    pub fn created(&self) -> io::Result<SystemTime> {
        Err(io::const_error!(io::ErrorKind::Unsupported, "C: does not keep creation times"))
    }

    pub fn id(&self) -> u64 {
        self.id
    }

    pub fn owner(&self) -> u32 {
        self.owner
    }
}

impl FilePermissions {
    pub fn readonly(&self) -> bool {
        self.readonly
    }

    pub fn set_readonly(&mut self, readonly: bool) {
        self.readonly = readonly;
    }
}

/// 読取り専用にする権限は C: に無い。書ける形はもともとの形なので、それだけを受ける。
fn apply_permissions(perm: &FilePermissions) -> io::Result<()> {
    if perm.readonly { unsupported() } else { Ok(()) }
}

impl FileTimes {
    /// C: は読んだ時刻を持たないので、この値は使わない。
    pub fn set_accessed(&mut self, _t: SystemTime) {}

    pub fn set_modified(&mut self, t: SystemTime) {
        self.modified = Some(t);
    }
}

impl FileType {
    pub fn is_dir(&self) -> bool {
        self.kind == libc::KABI_KIND_FOLDER
    }

    pub fn is_file(&self) -> bool {
        self.kind == libc::KABI_KIND_DOCUMENT
    }

    pub fn is_symlink(&self) -> bool {
        false
    }
}

impl ReadDir {
    pub fn dir(&self) -> io::Result<Dir> {
        Dir::open_for_traversal(&self.root)
    }
}

impl fmt::Debug for ReadDir {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("ReadDir").field(&self.root).finish()
    }
}

impl Iterator for ReadDir {
    type Item = io::Result<DirEntry>;

    fn next(&mut self) -> Option<io::Result<DirEntry>> {
        self.entries.next().map(Ok)
    }
}

impl DirEntry {
    pub fn path(&self) -> PathBuf {
        self.root.join(&self.name)
    }

    pub fn file_name(&self) -> OsString {
        self.name.clone()
    }

    pub fn metadata(&self) -> io::Result<FileAttr> {
        Ok(self.attr.clone())
    }

    pub fn file_type(&self) -> io::Result<FileType> {
        Ok(self.attr.file_type())
    }
}

impl OpenOptions {
    pub fn new() -> OpenOptions {
        OpenOptions {
            read: false,
            write: false,
            append: false,
            truncate: false,
            create: false,
            create_new: false,
        }
    }

    pub fn read(&mut self, read: bool) {
        self.read = read;
    }
    pub fn write(&mut self, write: bool) {
        self.write = write;
    }
    pub fn append(&mut self, append: bool) {
        self.append = append;
    }
    pub fn truncate(&mut self, truncate: bool) {
        self.truncate = truncate;
    }
    pub fn create(&mut self, create: bool) {
        self.create = create;
    }
    pub fn create_new(&mut self, create_new: bool) {
        self.create_new = create_new;
    }

    fn writes(&self) -> bool {
        self.write || self.append
    }

    fn check(&self) -> io::Result<()> {
        if !self.read && !self.writes() {
            return Err(invalid("must specify at least one of read, write, or append access"));
        }
        if !self.writes() && (self.truncate || self.create || self.create_new) {
            return Err(invalid("creating or truncating a file requires write or append access"));
        }
        if self.append && self.truncate && !self.create_new {
            return Err(invalid("creating or truncating a file requires write access"));
        }
        Ok(())
    }
}

fn open_handle(full: *const c_char, access: u32) -> io::Result<OwnedHandle> {
    let h = cvt(unsafe { libc::n_document_open(full, access as i32) } as libc::n_result)?;
    // SAFETY: n_document_open が開いたハンドルで、ほかに持ち主は無い。
    Ok(unsafe { OwnedHandle::from_raw_handle(h as libc::n_handle) })
}

impl File {
    pub fn open(path: &Path, opts: &OpenOptions) -> io::Result<File> {
        opts.check()?;
        with_complete_path(path, &|full| {
            let handle = if opts.create_new {
                open_handle(full, libc::KABI_DOCUMENT_CREATE)?
            } else if opts.writes() {
                let h = match open_handle(full, libc::KABI_DOCUMENT_EDIT) {
                    Err(e) if opts.create && e.raw_os_error() == Some(libc::KABI_ERR_NOT_FOUND as i32) => {
                        match open_handle(full, libc::KABI_DOCUMENT_CREATE) {
                            // その間にほかが作った。
                            Err(e) if e.raw_os_error() == Some(libc::KABI_ERR_EXISTS as i32) => {
                                open_handle(full, libc::KABI_DOCUMENT_EDIT)?
                            }
                            other => other?,
                        }
                    }
                    other => other?,
                };
                if opts.truncate {
                    cvt(unsafe { libc::n_document_set_size(h.as_raw_handle(), 0) })?;
                }
                h
            } else {
                open_handle(full, libc::KABI_DOCUMENT_READ)?
            };
            Ok(File {
                handle,
                pos: AtomicU64::new(0),
                writable: opts.writes(),
                append: opts.append,
                path: Some(unsafe { CStr::from_ptr(full) }.to_bytes_with_nul().to_vec()),
            })
        })
    }

    /// 文書のハンドルから（位置は 0、書けるかはカーネルが確かめる）。
    pub fn from_handle(handle: OwnedHandle) -> File {
        File { handle, pos: AtomicU64::new(0), writable: true, append: false, path: None }
    }

    pub fn as_handle(&self) -> BorrowedHandle<'_> {
        use crate::os::nocturne::io::AsHandle;
        self.handle.as_handle()
    }

    pub fn into_handle(self) -> OwnedHandle {
        self.handle
    }

    fn raw(&self) -> libc::n_handle {
        self.handle.as_raw_handle()
    }

    pub fn file_attr(&self) -> io::Result<FileAttr> {
        // ハンドルは名でなく文書そのものを指す：開いた後に移されても同じ文書の欄。
        let mut e = libc::kabi_entry::default();
        cvt(unsafe { libc::n_document_info(self.raw(), &mut e) })?;
        Ok(FileAttr::from_entry(&e))
    }

    pub fn fsync(&self) -> io::Result<()> {
        // 媒体に届くまで待つ。
        cvt(unsafe { libc::n_document_commit(self.raw(), libc::KABI_COMMIT_WAIT as i32) }).map(|_| ())
    }

    pub fn datasync(&self) -> io::Result<()> {
        self.fsync()
    }

    /// 文書の錠（`n_document_claim`）：共有の錠は幾つでも並び、排他の錠はほかの錠と並ばない。
    fn claim(&self, how: u32) -> io::Result<()> {
        cvt(unsafe { libc::n_document_claim(self.raw(), how as i32, true) }).map(|_| ())
    }

    fn try_claim(&self, how: u32) -> Result<(), TryLockError> {
        let r = unsafe { libc::n_document_claim(self.raw(), how as i32, false) };
        if failed_with(r, libc::KABI_ERR_NOT_READY) {
            Err(TryLockError::WouldBlock)
        } else {
            cvt(r).map(|_| ()).map_err(TryLockError::Error)
        }
    }

    pub fn lock(&self) -> io::Result<()> {
        self.claim(libc::KABI_CLAIM_EXCLUSIVE)
    }

    pub fn lock_shared(&self) -> io::Result<()> {
        self.claim(libc::KABI_CLAIM_SHARED)
    }

    pub fn try_lock(&self) -> Result<(), TryLockError> {
        self.try_claim(libc::KABI_CLAIM_EXCLUSIVE)
    }

    pub fn try_lock_shared(&self) -> Result<(), TryLockError> {
        self.try_claim(libc::KABI_CLAIM_SHARED)
    }

    pub fn unlock(&self) -> io::Result<()> {
        cvt(unsafe { libc::n_document_release(self.raw()) }).map(|_| ())
    }

    pub fn truncate(&self, size: u64) -> io::Result<()> {
        cvt(unsafe { libc::n_document_set_size(self.raw(), size) }).map(|_| ())
    }

    pub fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        let pos = self.pos.load(Ordering::Relaxed);
        let n = cvt(unsafe {
            libc::n_document_read_at(self.raw(), pos, buf.as_mut_ptr().cast(), buf.len())
        })?;
        self.pos.store(pos + n, Ordering::Relaxed);
        Ok(n as usize)
    }

    pub fn read_vectored(&self, bufs: &mut [IoSliceMut<'_>]) -> io::Result<usize> {
        io::default_read_vectored(|b| self.read(b), bufs)
    }

    #[inline]
    pub fn is_read_vectored(&self) -> bool {
        false
    }

    pub fn read_buf(&self, cursor: BorrowedCursor<'_, u8>) -> io::Result<()> {
        io::default_read_buf(|b| self.read(b), cursor)
    }

    pub fn write(&self, buf: &[u8]) -> io::Result<usize> {
        if !self.writable {
            return Err(error(-(libc::KABI_ERR_DENIED as libc::n_result)));
        }
        if buf.is_empty() {
            return Ok(0);
        }
        if !self.append {
            let pos = self.pos.load(Ordering::Relaxed);
            let n = cvt(unsafe {
                libc::n_document_write_at(self.raw(), pos, buf.as_ptr().cast(), buf.len())
            })?;
            self.pos.store(pos + n, Ordering::Relaxed);
            return Ok(n as usize);
        }
        // 排他が、同じ文書へ足すほかの書き手と同じ末尾に書くのを防ぐ。
        cvt(unsafe { libc::n_document_claim(self.raw(), libc::KABI_CLAIM_EXCLUSIVE as i32, true) })?;
        let result = (|| {
            let end = cvt(unsafe { libc::n_document_size(self.raw()) })?;
            let n = cvt(unsafe {
                libc::n_document_write_at(self.raw(), end, buf.as_ptr().cast(), buf.len())
            })?;
            self.pos.store(end + n, Ordering::Relaxed);
            Ok(n as usize)
        })();
        cvt(unsafe { libc::n_document_release(self.raw()) })?;
        result
    }

    pub fn write_vectored(&self, bufs: &[IoSlice<'_>]) -> io::Result<usize> {
        io::default_write_vectored(|b| self.write(b), bufs)
    }

    #[inline]
    pub fn is_write_vectored(&self) -> bool {
        false
    }

    pub fn flush(&self) -> io::Result<()> {
        Ok(())
    }

    pub fn seek(&self, pos: SeekFrom) -> io::Result<u64> {
        let target = match pos {
            SeekFrom::Start(n) => Some(n),
            SeekFrom::Current(d) => self.pos.load(Ordering::Relaxed).checked_add_signed(d),
            SeekFrom::End(d) => cvt(unsafe { libc::n_document_size(self.raw()) })?.checked_add_signed(d),
        };
        let target =
            target.ok_or_else(|| invalid("invalid seek to a negative or overflowing position"))?;
        self.pos.store(target, Ordering::Relaxed);
        Ok(target)
    }

    pub fn size(&self) -> Option<io::Result<u64>> {
        Some(cvt(unsafe { libc::n_document_size(self.raw()) }))
    }

    pub fn tell(&self) -> io::Result<u64> {
        Ok(self.pos.load(Ordering::Relaxed))
    }

    /// ハンドルの複製は無い：同じパスの文書を開き直す（位置は写す）。
    pub fn duplicate(&self) -> io::Result<File> {
        let Some(path) = &self.path else {
            return Err(io::const_error!(
                io::ErrorKind::Unsupported,
                "a File made from a handle has no path to open again",
            ));
        };
        let access = if self.writable { libc::KABI_DOCUMENT_EDIT } else { libc::KABI_DOCUMENT_READ };
        Ok(File {
            handle: open_handle(path.as_ptr().cast(), access)?,
            pos: AtomicU64::new(self.pos.load(Ordering::Relaxed)),
            writable: self.writable,
            append: self.append,
            path: Some(path.clone()),
        })
    }

    pub fn set_permissions(&self, perm: FilePermissions) -> io::Result<()> {
        apply_permissions(&perm)
    }

    /// 更新時刻は、このハンドルの次の保存が記す（`n_document_set_modified`）。後の書込みが取り消す。
    pub fn set_times(&self, times: FileTimes) -> io::Result<()> {
        let Some(modified) = times.modified else { return Ok(()) };
        let ns = modified.wall_ns().ok_or_else(|| {
            io::const_error!(io::ErrorKind::InvalidInput, "the time is past what C: keeps")
        })?;
        cvt(unsafe { libc::n_document_set_modified(self.raw(), ns) }).map(|_| ())
    }
}

impl fmt::Debug for File {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut d = f.debug_struct("File");
        d.field("handle", &self.raw());
        if let Some(path) = &self.path {
            d.field("path", &String::from_utf8_lossy(&path[..path.len() - 1]));
        }
        d.finish()
    }
}

impl DirBuilder {
    pub fn new() -> DirBuilder {
        DirBuilder {}
    }

    pub fn mkdir(&self, p: &Path) -> io::Result<()> {
        with_complete_path(p, &|full| cvt(unsafe { libc::n_folder_create(full) }).map(|_| ()))
    }
}

pub fn readdir(p: &Path) -> io::Result<ReadDir> {
    with_complete_path(p, &|full| {
        let mut list: *mut libc::kabi_entry = crate::ptr::null_mut();
        let count = cvt(unsafe { libc::n_folder_entries(full, &mut list) })? as usize;
        let mut entries = Vec::with_capacity(count);
        for i in 0..count {
            // SAFETY: n_folder_entries が count 個の項目を置いた配列。
            let e = unsafe { &*list.add(i) };
            let name = unsafe { CStr::from_ptr(e.name.as_ptr()) }.to_bytes();
            entries.push(DirEntry {
                root: p.to_path_buf(),
                // SAFETY: 名前はただのバイト。
                name: unsafe { OsString::from_encoded_bytes_unchecked(name.to_vec()) },
                attr: FileAttr::from_entry(e),
            });
        }
        unsafe { libc::free(list.cast()) };
        Ok(ReadDir { root: p.to_path_buf(), entries: entries.into_iter() })
    })
}

pub fn unlink(p: &Path) -> io::Result<()> {
    with_complete_path(p, &|full| {
        if info(full)?.kind == libc::KABI_KIND_FOLDER {
            return Err(error(-(libc::KABI_ERR_IS_FOLDER as libc::n_result)));
        }
        cvt(unsafe { libc::n_entry_remove(full) }).map(|_| ())
    })
}

/// 既にある文書は一つの確定で置き換わる（`n_entry_replace`）。
pub fn rename(old: &Path, new: &Path) -> io::Result<()> {
    with_complete_path(old, &|old| {
        with_complete_path(new, &|new| cvt(unsafe { libc::n_entry_replace(old, new) }).map(|_| ()))
    })
}

/// 既にある名前を決して上書きしない（`n_entry_move`）。
pub fn rename_noreplace(old: &Path, new: &Path) -> io::Result<()> {
    with_complete_path(old, &|old| {
        with_complete_path(new, &|new| cvt(unsafe { libc::n_entry_move(old, new) }).map(|_| ()))
    })
}

pub fn set_perm(p: &Path, perm: FilePermissions) -> io::Result<()> {
    stat(p)?;
    apply_permissions(&perm)
}

pub fn set_perm_nofollow(p: &Path, perm: FilePermissions) -> io::Result<()> {
    set_perm(p, perm)
}

/// 項目（文書もフォルダーも）の時刻を今変える（`n_entry_set_modified`）。文書は次の保存が自分の時刻を記す。
pub fn set_times(p: &Path, times: FileTimes) -> io::Result<()> {
    let Some(modified) = times.modified else { return Ok(()) };
    let ns = modified.wall_ns().ok_or_else(|| {
        io::const_error!(io::ErrorKind::InvalidInput, "the time is past what C: keeps")
    })?;
    with_complete_path(p, &|full| cvt(unsafe { libc::n_entry_set_modified(full, ns) }).map(|_| ()))
}

/// リンクは無い。
pub fn set_times_nofollow(p: &Path, times: FileTimes) -> io::Result<()> {
    set_times(p, times)
}

pub fn rmdir(p: &Path) -> io::Result<()> {
    with_complete_path(p, &|full| {
        if info(full)?.kind != libc::KABI_KIND_FOLDER {
            return Err(error(-(libc::KABI_ERR_NOT_FOLDER as libc::n_result)));
        }
        cvt(unsafe { libc::n_entry_remove(full) }).map(|_| ())
    })
}

/// C: にリンクは無い。
pub fn readlink(_p: &Path) -> io::Result<PathBuf> {
    unsupported()
}

pub fn symlink(_original: &Path, _link: &Path) -> io::Result<()> {
    unsupported()
}

pub fn link(_src: &Path, _dst: &Path) -> io::Result<()> {
    unsupported()
}

pub fn stat(p: &Path) -> io::Result<FileAttr> {
    with_complete_path(p, &|full| info(full))
}

pub fn lstat(p: &Path) -> io::Result<FileAttr> {
    stat(p)
}

/// 完全で、`.` と `..` を解いたパス。リンクが無いので、これがその項目の唯一の名。
pub fn canonicalize(p: &Path) -> io::Result<PathBuf> {
    with_complete_path(p, &|full| {
        info(full)?;
        Ok(unsafe { c_path(full) })
    })
}
