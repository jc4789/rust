//! Nocturne の時計（docs/nocturne-native-abi.md §8）：`Instant` は単調時計 `n_clock_monotonic`、
//! `SystemTime` は壁時計（UTC）`n_clock_wall`。どちらも ns で、エントリーイメージの中で読む。

use crate::time::Duration;

#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Debug, Hash)]
pub struct Instant(Duration);

/// 1970 年からの時間。壁時計とストアの時刻は 1970 年からの ns。
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Debug, Hash)]
pub struct SystemTime(Duration);

pub const UNIX_EPOCH: SystemTime = SystemTime(Duration::from_secs(0));

impl Instant {
    pub fn now() -> Instant {
        Instant(Duration::from_nanos(unsafe { libc::n_clock_monotonic() }))
    }

    /// 単調時計の期限（ABI の deadline）。
    pub fn as_deadline(&self) -> u64 {
        u64::try_from(self.0.as_nanos()).unwrap_or(libc::N_CLOCK_NEVER)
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

    /// 1970 年からの壁時計の ns（`n_store_info`・`n_store_child` の `created`・`modified`）。
    pub fn from_wall_ns(ns: i64) -> SystemTime {
        SystemTime(Duration::from_nanos(ns.max(0) as u64))
    }

    /// 壁時計の ns（`N_STORE_SET_MODIFIED` が受ける形）。i64 に入らなければ None。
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
