//! アプリの起動（docs/nocturne-native-abi.md §5）：`n_app_launch` と `struct kabi_launch`。
//!
//! fork と exec は無い。子は引数の列、環境の列、入力・出力・記録の流れ、引き渡すハンドルの表、
//! 今のフォルダー、端末へつながる流れを型のある欄で受ける。管は channel の対（`sys::pipe`）。終わりは
//! アプリのハンドルで待つ（`n_app_result`）。

use super::env::{CommandEnv, CommandEnvs, CommandResolvedEnvs};
pub use crate::ffi::OsString as EnvKey;
use crate::ffi::{CString, OsStr, OsString, c_char};
use crate::num::NonZero;
use crate::os::nocturne::io::{AsRawHandle, BorrowedHandle, FromRawHandle, OwnedHandle, RawHandle};
use crate::os::nocturne::process::{AppEnd, AppPlace, AppRegion, AppResource, AppStopReason};
use crate::path::Path;
use crate::process::StdioPipes;
use crate::sync::Arc;
use crate::sys::fs::File;
use crate::sys::pal::stream::{Standard, Stream};
use crate::sys::pal::{cvt, error, failed_with, with_complete_path};
use crate::sys::pipe::{Pipe, pipe};
use crate::{fmt, io};

pub type ChildPipe = Pipe;

pub struct Command {
    program: OsString,
    args: Vec<OsString>,
    env: CommandEnv,
    cwd: Option<OsString>,
    stdin: Option<Stdio>,
    stdout: Option<Stdio>,
    stderr: Option<Stdio>,
    /// 表の 0 から上へ渡すハンドル（子の番号、このアプリの番号）。
    passed: Vec<(u32, RawHandle)>,
}

pub enum Stdio {
    /// このアプリの同じ標準の流れ。
    Inherit,
    /// 流れを渡さない：子のその流れは無い（読めば終わり、書けば失敗する）。
    Null,
    /// 新しい管。このアプリの側は `StdioPipes` に入る。
    MakePipe,
    /// このアプリの標準の出力か記録。
    ParentStdio(Standard),
    /// 呼ぶ側が渡す文書。
    File(File),
    /// 呼ぶ側が渡す管の端。
    Pipe(Arc<Stream>),
}

impl Command {
    pub fn new(program: &OsStr) -> Command {
        Command {
            program: program.to_owned(),
            args: vec![program.to_owned()],
            env: Default::default(),
            cwd: None,
            stdin: None,
            stdout: None,
            stderr: None,
            passed: Vec::new(),
        }
    }

    pub fn arg(&mut self, arg: &OsStr) {
        self.args.push(arg.to_owned());
    }

    pub fn env_mut(&mut self) -> &mut CommandEnv {
        &mut self.env
    }

    pub fn cwd(&mut self, dir: &OsStr) {
        self.cwd = Some(dir.to_owned());
    }

    pub fn stdin(&mut self, stdin: Stdio) {
        self.stdin = Some(stdin);
    }

    pub fn stdout(&mut self, stdout: Stdio) {
        self.stdout = Some(stdout);
    }

    pub fn stderr(&mut self, stderr: Stdio) {
        self.stderr = Some(stderr);
    }

    /// `CommandExt::pass_handle`：子の番号 `number` に、このアプリのハンドル `handle` を渡す。
    pub fn pass_handle(&mut self, number: u32, handle: RawHandle) {
        self.passed.retain(|&(n, _)| n != number);
        self.passed.push((number, handle));
    }

    /// `CommandExt::pass_handle_next`：まだ渡していない一番小さい番号（0 から上）に渡す。
    pub fn pass_handle_next(&mut self, handle: RawHandle) -> u32 {
        let number = (0..).find(|n| self.passed.iter().all(|&(m, _)| m != *n)).unwrap();
        self.passed.push((number, handle));
        number
    }

    pub fn get_program(&self) -> &OsStr {
        &self.program
    }

