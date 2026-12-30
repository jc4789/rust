//! プロセスの起動（`n_process_launch`、docs/nocturne-native-abi.md §5）の Nocturne の欄。

#![stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]

use crate::os::nocturne::io::RawHandle;
use crate::path::PathBuf;
use crate::sys::{AsInner, AsInnerMut, FromInner, handle_path, path_from_bytes, startup};
use crate::{fmt, io, process};

/// OS のノードのパス。このプロセスが起動の時に渡されたノードから取る。
#[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
pub fn system_path() -> io::Result<PathBuf> {
    handle_path(startup().system).map(path_from_bytes)
}

/// `Command` の Nocturne の欄。
#[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
pub impl(self) trait CommandExt {
    /// 子のプロセスのハンドルの番号 `number`（0 から上）に、このプロセスのハンドル `handle` を渡す。
    /// このプロセスのハンドルは開いたまま残る。
    ///
    /// # Safety
    ///
    /// `handle` は `spawn` まで開いたハンドルでなければならない。
    #[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
    unsafe fn pass_handle(&mut self, number: u32, handle: RawHandle) -> &mut process::Command;

    /// 子のプロセスのハンドルの番号のうち、まだ渡していない一番小さいもの（0 から上）に、このプロセスの
    /// ハンドル `handle` を渡し、その番号を返す。
    ///
    /// # Safety
    ///
    /// `handle` は `spawn` まで開いたハンドルでなければならない。
    #[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
    unsafe fn pass_handle_next(&mut self, handle: RawHandle) -> u32;
}

#[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
impl CommandExt for process::Command {
    unsafe fn pass_handle(&mut self, number: u32, handle: RawHandle) -> &mut process::Command {
        self.as_inner_mut().pass_handle(number, handle);
        self
    }

    unsafe fn pass_handle_next(&mut self, handle: RawHandle) -> u32 {
        self.as_inner_mut().pass_handle_next(handle)
    }
}

/// このプロセスを起こした者が、番号 `number` で渡したハンドル（`CommandExt::pass_handle`）。プロセスの終わりまで開いている。
#[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
pub fn passed_handle(number: u32) -> Option<RawHandle> {
    crate::sys::passed_handle(number)
}

/// プロセスの終わり方（問い `"end"` が返す `struct n_process_end`、docs/nocturne-native-abi.md §5）。
/// 終わりの原因は一つで、最初に決まったものが残る。
#[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[non_exhaustive]
pub enum AppEnd {
    /// プログラムが自分で終わった（`N_PROCESS_EXITED`）。値はその code。
    Exited(i64),
    /// プログラムが自分を失敗として打ち切った（`N_PROCESS_ABORTED`）。
    Aborted {
        /// 打ち切ったスレッド。
        thread: u64,
        /// 打ち切りを呼んだ番地。
        from: u64,
    },
    /// スレッドの CPU の例外（`N_PROCESS_FAULTED`）。
    Fault {
        /// 例外を起こしたスレッドと命令と CPU。
        at: AppPlace,
        /// 頁違反（vector 14）で触れた番地。ほかの例外では 0。
        address: u64,
        /// 例外の error code。持たない例外では 0。
        error: u64,
        /// 例外の番号。
        vector: u64,
    },
    /// スレッドが資源を使い切った（`N_PROCESS_EXHAUSTED`）。
    Resource {
        /// 使い切ったスレッドと命令と CPU。
        at: AppPlace,
        /// 資源の外で触れた番地。
        address: u64,
        /// 使い切った資源。
        resource: AppResource,
    },
    /// システムエントリーページの外からカーネルへ入った（`N_PROCESS_FOREIGN_CALL`）。
    ForeignCall {
        /// 入ったスレッドと命令と CPU。
        at: AppPlace,
        /// 呼出しの番号。
        call: u64,
    },
    /// 止められた（`N_PROCESS_STOPPED`）。
    Stopped {
        /// わけ。
        reason: AppStopReason,
        /// 止めたプロセスを起動したノードのボリューム番号（カーネルなら 0）。
        by_volume: u64,
        /// 止めたプロセスを起動したノードの番号（カーネルなら 0）。
        by_node: u64,
    },
}

