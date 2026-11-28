//! Nocturne の時計（docs/nocturne-native-abi.md §8）：`Instant` は単調時計 `n_clock_monotonic`、
//! `SystemTime` は壁時計（UTC）`n_clock_wall`。どちらも ns で、入口の像の中で読む。

use crate::time::Duration;

#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Debug, Hash)]
pub struct Instant(Duration);

/// 1970 年からの時間。壁時計と C: の更新時刻は 1970 年より前を持たない。
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Debug, Hash)]
pub struct SystemTime(Duration);

pub const UNIX_EPOCH: SystemTime = SystemTime(Duration::from_secs(0));

impl Instant {
    pub fn now() -> Instant {
        Instant(Duration::from_nanos(unsafe { libc::n_clock_monotonic() }))
    }

    /// 単調時計の期限（ABI の deadline）。
    pub fn as_deadline(&self) -> u64 {
        u64::try_from(self.0.as_nanos()).unwrap_or(libc::KABI_CLOCK_NEVER)
    }

    pub fn checked_sub_instant(&self, other: &Instant) -> Option<Duration> {
        self.0.checked_sub(other.0)
    }

    pub fn checked_add_duration(&self, other: &Duration) -> Option<Instant> {
        Some(Instant(self.0.checked_add(*other)?))
    }

    pub fn checked_sub_duration(&self, other: &Duration) -> Option<Instant> {
        Some(Instant(self.0.checked_sub(*other)?))
    }
}

impl SystemTime {
    pub const MAX: SystemTime = SystemTime(Duration::MAX);

    pub const MIN: SystemTime = SystemTime(Duration::ZERO);

    /// 1970 年からの秒とその秒の中の ns（`struct kabi_entry` の `modified`・`modified_ns`）。
    pub fn from_store(seconds: i64, nanoseconds: u32) -> SystemTime {
        SystemTime(Duration::new(seconds.max(0) as u64, nanoseconds.min(999_999_999)))
    }

    /// 壁時計の ns（`n_document_set_modified` が受ける形）。i64 に入らなければ None。
    pub fn wall_ns(&self) -> Option<i64> {
        i64::try_from(self.0.as_nanos()).ok()
    }

    pub fn now() -> SystemTime {
        let ns = unsafe { libc::n_clock_wall() };
        SystemTime(Duration::from_nanos(ns.max(0) as u64))
    }

    pub fn sub_time(&self, other: &SystemTime) -> Result<Duration, Duration> {
        self.0.checked_sub(other.0).ok_or_else(|| other.0 - self.0)
    }

    pub fn checked_add_duration(&self, other: &Duration) -> Option<SystemTime> {
        Some(SystemTime(self.0.checked_add(*other)?))
    }

    pub fn checked_sub_duration(&self, other: &Duration) -> Option<SystemTime> {
        Some(SystemTime(self.0.checked_sub(*other)?))
    }
}
