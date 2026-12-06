//! ストアのノードとファイル（docs/nocturne-native-abi.md §3）。
//!
//! `File` はファイルのハンドル（`n_handle_open` + `N_STORE_OPEN_SCHEMA`）。カーネルに共有の位置は
//! 無いので、`File` が自分の位置を持つ。末尾へ足す `File` は `N_STORE_APPEND` で原子的に末尾へ書く。
//! パスはプロセスが保持するノードハンドル群（作業ディレクトリー、`program`、`system`、起動フレームの
//! 添付ハンドル）から最長一致で解決する。権限の bit、記号のリンク、ハードリンクは無い。

use crate::ffi::OsString;
use crate::fmt;
use crate::fs::TryLockError;
use crate::hash::Hash;
use crate::io::{self, BorrowedCursor, IoSlice, IoSliceMut, SeekFrom};
use crate::mem::size_of;
use crate::os::nocturne::io::{AsHandle, AsRawHandle, BorrowedHandle, FromRawHandle, OwnedHandle};
use crate::path::{Path, PathBuf};
use crate::sync::atomic::{AtomicU64, Ordering};
pub use crate::sys::fs::common::{Dir, ExtraHomeDirs, ExtraMediaDirs, copy, exists, remove_dir_all};
use crate::sys::pal::{
    c_bytes, cvt, error_code, failed_with, frame_slice_bytes, handle_path, io_call, n_text,
    open_store, path_from_bytes, query_frame, resolve_parent, unsupported, with_complete_path,
};
use crate::sys::time::SystemTime;

const NODE_GENERAL: &[u8] = b"node_general";

pub struct File {
    handle: OwnedHandle,
    pos: AtomicU64,
    writable: bool,
    append: bool,
    /// 開いた時の完全なパス。ハンドルから作った `File` には無い。
    path: Option<Vec<u8>>,
}

#[derive(Clone)]
pub struct FileAttr {
    size: u64,
    is_file: bool,
    node_type: String,
    created: i64,
    modified: i64,
    volume_id: u64,
    node_id: u64,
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

/// ストアの項目が変更できる時刻は更新時刻。
#[derive(Copy, Clone, Debug, Default)]
pub struct FileTimes {
    modified: Option<SystemTime>,
}

/// ストアに権限の bit は無い：権利はハンドルが決める。
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct FilePermissions {
    readonly: bool,
}

#[derive(Copy, Clone, PartialEq, Eq, Hash, Debug)]
pub struct FileType {
    is_file: bool,
}

#[derive(Debug)]
pub struct DirBuilder {}

fn invalid(msg: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg)
}

fn query_info_handle(handle: libc::n_handle) -> io::Result<FileAttr> {
    let (buf, _got) = query_frame(handle, c_bytes(libc::N_STORE_QUERY_INFO), libc::N_STORE_INFO_SCHEMA)?;
    let frame = buf.as_ptr().cast::<libc::n_frame>();
    if unsafe { (*frame).payload_bytes } < size_of::<libc::n_store_info>() as u64 {
        return Err(error_code(libc::N_ERR_CORRUPT));
    }
    let info = unsafe { &*libc::n_frame_payload(frame).cast::<libc::n_store_info>() };
    let ty_bytes = frame_slice_bytes(frame, info.type_)?;
    let is_file = ty_bytes.as_slice() == c_bytes(libc::N_TYPE_FILE);
    let node_type = String::from_utf8_lossy(&ty_bytes).into_owned();
    Ok(FileAttr {
        size: info.size,
        is_file,
        node_type,
        created: info.created,
        modified: info.modified,
        volume_id: info.volume_id,
        node_id: info.node_id,
    })
}

fn info(full: &[u8]) -> io::Result<FileAttr> {
    let h = open_store(full, libc::N_STORE_ACCESS_READ, 0, None)?;
    query_info_handle(h.as_raw_handle())
}

impl FileAttr {
    pub fn size(&self) -> u64 {
        self.size
    }

    pub fn perm(&self) -> FilePermissions {
        FilePermissions { readonly: false }
    }

    pub fn file_type(&self) -> FileType {
        FileType { is_file: self.is_file }
    }

    pub fn modified(&self) -> io::Result<SystemTime> {
        Ok(SystemTime::from_wall_ns(self.modified))
    }

    /// ストアは読んだ時刻を持たない。
    pub fn accessed(&self) -> io::Result<SystemTime> {
        Err(io::const_error!(io::ErrorKind::Unsupported, "store does not keep access times"))
    }

