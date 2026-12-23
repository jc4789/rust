//! プロセスの起動（docs/nocturne-native-abi.md §5）：`n_process_launch` と `struct n_launch`。
//!
//! fork と exec は無い。子は `STD_LAUNCH_SCHEMA` の起動 `NFrame` と添付ハンドルで引数、環境、作業
//! ディレクトリー、標準の入出力、引き渡すハンドルを受ける。管はチャンネルの対（`sys::pipe`）。終わりは
//! プロセスのハンドルを見張り（`N_PROCESS_ENDED`）、問い `"end"`（`N_PROCESS_END_SCHEMA`）で読む。

use super::env::{CommandEnv, CommandEnvs, CommandResolvedEnvs};
pub use crate::ffi::OsString as EnvKey;
use crate::ffi::{OsStr, OsString};
use crate::mem::size_of;
use crate::num::NonZero;
use crate::os::nocturne::io::{AsHandle, AsRawHandle, BorrowedHandle, FromRawHandle, OwnedHandle, RawHandle};
use crate::os::nocturne::process::{AppEnd, AppPlace, AppRegion, AppResource, AppStopReason};
use crate::path::Path;
use crate::process::StdioPipes;
use crate::ptr;
use crate::sync::Arc;
use crate::sys::fs::File;
use crate::sys::pal::stream::{Standard, Stream};
use crate::sys::pal::{
    STD_LAUNCH_SCHEMA, StdLaunchPayload, align_up_8, c_bytes, complete_path, create_cq, cvt,
    cwd_bytes, error_code, failed_with, handle_type_name, n_text, open_store, query_frame,
    resolve_parent, startup,
};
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
    /// 子の番号（0 から上）と、このプロセスのハンドル。
    passed: Vec<(u32, RawHandle)>,
}

pub enum Stdio {
    /// このプロセスの同じ標準の流れ。
    Inherit,
    /// 流れを渡さない：子のその流れは無い。
    Null,
    /// 新しい管。このプロセスの側は `StdioPipes` に入る。
    MakePipe,
    /// このプロセスの標準の出力か記録。
    ParentStdio(Standard),
    /// 呼ぶ側が渡すファイル。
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

    /// `CommandExt::pass_handle`：子の番号 `number` に、このプロセスのハンドル `handle` を渡す。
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

    /// 起動するプログラムのノードハンドルと（入口ファイル指定なら）イメージ名を解決する。
    fn resolve_program(&self) -> io::Result<(OwnedHandle, Vec<u8>)> {
        let full = complete_path(Path::new(&self.program))?;
        // まずノードとして起動権利付きで開くことを試みる。
        if let Ok(h) = open_store(&full, libc::N_STORE_ACCESS_LAUNCH, 0, None) {
            if let Ok(ty) = handle_type_name(h.as_raw_handle()) {
                if ty.as_slice() != c_bytes(libc::N_TYPE_FILE) {
                    return Ok((h, Vec::new()));
                }
            }
        }
        // ファイルパス（例：`C:\Programs\Foo\foo.NOS`）なら親ノードを LAUNCH 権利で開き、ファイル名を image に渡す。
        let (parent_full_node, image_name) = resolve_parent(&full, false)?;
        let parent_path = crate::sys::pal::handle_path(parent_full_node.as_raw_handle())?;
        drop(parent_full_node);
        let program_node = open_store(&parent_path, libc::N_STORE_ACCESS_LAUNCH, 0, None)?;
        Ok((program_node, image_name))
    }

