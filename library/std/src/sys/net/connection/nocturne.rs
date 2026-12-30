//! 網：カーネルの網の級（型 `"net"`）と TCP・UDP のソケット、名前引き。
//!
//! 網の級のハンドルと名前引きは `net.NLIB` から受ける。ソケットを開くことと操作は、型の操作（`n_handle_call`）と
//! `completion_queue` の見張りで行う。IPv4 と IPv6 は、同じ型（`n_net_endpoint`）と同じ操作で扱う。

use crate::fmt;
use crate::io::{self, BorrowedCursor, IoSlice, IoSliceMut};
use crate::mem::{ManuallyDrop, size_of};
use crate::net::{
    IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, SocketAddrV4, SocketAddrV6, ToSocketAddrs,
};
use crate::os::nocturne::io::{
    AsRawHandle, BorrowedHandle, FromRawHandle, IntoRawHandle, OwnedHandle, RawHandle,
};
use crate::ptr;
use crate::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use crate::sync::{Arc, Mutex};
use super::each_addr;
use crate::sys::pal::{create_cq, cvt, duplicate, error_code, failed_with, n_text, unsupported};
use crate::time::Duration;

fn net_reason_error(reason: u64) -> io::Error {
    match reason {
        libc::N_NET_UNREACHABLE => io::Error::from(io::ErrorKind::HostUnreachable),
        libc::N_NET_REFUSED => io::Error::from(io::ErrorKind::ConnectionRefused),
        libc::N_NET_RESET => io::Error::from(io::ErrorKind::ConnectionReset),
        libc::N_NET_ADDRESS_IN_USE => io::Error::from(io::ErrorKind::AddrInUse),
        libc::N_NET_PROHIBITED => io::Error::from(io::ErrorKind::PermissionDenied),
        libc::N_NET_TIMED_OUT => io::Error::from(io::ErrorKind::TimedOut),
        libc::N_NET_GONE => io::Error::from(io::ErrorKind::NetworkDown),
        libc::N_NET_NO_TRANSPORT => io::Error::from(io::ErrorKind::ConnectionRefused),
        libc::N_NET_PARAMETER => io::Error::from(io::ErrorKind::InvalidInput),
        libc::N_NET_TOO_BIG => io::Error::from(io::ErrorKind::InvalidInput),
        _ => io::Error::from(io::ErrorKind::Other),
    }
}

/// 網の級のハンドル（プロセスの終わりまで持つ）。
fn net_class_handle() -> io::Result<libc::n_handle> {
    static NET_CLASS: Mutex<Option<OwnedHandle>> = Mutex::new(None);
    let mut guard = NET_CLASS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(ref h) = *guard {
        return Ok(h.as_raw_handle());
    }
    let mut net: libc::n_handle = 0;
    cvt(unsafe { libc::n_net_open(0, &mut net) })?;
    // SAFETY: n_net_open が開いたハンドルで、ほかに持ち主は無い。
    *guard = Some(unsafe { OwnedHandle::from_raw_handle(net) });
    Ok(net)
}

/// 型の操作 `op` を引数の構造体 `args` で行う。できなければ `-N_ERR_NOT_READY` で、待たない。
fn call<T>(handle: libc::n_handle, op: u64, args: &mut T) -> libc::n_result {
    unsafe { libc::n_handle_call(handle, op, (&raw mut *args).cast(), size_of::<T>() as u64) }
}

fn ip_of(ip: &IpAddr) -> libc::n_net_ip {
    let mut out = libc::n_net_ip::default();
    match ip {
        IpAddr::V4(a) => {
            out.family = libc::N_NET_IPV4;
            out.bytes[..4].copy_from_slice(&a.octets());
        }
        IpAddr::V6(a) => {
            out.family = libc::N_NET_IPV6;
            out.bytes = a.octets();
        }
    }
    out
}

/// std の住所からカーネルの端へ。
fn endpoint(addr: &SocketAddr) -> libc::n_net_endpoint {
    let mut out = libc::n_net_endpoint::default();
    out.ip = ip_of(&addr.ip());
    if let SocketAddr::V6(a) = addr {
        out.ip.zone = u64::from(a.scope_id());
    }
    out.port = u64::from(addr.port());
    out
}

/// カーネルの住所と port から std の住所へ。
fn socket_addr(ip: &libc::n_net_ip, port: u16) -> SocketAddr {
    if ip.family == libc::N_NET_IPV4 {
        let [a, b, c, d, ..] = ip.bytes;
        SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(a, b, c, d), port))
    } else {
        SocketAddr::V6(SocketAddrV6::new(Ipv6Addr::from(ip.bytes), port, 0, ip.zone as u32))
    }
}

fn from_native(e: &libc::n_net_endpoint) -> SocketAddr {
    socket_addr(&e.ip, e.port as u16)
}

/// 時間切れの値（ns、0 は無し）を、呼ぶたびの期限にする。
struct Timeout(AtomicU64);

impl Timeout {
    const fn new() -> Timeout {
        Timeout(AtomicU64::new(0))
    }

