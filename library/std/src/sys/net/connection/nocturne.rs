//! 網（中核の契約の `n_tcp_*`・`n_udp_*`・`n_net_*`）：カーネルの TCP と UDP の接続。
//!
//! 接続はハンドル（種類 tcp、udp）で、`n_handle_close` で閉じる。IPv4 と IPv6 は同じ型
//! （`struct n_net_endpoint`）と同じ呼出しで扱う。IPv6 の `scope_id` は住所の zone（adapter の id）で、`flowinfo` は
//! カーネルの端に欄が無いので渡らない（受けた住所の `flowinfo` は 0）。待つ呼出し（`_until`）は単調時計の期限を受ける：std の
//! 時間切れは呼ぶたびの期限になり、待たない形は待たない呼出し（`not_ready` を返す）になる。名前引きはサービス `network`
//! （`n_net_resolve`：A と AAAA を RFC 6724 の順で）。`try_clone` は同じハンドルと値（時間切れ、待たない形）を共有する。
//! ハンドルとの行き来（`os::nocturne::io`）：ハンドルから作った接続の値は既定から始まる。

use crate::fmt;
use crate::io::{self, BorrowedCursor, IoSlice, IoSliceMut};
use crate::mem::ManuallyDrop;
use crate::net::{IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, SocketAddrV4, SocketAddrV6, ToSocketAddrs};
use crate::os::nocturne::io::{BorrowedHandle, FromRawHandle, IntoRawHandle, OwnedHandle};
use crate::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use crate::sync::{Arc, Mutex};
use super::each_addr;
use crate::sys::pal::{cvt, error, error_code, failed_with, unsupported};
use crate::time::Duration;

/// カーネルが IPv4 の datagram に書く TTL（`kernel/src/net/ip.rs` の `DEFAULT_HOP`：IANA の既定の 64）。IPv6 の
/// Hop Limit は link の RA の CurHopLimit に従い、socket ごとの値は無い。
const TTL: u32 = 64;

/// 取り消しのハンドルを渡さない待ち。
const NO_CANCEL: *const libc::n_handle = crate::ptr::null();

fn ip_of(ip: &IpAddr) -> libc::n_net_ip {
    let mut out = libc::n_net_ip::default();
    match ip {
        IpAddr::V4(a) => {
            out.family = libc::n_net_family::IPV4;
            out.bytes[..4].copy_from_slice(&a.octets());
        }
        IpAddr::V6(a) => {
            out.family = libc::n_net_family::IPV6;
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
        out.ip.zone = a.scope_id();
    }
    out.port = addr.port();
    out
}

/// カーネルの住所と port から std の住所へ。住所の無い端（family の any：両方の family の全部の住所）は `[::]`。
fn socket_addr(ip: &libc::n_net_ip, port: u16) -> SocketAddr {
    if ip.family == libc::n_net_family::IPV4 {
        let [a, b, c, d, ..] = ip.bytes;
        SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(a, b, c, d), port))
    } else {
        SocketAddr::V6(SocketAddrV6::new(Ipv6Addr::from(ip.bytes), port, 0, ip.zone))
    }
}

