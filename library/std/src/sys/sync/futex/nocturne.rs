//! 番地の待ち（`n_wait_on_address`・`n_wake_address`、docs/nocturne-native-abi.md §7）の上の futex。std の
//! `Mutex`、`Condvar`、`RwLock`、`Once`、スレッドの parker はこれで建つ。

use crate::sync::atomic::Atomic;
use crate::time::Duration;

/// An atomic for use as a futex that is at least 32-bits but may be larger
pub type Futex = Atomic<Primitive>;
/// Must be the underlying type of Futex（`n_wait_on_address` は 8 byte 揃えの 64 bit 語を待つ）。
pub type Primitive = u64;

/// An atomic for use as a futex that is at least 8-bits but may be larger.
pub type SmallFutex = Atomic<SmallPrimitive>;
/// Must be the underlying type of SmallFutex
pub type SmallPrimitive = u64;

/// 値が `expected` の間、`futex_wake` まで待つ。期限が来れば false、ほか（起こされた、値が違った、
/// 理由の無い戻り）は true。
pub fn futex_wait(futex: &Atomic<u64>, expected: u64, timeout: Option<Duration>) -> bool {
    let deadline = crate::sys::pal::deadline(timeout);
    let r = unsafe { libc::n_wait_on_address(futex.as_ptr().cast_const(), expected, deadline) };
    !crate::sys::pal::failed_with(r, libc::N_ERR_TIMEOUT)
}

/// この futex で待つスレッドを一つ起こす。起こしたら true。
#[inline]
pub fn futex_wake(futex: &Atomic<u64>) -> bool {
    unsafe { libc::n_wake_address(futex.as_ptr().cast_const(), 1) > 0 }
}

/// この futex で待つスレッドを全部起こす。
#[inline]
pub fn futex_wake_all(futex: &Atomic<u64>) {
    unsafe { libc::n_wake_address(futex.as_ptr().cast_const(), u64::MAX) };
}