    pub fn get_args(&self) -> CommandArgs<'_> {
        let mut iter = self.args.iter();
        iter.next();
        CommandArgs { iter }
    }

    pub fn get_envs(&self) -> CommandEnvs<'_> {
        self.env.iter()
    }

    pub fn get_env_clear(&self) -> bool {
        self.env.does_clear()
    }

    pub fn get_resolved_envs(&self) -> CommandResolvedEnvs {
        CommandResolvedEnvs::new(self.env.capture())
    }

    pub fn get_current_dir(&self) -> Option<&Path> {
        self.cwd.as_ref().map(|cs| Path::new(cs))
    }

    /// プログラムの完全なパス：名だけなら `find_program`（パッケージが宣言するコマンドの名前）、ほかは
    /// 今のフォルダーで完全にする。
    fn program_path(&self) -> io::Result<CString> {
        let name = cstring(&self.program)?;
        // find_program は入らないパスを「無い」と言う：プログラムの名より十分に長い場所を渡す。
        let mut full: Vec<c_char> = vec![0; name.as_bytes().len() + 32 * 1024];
        if !unsafe { libc::find_program(name.as_ptr(), full.as_mut_ptr(), full.len()) } {
            return Err(io::const_error!(io::ErrorKind::NotFound, "program not found"));
        }
        Ok(unsafe { crate::ffi::CStr::from_ptr(full.as_ptr()) }.to_owned())
    }

    pub fn spawn(&mut self, default: Stdio, needs_stdin: bool) -> io::Result<(Process, StdioPipes)> {
        let path = self.program_path()?;
        let arguments = self.args.iter().map(|a| cstring(a)).collect::<io::Result<Vec<_>>>()?;
        let environment = self
            .env
            .capture()
            .into_iter()
            .map(|(k, v)| {
                let mut kv = k.into_encoded_bytes();
                kv.push(b'=');
                kv.extend_from_slice(v.as_encoded_bytes());
                CString::new(kv).map_err(|_| nul_error())
            })
            .collect::<io::Result<Vec<_>>>()?;
        let folder = match &self.cwd {
            Some(dir) => Some(with_complete_path(Path::new(dir), &|full| {
                Ok(unsafe { crate::ffi::CStr::from_ptr(full) }.to_owned())
            })?),
            None => None,
        };

        let stdin = self.stdin.as_ref().unwrap_or(if needs_stdin { &default } else { &Stdio::Null });
        let stdout = self.stdout.as_ref().unwrap_or(&default);
        let stderr = self.stderr.as_ref().unwrap_or(&default);
        let mut ours = StdioPipes { stdin: None, stdout: None, stderr: None };
        let (h0, k0) = stdin.child_end(Standard::Input, &mut |p| ours.stdin = Some(p))?;
        let (h1, k1) = stdout.child_end(Standard::Output, &mut |p| ours.stdout = Some(p))?;
        let (h2, k2) = stderr.child_end(Standard::Log, &mut |p| ours.stderr = Some(p))?;

        let count = self.passed.iter().map(|&(n, _)| n as usize + 1).max().unwrap_or(0);
        let mut handles = vec![-1 as RawHandle; count];
        for &(n, h) in &self.passed {
            handles[n as usize] = h;
        }
        // 実行できる記憶を新しく作る権利（KABI_CAP_EXECUTE）を持てば、子にも渡す（C の n_program_run と同じ）：
        // cargo run、ビルドスクリプト、rustc が組んだプログラムは、インストールされていない文書のイメージで、起動に
        // この権利が要る。子は能力を種類で引く（n_cap_find）ので、渡した番号の後ろに足す。
        let execute = unsafe { libc::n_cap_find(libc::KABI_CAP_EXECUTE) } as RawHandle;
        if execute >= 0 && !handles.contains(&execute) {
            handles.push(execute);
        }

        let argument_pointers: Vec<*const c_char> =
            arguments.iter().map(|a| a.as_ptr()).chain([crate::ptr::null()]).collect();
        let environment_pointers: Vec<*const c_char> =
            environment.iter().map(|e| e.as_ptr()).chain([crate::ptr::null()]).collect();
        let mut launch = libc::kabi_launch {
            arguments: argument_pointers.as_ptr(),
            environment: environment_pointers.as_ptr(),
            handles: handles.as_ptr(),
            argument_count: arguments.len() as u32,
            environment_count: environment.len() as u32,
            handle_count: handles.len() as u32,
            folder: folder.as_ref().map_or(crate::ptr::null(), |f| f.as_ptr()),
            input: h0,
            output: h1,
            log: h2,
            interrupts: -1,
            identity_grant: -1,
            ..Default::default()
        };
        // 子のどの流れが端末へつながるか（このアプリの端末の流れを渡したもの）。
        launch.terminal = unsafe { libc::n_launch_terminal(&launch) };
        let app = unsafe { libc::n_app_launch(path.as_ptr(), &launch) };
        // 子は自分の参照を持つ：新しい管の子の端はここで閉じる。
        drop((k0, k1, k2));
        let app = cvt(app as libc::n_result)?;
        // SAFETY: n_app_launch が開いたアプリのハンドルで、ほかに持ち主は無い。
        let handle = unsafe { OwnedHandle::from_raw_handle(app as RawHandle) };
        Ok((Process { handle, status: None }, ours))
    }
}

