use std::fs::File;
use std::io;
use std::ops::{Deref, DerefMut};

/// A trivial wrapper for [`memmap2::Mmap`] (or `Vec<u8>` on WASM, or a document's pages on Nocturne).
#[cfg(not(any(miri, target_arch = "wasm32", target_os = "nocturne")))]
pub struct Mmap(memmap2::Mmap);

#[cfg(any(miri, target_arch = "wasm32"))]
pub struct Mmap(Vec<u8>);

#[cfg(all(target_os = "nocturne", not(miri)))]
pub struct Mmap(Pages);

#[cfg(not(any(miri, target_arch = "wasm32", target_os = "nocturne")))]
impl Mmap {
    /// # Safety
    ///
    /// The given file must not be mutated (i.e., not written, not truncated, ...) until the mapping is closed.
    ///
    /// However in practice most callers do not ensure this, so uses of this function are likely unsound.
    #[inline]
    pub unsafe fn map(file: File) -> io::Result<Self> {
        // By default, memmap2 creates shared mappings, implying that we could see updates to the
        // file through the mapping. That would violate our precondition; so by requesting a
        // map_copy_read_only we do not lose anything.
        // This mapping mode also improves our support for filesystems such as cacheless virtiofs.
        // For more details see https://github.com/rust-lang/rust/issues/122262
        //
        // SAFETY: The caller must ensure that this is safe.
        unsafe { memmap2::MmapOptions::new().map_copy_read_only(&file).map(Mmap) }
    }
}

#[cfg(any(miri, target_arch = "wasm32"))]
impl Mmap {
    #[inline]
    pub unsafe fn map(mut file: File) -> io::Result<Self> {
        use std::io::Read;

        let mut data = Vec::new();
        file.read_to_end(&mut data)?;
        Ok(Mmap(data))
    }
}

#[cfg(all(target_os = "nocturne", not(miri)))]
impl Mmap {
    /// # Safety
    ///
    /// None beyond the others' signature: a document opened to read reads the version it opened,
    /// which no writer changes, and the pages come from that version (`n_document_map`).
    #[inline]
    pub unsafe fn map(file: File) -> io::Result<Self> {
        use std::os::nocturne::io::AsRawHandle;

        let h = file.as_raw_handle();
        let size = Pages::check(unsafe { libc::n_document_size(h) })?;
        let len = usize::try_from(size).map_err(|_| io::Error::from(io::ErrorKind::OutOfMemory))?;
        if len == 0 {
            return Ok(Mmap(Pages::empty()));
        }
        // The pages hold the document's content: the file may close after this.
        let shared = Pages::check(unsafe { libc::n_document_map(h, 0, len) }.into())? as libc::n_handle;
        let mut at = std::ptr::null_mut();
        let r = unsafe { libc::n_shared_map(shared, len, libc::KABI_MEMORY_READ as i32, &mut at) };
        unsafe { libc::n_handle_close(shared) };
        Pages::check(r)?;
        Ok(Mmap(Pages { at: at.cast(), len }))
    }
}

impl Deref for Mmap {
    type Target = [u8];

    #[inline]
    fn deref(&self) -> &[u8] {
        &self.0
    }
}

impl AsRef<[u8]> for Mmap {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

#[cfg(not(any(miri, target_arch = "wasm32", target_os = "nocturne")))]
pub struct MmapMut(memmap2::MmapMut);

#[cfg(any(miri, target_arch = "wasm32"))]
pub struct MmapMut(Vec<u8>);

#[cfg(all(target_os = "nocturne", not(miri)))]
pub struct MmapMut(Pages);

#[cfg(not(any(miri, target_arch = "wasm32", target_os = "nocturne")))]
impl MmapMut {
    #[inline]
    pub fn map_anon(len: usize) -> io::Result<Self> {
        let mmap = memmap2::MmapMut::map_anon(len)?;
        Ok(MmapMut(mmap))
    }

    #[inline]
    pub fn make_read_only(self) -> std::io::Result<Mmap> {
        let mmap = self.0.make_read_only()?;
        Ok(Mmap(mmap))
    }
}

#[cfg(any(miri, target_arch = "wasm32"))]
impl MmapMut {
    #[inline]
    pub fn map_anon(len: usize) -> io::Result<Self> {
        Ok(MmapMut(vec![0; len]))
    }

    #[inline]
    pub fn make_read_only(self) -> std::io::Result<Mmap> {
        Ok(Mmap(self.0))
    }
}

#[cfg(all(target_os = "nocturne", not(miri)))]
impl MmapMut {
    #[inline]
    pub fn map_anon(len: usize) -> io::Result<Self> {
        if len == 0 {
            return Ok(MmapMut(Pages::empty()));
        }
        let mut at = std::ptr::null_mut();
        Pages::check(unsafe { libc::n_memory_reserve(len, 0, libc::KABI_MEMORY_READ_WRITE as i32, 0, &mut at) })?;
        Ok(MmapMut(Pages { at: at.cast(), len }))
    }

    #[inline]
    pub fn make_read_only(self) -> std::io::Result<Mmap> {
        if self.0.len != 0 {
            Pages::check(unsafe {
                libc::n_memory_protect(self.0.at.cast(), self.0.len, libc::KABI_MEMORY_READ as i32)
            })?;
        }
        Ok(Mmap(self.0))
    }
}

impl Deref for MmapMut {
    type Target = [u8];

    #[inline]
    fn deref(&self) -> &[u8] {
        &self.0
    }
}

impl DerefMut for MmapMut {
    #[inline]
    fn deref_mut(&mut self) -> &mut [u8] {
        &mut self.0
    }
}

/// Pages of this process's own memory: a document's read-only pages, or fresh ones. The drop
/// releases them (`n_memory_release`).
#[cfg(all(target_os = "nocturne", not(miri)))]
struct Pages {
    at: *mut u8,
    len: usize,
}

// SAFETY: the pages are this process's until the drop, and only `&mut` writes them.
#[cfg(all(target_os = "nocturne", not(miri)))]
unsafe impl Send for Pages {}
#[cfg(all(target_os = "nocturne", not(miri)))]
unsafe impl Sync for Pages {}

#[cfg(all(target_os = "nocturne", not(miri)))]
impl Pages {
    fn empty() -> Pages {
        Pages { at: std::ptr::NonNull::dangling().as_ptr(), len: 0 }
    }

    /// A native result (`-KABI_ERR_*` when negative) as an `io::Result`.
    fn check(r: libc::n_result) -> io::Result<u64> {
        if r < 0 { Err(io::Error::from_raw_os_error((-r).clamp(1, i32::MAX as i64) as i32)) } else { Ok(r as u64) }
    }
}

#[cfg(all(target_os = "nocturne", not(miri)))]
impl Drop for Pages {
    fn drop(&mut self) {
        if self.len != 0 {
            unsafe { libc::n_memory_release(self.at.cast(), self.len) };
        }
    }
}

#[cfg(all(target_os = "nocturne", not(miri)))]
impl Deref for Pages {
    type Target = [u8];

    #[inline]
    fn deref(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.at, self.len) }
    }
}

#[cfg(all(target_os = "nocturne", not(miri)))]
impl DerefMut for Pages {
    #[inline]
    fn deref_mut(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.at, self.len) }
    }
}