    fn set(&self, dur: Option<Duration>) -> io::Result<()> {
        let ns = match dur {
            None => 0,
            Some(d) if d.is_zero() => {
                return Err(io::const_error!(io::ErrorKind::InvalidInput, "cannot set a 0 duration timeout"));
            }
            Some(d) => u64::try_from(d.as_nanos()).unwrap_or(u64::MAX),
        };
        self.0.store(ns, Ordering::Relaxed);
        Ok(())
    }

    fn get(&self) -> Option<Duration> {
        match self.0.load(Ordering::Relaxed) {
            0 => None,
            ns => Some(Duration::from_nanos(ns)),
        }
    }

    fn deadline(&self) -> u64 {
        crate::sys::pal::deadline(self.get())
    }
}

/// `op` を試し、`N_ERR_NOT_READY` かつブロッキングなら `cq` の見張りで `events | N_EVENT_CLOSED` を `deadline` まで待つ。
fn retry_socket<F>(
    handle: libc::n_handle,
    events: u64,
    nonblocking: bool,
    deadline: u64,
    mut try_op: F,
) -> io::Result<u64>
where
    F: FnMut() -> libc::n_result,
{
    let r = try_op();
    if !failed_with(r, libc::N_ERR_NOT_READY) {
        return cvt(r);
    }
    if nonblocking {
        return Err(io::Error::from(io::ErrorKind::WouldBlock));
    }
    let cq = create_cq()?;
    cvt(unsafe { libc::n_handle_watch(handle, events | libc::N_EVENT_CLOSED, cq.as_raw_handle(), 0) })?;
    loop {
        let r = try_op();
        if !failed_with(r, libc::N_ERR_NOT_READY) {
            return cvt(r);
        }
        let mut comp = libc::n_completion::default();
        let got = cvt(unsafe { libc::n_cq_wait(cq.as_raw_handle(), &mut comp, 1, 1, deadline) })?;
        if got == 0 {
            return Err(error_code(libc::N_ERR_TIMEOUT));
        }
    }
}

/// 自分の側の端。
fn local_endpoint(h: libc::n_handle) -> io::Result<SocketAddr> {
    let mut local = libc::n_net_endpoint::default();
    let mut req = libc::n_net_endpoints { local: &mut local, remote: ptr::null_mut() };
    cvt(call(h, libc::N_SOCKET_ENDPOINTS, &mut req))?;
    Ok(from_native(&local))
}

/// 相手の側の端。相手があるのは TCP の接続だけ。
fn remote_endpoint(h: libc::n_handle) -> io::Result<SocketAddr> {
    let mut remote = libc::n_net_endpoint::default();
    let mut req = libc::n_net_endpoints { local: ptr::null_mut(), remote: &mut remote };
    cvt(call(h, libc::N_SOCKET_ENDPOINTS, &mut req))?;
    Ok(from_native(&remote))
}

fn tcp_status(h: libc::n_handle) -> io::Result<libc::n_net_tcp_status> {
    let mut st = libc::n_net_tcp_status::default();
    cvt(call(h, libc::N_TCP_STATUS, &mut st))?;
    Ok(st)
}

/// 受信リングの、このプロセスのマッピング。大きさはリングの 2 倍で、後半は前半と同じページなので、折り返しをまたぐデータも連続して読める。
struct Ring {
    view: *const u8,
    bytes: u64,
}

// SAFETY: マッピングは読み取り専用で、どのスレッドからも同じ内容が読める。
unsafe impl Send for Ring {}

impl Ring {
    /// リングの位置 `position` のバイトのアドレス。
    fn at(&self, position: u64) -> *const u8 {
        self.view.wrapping_add((position % self.bytes) as usize)
    }
}

impl Drop for Ring {
    fn drop(&mut self) {
        unsafe { libc::n_memory_release(0, self.view.cast_mut().cast(), 2 * self.bytes) };
    }
}

struct Connection {
    /// 受信リングのマッピング。`peek` を初めて使う時に作る。データを取り出す側と、マッピングから読む側は、このロックを取る。
    ring: Mutex<Option<Ring>>,
    id: RawHandle,
    read_timeout: Timeout,
    write_timeout: Timeout,
    nonblocking: AtomicBool,
    /// shutdown(Read) の後：読みは終わり（0）。
    read_closed: AtomicBool,
}

impl Connection {
    fn with(id: RawHandle) -> Arc<Connection> {
        Arc::new(Connection {
            ring: Mutex::new(None),
            id,
            read_timeout: Timeout::new(),
            write_timeout: Timeout::new(),
            nonblocking: AtomicBool::new(false),
            read_closed: AtomicBool::new(false),
        })
    }

    fn open(id: RawHandle) -> Arc<Connection> {
        Connection::with(id)
    }

    fn from_handle(handle: OwnedHandle) -> Arc<Connection> {
        Connection::with(handle.into_raw_handle())
    }