fn nul_error() -> io::Error {
    io::const_error!(io::ErrorKind::InvalidInput, "nul byte found in provided data")
}

fn cstring(s: &OsStr) -> io::Result<CString> {
    CString::new(s.as_encoded_bytes()).map_err(|_| nul_error())
}

impl Stdio {
    /// 子の標準の流れ `which` に渡すハンドル（負の値：無し）。新しい管はこのアプリの端を `ours` へ
    /// 渡し、子の端を返す（起動まで開いておき、起動の後に閉じる）。文書と管の端は `Command` が持ち続ける。
    fn child_end(&self, which: Standard, ours: &mut dyn FnMut(Pipe)) -> io::Result<(RawHandle, Option<Pipe>)> {
        Ok(match self {
            Stdio::Inherit => (which.raw(), None),
            Stdio::Null => (-1, None),
            Stdio::ParentStdio(parent) => (parent.raw(), None),
            Stdio::MakePipe => {
                let (mine, theirs) = pipe()?;
                ours(mine);
                (theirs.as_handle().as_raw_handle(), Some(theirs))
            }
            Stdio::File(file) => (file.as_handle().as_raw_handle(), None),
            Stdio::Pipe(stream) => (stream.raw(), None),
        })
    }
}

pub fn output(cmd: &mut Command) -> io::Result<(ExitStatus, Vec<u8>, Vec<u8>)> {
    let (mut process, mut pipes) = cmd.spawn(Stdio::MakePipe, false)?;
    drop(pipes.stdin.take());
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    match (pipes.stdout.take(), pipes.stderr.take()) {
        (None, None) => {}
        (Some(out), None) => {
            out.read_to_end(&mut stdout)?;
        }
        (None, Some(err)) => {
            err.read_to_end(&mut stderr)?;
        }
        (Some(out), Some(err)) => read_output(out, &mut stdout, err, &mut stderr)?,
    }
    let status = process.wait()?;
    Ok((status, stdout, stderr))
}

impl From<ChildPipe> for Stdio {
    fn from(pipe: ChildPipe) -> Stdio {
        Stdio::Pipe(pipe.share())
    }
}

impl From<io::Stdout> for Stdio {
    fn from(_: io::Stdout) -> Stdio {
        Stdio::ParentStdio(Standard::Output)
    }
}

impl From<io::Stderr> for Stdio {
    fn from(_: io::Stderr) -> Stdio {
        Stdio::ParentStdio(Standard::Log)
    }
}

impl From<File> for Stdio {
    fn from(file: File) -> Stdio {
        Stdio::File(file)
    }
}

impl fmt::Debug for Stdio {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Stdio::Inherit => f.write_str("Inherit"),
            Stdio::Null => f.write_str("Null"),
            Stdio::MakePipe => f.write_str("MakePipe"),
            Stdio::ParentStdio(h) => f.debug_tuple("ParentStdio").field(h).finish(),
            Stdio::File(file) => f.debug_tuple("File").field(file).finish(),
            Stdio::Pipe(stream) => f.debug_tuple("Pipe").field(stream).finish(),
        }
    }
}

impl fmt::Debug for Command {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if f.alternate() {
            let mut debug_command = f.debug_struct("Command");
            debug_command.field("program", &self.program).field("args", &self.args);
            if !self.env.is_unchanged() {
                debug_command.field("env", &self.env);
            }
            if self.cwd.is_some() {
                debug_command.field("cwd", &self.cwd);
            }
            if self.stdin.is_some() {
                debug_command.field("stdin", &self.stdin);
            }
            if self.stdout.is_some() {
                debug_command.field("stdout", &self.stdout);
            }
            if self.stderr.is_some() {
                debug_command.field("stderr", &self.stderr);
            }
            debug_command.finish()
        } else {
            if let Some(ref cwd) = self.cwd {
                write!(f, "cd {cwd:?} && ")?;
            }
            for (key, value_opt) in self.get_envs() {
                if let Some(value) = value_opt {
                    write!(f, "{}={value:?} ", key.to_string_lossy())?;
                }
            }
            if self.program != self.args[0] {
                write!(f, "[{:?}] ", self.program)?;
            }
            write!(f, "{:?}", self.args[0])?;
            for arg in &self.args[1..] {
                write!(f, " {:?}", arg)?;
            }
            Ok(())
        }
    }
}

