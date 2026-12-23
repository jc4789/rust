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
    /// 現行 64 bit ネイティブ ABI（`N_SECTION_FILE` + `n_section_map`、失敗時は私的頁読み込み＋読み取り専用保護）。
    #[inline]
    pub unsafe fn map(file: File) -> io::Result<Self> {
        use std::ffi::c_void;
        use std::mem::size_of;
        use std::os::nocturne::io::AsRawHandle;
        use std::ptr;

        #[repr(C)]
        struct SectionCreateFrame {
            head: libc::n_frame,
            payload: libc::n_section_create,
            handle: libc::n_handle,
        }

        let h = file.as_raw_handle();
        let size = Pages::file_size(h)?;
        let len = usize::try_from(size).map_err(|_| io::Error::from(io::ErrorKind::OutOfMemory))?;
        if len == 0 {
            return Ok(Mmap(Pages::empty()));
        }
        let mapped = Pages::round_up(len)?;
        let sf = unsafe { libc::n_process_startup() };
        let job = if sf.is_null() { 0 } else { unsafe { (*sf).job } };
        let req = SectionCreateFrame {
            head: unsafe {
                libc::n_frame_head(
                    libc::N_SECTION_CREATE_SCHEMA,
                    size_of::<libc::n_section_create>() as u64,
                    size_of::<libc::n_section_create>() as u64,
                    1,
                )
            },
            payload: libc::n_section_create {
                kind: libc::N_SECTION_FILE,
                bytes: mapped as u64,
                flags: 0,
                source: 1,
                offset: 0,
                cache: 0,
                numa: 0,
                ranges: libc::n_frame_slice::default(),
            },
            handle: h,
        };
        let frames = libc::n_frames {
            params: &raw const req.head,
            params_bytes: size_of::<SectionCreateFrame>() as u64,
            answer: ptr::null_mut(),
            answer_bytes: 0,
        };
        let ty = libc::n_text {
            utf8_ptr: libc::N_TYPE_SECTION.as_ptr(),
            byte_len: (libc::N_TYPE_SECTION.len() - 1) as u64,
        };
        let mut section: libc::n_handle = 0;
        if unsafe { libc::n_object_create(ty, job, &frames, &mut section) } >= 0 {
            let mut at: *mut c_void = ptr::null_mut();
            let map_r = unsafe {
                libc::n_section_map(section, 0, 0, mapped as u64, libc::N_MEMORY_READ, &mut at)
            };
            unsafe { libc::n_handle_close(section) };
            if map_r >= 0 && !at.is_null() {
                return Ok(Mmap(Pages { at: at.cast(), len, mapped }));
            }
        }
        let mut pages = MmapMut::map_anon(len)?;
        let mut done = 0usize;
        while done < len {
            let mut args = libc::n_store_read {
                offset: done as u64,
                buffer: unsafe { pages.0.at.add(done) }.cast(),
                bytes: (len - done) as u64,
            };
            let bytes = size_of_val(&args) as u64;
            let got = Pages::check(unsafe {
                libc::n_handle_call_wait(h, libc::N_STORE_READ, (&raw mut args).cast(), bytes, ptr::null_mut())
            })? as usize;
            if got == 0 {
                break;
            }
            done += got;
        }
        pages.make_read_only()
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
        let mapped = Pages::round_up(len)?;
        let mut at = std::ptr::null_mut();
        Pages::check(unsafe {
            libc::n_memory_reserve(
                0,
                mapped as u64,
                0,
                0,
                libc::N_MEMORY_READ | libc::N_MEMORY_WRITE,
                0,
                &mut at,
            )
        })?;
        Ok(MmapMut(Pages { at: at.cast(), len, mapped }))
    }

    #[inline]
    pub fn make_read_only(self) -> std::io::Result<Mmap> {
        if self.0.mapped != 0 {
            Pages::check(unsafe {
                libc::n_memory_protect(0, self.0.at.cast(), self.0.mapped as u64, libc::N_MEMORY_READ)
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
    mapped: usize,
}

// SAFETY: the pages are this process's until the drop, and only `&mut` writes them.
#[cfg(all(target_os = "nocturne", not(miri)))]
unsafe impl Send for Pages {}
#[cfg(all(target_os = "nocturne", not(miri)))]
unsafe impl Sync for Pages {}

#[cfg(all(target_os = "nocturne", not(miri)))]
impl Pages {
    fn empty() -> Pages {
        Pages { at: std::ptr::NonNull::dangling().as_ptr(), len: 0, mapped: 0 }
    }

    fn round_up(len: usize) -> io::Result<usize> {
        let p = unsafe { libc::n_memory_page_bytes() } as usize;
        let page = if p == 0 { 4096 } else { p };
        len.checked_add(page - 1)
            .map(|b| b & !(page - 1))
            .ok_or_else(|| io::Error::from(io::ErrorKind::OutOfMemory))
    }

    fn file_size(h: libc::n_handle) -> io::Result<u64> {
        let mut words = [0u64; 128];
        let frame = words.as_mut_ptr().cast::<libc::n_frame>();
        let bytes = (words.len() * std::mem::size_of::<u64>()) as u64;
        let q = libc::n_text {
            utf8_ptr: libc::N_STORE_QUERY_INFO.as_ptr(),
            byte_len: (libc::N_STORE_QUERY_INFO.len() - 1) as u64,
        };
        Self::check(unsafe { libc::n_handle_query(h, q, frame, bytes) })?;
        unsafe {
            if !libc::n_frame_fits(frame, bytes)
                || !libc::n_frame_is(frame, libc::N_STORE_INFO_SCHEMA)
                || (*frame).payload_bytes < std::mem::size_of::<libc::n_store_info>() as u64
            {
                return Err(io::Error::from(io::ErrorKind::InvalidData));
            }
            let info = &*libc::n_frame_payload(frame).cast::<libc::n_store_info>();
            Ok(info.size)
        }
    }

    /// A native result (`-N_ERR_*` when negative) as an `io::Result`.
    fn check(r: libc::n_result) -> io::Result<u64> {
        if r < 0 { Err(io::Error::from_raw_os_error((-r).clamp(1, i32::MAX as i64) as i32)) } else { Ok(r as u64) }
    }
}

#[cfg(all(target_os = "nocturne", not(miri)))]
impl Drop for Pages {
    fn drop(&mut self) {
        if self.mapped != 0 {
            unsafe { libc::n_memory_release(0, self.at.cast(), self.mapped as u64) };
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