    pub fn spawn(&mut self, default: Stdio, needs_stdin: bool) -> io::Result<(Process, StdioPipes)> {
        let (program_node, image_name) = self.resolve_program()?;

        let mut arguments = Vec::new();
        for a in &self.args {
            push_item(&mut arguments, a.as_encoded_bytes())?;
        }
        let mut environment = Vec::new();
        for (k, v) in self.env.capture() {
            let mut kv = k.into_encoded_bytes();
            kv.push(b'=');
            kv.extend_from_slice(v.as_encoded_bytes());
            push_item(&mut environment, &kv)?;
        }
        let folder = match &self.cwd {
            Some(dir) => complete_path(Path::new(dir))?,
            None => cwd_bytes().unwrap_or_default(),
        };

        let stdin = self.stdin.as_ref().unwrap_or(if needs_stdin { &default } else { &Stdio::Null });
        let stdout = self.stdout.as_ref().unwrap_or(&default);
        let stderr = self.stderr.as_ref().unwrap_or(&default);
        let mut ours = StdioPipes { stdin: None, stdout: None, stderr: None };
        let (h0, k0) = stdin.child_end(Standard::Input, &mut |p| ours.stdin = Some(p))?;
        let (h1, k1) = stdout.child_end(Standard::Output, &mut |p| ours.stdout = Some(p))?;
        let (h2, k2) = stderr.child_end(Standard::Log, &mut |p| ours.stderr = Some(p))?;

        // 添付ハンドル配列を組み立てる（1-based 番号でフレーム内から参照）。
        let mut attached: Vec<libc::n_handle> = Vec::new();
        let mut push_handle = |h: RawHandle| -> u64 {
            if h > 0 {
                attached.push(h);
                attached.len() as u64
            } else {
                0
            }
        };
        let stdin_idx = push_handle(h0);
        let stdout_idx = push_handle(h1);
        let stderr_idx = push_handle(h2);
        let mut passed_pairs: Vec<[u64; 2]> = Vec::with_capacity(self.passed.len());
        for &(num, h) in &self.passed {
            let idx = push_handle(h);
            if idx != 0 {
                passed_pairs.push([num as u64, idx]);
            }
        }

        // `STD_LAUNCH_SCHEMA` の起動 NFrame を組む。
        let head_len = size_of::<libc::n_frame>();
        let fixed_len = size_of::<StdLaunchPayload>();
        let args_at = head_len + fixed_len;
        let env_at = args_at + align_up_8(arguments.len());
        let cwd_at = env_at + align_up_8(environment.len());
        let passed_bytes = passed_pairs.len() * size_of::<[u64; 2]>();
        let passed_at = cwd_at + align_up_8(folder.len());
        let total_len = passed_at + align_up_8(passed_bytes);
        let payload_len = total_len - head_len;

        let mut words = vec![0u64; total_len / size_of::<u64>()];
        let raw = words.as_mut_ptr().cast::<u8>();
        unsafe {
            ptr::write(
                raw.cast::<libc::n_frame>(),
                libc::n_frame_head(STD_LAUNCH_SCHEMA, fixed_len as u64, payload_len as u64, 0),
            );
            ptr::write(
                raw.add(head_len).cast::<StdLaunchPayload>(),
                StdLaunchPayload {
                    args: libc::n_frame_slice {
                        at: if arguments.is_empty() { 0 } else { args_at as u64 },
                        count: arguments.len() as u64,
                    },
                    env: libc::n_frame_slice {
                        at: if environment.is_empty() { 0 } else { env_at as u64 },
                        count: environment.len() as u64,
                    },
                    cwd: libc::n_frame_slice {
                        at: if folder.is_empty() { 0 } else { cwd_at as u64 },
                        count: folder.len() as u64,
                    },
                    stdin_idx,
                    stdout_idx,
                    stderr_idx,
                    passed: libc::n_frame_slice {
                        at: if passed_pairs.is_empty() { 0 } else { passed_at as u64 },
                        count: passed_pairs.len() as u64,
                    },
                },
            );
            if !arguments.is_empty() {
                ptr::copy_nonoverlapping(arguments.as_ptr(), raw.add(args_at), arguments.len());
            }
            if !environment.is_empty() {
                ptr::copy_nonoverlapping(environment.as_ptr(), raw.add(env_at), environment.len());
            }
            if !folder.is_empty() {
                ptr::copy_nonoverlapping(folder.as_ptr(), raw.add(cwd_at), folder.len());
            }
            if !passed_pairs.is_empty() {
                ptr::copy_nonoverlapping(
                    passed_pairs.as_ptr().cast::<u8>(),
                    raw.add(passed_at),
                    passed_bytes,
                );
            }
        }

        let launch = libc::n_launch {
            bytes: size_of::<libc::n_launch>() as u64,
            program: program_node.as_raw_handle(),
            job: startup().job,
            frame: raw.cast::<libc::n_frame>(),
            frame_bytes: total_len as u64,
            handles: if attached.is_empty() { ptr::null() } else { attached.as_ptr() },
            handle_count: attached.len() as u64,
            failure: ptr::null_mut(),
            failure_bytes: 0,
            image: n_text(&image_name),
        };
        let mut child: libc::n_handle = 0;
        let r = unsafe { libc::n_process_launch(&launch, &mut child) };
        // 子は自分の参照を持つ：新しい管の子の端はここで閉じる。
        drop((k0, k1, k2));
        cvt(r)?;
        // SAFETY: n_process_launch が開いたプロセスのハンドルで、ほかに持ち主は無い。
        let handle = unsafe { OwnedHandle::from_raw_handle(child) };
        Ok((Process { handle, status: None }, ours))
    }
}

