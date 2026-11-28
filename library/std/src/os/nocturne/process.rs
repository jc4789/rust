//! アプリの起動（`n_app_launch`、docs/nocturne-native-abi.md §5）の Nocturne の欄。

#![stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]

use crate::borrow::Cow;
use crate::fmt;
use crate::os::nocturne::io::RawHandle;
use crate::process;
use crate::sys::{AsInner, AsInnerMut, FromInner};

/// `Command` の Nocturne の欄。
#[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
pub impl(self) trait CommandExt {
    /// 子のアプリのハンドルの番号 `number`（0 から上。標準の入出力はハンドルの表ではなく、起動の
    /// 入力・出力・記録の欄で渡す）に、このアプリのハンドル `handle` を渡す（起動の引渡しの表）。
    /// このアプリのハンドルは開いたまま残る。
    ///
    /// # Safety
    ///
    /// `handle` は `spawn` まで開いたハンドルでなければならない。
    #[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
    unsafe fn pass_handle(&mut self, number: u32, handle: RawHandle) -> &mut process::Command;

    /// 子のアプリのハンドルの番号のうち、まだ渡していない一番小さいもの（0 から上）に、このアプリの
    /// ハンドル `handle` を渡し、その番号を返す。子の中のハンドルの番号はその番号そのもの。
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

/// アプリの終わり方（`n_app_result` が書く `struct kabi_app_end`、docs/nocturne-native-abi.md §5）。
/// 終わりの原因は一つで、最初に決まったものが残る。
#[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[non_exhaustive]
pub enum AppEnd {
    /// プログラムが自分で終わった（`KABI_APP_END_EXITED`）。値はその code。
    Exited(i32),
    /// プログラムが自分を失敗として打ち切った（`KABI_APP_END_ABORTED`、ISO C の `abort` など）。
    Aborted {
        /// 打ち切ったスレッド。
        thread: i64,
        /// 打ち切りを呼んだ番地（プログラムが言ったもの）。
        from: u64,
    },
    /// スレッドの CPU の例外（`KABI_APP_END_FAULT`）。
    Fault {
        /// 例外を起こしたスレッドと命令と CPU。
        at: AppPlace,
        /// 頁違反（vector 14）で触れた番地。ほかの例外では 0。
        address: u64,
        /// 例外の error code（AMD64 APM Vol. 2 §8.4）。持たない例外では 0。
        error: u64,
        /// 例外の番号（AMD64 APM Vol. 2 Table 8-1）。
        vector: u32,
    },
    /// スレッドが資源を使い切った（`KABI_APP_END_RESOURCE`）。
    Resource {
        /// 使い切ったスレッドと命令と CPU。
        at: AppPlace,
        /// 資源の外で触れた番地。
        address: u64,
        /// 使い切った資源。
        resource: AppResource,
    },
    /// 入口の像の外から核へ入った（`KABI_APP_END_FOREIGN_CALL`）。
    ForeignCall {
        /// 入ったスレッドと命令と CPU。
        at: AppPlace,
        /// 呼出しの番号。
        call: u64,
    },
    /// 止められた（`KABI_APP_END_STOPPED`）。
    Stopped {
        /// わけ。
        reason: AppStopReason,
        /// 止めたアプリ（`n_app_self` の値）。核が自分で止めたなら 0。
        by_app: i64,
        /// 止めたアプリのプログラムの名（NUL で終わる。32 バイトちょうどなら NUL は無い）。
        by_program: [u8; 32],
        /// 止めるように頼まれたアプリ（`n_app_stop` が指したアプリ。木ごとなら木の根）。
        asked_app: i64,
    },
}

/// 終わりを決めたスレッドと、その時の命令と CPU。
#[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct AppPlace {
    /// スレッドの番号。
    pub thread: i64,
    /// 命令の番地。
    pub instruction: u64,
    /// スレッドが走っていた CPU の番号。
    pub cpu: u32,
}

/// スレッドが使い切る資源（`KABI_APP_RESOURCE_*`）。
#[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[non_exhaustive]
pub enum AppResource {
    /// スタック（`KABI_APP_RESOURCE_STACK`）。
    Stack,
    /// スレッドが初めて触れた頁に、システムが記憶を割り当てられなかった（`KABI_APP_RESOURCE_MEMORY`）。
    /// 中身は触れた区間。
    Memory(AppRegion),
}

/// アプリの番地の空間の区間（`KABI_APP_REGION_*`）。
#[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[non_exhaustive]
pub enum AppRegion {
    /// プログラムの像（`KABI_APP_REGION_IMAGE`）。
    Image,
    /// スタック（`KABI_APP_REGION_STACK`）。
    Stack,
    /// 共有の写し（`KABI_APP_REGION_SHARED`）。
    Shared,
    /// 予約の区間の私的な頁（`KABI_APP_REGION_RESERVED`）。
    Reserved,
}

/// アプリが止められたわけ（`KABI_APP_STOP_*`）。
#[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[non_exhaustive]
pub enum AppStopReason {
    /// アプリが止めた（`n_app_stop`、`KABI_APP_STOP_ASKED`）。
    Asked,
    /// アプリのセッションが終わった（`KABI_APP_STOP_SESSION`）。
    Session,
    /// 電源を切る前か再起動の前に、システムが全部のアプリを止めた（`KABI_APP_STOP_POWER`）。
    Power,
}

fn program_name(name: &[u8; 32]) -> Cow<'_, str> {
    let length = name.iter().position(|&b| b == 0).unwrap_or(name.len());
    crate::string::String::from_utf8_lossy(&name[..length])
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
                            AppRegion::Image => "program image",
                            AppRegion::Stack => "stack",
                            AppRegion::Shared => "shared mapping",
                            AppRegion::Reserved => "reserved memory",
                        };
                        write!(f, "no memory for a page of its {region}: ")?
                    }
                }
                write_place(f, at)?;
                write!(f, ", address {address:#x}")
            }
            AppEnd::ForeignCall { at, call } => {
                write!(f, "entered the kernel outside the entry image (call {call}): ")?;
                write_place(f, at)
            }
            AppEnd::Stopped { reason: AppStopReason::Session, .. } => f.write_str("stopped: its session ended"),
            AppEnd::Stopped { reason: AppStopReason::Power, .. } => {
                f.write_str("stopped by the system before power-off or restart")
            }
            AppEnd::Stopped { reason: AppStopReason::Asked, by_app, by_program, .. } => {
                write!(f, "stopped by {} (app {by_app})", program_name(by_program))
            }
        }
    }
}

/// `ExitStatus` の Nocturne の欄。
#[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
pub impl(self) trait ExitStatusExt {
    /// アプリの終わり方から。
    #[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
    fn from_app_end(end: AppEnd) -> Self;

    /// アプリがどう終わったか。`code` は自分で終わった時だけ値を持ち、ほかの終わり方はここで分かる。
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