    /// 持ち主のハンドル：ほかの写し（`try_clone`）が無ければこのハンドル、あれば同じハンドルの新しい番号。
    fn into_handle(this: Arc<Connection>) -> OwnedHandle {
        let id = match Arc::try_unwrap(this) {
            Ok(alone) => ManuallyDrop::new(alone).id,
            Err(shared) => {
                return duplicate(shared.id)
                    .unwrap_or_else(|e| panic!("the connection's handle cannot be duplicated: {e}"));
            }
        };
        unsafe { OwnedHandle::from_raw_handle(id) }
    }

    fn as_handle(&self) -> BorrowedHandle<'_> {
        unsafe { BorrowedHandle::borrow_raw(self.id) }
    }

    fn raw(&self) -> RawHandle {
        self.id
    }

    fn nonblocking(&self) -> bool {
        self.nonblocking.load(Ordering::Relaxed)
    }

    /// 受けた物を取り出す操作 `op`。
    fn take<T>(&self, op: u64, args: &mut T) -> libc::n_result {
        let _taking = self.ring.lock().unwrap_or_else(|e| e.into_inner());
        call(self.id, op, args)
    }

    /// 受信リングのマッピングを `ring` に用意し、まだ取り出していないデータの先頭の位置を返す。
    fn map_ring<'a>(&self, ring: &'a mut Option<Ring>) -> Result<(&'a Ring, u64), libc::n_result> {
        let mut now = libc::n_net_ring::default();
        let mut req = libc::n_net_ring_map { bytes: 0, out: &mut now };
        let r = call(self.id, libc::N_SOCKET_RING_MAP, &mut req);
        if r < 0 {
            return Err(r);
        }
        // SAFETY: N_SOCKET_RING_MAP が開いたハンドルで、ほかに持ち主は無い。
        let memory = unsafe { OwnedHandle::from_raw_handle(now.memory) };
        if ring.is_none() {
            let mut view = ptr::null_mut();
            let r = unsafe {
                libc::n_section_map(memory.as_raw_handle(), 0, 0, 2 * now.bytes, libc::N_MEMORY_READ, &mut view)
            };
            if r < 0 {
                return Err(r);
            }
            *ring = Some(Ring { view: view.cast_const().cast(), bytes: now.bytes });
        }
        Ok((ring.as_ref().unwrap(), now.consumed))
    }

    /// 受けたバイトを、取り出さずに `buf` へ写す。0 は相手の終わり。
    fn peek_bytes(&self, buf: &mut [u8]) -> libc::n_result {
        let mut ring = self.ring.lock().unwrap_or_else(|e| e.into_inner());
        let (ring, mut position) = match self.map_ring(&mut ring) {
            Ok(mapped) => mapped,
            Err(r) => return r,
        };
        let readable = call(self.id, libc::N_SOCKET_RING_CONSUMED, &mut position);
        if readable <= 0 {
            return readable;
        }
        let n = buf.len().min(readable as usize);
        // SAFETY: position から readable バイトは読め、取り出す側はロックを待つので、上書きされない。
        unsafe { ptr::copy_nonoverlapping(ring.at(position), buf.as_mut_ptr(), n) };
        n as libc::n_result
    }

    /// 閉じた接続の誤りを、終わりの理由（`N_TCP_STATUS` の `reason`）にする。
    fn explained(&self, result: io::Result<u64>) -> io::Result<usize> {
        match result {
            Err(e) if e.raw_os_error() == Some(libc::N_ERR_CLOSED as i32) => Err(match tcp_status(self.id) {
                Ok(st) if st.reason != libc::N_NET_OK => net_reason_error(st.reason),
                _ => e,
            }),
            result => result.map(|n| n as usize),
        }
    }

    /// 今の TCP の選び（`N_TCP_OPTIONS`）。
    fn options(&self) -> io::Result<libc::n_net_tcp_options> {
        let mut was = libc::n_net_tcp_options::default();
        let mut req = libc::n_net_tcp_options_request {
            set: ptr::null(),
            was: &mut was,
            options_bytes: size_of::<libc::n_net_tcp_options>() as u64,
        };
        cvt(call(self.id, libc::N_TCP_OPTIONS, &mut req))?;
        Ok(was)
    }

    /// 選びの一つを変える。輪の大きさは 0（変えない）で渡す。
    fn change_options(&self, change: impl FnOnce(&mut libc::n_net_tcp_options)) -> io::Result<()> {
        let mut set = self.options()?;
        set.send_bytes = 0;
        set.receive_bytes = 0;
        change(&mut set);
        let mut req = libc::n_net_tcp_options_request {
            set: &set,
            was: ptr::null_mut(),
            options_bytes: size_of::<libc::n_net_tcp_options>() as u64,
        };
        cvt(call(self.id, libc::N_TCP_OPTIONS, &mut req)).map(drop)
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        if self.id > 0 {
            unsafe { libc::n_handle_close(self.id) };
        }
    }
}

pub struct TcpStream(Arc<Connection>);

