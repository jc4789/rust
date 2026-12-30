//! プロセスの起動：`n_process_launch` と、OS のコマンドの起動のフレーム（`N_COMMAND_START_SCHEMA`）。
//!
//! fork と exec は無い。子は、型付きの引数、作業ディレクトリーのノード、入力と出力のチャンネルを受けるので、どの言語の
//! プログラムも起こせる。触れてよいノードは、このプロセスが起動の時に借りた物を、同じ権利で貸す。環境変数と、番号で渡す
//! ハンドルは、Rust のプロセスだけが読む続き（`Extra`）で渡す。
//!
//! 子の出力のチャンネルは一つで、標準エラーの文字は旗で分かる。標準出力と標準エラーの行き先が親の同じ流れでない時は、
//! 中継のスレッドが分ける。終わりはプロセスのハンドルを見張り（`N_PROCESS_ENDED`）、問い `"end"` で読む。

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
use crate::sys::stdio::{Stderr, Stdout};
use crate::sys::pal::{
    EXTRA_MARK, Extra, align_up_8, c_bytes, complete_path, create_cq, cvt, cwd_bytes,
    duplicate_with, failed_with, handle_access, handle_type_name, lendable_nodes, n_text,
    open_folder, open_store, program_path, query_record, resolve_parent, startup, startup_info,
};
use crate::sys::pipe::{Pipe, pipe};
use crate::thread::{Builder, JoinHandle};
use crate::{fmt, io, slice};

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
    /// 書いた物は消え、読む物は無い。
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

    /// 起動するプログラムのノードと、入口のイメージの名前（空なら、ノードが宣言する入口）。名前だけのプログラムは、この
    /// プログラムの隣から探す。
    fn resolve_program(&self) -> io::Result<(OwnedHandle, Vec<u8>)> {
        let name = Path::new(&self.program);
        let mut full = complete_path(name)?;
        if name.parent().is_some_and(|folder| folder.as_os_str().is_empty()) {
            full = program_path()?;
            full.push(b'\\');
            full.extend_from_slice(self.program.as_encoded_bytes());
        }
        let launch = libc::N_STORE_ACCESS_LAUNCH;
        if let Ok(node) = open_store(&full, launch, 0, None)
            && handle_type_name(node.as_raw_handle())? != c_bytes(libc::N_TYPE_FILE)
        {
            return Ok((node, Vec::new()));
        }
        let (folder, mut image) = resolve_parent(&full, false)?;
        if open_store(&full, libc::N_STORE_ACCESS_READ, 0, None).is_err() {
            image.extend_from_slice(b".NOS");
            full.extend_from_slice(b".NOS");
            open_store(&full, libc::N_STORE_ACCESS_READ, 0, None)?;
        }
        let folder = crate::sys::pal::handle_path(folder.as_raw_handle())?;
        Ok((open_store(&folder, launch, 0, None)?, image))
    }

    pub fn spawn(&mut self, default: Stdio, needs_stdin: bool) -> io::Result<(Process, StdioPipes)> {
        let (program, image) = self.resolve_program()?;
        let folder = match &self.cwd {
            Some(dir) => complete_path(Path::new(dir))?,
            None => cwd_bytes()?,
        };
        let folder_node = match open_folder(&folder) {
            Ok(node) => Some(node),
            Err(e) if self.cwd.is_some() => return Err(e),
            Err(_) => None,
        };

        let stdin = self.stdin.as_ref().unwrap_or(if needs_stdin { &default } else { &Stdio::Null });
        let stdout = self.stdout.as_ref().unwrap_or(&default);
        let stderr = self.stderr.as_ref().unwrap_or(&default);
        let mut ours = StdioPipes { stdin: None, stdout: None, stderr: None };
        let input = stdin.input(&mut |pipe| ours.stdin = Some(pipe))?;
        let output = ChildOutput::new(
            stdout.sink(Standard::Output, &mut |pipe| ours.stdout = Some(pipe))?,
            stderr.sink(Standard::Log, &mut |pipe| ours.stderr = Some(pipe))?,
        )?;

        let mut attached: Vec<libc::n_handle> = Vec::new();
        let mut attach = |handle: libc::n_handle| -> u64 {
            if handle <= 0 {
                return 0;
            }
            let at = attached.iter().position(|&h| h == handle).unwrap_or_else(|| {
                attached.push(handle);
                attached.len() - 1
            });
            at as u64 + 1
        };
        let mut start = libc::n_command_start {
            flags: if input.handle() > 0 { libc::N_COMMAND_START_PIPE_IN } else { 0 },
            cwd: attach(folder_node.as_ref().map_or(0, |node| node.as_raw_handle())),
            out: attach(output.handle),
            in_: attach(input.handle()),
            volume: attach(startup_info().volume),
            ..Default::default()
        };
        for node in lendable_nodes() {
            attach(node);
        }
        // 引数がこのプログラムのノードの中を指すなら、読むだけの権利で貸す。
        let own = self.own_node_for_child()?;
        if let Some(own) = &own {
            attach(own.as_raw_handle());
        }
        let passed: Vec<[u64; 2]> =
            self.passed.iter().map(|&(number, handle)| [number as u64, attach(handle)]).collect();

        let mut frame = LaunchFrame::new();
        let mut items = Vec::with_capacity(self.args.len() - 1);
        for argument in &self.args[1..] {
            items.push(libc::n_command_arg {
                kind: libc::N_COMMAND_ARG_TEXT,
                text: frame.add(argument.as_encoded_bytes()),
                ..Default::default()
            });
        }
        start.args = frame.add(&items);
        start.cwd_path = frame.add(&folder);
        let mut environment = Vec::new();
        for (name, value) in self.env.capture() {
            let mut item = name.into_encoded_bytes();
            item.push(b'=');
            item.extend_from_slice(value.as_encoded_bytes());
            push_item(&mut environment, &item)?;
        }
        if !environment.is_empty() || !passed.is_empty() {
            let extra = Extra {
                environment: frame.add(&environment),
                passed: frame.add(&passed),
                mark: EXTRA_MARK,
            };
            frame.add(&[extra]);
        }
        let words = frame.finish(start);

        let relay = output.start()?;
        let launch = libc::n_launch {
            bytes: size_of::<libc::n_launch>() as u64,
            program: program.as_raw_handle(),
            job: startup().job,
            frame: words.as_ptr().cast(),
            frame_bytes: size_of_val(words.as_slice()) as u64,
            handles: attached.as_ptr(),
            handle_count: attached.len() as u64,
            failure: ptr::null_mut(),
            failure_bytes: 0,
            image: n_text(&image),
        };
        let mut child: libc::n_handle = 0;
        let r = unsafe { libc::n_process_launch(&launch, &mut child) };
        // 子は自分の参照を持つ。チャンネルの子の端は、ここで閉じる。
        drop(input);
        let relay = relay.launched();
        cvt(r)?;
        // SAFETY: n_process_launch が開いたプロセスのハンドルで、ほかに持ち主は無い。
        let handle = unsafe { OwnedHandle::from_raw_handle(child) };
        Ok((Process { handle, status: None, relay }, ours))
    }

    /// 引数がこのプログラムのノードの中のパスを含むなら、そのノードを読むだけの権利で。
    fn own_node_for_child(&self) -> io::Result<Option<OwnedHandle>> {
        let own = program_path()?;
        let mentions = |argument: &OsString| {
            argument
                .as_encoded_bytes()
                .windows(own.len().max(1))
                .any(|part| part.eq_ignore_ascii_case(&own))
        };
        if own.is_empty() || !self.args[1..].iter().any(mentions) {
            return Ok(None);
        }
        let node = startup().program;
        let access = handle_access(node)? & (libc::N_STORE_ACCESS_READ | libc::N_ACCESS_COMMON);
        duplicate_with(node, access).map(Some)
    }
}