    pub fn created(&self) -> io::Result<SystemTime> {
        Ok(SystemTime::from_wall_ns(self.created))
    }

    pub fn id(&self) -> u64 {
        self.node_id
    }

    pub fn volume_id(&self) -> u64 {
        self.volume_id
    }

    pub fn node_type(&self) -> &str {
        &self.node_type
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

/// 読取り専用にする権限の bit は無い。書ける形だけを受ける。
fn apply_permissions(perm: &FilePermissions) -> io::Result<()> {
    if perm.readonly { unsupported() } else { Ok(()) }
}

impl FileTimes {
    /// ストアは読んだ時刻を持たないので、この値は使わない。
    pub fn set_accessed(&mut self, _t: SystemTime) {}

    pub fn set_modified(&mut self, t: SystemTime) {
        self.modified = Some(t);
    }
}

impl FileType {
    pub fn is_dir(&self) -> bool {
        !self.is_file
    }

    pub fn is_file(&self) -> bool {
        self.is_file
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

impl File {
    pub fn open(path: &Path, opts: &OpenOptions) -> io::Result<File> {
        opts.check()?;
        with_complete_path(path, &|full| {
            let mut access = 0u64;
            if opts.read {
                access |= libc::N_STORE_ACCESS_READ;
            }
            if opts.writes() {
                access |= libc::N_STORE_ACCESS_WRITE;
            }
            let flags = if opts.create_new {
                libc::N_STORE_OPEN_CREATE | libc::N_STORE_OPEN_NEW
            } else if opts.create {
                libc::N_STORE_OPEN_CREATE
            } else {
                0
            };
            let create_type = if flags != 0 { Some(c_bytes(libc::N_TYPE_FILE)) } else { None };
            let handle = open_store(full, access, flags, create_type)?;
            // 書き込みを開く時にディレクトリ（ノード）だった場合は誤りにする。
            if opts.writes() && !query_info_handle(handle.as_raw_handle())?.is_file {
                return Err(io::Error::from(io::ErrorKind::IsADirectory));
            }
            if opts.truncate && !opts.create_new {
                io_call(libc::N_STORE_SET_SIZE, handle.as_raw_handle(), [0, 0, 0, 0])?;
            }
            Ok(File {
                handle,
                pos: AtomicU64::new(0),
                writable: opts.writes(),
                append: opts.append,
                path: Some(full.to_vec()),
            })
        })
    }

    /// ファイルのハンドルから（位置は 0、書けるかはカーネルが確かめる）。
    pub fn from_handle(handle: OwnedHandle) -> File {
        File { handle, pos: AtomicU64::new(0), writable: true, append: false, path: None }
    }

    pub fn as_handle(&self) -> BorrowedHandle<'_> {
        self.handle.as_handle()
    }

    pub fn into_handle(self) -> OwnedHandle {
        self.handle
    }

    fn raw(&self) -> libc::n_handle {
        self.handle.as_raw_handle()
    }

    fn file_size(&self) -> io::Result<u64> {
        Ok(self.file_attr()?.size)
    }

    pub fn file_attr(&self) -> io::Result<FileAttr> {
        query_info_handle(self.raw())
    }

    pub fn fsync(&self) -> io::Result<()> {
        io_call(libc::N_STORE_COMMIT, self.raw(), [0, 0, 0, 0]).map(|_| ())
    }

    pub fn datasync(&self) -> io::Result<()> {
        self.fsync()
    }

    /// ファイルの全部の錠（`N_STORE_LOCK`）：`shared = 1` は共有、`0` は排他。
    fn lock_op(&self, shared: bool, wait: bool) -> libc::n_result {
        let sqe = libc::n_io_sqe {
            op: libc::N_STORE_LOCK,
            handle: self.raw(),
            key: 0,
            flags: 0,
            args: [0, libc::N_STORE_WHOLE, shared as u64, wait as u64],
        };
        unsafe { libc::n_io_call(&sqe, crate::ptr::null_mut()) }
    }

    pub fn lock(&self) -> io::Result<()> {
        cvt(self.lock_op(false, true)).map(|_| ())
    }

    pub fn lock_shared(&self) -> io::Result<()> {
        cvt(self.lock_op(true, true)).map(|_| ())
    }

    pub fn try_lock(&self) -> Result<(), TryLockError> {
        let r = self.lock_op(false, false);
        if failed_with(r, libc::N_ERR_NOT_READY) {
            Err(TryLockError::WouldBlock)
        } else {
            cvt(r).map(|_| ()).map_err(TryLockError::Error)
        }
    }

    pub fn try_lock_shared(&self) -> Result<(), TryLockError> {
        let r = self.lock_op(true, false);
        if failed_with(r, libc::N_ERR_NOT_READY) {
            Err(TryLockError::WouldBlock)
        } else {
            cvt(r).map(|_| ()).map_err(TryLockError::Error)
        }
    }

    pub fn unlock(&self) -> io::Result<()> {
        io_call(libc::N_STORE_UNLOCK, self.raw(), [0, libc::N_STORE_WHOLE, 0, 0]).map(|_| ())
    }

    pub fn truncate(&self, size: u64) -> io::Result<()> {
        io_call(libc::N_STORE_SET_SIZE, self.raw(), [size, 0, 0, 0]).map(|_| ())
    }

    pub fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let pos = self.pos.load(Ordering::Relaxed);
        let (n, _) = io_call(
            libc::N_STORE_READ,
            self.raw(),
            [pos, buf.as_mut_ptr().addr() as u64, buf.len() as u64, 0],
        )?;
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
            return Err(error_code(libc::N_ERR_DENIED));
        }
        if buf.is_empty() {
            return Ok(0);
        }
        if !self.append {
            let pos = self.pos.load(Ordering::Relaxed);
            let (n, _) = io_call(
                libc::N_STORE_WRITE,
                self.raw(),
                [pos, buf.as_ptr().addr() as u64, buf.len() as u64, 0],
            )?;
            self.pos.store(pos + n, Ordering::Relaxed);
            return Ok(n as usize);
        }
        let (written_at, _) = io_call(
            libc::N_STORE_APPEND,
            self.raw(),
            [buf.as_ptr().addr() as u64, buf.len() as u64, 0, 0],
        )?;
        self.pos.store(written_at + buf.len() as u64, Ordering::Relaxed);
        Ok(buf.len())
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
            SeekFrom::End(d) => self.file_size()?.checked_add_signed(d),
        };
        let target =
            target.ok_or_else(|| invalid("invalid seek to a negative or overflowing position"))?;
        self.pos.store(target, Ordering::Relaxed);
        Ok(target)
    }