impl TcpStream {
    pub fn connect<A: ToSocketAddrs>(addr: A) -> io::Result<TcpStream> {
        each_addr(addr, |a| TcpStream::connect_until(a, libc::N_CLOCK_NEVER))
    }

    pub fn connect_timeout(addr: &SocketAddr, timeout: Duration) -> io::Result<TcpStream> {
        if timeout.is_zero() {
            return Err(io::const_error!(io::ErrorKind::InvalidInput, "cannot set a 0 duration timeout"));
        }
        TcpStream::connect_until(addr, crate::sys::pal::deadline(Some(timeout)))
    }

    /// 握手が終わるまで待つ。立たなければソケットは閉じてエラーを返す。
    fn connect_until(addr: &SocketAddr, deadline: u64) -> io::Result<TcpStream> {
        let net = net_class_handle()?;
        let mut req = libc::n_net_tcp_connect {
            remote: endpoint(addr),
            local: libc::n_net_endpoint {
                ip: libc::n_net_ip { family: libc::N_NET_ANY, zone: 0, bytes: [0; 16] },
                port: 0,
            },
        };
        let sock_raw = cvt(call(net, libc::N_NET_TCP_CONNECT, &mut req))? as libc::n_handle;
        let sock = unsafe { OwnedHandle::from_raw_handle(sock_raw) };

        let cq = create_cq()?;
        cvt(unsafe {
            libc::n_handle_watch(
                sock.as_raw_handle(),
                libc::N_SOCKET_SENDABLE | libc::N_EVENT_CLOSED,
                cq.as_raw_handle(),
                0,
            )
        })?;
        loop {
            let st = tcp_status(sock.as_raw_handle())?;
            if st.state == libc::N_TCP_CLOSED {
                return Err(if st.reason != libc::N_NET_OK {
                    net_reason_error(st.reason)
                } else {
                    io::Error::from(io::ErrorKind::ConnectionAborted)
                });
            }
            if st.state != libc::N_TCP_SYN_SENT && st.state != libc::N_TCP_SYN_RECEIVED {
                return Ok(TcpStream(Connection::from_handle(sock)));
            }
            let mut comp = libc::n_completion::default();
            let got = cvt(unsafe { libc::n_cq_wait(cq.as_raw_handle(), &mut comp, 1, 1, deadline) })?;
            if got == 0 {
                return Err(error_code(libc::N_ERR_TIMEOUT));
            }
        }
    }

    pub fn set_read_timeout(&self, t: Option<Duration>) -> io::Result<()> {
        self.0.read_timeout.set(t)
    }

    pub fn set_write_timeout(&self, t: Option<Duration>) -> io::Result<()> {
        self.0.write_timeout.set(t)
    }

    pub fn read_timeout(&self) -> io::Result<Option<Duration>> {
        Ok(self.0.read_timeout.get())
    }

    pub fn write_timeout(&self) -> io::Result<Option<Duration>> {
        Ok(self.0.write_timeout.get())
    }

    /// 受けたバイトを、残したまま読む。
    pub fn peek(&self, buf: &mut [u8]) -> io::Result<usize> {
        self.receive(buf, |buf| self.0.peek_bytes(buf))
    }

