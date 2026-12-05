//! Nocturne のスレッド（docs/nocturne-native-abi.md §5）：`n_thread_create`・`N_THREAD_ENDED` の見張り。
//!
//! 中核のライブラリーが新しいスレッドの TLS の区画（`#[thread_local]`）を入口の前に作る。スレッドの
//! 終わりの Rust thread-local の後始末は std が自分で走らせる。

use crate::ffi::{CStr, c_void};
use crate::io;
use crate::mem::size_of;
use crate::num::NonZero;
use crate::os::nocturne::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use crate::ptr;
use crate::sys::pal::{c_bytes, create_cq, cvt, query_frame, startup};
use crate::thread::ThreadInit;
use crate::time::{Duration, Instant};

/// `thread::Builder` が大きさを言わない時のスタック（256 KiB）。
pub const DEFAULT_MIN_STACK_SIZE: usize = 256 * 1024;

pub struct Thread {
    handle: OwnedHandle,
}

unsafe impl Send for Thread {}
unsafe impl Sync for Thread {}

fn thread_info(handle: libc::n_handle) -> io::Result<libc::n_thread_info> {
    let (buf, _got) = query_frame(handle, c_bytes(libc::N_THREAD_QUERY_INFO), libc::N_THREAD_INFO_SCHEMA)?;
    let frame = buf.as_ptr().cast::<libc::n_frame>();
    if unsafe { (*frame).payload_bytes } < size_of::<libc::n_thread_info>() as u64 {
        return Err(crate::sys::pal::error_code(libc::N_ERR_CORRUPT));
    }
    Ok(unsafe { *libc::n_frame_payload(frame).cast::<libc::n_thread_info>() })
}

impl Thread {
    // unsafe: see thread::Builder::spawn_unchecked for safety requirements
    pub unsafe fn new(stack: usize, init: Box<ThreadInit>) -> io::Result<Thread> {
        unsafe extern "C" fn thread_start(data: *mut c_void, _self: libc::n_handle) {
            // SAFETY: 下で手放した Box を作り直す。
            let init = unsafe { Box::from_raw(data.cast::<ThreadInit>()) };
            let rust_start = init.init();
            rust_start();
            unsafe { crate::sys::thread_local::destructors::run() };
            crate::rt::thread_cleanup();
        }

        let data = Box::into_raw(init);
        let mut handle: libc::n_handle = 0;
        // ページは初めて触れた時に割り当たる（§5）。
        let r = unsafe {
            libc::n_thread_create(
                startup().job,
                Some(thread_start),
                data.cast(),
                stack as u64,
                &mut handle,
            )
        };
        match cvt(r) {
            Ok(_) => {
                // SAFETY: n_thread_create が開いたスレッドのハンドル。
                Ok(Thread { handle: unsafe { OwnedHandle::from_raw_handle(handle) } })
            }
            Err(e) => {
                // スレッドは始まらず、data は使われていない。
                drop(unsafe { Box::from_raw(data) });
                Err(e)
            }
        }
    }

    pub fn join(self) {
        let h = self.handle.as_raw_handle();
        let cq = create_cq(4).expect("completion_queue creation for thread join failed");
        cvt(unsafe { libc::n_handle_watch(h, libc::N_THREAD_ENDED, cq.as_raw_handle(), 0) })
            .expect("n_handle_watch failed in thread join");
        loop {
            match thread_info(h) {
                Ok(info) if info.state == libc::N_THREAD_FINISHED => return,
                Ok(_) => {}
                Err(e) => panic!("thread_join query failed: {e}"),
            }
            let mut comp = libc::n_completion::default();
            let r = unsafe { libc::n_cq_wait(cq.as_raw_handle(), &mut comp, 1, 1, libc::N_CLOCK_NEVER) };
            assert!(r >= 0, "thread_join wait failed: {}", crate::sys::pal::error(r));
        }
    }
}

pub fn available_parallelism() -> io::Result<NonZero<usize>> {
    let (buf, _got) = query_frame(
        startup().job,
        c_bytes(libc::N_JOB_QUERY_CPUS),
        libc::N_JOB_CPUS_SCHEMA,
    )?;
    let frame = buf.as_ptr().cast::<libc::n_frame>();
    if unsafe { (*frame).payload_bytes } < size_of::<libc::n_job_cpus>() as u64 {
        return Err(io::Error::UNKNOWN_THREAD_COUNT);
    }
    let cpus = unsafe { &*libc::n_frame_payload(frame).cast::<libc::n_job_cpus>() };
    NonZero::new(cpus.usable as usize).ok_or(io::Error::UNKNOWN_THREAD_COUNT)
}

pub fn current_os_id() -> Option<u64> {
    thread_info(unsafe { libc::n_thread_self() }).ok().map(|info| info.number)
}

pub fn yield_now() {
    let _ = unsafe {
        libc::n_handle_call(libc::n_thread_self(), libc::N_THREAD_YIELD, ptr::null_mut(), 0)
    };
}

/// 呼んだスレッドの名（スレッドの一覧、profiler、panic の報告。§5 の `N_THREAD_NAME`）。
pub fn set_name(name: &CStr) {
    let bytes = name.to_bytes();
    let r = unsafe {
        libc::n_handle_call(
            libc::n_thread_self(),
            libc::N_THREAD_NAME,
            bytes.as_ptr().cast_mut().cast(),
            bytes.len() as u64,
        )
    };
    debug_assert!(r >= 0);
}

pub fn sleep(dur: Duration) {
    unsafe { libc::n_sleep_until(crate::sys::pal::deadline(Some(dur))) };
}

/// 単調時計の期限まで眠る（`Instant` は同じ時計）。
pub fn sleep_until(deadline: Instant) {
    unsafe { libc::n_sleep_until(deadline.into_inner().as_deadline()) };
}