    pub fn size(&self) -> Option<io::Result<u64>> {
        Some(self.file_size())
    }

    pub fn tell(&self) -> io::Result<u64> {
        Ok(self.pos.load(Ordering::Relaxed))
    }

    /// 同じハンドルの複製（`n_handle_duplicate`、位置は写す）。
    pub fn duplicate(&self) -> io::Result<File> {
        let mut dup: libc::n_handle = 0;
        cvt(unsafe { libc::n_handle_duplicate(self.raw(), 0, &mut dup) })?;
        Ok(File {
            handle: unsafe { OwnedHandle::from_raw_handle(dup) },
            pos: AtomicU64::new(self.pos.load(Ordering::Relaxed)),
            writable: self.writable,
            append: self.append,
            path: self.path.clone(),
        })
    }

    pub fn set_permissions(&self, perm: FilePermissions) -> io::Result<()> {
        apply_permissions(&perm)
    }

    /// 更新時刻を変える（`N_STORE_SET_MODIFIED`）。
    pub fn set_times(&self, times: FileTimes) -> io::Result<()> {
        let Some(modified) = times.modified else { return Ok(()) };
        let mut ns = modified.wall_ns().ok_or_else(|| {
            io::const_error!(io::ErrorKind::InvalidInput, "the time is past what store keeps")
        })?;
        cvt(unsafe {
            libc::n_handle_call(
                self.raw(),
                libc::N_STORE_SET_MODIFIED,
                (&raw mut ns).cast(),
                size_of::<i64>() as u64,
            )
        })
        .map(|_| ())
    }
}

impl fmt::Debug for File {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut d = f.debug_struct("File");
        d.field("handle", &self.raw());
        if let Some(path) = &self.path {
            d.field("path", &String::from_utf8_lossy(path));
        }
        d.finish()
    }
}

impl DirBuilder {
    pub fn new() -> DirBuilder {
        DirBuilder {}
    }

    pub fn mkdir(&self, p: &Path) -> io::Result<()> {
        with_complete_path(p, &|full| {
            let _ = open_store(
                full,
                libc::N_STORE_ACCESS_READ,
                libc::N_STORE_OPEN_CREATE | libc::N_STORE_OPEN_NEW,
                Some(NODE_GENERAL),
            )?;
            Ok(())
        })
    }
}