    pub fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        self.receive(buf, |buf| {
            let mut arg = libc::n_net_tcp_receive { data: buf.as_mut_ptr().cast(), bytes: buf.len() as u64 };
            self.0.take(libc::N_TCP_RECEIVE, &mut arg)
        })
    }

    /// `buf` へ受ける操作 `op` を、読める物か相手の終わりが来るまで試す。
    fn receive(&self, buf: &mut [u8], mut op: impl FnMut(&mut [u8]) -> libc::n_result) -> io::Result<usize> {
        if buf.is_empty() || self.0.read_closed.load(Ordering::Relaxed) {
            return Ok(0);
        }
        let deadline = self.0.read_timeout.deadline();
        self.0.explained(retry_socket(self.0.raw(), libc::N_SOCKET_RECEIVABLE, self.0.nonblocking(), deadline, || {
            op(buf)
        }))
    }

    pub fn read_buf(&self, cursor: BorrowedCursor<'_, u8>) -> io::Result<()> {
        io::default_read_buf(|b| self.read(b), cursor)
    }

    pub fn read_vectored(&self, bufs: &mut [IoSliceMut<'_>]) -> io::Result<usize> {
        io::default_read_vectored(|b| self.read(b), bufs)
    }

    pub fn is_read_vectored(&self) -> bool {
        false
    }

    pub fn write(&self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let h = self.0.raw();
        let deadline = self.0.write_timeout.deadline();
        let mut arg = libc::n_net_tcp_send { data: buf.as_ptr().cast(), bytes: buf.len() as u64, flags: 0 };
        self.0.explained(retry_socket(h, libc::N_SOCKET_SENDABLE, self.0.nonblocking(), deadline, || {
            call(h, libc::N_TCP_SEND, &mut arg)
        }))
    }

    pub fn write_vectored(&self, bufs: &[IoSlice<'_>]) -> io::Result<usize> {
        io::default_write_vectored(|b| self.write(b), bufs)
    }

    pub fn is_write_vectored(&self) -> bool {
        false
    }

    pub fn peer_addr(&self) -> io::Result<SocketAddr> {
        remote_endpoint(self.0.raw())
    }

    pub fn socket_addr(&self) -> io::Result<SocketAddr> {
        local_endpoint(self.0.raw())
    }

    /// 書く側の終わりは FIN（`N_TCP_FINISH`）。読む側の終わりはこちらで読みを止める。
    pub fn shutdown(&self, how: Shutdown) -> io::Result<()> {
        if matches!(how, Shutdown::Write | Shutdown::Both) {
            cvt(unsafe { libc::n_handle_call(self.0.raw(), libc::N_TCP_FINISH, ptr::null_mut(), 0) })?;
        }
        if matches!(how, Shutdown::Read | Shutdown::Both) {
            self.0.read_closed.store(true, Ordering::Relaxed);
        }
        Ok(())
    }

    pub fn duplicate(&self) -> io::Result<TcpStream> {
        Ok(TcpStream(self.0.clone()))
    }

    pub fn from_handle(handle: OwnedHandle) -> TcpStream {
        TcpStream(Connection::from_handle(handle))
    }

    pub fn as_handle(&self) -> BorrowedHandle<'_> {
        self.0.as_handle()
    }

    pub fn into_handle(self) -> OwnedHandle {
        Connection::into_handle(self.0)
    }

    pub fn nonblocking(&self) -> bool {
        self.0.nonblocking()
    }

    pub fn set_linger(&self, linger: Option<Duration>) -> io::Result<()> {
        if linger.is_none() { Ok(()) } else { unsupported() }
    }

    pub fn linger(&self) -> io::Result<Option<Duration>> {
        Ok(None)
    }

    pub fn set_keepalive(&self, keepalive: bool) -> io::Result<()> {
        self.0.change_options(|o| o.keepalive_on = keepalive as u64)
    }

    pub fn keepalive(&self) -> io::Result<bool> {
        Ok(self.0.options()?.keepalive_on != 0)
    }

    pub fn set_nodelay(&self, nodelay: bool) -> io::Result<()> {
        self.0.change_options(|o| o.no_delay = nodelay as u64)
    }

    pub fn nodelay(&self) -> io::Result<bool> {
        Ok(self.0.options()?.no_delay != 0)
    }

    pub fn set_ttl(&self, _: u32) -> io::Result<()> {
        unsupported()
    }

    pub fn ttl(&self) -> io::Result<u32> {
        unsupported()
    }

    pub fn set_hop_limit_v6(&self, _: u8) -> io::Result<()> {
        unsupported()
    }

    pub fn hop_limit_v6(&self) -> io::Result<u8> {
        unsupported()
    }

    /// 接続の終わりの理由（`N_TCP_STATUS` の `reason`）。
    pub fn take_error(&self) -> io::Result<Option<io::Error>> {
        let st = tcp_status(self.0.raw())?;
        if st.state == libc::N_TCP_CLOSED && st.reason != libc::N_NET_OK {
            Ok(Some(net_reason_error(st.reason)))
        } else {
            Ok(None)
        }
    }

    pub fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
        self.0.nonblocking.store(nonblocking, Ordering::Relaxed);
        Ok(())
    }
}

impl fmt::Debug for TcpStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut d = f.debug_struct("TcpStream");
        if let Ok(local) = self.socket_addr() {
            d.field("addr", &local);
        }
        if let Ok(remote) = self.peer_addr() {
            d.field("peer", &remote);
        }
        d.field("id", &self.0.raw()).finish()
    }
}

pub struct TcpListener(Arc<Connection>);

impl TcpListener {
    /// 住所の bytes が 0 の住所はその family の全部の住所に立つ（`[::]` は IPv6 だけ）。
    pub fn bind<A: ToSocketAddrs>(addr: A) -> io::Result<TcpListener> {
        each_addr(addr, |a| {
            let net = net_class_handle()?;
            let mut req = libc::n_net_tcp_listen { local: endpoint(a), backlog: 0 };
            let h = cvt(call(net, libc::N_NET_TCP_LISTEN, &mut req))? as RawHandle;
            Ok(TcpListener(Connection::open(h)))
        })
    }

    pub fn socket_addr(&self) -> io::Result<SocketAddr> {
        local_endpoint(self.0.raw())
    }

    pub fn accept(&self) -> io::Result<(TcpStream, SocketAddr)> {
        let h = self.0.raw();
        let mut remote = libc::n_net_endpoint::default();
        let accepted = retry_socket(
            h,
            libc::N_SOCKET_RECEIVABLE,
            self.0.nonblocking(),
            libc::N_CLOCK_NEVER,
            || call(h, libc::N_TCP_ACCEPT, &mut remote),
        )? as RawHandle;
        Ok((TcpStream(Connection::open(accepted)), from_native(&remote)))
    }

    pub fn from_handle(handle: OwnedHandle) -> TcpListener {
        TcpListener(Connection::from_handle(handle))
    }