/// `item` と 0 の byte を `list` に足す。項に 0 の byte があれば区切りと見分けられない。
fn push_item(list: &mut Vec<u8>, item: &[u8]) -> io::Result<()> {
    if item.contains(&0) {
        return Err(io::const_error!(io::ErrorKind::InvalidInput, "nul byte found in provided data"));
    }
    list.extend_from_slice(item);
    list.push(0);
    Ok(())
}

impl Stdio {
    /// 子の標準の流れ `which` に渡すハンドル（0 以下：無し）。新しい管はこのプロセスの端を `ours` へ
    /// 渡し、子の端を返す（起動まで開いておき、起動の後に閉じる）。
    fn child_end(&self, which: Standard, ours: &mut dyn FnMut(Pipe)) -> io::Result<(RawHandle, Option<Pipe>)> {
        Ok(match self {
            Stdio::Inherit => (which.raw(), None),
            Stdio::Null => (0, None),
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

/// プロセスの終わり方（`struct n_process_end`）。成功は自分で code 0 で終わった時だけ。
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

    /// 自分で終わった時の code。落ちた、打ち切った、止められたプロセスは code を持たない。
    pub fn code(&self) -> Option<i32> {
        match self.0 {
            AppEnd::Exited(code) => Some(code as i32),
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
            AppEnd::Exited(code) => NonZero::new(code as i32),
            _ => None,
        }
    }
}

fn read_end(end: &libc::n_process_end) -> io::Result<AppEnd> {
    let unknown = || io::const_error!(io::ErrorKind::InvalidData, "process end query returned unknown kind");
    let place = AppPlace { thread: end.thread, instruction: end.pc, cpu: end.cpu };
    match end.kind {
        libc::N_PROCESS_EXITED => Ok(AppEnd::Exited(end.code)),
        libc::N_PROCESS_ABORTED => Ok(AppEnd::Aborted { thread: end.thread, from: end.address }),
        libc::N_PROCESS_FAULTED => Ok(AppEnd::Fault {
            at: place,
            address: end.address,
            error: end.error,
            vector: end.exception,
        }),
        libc::N_PROCESS_EXHAUSTED => {
            let resource = match end.resource {
                libc::N_RESOURCE_STACK => AppResource::Stack,
                libc::N_RESOURCE_MEMORY => AppResource::Memory(match end.region {
                    libc::N_REGION_IMAGE => AppRegion::Image,
                    libc::N_REGION_STACK => AppRegion::Stack,
                    libc::N_REGION_SECTION => AppRegion::Section,
                    libc::N_REGION_RESERVED => AppRegion::Reserved,
                    _ => AppRegion::Unknown,
                }),
                _ => return Err(unknown()),
            };
            Ok(AppEnd::Resource { at: place, address: end.address, resource })
        }
        libc::N_PROCESS_FOREIGN_CALL => Ok(AppEnd::ForeignCall { at: place, call: end.call }),
        libc::N_PROCESS_STOPPED => {
            let reason = match end.stop {
                libc::N_STOP_TERMINATED => AppStopReason::Terminated,
                libc::N_STOP_JOB => AppStopReason::Job,
                libc::N_STOP_POWER => AppStopReason::Power,
                _ => return Err(unknown()),
            };
            Ok(AppEnd::Stopped { reason, by_volume: end.by_volume, by_node: end.by_node })
        }
        _ => Err(unknown()),
    }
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

fn process_number(handle: libc::n_handle) -> u32 {
    let Ok((buf, _got)) =
        query_frame(handle, c_bytes(libc::N_PROCESS_QUERY_INFO), libc::N_PROCESS_INFO_SCHEMA)
    else {
        return 0;
    };
    let frame = buf.as_ptr().cast::<libc::n_frame>();
    if unsafe { (*frame).payload_bytes } < size_of::<libc::n_process_info>() as u64 {
        return 0;
    }
    let info = unsafe { &*libc::n_frame_payload(frame).cast::<libc::n_process_info>() };
    info.number as u32
}

pub struct Process {
    handle: OwnedHandle,
    /// 一度読んだ終わり方（記録はハンドルが閉じるまで残るが、読み直さない）。
    status: Option<ExitStatus>,
}

impl Process {
    pub fn as_handle(&self) -> BorrowedHandle<'_> {
        self.handle.as_handle()
    }

    pub fn id(&self) -> u32 {
        process_number(self.handle.as_raw_handle())
    }

    /// 子を止める（`N_PROCESS_TERMINATE`）。
    pub fn kill(&mut self) -> io::Result<()> {
        if self.status.is_some() {
            return Ok(());
        }
        let r = unsafe {
            libc::n_handle_call(
                self.handle.as_raw_handle(),
                libc::N_PROCESS_TERMINATE,
                ptr::null_mut(),
                0,
            )
        };
        if failed_with(r, libc::N_ERR_CLOSED) { Ok(()) } else { cvt(r).map(|_| ()) }
    }

    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        if let Some(status) = self.status {
            return Ok(Some(status));
        }
        let (buf, _got) = match query_frame(
            self.handle.as_raw_handle(),
            c_bytes(libc::N_PROCESS_QUERY_END),
            libc::N_PROCESS_END_SCHEMA,
        ) {
            Ok(v) => v,
            Err(e) if e.raw_os_error() == Some(libc::N_ERR_NOT_READY as i32) => return Ok(None),
            Err(e) => return Err(e),
        };
        let frame = buf.as_ptr().cast::<libc::n_frame>();
        if unsafe { (*frame).payload_bytes } < size_of::<libc::n_process_end>() as u64 {
            return Err(error_code(libc::N_ERR_CORRUPT));
        }
        let end = unsafe { &*libc::n_frame_payload(frame).cast::<libc::n_process_end>() };
        let status = ExitStatus(read_end(end)?);
        self.status = Some(status);
        Ok(Some(status))
    }

    pub fn wait(&mut self) -> io::Result<ExitStatus> {
        if let Some(status) = self.status {
            return Ok(status);
        }
        let cq = create_cq()?;
        cvt(unsafe {
            libc::n_handle_watch(
                self.handle.as_raw_handle(),
                libc::N_PROCESS_ENDED,
                cq.as_raw_handle(),
                0,
            )
        })?;
        loop {
            if let Some(status) = self.try_wait()? {
                return Ok(status);
            }
            let mut comp = libc::n_completion::default();
            cvt(unsafe { libc::n_cq_wait(cq.as_raw_handle(), &mut comp, 1, 1, libc::N_CLOCK_NEVER) })?;
        }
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

/// 二つの管を同時に読む：子がどちらかを満たして止まらないように、完了の待ち行列で両方を待つ。
pub fn read_output(
    out: ChildPipe,
    stdout: &mut Vec<u8>,
    err: ChildPipe,
    stderr: &mut Vec<u8>,
) -> io::Result<()> {
    let cq = create_cq()?;
    let interest = libc::N_CHANNEL_RECEIVABLE | libc::N_EVENT_CLOSED;
    cvt(unsafe {
        libc::n_handle_watch(out.as_handle().as_raw_handle(), interest, cq.as_raw_handle(), 0)
    })?;
    cvt(unsafe {
        libc::n_handle_watch(err.as_handle().as_raw_handle(), interest, cq.as_raw_handle(), 1)
    })?;

    let mut open = [true, true];
    // 見張り登録より前に届いていた分・すでに閉じていた分を先に読む。
    if !out.read_available(stdout)? {
        open[0] = false;
        let _ = unsafe {
            libc::n_handle_watch(out.as_handle().as_raw_handle(), 0, cq.as_raw_handle(), 0)
        };
    }
    if !err.read_available(stderr)? {
        open[1] = false;
        let _ = unsafe {
            libc::n_handle_watch(err.as_handle().as_raw_handle(), 0, cq.as_raw_handle(), 1)
        };
    }

    let mut completions = [libc::n_completion::default(); 4];
    while open[0] || open[1] {
        let n = cvt(unsafe {
            libc::n_cq_wait(
                cq.as_raw_handle(),
                completions.as_mut_ptr(),
                completions.len() as u64,
                1,
                libc::N_CLOCK_NEVER,
            )
        })? as usize;
        for c in &completions[..n] {
            let i = c.key as usize;
            if i >= 2 || !open[i] {
                continue;
            }
            let (pipe, buf) = if i == 0 { (&out, &mut *stdout) } else { (&err, &mut *stderr) };
            if !pipe.read_available(buf)? {
                open[i] = false;
                let _ = unsafe {
                    libc::n_handle_watch(pipe.as_handle().as_raw_handle(), 0, cq.as_raw_handle(), i as u64)
                };
            }
        }
    }
    Ok(())
}

pub fn getpid() -> u32 {
    process_number(startup().process)
}