/// 起動のフレーム。中身は、コマンドの起動の構造体と、その後ろに足した並び。
struct LaunchFrame(Vec<u8>);

impl LaunchFrame {
    const HEAD: usize = size_of::<libc::n_frame>();
    const FIXED: usize = size_of::<libc::n_command_start>();

    fn new() -> LaunchFrame {
        LaunchFrame(vec![0; Self::HEAD + Self::FIXED])
    }

    /// 並びを足し、その場所を返す。
    fn add<T: Copy>(&mut self, list: &[T]) -> libc::n_frame_slice {
        if list.is_empty() {
            return libc::n_frame_slice::default();
        }
        let at = self.0.len() as u64;
        // SAFETY: list の全部のバイトを読む。T は埋め草の無い、整数だけの構造体か byte。
        self.0.extend_from_slice(unsafe {
            slice::from_raw_parts(list.as_ptr().cast::<u8>(), size_of_val(list))
        });
        self.0.resize(align_up_8(self.0.len()), 0);
        libc::n_frame_slice { at, count: list.len() as u64 }
    }

    /// 頭と構造体を書いた、8 byte の境から始まるフレーム。
    fn finish(self, start: libc::n_command_start) -> Vec<u64> {
        let mut words = vec![0u64; self.0.len() / size_of::<u64>()];
        let payload = (self.0.len() - Self::HEAD) as u64;
        let frame = words.as_mut_ptr().cast::<u8>();
        // SAFETY: words は self.0 と同じ大きさで、頭と構造体は new が空けた所に入る。
        unsafe {
            ptr::copy_nonoverlapping(self.0.as_ptr(), frame, self.0.len());
            frame.cast::<libc::n_frame>().write(libc::n_frame_head(
                libc::N_COMMAND_START_SCHEMA,
                Self::FIXED as u64,
                payload,
                0,
            ));
            frame.add(Self::HEAD).cast::<libc::n_command_start>().write(start);
        }
        words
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

/// 子の入力のチャンネル。
enum ChildInput {
    None,
    Borrowed(RawHandle),
    Shared(Arc<Stream>),
    End(Pipe),
}

impl ChildInput {
    /// 子へ渡すハンドル。無ければ 0。
    fn handle(&self) -> RawHandle {
        match self {
            ChildInput::None => 0,
            ChildInput::Borrowed(handle) => (*handle).max(0),
            ChildInput::Shared(stream) => stream.raw(),
            ChildInput::End(pipe) => pipe.as_handle().as_raw_handle(),
        }
    }
}

/// 子の標準出力か標準エラーの行き先。
enum Sink {
    Parent(Standard),
    Nowhere,
    File(File),
    Stream(Arc<Stream>),
}

impl Sink {
    fn write(&self, mut bytes: &[u8]) -> io::Result<()> {
        while !bytes.is_empty() {
            let n = match self {
                Sink::Parent(Standard::Log) => io::Write::write(&mut Stderr::new(), bytes)?,
                Sink::Parent(_) => io::Write::write(&mut Stdout::new(), bytes)?,
                Sink::Nowhere => return Ok(()),
                Sink::File(file) => file.write(bytes)?,
                Sink::Stream(stream) => stream.write(bytes)?,
            };
            bytes = &bytes[n..];
        }
        Ok(())
    }

    /// 中身を読む相手がこのプロセスの外にいるか、ファイルか：子の終わりを待つ者は、書き終わりも待つ。
    fn is_waited(&self) -> bool {
        matches!(self, Sink::Parent(_) | Sink::File(_))
    }
}

/// 子の出力のチャンネル。
struct ChildOutput {
    /// 子へ渡すハンドル。
    handle: RawHandle,
    split: Option<Split>,
}

/// 一つのチャンネルの出力を、二つの行き先に分ける。
struct Split {
    ours: Stream,
    theirs: OwnedHandle,
    out: Sink,
    err: Sink,
}

/// 動いている中継。
struct Relay {
    theirs: Option<OwnedHandle>,
    waited: Option<JoinHandle<()>>,
}

impl ChildOutput {
    fn new(out: Sink, err: Sink) -> io::Result<ChildOutput> {
        if let (Sink::Parent(Standard::Output), Sink::Parent(Standard::Log)) = (&out, &err) {
            return Ok(ChildOutput { handle: Standard::Output.raw().max(0), split: None });
        }
        let (mut a, mut b): (libc::n_handle, libc::n_handle) = (0, 0);
        cvt(unsafe { libc::n_channel_create(startup().job, &mut a, &mut b) })?;
        // SAFETY: n_channel_create が開いた二つのハンドルで、ほかに持ち主は無い。
        let (ours, theirs) =
            unsafe { (OwnedHandle::from_raw_handle(a), OwnedHandle::from_raw_handle(b)) };
        let split = Split { ours: Stream::owned(ours), theirs, out, err };
        Ok(ChildOutput { handle: b, split: Some(split) })
    }

    /// 中継を始める。子の端が閉じれば、チャンネルに残った物を送り終えて止まる。
    fn start(self) -> io::Result<Relay> {
        let Some(Split { ours, theirs, out, err }) = self.split else {
            return Ok(Relay { theirs: None, waited: None });
        };
        let waited = out.is_waited() || err.is_waited();
        let thread = Builder::new().spawn(move || {
            while let Ok(Some(message)) = ours.receive(true) {
                // 行き先が閉じていれば、その分は捨てる。子は止めない。
                let _ = if message.log { err.write(&message.bytes) } else { out.write(&message.bytes) };
            }
        })?;
        Ok(Relay { theirs: Some(theirs), waited: waited.then_some(thread) })
    }
}

impl Relay {
    /// 子が起動した：このプロセスの持つ子の端を閉じ、子の終わりと一緒に待つスレッドを返す。
    fn launched(self) -> Option<JoinHandle<()>> {
        drop(self.theirs);
        self.waited
    }
}

impl Stdio {
    /// 子の標準入力。新しい管は、このプロセスの端を `ours` へ渡す。
    fn input(&self, ours: &mut dyn FnMut(Pipe)) -> io::Result<ChildInput> {
        Ok(match self {
            Stdio::Inherit | Stdio::ParentStdio(Standard::Input) => {
                ChildInput::Borrowed(Standard::Input.raw())
            }
            Stdio::Null | Stdio::ParentStdio(_) => ChildInput::None,
            Stdio::MakePipe => {
                let (mine, theirs) = pipe()?;
                ours(mine);
                ChildInput::End(theirs)
            }
            Stdio::File(file) => {
                let (mine, theirs) = pipe()?;
                let file = file.duplicate()?;
                Builder::new().spawn(move || {
                    let mut chunk = vec![0; 1 << 16];
                    while let Ok(n @ 1..) = file.read(&mut chunk) {
                        if Sink::Stream(mine.share()).write(&chunk[..n]).is_err() {
                            break;
                        }
                    }
                })?;
                ChildInput::End(theirs)
            }
            Stdio::Pipe(stream) => ChildInput::Shared(stream.clone()),
        })
    }

    /// 子の標準出力か標準エラー（`which`）の行き先。新しい管は、このプロセスの端を `ours` へ渡す。
    fn sink(&self, which: Standard, ours: &mut dyn FnMut(Pipe)) -> io::Result<Sink> {
        Ok(match self {
            Stdio::Inherit => Sink::Parent(which),
            Stdio::ParentStdio(parent) => Sink::Parent(*parent),
            Stdio::Null => Sink::Nowhere,
            Stdio::MakePipe => {
                let (mine, theirs) = pipe()?;
                ours(mine);
                Sink::Stream(theirs.share())
            }
            Stdio::File(file) => Sink::File(file.duplicate()?),
            Stdio::Pipe(stream) => Sink::Stream(stream.clone()),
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
    query_record::<libc::n_process_info>(
        handle,
        c_bytes(libc::N_PROCESS_QUERY_INFO),
        libc::N_PROCESS_INFO_SCHEMA,
    )
    .map_or(0, |info| info.number as u32)
}

pub struct Process {
    handle: OwnedHandle,
    /// 一度読んだ終わり方（記録はハンドルが閉じるまで残るが、読み直さない）。
    status: Option<ExitStatus>,
    /// 子の出力を、このプロセスの出力かファイルへ書いているスレッド。
    relay: Option<JoinHandle<()>>,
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
        let end = match query_record::<libc::n_process_end>(
            self.handle.as_raw_handle(),
            c_bytes(libc::N_PROCESS_QUERY_END),
            libc::N_PROCESS_END_SCHEMA,
        ) {
            Ok(end) => end,
            Err(e) if e.raw_os_error() == Some(libc::N_ERR_NOT_READY as i32) => return Ok(None),
            Err(e) => return Err(e),
        };
        let status = ExitStatus(read_end(&end)?);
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
                if let Some(relay) = self.relay.take() {
                    let _ = relay.join();
                }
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