    pub fn as_handle(&self) -> BorrowedHandle<'_> {
        self.0.as_handle()
    }

    pub fn into_handle(self) -> OwnedHandle {
        Connection::into_handle(self.0)
    }

    pub fn nonblocking(&self) -> bool {
        self.0.nonblocking()
    }

    pub fn duplicate(&self) -> io::Result<TcpListener> {
        Ok(TcpListener(self.0.clone()))
    }

    pub fn set_ttl(&self, _: u32) -> io::Result<()> {
        unsupported()
    }

    pub fn ttl(&self) -> io::Result<u32> {
        unsupported()
    }

    pub fn set_hop_limit_v6(&self, _: u8) -> io::Result<()> {
        unsupported()
    }

    pub fn hop_limit_v6(&self) -> io::Result<u8> {
        unsupported()
    }

    pub fn set_only_v6(&self, only_v6: bool) -> io::Result<()> {
        if only_v6 == self.only_v6()? { Ok(()) } else { unsupported() }
    }

    pub fn only_v6(&self) -> io::Result<bool> {
        Ok(self.socket_addr()?.is_ipv6())
    }

    pub fn take_error(&self) -> io::Result<Option<io::Error>> {
        Ok(None)
    }

    pub fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
        self.0.nonblocking.store(nonblocking, Ordering::Relaxed);
        Ok(())
    }
}

impl fmt::Debug for TcpListener {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut d = f.debug_struct("TcpListener");
        if let Ok(local) = self.socket_addr() {
            d.field("addr", &local);
        }
        d.field("id", &self.0.raw()).finish()
    }
}

pub struct UdpSocket {
    connection: Arc<Connection>,
    /// connect の相手：送り先になり、ほかからの datagram は捨てる。
    peer: Arc<Mutex<Option<SocketAddr>>>,
}

impl UdpSocket {
    /// ソケットはこの機械の住所の一つに立つ（`N_NET_UDP_OPEN`）。
    pub fn bind<A: ToSocketAddrs>(addr: A) -> io::Result<UdpSocket> {
        each_addr(addr, |a| {
            let net = net_class_handle()?;
            let mut req = libc::n_net_udp_open {
                local: endpoint(a),
                adapter: 0,
                flags: 0,
                member: 0,
                cpu: 0,
            };
            let h = cvt(call(net, libc::N_NET_UDP_OPEN, &mut req))? as RawHandle;
            Ok(UdpSocket { connection: Connection::open(h), peer: Default::default() })
        })
    }

    fn raw(&self) -> RawHandle {
        self.connection.raw()
    }

    pub fn peer_addr(&self) -> io::Result<SocketAddr> {
        let peer = self.peer.lock().unwrap_or_else(|e| e.into_inner());
        peer.ok_or_else(|| io::Error::from(io::ErrorKind::NotConnected))
    }

    pub fn socket_addr(&self) -> io::Result<SocketAddr> {
        local_endpoint(self.raw())
    }

    /// 受けた記録が datagram で、connect の相手から（相手が無ければ誰からでも）なら、その元。
    fn sender(&self, reason: u64, from: &libc::n_net_endpoint) -> Option<SocketAddr> {
        let from = from_native(from);
        let peer = *self.peer.lock().unwrap_or_else(|e| e.into_inner());
        (reason == libc::N_NET_OK && peer.is_none_or(|p| p == from)).then_some(from)
    }

    /// 次の datagram（入らない分は捨てる）。ICMP の誤り知らせや相手以外の datagram は読み飛ばす。
    fn receive(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        let h = self.raw();
        let nonblocking = self.connection.nonblocking();
        let deadline = self.connection.read_timeout.deadline();
        loop {
            let mut item = libc::n_net_received {
                from: libc::n_net_endpoint::default(),
                to: libc::n_net_ip::default(),
                adapter: 0,
                reason: 0,
                data: buf.as_mut_ptr().cast(),
                capacity: buf.len() as u64,
                bytes: 0,
                mtu: 0,
            };
            let mut list = libc::n_net_receive_list { list: &mut item, count: 1 };
            let got = retry_socket(h, libc::N_SOCKET_RECEIVABLE, nonblocking, deadline, || {
                self.connection.take(libc::N_UDP_RECEIVE, &mut list)
            })?;
            if got > 0
                && let Some(from) = self.sender(item.reason, &item.from)
            {
                return Ok((buf.len().min(item.bytes as usize), from));
            }
        }
    }

    pub fn recv_from(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        self.receive(buf)
    }