fn from_native(e: &libc::n_net_endpoint) -> SocketAddr {
    socket_addr(&e.ip, e.port)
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

/// 待たない呼出しの `not_ready` は `WouldBlock`。
fn waited(r: libc::n_result) -> io::Result<u64> {
    if failed_with(r, libc::N_ERR_NOT_READY) {
        return Err(io::Error::from(io::ErrorKind::WouldBlock));
    }
    cvt(r)
}

/// ハンドルの local と remote の端（`n_net_endpoints`）。
fn endpoints(h: i32) -> io::Result<(libc::n_net_endpoint, libc::n_net_endpoint)> {
    let mut local = libc::n_net_endpoint::default();
    let mut remote = libc::n_net_endpoint::default();
    cvt(unsafe { libc::n_net_endpoints(libc::n_handle { handle: h }, &mut local, &mut remote) })?;
    Ok((local, remote))
}

struct Connection {
    id: i32,
    read_timeout: Timeout,
    write_timeout: Timeout,
    nonblocking: AtomicBool,
    /// shutdown(Read) の後：読みは終わり（0）。
    read_closed: AtomicBool,
}

impl Connection {
    fn with(id: i32) -> Arc<Connection> {
        Arc::new(Connection {
            id,
            read_timeout: Timeout::new(),
            write_timeout: Timeout::new(),
            nonblocking: AtomicBool::new(false),
            read_closed: AtomicBool::new(false),
        })
    }

    /// 網の呼出しが開いた接続のハンドルから。
    fn open(id: i32) -> Arc<Connection> {
        Connection::with(id)
    }

    fn from_handle(handle: OwnedHandle) -> Arc<Connection> {
        Connection::with(handle.into_raw_handle())
    }

    /// 持ち主のハンドル：ほかの写し（`try_clone`）が無ければこのハンドル、あれば同じハンドルの新しい番号
    /// （`n_handle_duplicate`）。写しは開いたまま残る。
    fn into_handle(this: Arc<Connection>) -> OwnedHandle {
        let id = match Arc::try_unwrap(this) {
            Ok(alone) => ManuallyDrop::new(alone).id,
            Err(shared) => {
                let mut h = libc::n_handle { handle: -1 };
                let r = unsafe { libc::n_handle_duplicate(libc::n_handle { handle: shared.id }, &mut h) };
                if r < 0 {
                    panic!("the connection's handle cannot be given a second number: {}", error(r));
                }
                h.handle
            }
        };
        unsafe { OwnedHandle::from_raw_handle(id) }
    }

    fn as_handle(&self) -> BorrowedHandle<'_> {
        unsafe { BorrowedHandle::borrow_raw(self.id) }
    }

    fn raw(&self) -> i32 {
        self.id
    }

    fn tcp(&self) -> libc::n_tcp {
        libc::n_tcp { handle: self.id }
    }

    fn udp(&self) -> libc::n_udp {
        libc::n_udp { handle: self.id }
    }

    fn nonblocking(&self) -> bool {
        self.nonblocking.load(Ordering::Relaxed)
    }

    /// 今の TCP の選び（`n_tcp_configure`）。
    fn options(&self) -> io::Result<libc::n_tcp_options> {
        let mut was = libc::n_tcp_options::default();
        cvt(unsafe { libc::n_tcp_configure(self.tcp(), crate::ptr::null(), &mut was) })?;
        Ok(was)
    }

    /// 選びの一つを変える。輪の大きさは 0（変えない）で渡し、網の設定に従う大きさはそのまま従う。
    fn change_options(&self, change: impl FnOnce(&mut libc::n_tcp_options)) -> io::Result<()> {
        let mut set = self.options()?;
        set.send_bytes = 0;
        set.receive_bytes = 0;
        change(&mut set);
        cvt(unsafe { libc::n_tcp_configure(self.tcp(), &set, crate::ptr::null_mut()) }).map(drop)
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        // ハンドルは開いた接続のもので、閉じる失敗は起きない。
        unsafe { libc::n_handle_close(libc::n_handle { handle: self.id }) };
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

    /// 握手が終わるまで待つ（`n_tcp_connect_until`）。立たなければ socket は閉じてある。
    fn connect_until(addr: &SocketAddr, deadline: u64) -> io::Result<TcpStream> {
        let remote = endpoint(addr);
        let mut tcp = libc::n_tcp { handle: -1 };
        cvt(unsafe { libc::n_tcp_connect_until(&remote, crate::ptr::null(), deadline, NO_CANCEL, 0, &mut tcp) })?;
        Ok(TcpStream(Connection::open(tcp.handle)))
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

    /// カーネルの TCP は受けた内容を残して見せる口を持たない（`n_tcp_receive` は取り出す）。
    pub fn peek(&self, _: &mut [u8]) -> io::Result<usize> {
        unsupported()
    }

    pub fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() || self.0.read_closed.load(Ordering::Relaxed) {
            return Ok(0);
        }
        let r = if self.0.nonblocking() {
            unsafe { libc::n_tcp_receive(self.0.tcp(), buf.as_mut_ptr(), buf.len()) }
        } else {
            let deadline = self.0.read_timeout.deadline();
            unsafe { libc::n_tcp_receive_until(self.0.tcp(), buf.as_mut_ptr(), buf.len(), deadline, NO_CANCEL, 0) }
        };
        Ok(waited(r)? as usize)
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
        let flags = libc::n_tcp_send_flags(0);
        let r = if self.0.nonblocking() {
            unsafe { libc::n_tcp_send(self.0.tcp(), buf.as_ptr(), buf.len(), flags) }
        } else {
            let deadline = self.0.write_timeout.deadline();
            unsafe { libc::n_tcp_send_until(self.0.tcp(), buf.as_ptr(), buf.len(), flags, deadline, NO_CANCEL, 0) }
        };
        Ok(waited(r)? as usize)
    }

    pub fn write_vectored(&self, bufs: &[IoSlice<'_>]) -> io::Result<usize> {
        io::default_write_vectored(|b| self.write(b), bufs)
    }

    pub fn is_write_vectored(&self) -> bool {
        false
    }

    pub fn peer_addr(&self) -> io::Result<SocketAddr> {
        endpoints(self.0.raw()).map(|(_, remote)| from_native(&remote))
    }

    pub fn socket_addr(&self) -> io::Result<SocketAddr> {
        endpoints(self.0.raw()).map(|(local, _)| from_native(&local))
    }

    /// 書く側の終わりは FIN（`n_tcp_finish`）。読む側の終わりはこちらで読みを止める。
    pub fn shutdown(&self, how: Shutdown) -> io::Result<()> {
        if matches!(how, Shutdown::Write | Shutdown::Both) {
            cvt(unsafe { libc::n_tcp_finish(self.0.tcp()) })?;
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

    /// ハンドルを閉じると、送りの輪の残りと FIN を送る。閉じる時に待つ選びと、RST で断つ選びは無い。
    pub fn set_linger(&self, linger: Option<Duration>) -> io::Result<()> {
        if linger.is_none() { Ok(()) } else { unsupported() }
    }

    pub fn linger(&self) -> io::Result<Option<Duration>> {
        Ok(None)
    }

    /// keep-alive（RFC 9293 の 3.8.4）を入れるか切る。間隔と回数は socket の選び（`n_tcp_configure`）のまま。
    pub fn set_keepalive(&self, keepalive: bool) -> io::Result<()> {
        self.0.change_options(|o| o.keepalive_on = keepalive as u32)
    }

    pub fn keepalive(&self) -> io::Result<bool> {
        Ok(self.0.options()?.keepalive_on != 0)
    }

    /// Nagle（RFC 9293 の 3.7.4）を使わない。
    pub fn set_nodelay(&self, nodelay: bool) -> io::Result<()> {
        self.0.change_options(|o| o.no_delay = nodelay as u32)
    }

    pub fn nodelay(&self) -> io::Result<bool> {
        Ok(self.0.options()?.no_delay != 0)
    }

    pub fn set_ttl(&self, ttl: u32) -> io::Result<()> {
        if ttl == TTL { Ok(()) } else { unsupported() }
    }

    pub fn ttl(&self) -> io::Result<u32> {
        Ok(TTL)
    }

    pub fn set_hop_limit_v6(&self, _: u8) -> io::Result<()> {
        unsupported()
    }

    pub fn hop_limit_v6(&self) -> io::Result<u8> {
        unsupported()
    }

    /// 接続の終わりの理由（`n_tcp_result`）：握手の失敗や断たれた接続。立つ間と握手の間は無い。
    pub fn take_error(&self) -> io::Result<Option<io::Error>> {
        let r = unsafe { libc::n_tcp_result(self.0.tcp()) };
        if r >= 0 || failed_with(r, libc::N_ERR_NOT_READY) { Ok(None) } else { Ok(Some(error(r))) }
    }

    pub fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
        self.0.nonblocking.store(nonblocking, Ordering::Relaxed);
        Ok(())
    }
}

impl fmt::Debug for TcpStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut d = f.debug_struct("TcpStream");
        if let Ok((local, remote)) = endpoints(self.0.raw()) {
            d.field("addr", &from_native(&local)).field("peer", &from_native(&remote));
        }
        d.field("id", &self.0.raw()).finish()
    }
}

pub struct TcpListener(Arc<Connection>);

impl TcpListener {
    /// 住所の bytes が 0 の住所はその family の全部の住所に立つ（`[::]` は IPv6 だけ）。
    pub fn bind<A: ToSocketAddrs>(addr: A) -> io::Result<TcpListener> {
        each_addr(addr, |a| {
            // 待ち行列の長さは既定（backlog 0）。
            let mut tcp = libc::n_tcp { handle: -1 };
            cvt(unsafe { libc::n_tcp_listen(&endpoint(a), 0, &mut tcp) })?;
            Ok(TcpListener(Connection::open(tcp.handle)))
        })
    }

    pub fn socket_addr(&self) -> io::Result<SocketAddr> {
        endpoints(self.0.raw()).map(|(local, _)| from_native(&local))
    }

    pub fn accept(&self) -> io::Result<(TcpStream, SocketAddr)> {
        let mut remote = libc::n_net_endpoint::default();
        let mut tcp = libc::n_tcp { handle: -1 };
        let r = if self.0.nonblocking() {
            unsafe { libc::n_tcp_accept(self.0.tcp(), &mut remote, &mut tcp) }
        } else {
            unsafe { libc::n_tcp_accept_until(self.0.tcp(), &mut remote, libc::N_CLOCK_NEVER, NO_CANCEL, 0, &mut tcp) }
        };
        waited(r)?;
        Ok((TcpStream(Connection::open(tcp.handle)), from_native(&remote)))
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

    pub fn set_ttl(&self, ttl: u32) -> io::Result<()> {
        if ttl == TTL { Ok(()) } else { unsupported() }
    }

    pub fn ttl(&self) -> io::Result<u32> {
        Ok(TTL)
    }

    pub fn set_hop_limit_v6(&self, _: u8) -> io::Result<()> {
        unsupported()
    }

    pub fn hop_limit_v6(&self) -> io::Result<u8> {
        unsupported()
    }

    /// IPv6 の住所に立つ listener は IPv6 だけを受け、IPv4 の住所の listener は IPv4 だけを受ける。立った後に
    /// 変える口は無い。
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
    /// socket はこの機械の住所の一つに立つ（`n_udp_open`）。住所の bytes が 0 ならその family の全部の住所に立つ。
    pub fn bind<A: ToSocketAddrs>(addr: A) -> io::Result<UdpSocket> {
        each_addr(addr, |a| {
            let mut udp = libc::n_udp { handle: -1 };
            cvt(unsafe { libc::n_udp_open(&endpoint(a), &mut udp) })?;
            Ok(UdpSocket { connection: Connection::open(udp.handle), peer: Default::default() })
        })
    }

    fn raw(&self) -> i32 {
        self.connection.raw()
    }

    pub fn peer_addr(&self) -> io::Result<SocketAddr> {
        let peer = self.peer.lock().unwrap_or_else(|e| e.into_inner());
        peer.ok_or_else(|| error_code(libc::N_ERR_NOT_CONNECTED))
    }

    pub fn socket_addr(&self) -> io::Result<SocketAddr> {
        endpoints(self.raw()).map(|(local, _)| from_native(&local))
    }

    /// 次の datagram（入らない分は捨てる）。相手を決めていれば、ほかからの datagram は捨てて次を見る。
    fn receive(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        let nonblocking = self.connection.nonblocking();
        // 期限は時刻なので、捨てた datagram の後も同じ期限で待つ。
        let deadline = self.connection.read_timeout.deadline();
        let udp = self.connection.udp();
        loop {
            let mut info = libc::n_udp_received::default();
            let r = if nonblocking {
                unsafe { libc::n_udp_receive(udp, buf.as_mut_ptr(), buf.len(), &mut info) }
            } else {
                unsafe { libc::n_udp_receive_until(udp, buf.as_mut_ptr(), buf.len(), &mut info, deadline, NO_CANCEL, 0) }
            };
            let n = (waited(r)? as usize).min(buf.len());
            let from = from_native(&info.from);
            let peer = *self.peer.lock().unwrap_or_else(|e| e.into_inner());
            if peer.is_none_or(|p| p == from) {
                return Ok((n, from));
            }
        }
    }

    pub fn recv_from(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        self.receive(buf)
    }

    /// カーネルは届いた datagram を残して見せる口を持たない。
    pub fn peek_from(&self, _: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        unsupported()
    }

    /// 一つの datagram を送る。送りの輪が一杯なら、待つ形は空きを書く時間の限りまで待つ。
    pub fn send_to(&self, buf: &[u8], addr: &SocketAddr) -> io::Result<usize> {
        let to = endpoint(addr);
        let nonblocking = self.connection.nonblocking();
        let deadline = self.connection.write_timeout.deadline();
        loop {
            let r = unsafe { libc::n_udp_send(self.connection.udp(), &to, buf.as_ptr(), buf.len()) };
            if !failed_with(r, libc::N_ERR_NOT_READY) {
                return cvt(r).map(|n| n as usize);
            }
            if nonblocking {
                return Err(io::Error::from(io::ErrorKind::WouldBlock));
            }
            let target = libc::n_handle { handle: self.raw() };
            cvt(unsafe { libc::n_net_wait(target, libc::N_EVENT_SENDABLE, deadline, NO_CANCEL, 0) })?;
        }
    }

    pub fn duplicate(&self) -> io::Result<UdpSocket> {
        Ok(UdpSocket { connection: self.connection.clone(), peer: self.peer.clone() })
    }

    /// `connect` の相手はこの値が持つ（カーネルに UDP の接続は無い）：ハンドルから作った socket は相手を持たず、
    /// ハンドルにすると相手は残らない。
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

    /// 255.255.255.255 への送りは、adapter に立つ socket（サービス network の DHCPv4）だけに許される。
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

    /// IPv4 の群に入る（IGMPv3）。adapter は住所で名指せないので、`interface` は全部 0 の住所（カーネルが選ぶ）だけ。
    pub fn join_multicast_v4(&self, group: &Ipv4Addr, interface: &Ipv4Addr) -> io::Result<()> {
        self.multicast_v4(group, interface, true)
    }

    /// IPv6 の群に入る（MLDv2、RFC 3810）。`interface` は adapter の id で、0 はカーネルが選ぶ。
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
        let group = ip_of(&IpAddr::V4(*group));
        cvt(unsafe { libc::n_udp_join(self.connection.udp(), &group, 0, enter as u8) }).map(drop)
    }

    pub fn leave_multicast_v6(&self, group: &Ipv6Addr, interface: u32) -> io::Result<()> {
        self.multicast_v6(group, interface, false)
    }

    fn multicast_v6(&self, group: &Ipv6Addr, interface: u32, enter: bool) -> io::Result<()> {
        let group = ip_of(&IpAddr::V6(*group));
        cvt(unsafe { libc::n_udp_join(self.connection.udp(), &group, interface, enter as u8) }).map(drop)
    }

    pub fn set_ttl(&self, ttl: u32) -> io::Result<()> {
        if ttl == TTL { Ok(()) } else { unsupported() }
    }

    pub fn ttl(&self) -> io::Result<u32> {
        Ok(TTL)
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

    pub fn peek(&self, _: &mut [u8]) -> io::Result<usize> {
        unsupported()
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
        f.debug_struct("UdpSocket").field("addr", &self.socket_addr().ok()).field("id", &self.raw()).finish()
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

/// 名前を住所へ（サービス `network`：A と AAAA の答えを RFC 6724 の順に。住所の文字と localhost はサービスを通らない）。
pub fn lookup_host(host: &str, port: u16) -> io::Result<LookupHost> {
    let mut ips = vec![libc::n_net_ip::default(); 16];
    loop {
        let mut result = libc::n_dns_result::default();
        let count = cvt(unsafe {
            libc::n_net_resolve(
                host.as_ptr(),
                host.len(),
                libc::n_dns_family(0),
                crate::ptr::null(),
                libc::N_CLOCK_NEVER,
                NO_CANCEL,
                0,
                ips.as_mut_ptr(),
                ips.len(),
                &mut result,
            )
        })? as usize;
        if count <= ips.len() {
            ips.truncate(count);
            return Ok(LookupHost { addresses: ips.into_iter(), port });
        }
        ips.resize(count, libc::n_net_ip::default());
    }
}
