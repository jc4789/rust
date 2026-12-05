//! 標準の入出力：起動フレーム（`STD_LAUNCH_SCHEMA`）で渡された入力・出力・記録の流れ。
//!
//! 管（チャンネル）やファイルが渡されればそこへ読み書きし、標準出力・標準エラーにハンドルが渡されていない時は
//! OS の `"systemlog"` へ `n_log` で書く。標準入力が無い時は EOF（0）を返す。読み書きは `sys::pal::stream`。

use crate::io::{self, IoSlice};
use crate::sys::pal::stream::{Standard, Stream};

static STDIN: Stream = Stream::stdio(Standard::Input);
static STDOUT: Stream = Stream::stdio(Standard::Output);
static STDERR: Stream = Stream::stdio(Standard::Log);

pub struct Stdin;
pub struct Stdout;
pub struct Stderr;

impl Stdin {
    pub const fn new() -> Stdin {
        Stdin
    }
}

impl io::Read for Stdin {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        STDIN.read(buf)
    }
}

impl Stdout {
    pub const fn new() -> Stdout {
        Stdout
    }
}

impl io::Write for Stdout {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        STDOUT.write(buf)
    }

    fn write_vectored(&mut self, bufs: &[IoSlice<'_>]) -> io::Result<usize> {
        io::default_write_vectored(|b| self.write(b), bufs)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Stderr {
    pub const fn new() -> Stderr {
        Stderr
    }
}

impl io::Write for Stderr {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        STDERR.write(buf)
    }

    fn write_vectored(&mut self, bufs: &[IoSlice<'_>]) -> io::Result<usize> {
        io::default_write_vectored(|b| self.write(b), bufs)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub const STDIN_BUF_SIZE: usize = crate::sys::io::DEFAULT_BUF_SIZE;

pub fn is_ebadf(err: &io::Error) -> bool {
    err.raw_os_error() == Some(libc::N_ERR_NO_HANDLE as i32)
}

pub fn panic_output() -> Option<impl io::Write> {
    Some(Stderr::new())
}
