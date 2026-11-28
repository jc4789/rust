//! Nocturne のスレッド（docs/nocturne-native-abi.md §5）：`n_thread_create`・`n_thread_join`。
//!
//! 中核のライブラリーが新しいスレッドの TLS の区画（`#[thread_local]`）を入口の前に作る。スレッドの
//! 終わりの thread-local の後始末は std が自分で走らせる（中核のライブラリーのスレッドの
//! 終わりは Rust の一覧を知らない）。

use crate::ffi::{CStr, c_void};
use crate::io;
use crate::num::NonZero;
use crate::sys::pal::cvt;
use crate::thread::ThreadInit;
use crate::time::{Duration, Instant};

/// `thread::Builder` が大きさを言わない時のスタック（カーネルの既定と同じ 256 KiB）。
pub const DEFAULT_MIN_STACK_SIZE: usize = 256 * 1024;

pub struct Thread {
    tid: u32,
}

unsafe impl Send for Thread {}
unsafe impl Sync for Thread {}

impl Thread {
    // unsafe: see thread::Builder::spawn_unchecked for safety requirements
    pub unsafe fn new(stack: usize, init: Box<ThreadInit>) -> io::Result<Thread> {
        unsafe extern "C" fn thread_start(data: *mut c_void) {
            // SAFETY: 下で手放した Box を作り直す。
            let init = unsafe { Box::from_raw(data.cast::<ThreadInit>()) };
            let rust_start = init.init();
            rust_start();
            unsafe { crate::sys::thread_local::destructors::run() };
            crate::rt::thread_cleanup();
        }

        let data = Box::into_raw(init);
        // ページは初めて触れた時に割り当たる（§5）。
        let r = unsafe { libc::n_thread_create(thread_start, data.cast(), stack) };
        match cvt(r) {
            Ok(tid) => Ok(Thread { tid: tid as u32 }),
            Err(e) => {
                // スレッドは始まらず、data は使われていない。
                drop(unsafe { Box::from_raw(data) });
                Err(e)
            }
        }
    }

    pub fn join(self) {
        let r = unsafe { libc::n_thread_join(self.tid) };
        assert!(r >= 0, "thread_join failed: {}", crate::sys::pal::error(r));
    }
}

pub fn available_parallelism() -> io::Result<NonZero<usize>> {
    let mut info = libc::n_processors::default();
    cvt(unsafe { libc::n_cpu_info(&mut info) })?;
    // アプリのスレッドを走らせる CPU の数（§9）。
    NonZero::new(info.scheduler as usize).ok_or(io::Error::UNKNOWN_THREAD_COUNT)
}

pub fn current_os_id() -> Option<u64> {
    Some(u64::from(unsafe { libc::n_thread_id() }))
}

pub fn yield_now() {
    unsafe { libc::n_yield() }
}

/// 呼んだスレッドの名（スレッドの一覧、profiler、panic の報告。§5 の `n_thread_name`）。
pub fn set_name(name: &CStr) {
    let name = name.to_bytes();
    let r = unsafe { libc::n_thread_name(name.as_ptr(), name.len()) };
    debug_assert!(r >= 0);
}

pub fn sleep(dur: Duration) {
    unsafe { libc::n_sleep_until(crate::sys::pal::deadline(Some(dur))) };
}

/// 単調時計の期限まで眠る（`Instant` は同じ時計）。
pub fn sleep_until(deadline: Instant) {
    unsafe { libc::n_sleep_until(deadline.into_inner().as_deadline()) };
}
