//! Nocturne の System の確保：C ライブラリーの `malloc` の一族と ISO C の `aligned_alloc`。
//!
//! C ライブラリーの heap の塊は大きさによらず 16 バイトに揃う（x86-64 の `MIN_ALIGN`、
//! `user/libc/malloc.c`）。それより大きな揃えは `aligned_alloc` が持ち、その塊も `free` で返す。

use super::{MIN_ALIGN, realloc_fallback};
use crate::alloc::Layout;
use crate::ptr;

#[inline]
pub unsafe fn alloc(layout: Layout) -> *mut u8 {
    if layout.align() <= MIN_ALIGN {
        unsafe { libc::malloc(layout.size()).cast() }
    } else {
        unsafe { libc::aligned_alloc(layout.align(), layout.size()).cast() }
    }
}

#[inline]
pub unsafe fn alloc_zeroed(layout: Layout) -> *mut u8 {
    if layout.align() <= MIN_ALIGN {
        unsafe { libc::calloc(layout.size(), 1).cast() }
    } else {
        let p = unsafe { alloc(layout) };
        if !p.is_null() {
            unsafe { ptr::write_bytes(p, 0, layout.size()) };
        }
        p
    }
}

#[inline]
pub unsafe fn dealloc(p: *mut u8, _layout: Layout) {
    unsafe { libc::free(p.cast()) }
}

#[inline]
pub unsafe fn realloc(p: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
    if layout.align() <= MIN_ALIGN {
        unsafe { libc::realloc(p.cast(), new_size).cast() }
    } else {
        unsafe { realloc_fallback(p, layout, new_size) }
    }
}