/// ノード `dir` の子を `N_STORE_LIST` で全件読む。
fn list_children(dir: libc::n_handle, volume_id: u64, root: &Path) -> io::Result<Vec<DirEntry>> {
    let mut entries = Vec::new();
    let mut after: Vec<u8> = Vec::new();
    let mut words: usize = 1024; // 8 KiB から開始
    loop {
        let mut buf = vec![0u64; words];
        let cap = buf.len() * size_of::<u64>();
        let after_ptr = if after.is_empty() { 0 } else { after.as_ptr().addr() as u64 };
        let sqe = libc::n_io_sqe {
            op: libc::N_STORE_LIST,
            handle: dir,
            key: 0,
            flags: 0,
            args: [after_ptr, after.len() as u64, buf.as_mut_ptr().addr() as u64, cap as u64],
        };
        let mut info = 0u64;
        let r = unsafe { libc::n_io_call(&sqe, &mut info) };
        if failed_with(r, libc::N_ERR_TOO_LARGE) {
            words = words.checked_mul(2).ok_or_else(|| error_code(libc::N_ERR_TOO_LARGE))?;
            continue;
        }
        let count = cvt(r)? as usize;
        let more = info != 0;
        let frame = buf.as_ptr().cast::<libc::n_frame>();
        if count > 0 {
            if !unsafe { libc::n_frame_fits(frame, cap as u64) }
                || !unsafe { libc::n_frame_is(frame, libc::N_STORE_LIST_SCHEMA) }
            {
                return Err(error_code(libc::N_ERR_CORRUPT));
            }
            let payload_bytes = unsafe { (*frame).payload_bytes } as usize;
            let needed = count
                .checked_mul(size_of::<libc::n_store_child>())
                .ok_or_else(|| error_code(libc::N_ERR_CORRUPT))?;
            if payload_bytes < needed {
                return Err(error_code(libc::N_ERR_CORRUPT));
            }
            let children = unsafe {
                crate::slice::from_raw_parts(
                    libc::n_frame_payload(frame).cast::<libc::n_store_child>(),
                    count,
                )
            };
            let mut last_name: Option<Vec<u8>> = None;
            for c in children {
                let name_bytes = frame_slice_bytes(frame, c.name)?;
                let ty_bytes = frame_slice_bytes(frame, c.type_)?;
                let is_file = ty_bytes.as_slice() == c_bytes(libc::N_TYPE_FILE);
                let node_type = String::from_utf8_lossy(&ty_bytes).into_owned();
                last_name = Some(name_bytes.clone());
                entries.push(DirEntry {
                    root: root.to_path_buf(),
                    // SAFETY: ストアの名前は UTF-8 バイト列。
                    name: unsafe { OsString::from_encoded_bytes_unchecked(name_bytes) },
                    attr: FileAttr {
                        size: c.size,
                        is_file,
                        node_type,
                        created: c.created,
                        modified: c.modified,
                        volume_id,
                        node_id: c.node_id,
                    },
                });
            }
            if let Some(last) = last_name {
                after = last;
            } else {
                break;
            }
        }
        if !more || count == 0 {
            break;
        }
    }
    Ok(entries)
}

pub fn readdir(p: &Path) -> io::Result<ReadDir> {
    with_complete_path(p, &|full| {
        let dir = open_store(full, libc::N_STORE_ACCESS_READ, 0, None)?;
        let attr = query_info_handle(dir.as_raw_handle())?;
        if attr.is_file {
            return Err(io::Error::from(io::ErrorKind::NotADirectory));
        }
        let entries = list_children(dir.as_raw_handle(), attr.volume_id, p)?;
        Ok(ReadDir { root: p.to_path_buf(), entries: entries.into_iter() })
    })
}

pub fn unlink(p: &Path) -> io::Result<()> {
    with_complete_path(p, &|full| {
        if !info(full)?.is_file {
            return Err(io::Error::from(io::ErrorKind::IsADirectory));
        }
        let (parent, name) = resolve_parent(full, true)?;
        let mut arg = libc::n_store_name { name: n_text(&name) };
        cvt(unsafe {
            libc::n_handle_call(
                parent.as_raw_handle(),
                libc::N_STORE_REMOVE,
                (&raw mut arg).cast(),
                size_of::<libc::n_store_name>() as u64,
            )
        })
        .map(|_| ())
    })
}