    /// 次の datagram を、残したまま読む。ICMP の誤り知らせや相手以外の datagram は捨てる。
    pub fn peek_from(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        let c = &*self.connection;
        let mut sender = None;
        let n = retry_socket(c.id, libc::N_SOCKET_RECEIVABLE, c.nonblocking(), c.read_timeout.deadline(), || {
            let mut ring = c.ring.lock().unwrap_or_else(|e| e.into_inner());
            let (ring, mut position) = match c.map_ring(&mut ring) {
                Ok(mapped) => mapped,
                Err(r) => return r,
            };
            loop {
                let readable = call(c.id, libc::N_SOCKET_RING_CONSUMED, &mut position);
                if readable < 0 {
                    return readable;
                }
                const HEAD: u64 = size_of::<libc::n_net_ring_datagram>() as u64;
                // SAFETY: position にはレコードのヘッダーがあり、N_NET_RING_ALIGN に揃う。取り出す側はロックを待つので、上書きされない。
                let head = unsafe { ring.at(position).cast::<libc::n_net_ring_datagram>().read() };
                sender = self.sender(head.reason, &head.from);
                if sender.is_some() {
                    let n = buf.len().min(head.bytes as usize);
                    // SAFETY: 記録の中身は頭のすぐ後ろに一続きである。
                    unsafe { ptr::copy_nonoverlapping(ring.at(position + HEAD), buf.as_mut_ptr(), n) };
                    return n as libc::n_result;
                }
                position += (HEAD + head.bytes).next_multiple_of(libc::N_NET_RING_ALIGN);
            }
        })?;
        Ok((n as usize, sender.unwrap()))
    }

    /// 一つの datagram を送る。
    pub fn send_to(&self, buf: &[u8], addr: &SocketAddr) -> io::Result<usize> {
        let h = self.raw();
        let nonblocking = self.connection.nonblocking();
        let deadline = self.connection.write_timeout.deadline();
        let item = libc::n_net_send { to: endpoint(addr), data: buf.as_ptr().cast(), bytes: buf.len() as u64 };
        let mut list = libc::n_net_send_list { list: &item, count: 1 };
        retry_socket(h, libc::N_SOCKET_SENDABLE, nonblocking, deadline, || {
            call(h, libc::N_UDP_SEND, &mut list)
        })?;
        Ok(buf.len())
    }

    pub fn duplicate(&self) -> io::Result<UdpSocket> {
        Ok(UdpSocket { connection: self.connection.clone(), peer: self.peer.clone() })
    }

    pub fn from_handle(handle: OwnedHandle) -> UdpSocket {
        UdpSocket { connection: Connection::from_handle(handle), peer: Default::default() }
    }

    pub fn as_handle(&self) -> BorrowedHandle<'_> {
        self.connection.as_handle()
    }

    pub fn into_handle(self) -> OwnedHandle {
        Connection::into_handle(self.connection)
    }

    pub fn nonblocking(&self) -> bool {
        self.connection.nonblocking()
    }

    pub fn set_read_timeout(&self, t: Option<Duration>) -> io::Result<()> {
        self.connection.read_timeout.set(t)
    }

    pub fn set_write_timeout(&self, t: Option<Duration>) -> io::Result<()> {
        self.connection.write_timeout.set(t)
    }

    pub fn read_timeout(&self) -> io::Result<Option<Duration>> {
        Ok(self.connection.read_timeout.get())
    }

    pub fn write_timeout(&self) -> io::Result<Option<Duration>> {
        Ok(self.connection.write_timeout.get())
    }

    pub fn set_broadcast(&self, broadcast: bool) -> io::Result<()> {
        if broadcast { unsupported() } else { Ok(()) }
    }

    pub fn broadcast(&self) -> io::Result<bool> {
        Ok(false)
    }

    pub fn set_multicast_loop_v4(&self, _: bool) -> io::Result<()> {
        unsupported()
    }

    pub fn multicast_loop_v4(&self) -> io::Result<bool> {
        unsupported()
    }

    pub fn set_multicast_ttl_v4(&self, _: u32) -> io::Result<()> {
        unsupported()
    }

    pub fn multicast_ttl_v4(&self) -> io::Result<u32> {
        unsupported()
    }

    pub fn set_multicast_loop_v6(&self, _: bool) -> io::Result<()> {
        unsupported()
    }

    pub fn multicast_loop_v6(&self) -> io::Result<bool> {
        unsupported()
    }

    pub fn join_multicast_v4(&self, group: &Ipv4Addr, interface: &Ipv4Addr) -> io::Result<()> {
        self.multicast_v4(group, interface, true)
    }

    pub fn join_multicast_v6(&self, group: &Ipv6Addr, interface: u32) -> io::Result<()> {
        self.multicast_v6(group, interface, true)
    }

    pub fn leave_multicast_v4(&self, group: &Ipv4Addr, interface: &Ipv4Addr) -> io::Result<()> {
        self.multicast_v4(group, interface, false)
    }

    fn multicast_v4(&self, group: &Ipv4Addr, interface: &Ipv4Addr, enter: bool) -> io::Result<()> {
        if !interface.is_unspecified() {
            return unsupported();
        }
        let mut arg = libc::n_net_join { group: ip_of(&IpAddr::V4(*group)), adapter: 0, join: enter as u64 };
        cvt(call(self.raw(), libc::N_UDP_JOIN, &mut arg)).map(drop)
    }

    pub fn leave_multicast_v6(&self, group: &Ipv6Addr, interface: u32) -> io::Result<()> {
        self.multicast_v6(group, interface, false)
    }

    fn multicast_v6(&self, group: &Ipv6Addr, interface: u32, enter: bool) -> io::Result<()> {
        let mut arg = libc::n_net_join {
            group: ip_of(&IpAddr::V6(*group)),
            adapter: u64::from(interface),
            join: enter as u64,
        };
        cvt(call(self.raw(), libc::N_UDP_JOIN, &mut arg)).map(drop)
    }

    pub fn set_ttl(&self, _: u32) -> io::Result<()> {
        unsupported()
    }

    pub fn ttl(&self) -> io::Result<u32> {
        unsupported()
    }

    pub fn set_hop_limit_v6(&self, _: u8) -> io::Result<()> {
        unsupported()
    }

    pub fn hop_limit_v6(&self) -> io::Result<u8> {
        unsupported()
    }

    pub fn set_multicast_hop_limit_v6(&self, _: u8) -> io::Result<()> {
        unsupported()
    }

    pub fn multicast_hop_limit_v6(&self) -> io::Result<u8> {
        unsupported()
    }

    pub fn take_error(&self) -> io::Result<Option<io::Error>> {
        Ok(None)
    }

    pub fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
        self.connection.nonblocking.store(nonblocking, Ordering::Relaxed);
        Ok(())
    }

    pub fn recv(&self, buf: &mut [u8]) -> io::Result<usize> {
        self.receive(buf).map(|(n, _)| n)
    }

    pub fn peek(&self, buf: &mut [u8]) -> io::Result<usize> {
        self.peek_from(buf).map(|(n, _)| n)
    }

    pub fn send(&self, buf: &[u8]) -> io::Result<usize> {
        let peer = self.peer_addr()?;
        self.send_to(buf, &peer)
    }

    pub fn connect<A: ToSocketAddrs>(&self, addr: A) -> io::Result<()> {
        each_addr(addr, |a| {
            *self.peer.lock().unwrap_or_else(|e| e.into_inner()) = Some(*a);
            Ok(())
        })
    }
}