/// アプリの終わり方（`n_app_result` の `struct kabi_app_end`）。成功は自分で code 0 で終わった時だけ。
#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub struct ExitStatus(AppEnd);

/// `ExitStatus::default` は成功。
impl Default for ExitStatus {
    fn default() -> ExitStatus {
        ExitStatus(AppEnd::Exited(0))
    }
}

impl ExitStatus {
    pub fn from_app_end(end: AppEnd) -> ExitStatus {
        ExitStatus(end)
    }

    pub fn app_end(&self) -> AppEnd {
        self.0
    }

    pub fn exit_ok(&self) -> Result<(), ExitStatusError> {
        if self.0 == AppEnd::Exited(0) { Ok(()) } else { Err(ExitStatusError(self.0)) }
    }

    /// 自分で終わった時の code。落ちた、打ち切った、止められたアプリは code を持たない。
    pub fn code(&self) -> Option<i32> {
        match self.0 {
            AppEnd::Exited(code) => Some(code),
            _ => None,
        }
    }
}

impl fmt::Display for ExitStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

/// 成功でない終わり方。
#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub struct ExitStatusError(AppEnd);

impl Into<ExitStatus> for ExitStatusError {
    fn into(self) -> ExitStatus {
        ExitStatus(self.0)
    }
}

impl ExitStatusError {
    pub fn code(self) -> Option<NonZero<i32>> {
        match self.0 {
            AppEnd::Exited(code) => NonZero::new(code),
            _ => None,
        }
    }
}

/// `n_app_result` が書いた終わり方を読む。核と libc の世代は起動の時に合わせてあるので、知らない値は
/// 核の誤りで、待ちの誤りとして返す。
fn read_end(end: &libc::kabi_app_end) -> io::Result<AppEnd> {
    let unknown = || io::const_error!(io::ErrorKind::InvalidData, "n_app_result wrote an unknown end");
    let place = |at: &libc::kabi_app_place| AppPlace { thread: at.thread, instruction: at.rip, cpu: at.cpu };
    let u = &end.anon1;
    // SAFETY: kind が、核が union のどの欄を書いたかを言う。
    Ok(unsafe {
        match end.kind {
            libc::KABI_APP_END_EXITED => AppEnd::Exited(u.exited.code),
            libc::KABI_APP_END_ABORTED => AppEnd::Aborted { thread: u.aborted.thread, from: u.aborted.from },
            libc::KABI_APP_END_FAULT => AppEnd::Fault {
                at: place(&u.fault.at),
                address: u.fault.address,
                error: u.fault.error,
                vector: u.fault.vector,
            },
            libc::KABI_APP_END_RESOURCE => AppEnd::Resource {
                at: place(&u.resource.at),
                address: u.resource.address,
                resource: match u.resource.resource {
                    libc::KABI_APP_RESOURCE_STACK => AppResource::Stack,
                    libc::KABI_APP_RESOURCE_MEMORY => AppResource::Memory(match u.resource.region {
                        libc::KABI_APP_REGION_IMAGE => AppRegion::Image,
                        libc::KABI_APP_REGION_STACK => AppRegion::Stack,
                        libc::KABI_APP_REGION_SHARED => AppRegion::Shared,
                        libc::KABI_APP_REGION_RESERVED => AppRegion::Reserved,
                        _ => return Err(unknown()),
                    }),
                    _ => return Err(unknown()),
                },
            },
            libc::KABI_APP_END_FOREIGN_CALL => {
                AppEnd::ForeignCall { at: place(&u.foreign_call.at), call: u.foreign_call.call }
            }
            libc::KABI_APP_END_STOPPED => AppEnd::Stopped {
                reason: match u.stopped.reason {
                    libc::KABI_APP_STOP_ASKED => AppStopReason::Asked,
                    libc::KABI_APP_STOP_SESSION => AppStopReason::Session,
                    libc::KABI_APP_STOP_POWER => AppStopReason::Power,
                    _ => return Err(unknown()),
                },
                by_app: u.stopped.by_app,
                by_program: u.stopped.by_program.map(|c| c as u8),
                asked_app: u.stopped.asked_app,
            },
            _ => return Err(unknown()),
        }
    })
}

#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub struct ExitCode(u8);

impl ExitCode {
    pub const SUCCESS: ExitCode = ExitCode(0);
    pub const FAILURE: ExitCode = ExitCode(1);

    pub fn as_i32(&self) -> i32 {
        self.0 as i32
    }
}

impl From<u8> for ExitCode {
    fn from(code: u8) -> Self {
        Self(code)
    }
}