fn move_op(old: &Path, new: &Path, op: u64) -> io::Result<()> {
    with_complete_path(old, &|old_full| {
        with_complete_path(new, &|new_full| {
            let (old_parent, old_name) = resolve_parent(old_full, true)?;
            let (new_parent, new_name) = resolve_parent(new_full, true)?;
            let mut arg = libc::n_store_move {
                name: n_text(&old_name),
                to: new_parent.as_raw_handle(),
                to_name: n_text(&new_name),
            };
            cvt(unsafe {
                libc::n_handle_call(
                    old_parent.as_raw_handle(),
                    op,
                    (&raw mut arg).cast(),
                    size_of::<libc::n_store_move>() as u64,
                )
            })
            .map(|_| ())
        })
    })
}

/// 既にあるファイルは一つのコミットで置き換わる（`N_STORE_REPLACE`）。
pub fn rename(old: &Path, new: &Path) -> io::Result<()> {
    move_op(old, new, libc::N_STORE_REPLACE)
}

/// 既にある名前を決して上書きしない（`N_STORE_MOVE`）。
pub fn rename_noreplace(old: &Path, new: &Path) -> io::Result<()> {
    move_op(old, new, libc::N_STORE_MOVE)
}

pub fn set_perm(p: &Path, perm: FilePermissions) -> io::Result<()> {
    stat(p)?;
    apply_permissions(&perm)
}

pub fn set_perm_nofollow(p: &Path, perm: FilePermissions) -> io::Result<()> {
    set_perm(p, perm)
}

/// 項目（ファイルもノードも）の更新時刻を変える（`N_STORE_SET_MODIFIED`）。
pub fn set_times(p: &Path, times: FileTimes) -> io::Result<()> {
    let Some(modified) = times.modified else { return Ok(()) };
    let ns = modified.wall_ns().ok_or_else(|| {
        io::const_error!(io::ErrorKind::InvalidInput, "the time is past what store keeps")
    })?;
    with_complete_path(p, &|full| {
        let h = open_store(full, libc::N_STORE_ACCESS_WRITE, 0, None)?;
        let mut val = ns;
        cvt(unsafe {
            libc::n_handle_call(
                h.as_raw_handle(),
                libc::N_STORE_SET_MODIFIED,
                (&raw mut val).cast(),
                size_of::<i64>() as u64,
            )
        })
        .map(|_| ())
    })
}

/// リンクは無い。
pub fn set_times_nofollow(p: &Path, times: FileTimes) -> io::Result<()> {
    set_times(p, times)
}

pub fn rmdir(p: &Path) -> io::Result<()> {
    with_complete_path(p, &|full| {
        let dir = open_store(full, libc::N_STORE_ACCESS_READ, 0, None)?;
        let attr = query_info_handle(dir.as_raw_handle())?;
        if attr.is_file {
            return Err(io::Error::from(io::ErrorKind::NotADirectory));
        }
        // `N_STORE_REMOVE` はノードの下を全部消すため、std の `remove_dir` 契約どおり空であることを確かめる。
        let mut buf = [0u64; 128];
        let sqe = libc::n_io_sqe {
            op: libc::N_STORE_LIST,
            handle: dir.as_raw_handle(),
            key: 0,
            flags: 0,
            args: [0, 0, buf.as_mut_ptr().addr() as u64, (buf.len() * size_of::<u64>()) as u64],
        };
        let mut info = 0u64;
        let r = unsafe { libc::n_io_call(&sqe, &mut info) };
        if r > 0 || info != 0 || failed_with(r, libc::N_ERR_TOO_LARGE) {
            return Err(error_code(libc::N_ERR_NOT_EMPTY));
        }
        cvt(r)?;
        drop(dir);

        let (parent, name) = resolve_parent(full, true)?;
        let mut arg = libc::n_store_name { name: n_text(&name) };
        cvt(unsafe {
            libc::n_handle_call(
                parent.as_raw_handle(),
                libc::N_STORE_REMOVE,
                (&raw mut arg).cast(),
                size_of::<libc::n_store_name>() as u64,
            )
        })
        .map(|_| ())
    })
}

/// ストアにリンクは無い。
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

/// 項目を開いてストアの表示パス（問い `"path"`）を返す。
pub fn canonicalize(p: &Path) -> io::Result<PathBuf> {
    with_complete_path(p, &|full| {
        let h = open_store(full, libc::N_STORE_ACCESS_READ, 0, None)?;
        let canonical = handle_path(h.as_raw_handle())?;
        if canonical.is_empty() {
            Ok(path_from_bytes(full.to_vec()))
        } else {
            Ok(path_from_bytes(canonical))
        }
    })
}