/// 終わりを決めたスレッドと、その時の命令と CPU。
#[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct AppPlace {
    /// スレッドの番号。
    pub thread: u64,
    /// 命令の番地。
    pub instruction: u64,
    /// スレッドが走っていた CPU の番号。
    pub cpu: u64,
}

/// スレッドが使い切る資源（`enum n_process_resource`）。
#[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[non_exhaustive]
pub enum AppResource {
    /// スタック。
    Stack,
    /// 初めて触れた頁に記憶を割り当てられなかった。中身は触れた区間。
    Memory(AppRegion),
}

/// プロセスの番地の空間の区間（`enum n_process_region`）。
#[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[non_exhaustive]
pub enum AppRegion {
    /// どの区間か分からない。
    Unknown,
    /// プログラムのイメージ。
    Image,
    /// スタック。
    Stack,
    /// section の写し。
    Section,
    /// 予約の区間の私的な頁。
    Reserved,
}

/// プロセスが止められたわけ（`enum n_process_stop`）。
#[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[non_exhaustive]
pub enum AppStopReason {
    /// `N_PROCESS_TERMINATE` で止められた。
    Terminated,
    /// 属する job が終わった。
    Job,
    /// 電源を切る前か再起動の前に、システムが全部のプロセスを止めた。
    Power,
}

fn write_place(f: &mut fmt::Formatter<'_>, at: &AppPlace) -> fmt::Result {
    write!(f, "thread {}, instruction {:#x}, CPU {}", at.thread, at.instruction, at.cpu)
}

#[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
impl fmt::Display for AppEnd {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AppEnd::Exited(code) => write!(f, "exit status: {code}"),
            AppEnd::Aborted { thread, from } => write!(f, "aborted (thread {thread}, from {from:#x})"),
            AppEnd::Fault { at, address, error, vector } => {
                write!(f, "CPU exception {vector} (error code {error:#x}): ")?;
                write_place(f, at)?;
                if *vector == 14 { write!(f, ", address {address:#x}") } else { Ok(()) }
            }
            AppEnd::Resource { at, address, resource } => {
                match resource {
                    AppResource::Stack => f.write_str("ran out of stack: ")?,
                    AppResource::Memory(region) => {
                        let region = match region {
                            AppRegion::Unknown => "address space",
                            AppRegion::Image => "program image",
                            AppRegion::Stack => "stack",
                            AppRegion::Section => "section mapping",
                            AppRegion::Reserved => "reserved memory",
                        };
                        write!(f, "no memory for a page of its {region}: ")?
                    }
                }
                write_place(f, at)?;
                write!(f, ", address {address:#x}")
            }
            AppEnd::ForeignCall { at, call } => {
                write!(f, "entered the kernel outside the entry page (call {call}): ")?;
                write_place(f, at)
            }
            AppEnd::Stopped { reason: AppStopReason::Job, .. } => f.write_str("stopped: its job ended"),
            AppEnd::Stopped { reason: AppStopReason::Power, .. } => {
                f.write_str("stopped by the system before power-off or restart")
            }
            AppEnd::Stopped { reason: AppStopReason::Terminated, by_volume, by_node } => {
                write!(f, "terminated by node ({by_volume:#x}, {by_node:#x})")
            }
        }
    }
}

/// `ExitStatus` の Nocturne の欄。
#[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
pub impl(self) trait ExitStatusExt {
    /// プロセスの終わり方から。
    #[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
    fn from_app_end(end: AppEnd) -> Self;

    /// プロセスがどう終わったか。`code` は自分で終わった時だけ値を持ち、ほかの終わり方はここで分かる。
    #[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
    fn app_end(&self) -> AppEnd;
}

#[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
impl ExitStatusExt for process::ExitStatus {
    fn from_app_end(end: AppEnd) -> process::ExitStatus {
        process::ExitStatus::from_inner(crate::sys::process::ExitStatus::from_app_end(end))
    }

    fn app_end(&self) -> AppEnd {
        self.as_inner().app_end()
    }
}