pub struct Process {
    handle: OwnedHandle,
    /// 一度読んだ終わり方（記録はハンドルが閉じるまで残るが、読み直さない）。
    status: Option<ExitStatus>,
}

impl Process {
    pub fn as_handle(&self) -> BorrowedHandle<'_> {
        use crate::os::nocturne::io::AsHandle;
        self.handle.as_handle()
    }

    pub fn id(&self) -> u32 {
        unsafe { libc::n_app_id(self.handle.as_raw_handle()) as u32 }
    }

    /// 子と、子が起こしたアプリを全部止める（`KABI_APP_STOP_TREE`）。
    pub fn kill(&mut self) -> io::Result<()> {
        if self.status.is_some() {
            return Ok(());
        }
        let r = unsafe { libc::n_app_stop(self.handle.as_raw_handle(), libc::KABI_APP_STOP_TREE as i32) };
        // もう終わっていれば止めるものは無い。
        if failed_with(r, libc::KABI_ERR_NO_APP) { Ok(()) } else { cvt(r).map(|_| ()) }
    }

    fn result(&mut self, deadline: u64) -> io::Result<Option<ExitStatus>> {
        if let Some(status) = self.status {
            return Ok(Some(status));
        }
        let mut end = libc::kabi_app_end::default();
        let r = unsafe { libc::n_app_result(self.handle.as_raw_handle(), deadline, &mut end) };
        if failed_with(r, libc::KABI_ERR_NOT_READY) || failed_with(r, libc::KABI_ERR_TIMEOUT) {
            return Ok(None);
        }
        if r < 0 {
            return Err(error(r));
        }
        self.status = Some(ExitStatus(read_end(&end)?));
        Ok(self.status)
    }

    pub fn wait(&mut self) -> io::Result<ExitStatus> {
        loop {
            if let Some(status) = self.result(libc::KABI_CLOCK_NEVER)? {
                return Ok(status);
            }
        }
    }

    /// 期限 0 は過ぎた期限：待たずに見る。
    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.result(0)
    }
}

pub struct CommandArgs<'a> {
    iter: crate::slice::Iter<'a, OsString>,
}

impl<'a> Iterator for CommandArgs<'a> {
    type Item = &'a OsStr;
    fn next(&mut self) -> Option<&'a OsStr> {
        self.iter.next().map(|os| &**os)
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.iter.size_hint()
    }
}

impl<'a> ExactSizeIterator for CommandArgs<'a> {
    fn len(&self) -> usize {
        self.iter.len()
    }
    fn is_empty(&self) -> bool {
        self.iter.is_empty()
    }
}

impl<'a> fmt::Debug for CommandArgs<'a> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.iter.clone()).finish()
    }
}

/// 二つの管を同時に読む：子がどちらかを満たして止まらないように、イベント待ち行列で両方を待つ。
pub fn read_output(
    out: ChildPipe,
    stdout: &mut Vec<u8>,
    err: ChildPipe,
    stderr: &mut Vec<u8>,
) -> io::Result<()> {
    let q = cvt(unsafe { libc::n_events_create() } as libc::n_result)?;
    // SAFETY: n_events_create が開いたハンドル。
    let q = unsafe { OwnedHandle::from_raw_handle(q as RawHandle) };
    let interest = libc::KABI_EVENT_RECEIVABLE | libc::KABI_EVENT_CLOSED;
    let pipes = [(&out, 0u64), (&err, 1u64)];
    for (pipe, token) in pipes {
        cvt(unsafe {
            libc::n_events_watch(q.as_raw_handle(), pipe.as_handle().as_raw_handle(), interest, token)
        })?;
    }
    let mut open = [true, true];
    let mut events = [libc::kabi_event::default(); 2];
    while open[0] || open[1] {
        let n = cvt(unsafe {
            libc::n_events_wait(q.as_raw_handle(), events.as_mut_ptr(), events.len(), libc::KABI_CLOCK_NEVER)
        })? as usize;
        for e in &events[..n] {
            let i = e.token as usize;
            if !open[i] {
                continue;
            }
            let (pipe, buf) = if i == 0 { (&out, &mut *stdout) } else { (&err, &mut *stderr) };
            if !pipe.read_available(buf)? {
                open[i] = false;
                cvt(unsafe { libc::n_events_unwatch(q.as_raw_handle(), e.token) })?;
            }
        }
    }
    Ok(())
}

pub fn getpid() -> u32 {
    unsafe { libc::n_app_self() as u32 }
}