impl fmt::Debug for UdpSocket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UdpSocket")
            .field("addr", &self.socket_addr().ok())
            .field("id", &self.raw())
            .finish()
    }
}

pub struct LookupHost {
    addresses: crate::vec::IntoIter<libc::n_net_ip>,
    port: u16,
}

impl Iterator for LookupHost {
    type Item = SocketAddr;
    fn next(&mut self) -> Option<SocketAddr> {
        self.addresses.next().map(|ip| socket_addr(&ip, self.port))
    }
}

/// 始めた名前引き。落とす時に止める。
struct Lookup(*mut libc::n_net_task);

impl Drop for Lookup {
    fn drop(&mut self) {
        unsafe { libc::n_net_task_end(self.0) };
    }
}

/// 名前をアドレスに解決する（A と AAAA。数字のアドレスと localhost も `n_net_lookup` が答える）。
pub fn lookup_host(host: &str, port: u16) -> io::Result<LookupHost> {
    let cq = create_cq()?;
    let mut task: *mut libc::n_net_task = ptr::null_mut();
    cvt(unsafe {
        libc::n_net_lookup(0, n_text(host.as_bytes()), 0, ptr::null(), cq.as_raw_handle(), 0, &mut task)
    })?;
    let task = Lookup(task);

    let mut addresses: Vec<libc::n_net_ip> = Vec::new();
    let mut failed = libc::N_NET_LOOKUP_OK;
    loop {
        let mut answer: *mut libc::n_net_answer = ptr::null_mut();
        let r = unsafe { libc::n_net_lookup_take(task.0, &mut answer) };
        if failed_with(r, libc::N_ERR_NOT_READY) {
            let mut done = libc::n_completion::default();
            cvt(unsafe { libc::n_cq_wait(cq.as_raw_handle(), &mut done, 1, 1, libc::N_CLOCK_NEVER) })?;
            continue;
        }
        cvt(r)?;
        // SAFETY: n_net_lookup_take が書いた答えで、住所の並びは同じ塊にあり、n_free まで変わらない。
        let last = unsafe {
            let found = &*answer;
            if found.count > 0 {
                addresses.extend_from_slice(crate::slice::from_raw_parts(found.addresses, found.count as usize));
            }
            if found.status != libc::N_NET_LOOKUP_OK {
                failed = found.status;
            }
            let last = found.last != 0;
            libc::n_free(answer.cast());
            last
        };
        if last {
            break;
        }
    }

    if addresses.is_empty() && failed != libc::N_NET_LOOKUP_OK {
        return Err(match failed {
            libc::N_NET_LOOKUP_TIMEOUT => io::Error::from(io::ErrorKind::TimedOut),
            libc::N_NET_LOOKUP_UNREACHABLE => io::Error::from(io::ErrorKind::HostUnreachable),
            _ => io::const_error!(io::ErrorKind::Other, "failed to lookup address information"),
        });
    }
    Ok(LookupHost { addresses: addresses.into_iter(), port })
}
