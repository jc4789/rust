//! 網（`common/net_abi.h`、C ライブラリーの `tcp_*`・`udp_*`・`n_net_*`）：カーネルの TCP と UDP の接続。
//!
//! 接続はハンドル（`KABI_KIND_TCP`、`KABI_KIND_UDP`）で、`n_handle_close` で閉じる。IPv4 と IPv6 は同じ型
//! （`struct kabi_net_endpoint`）と同じ呼出しで扱う。IPv6 の `scope_id` は住所の zone（adapter の id）で、`flowinfo` は
//! カーネルの端に欄が無いので渡らない（受けた住所の `flowinfo` は 0）。待つ呼出しは単調時計の期限を受ける：std の
//! 時間切れは呼ぶたびの期限になり、待たない形は過ぎた期限（0）になる。名前引きはサービス `network`
//! （`net_resolve`：A と AAAA を RFC 6724 の順で）。`try_clone` は同じハンドルと値（時間切れ、待たない形）を共有する。
//! ハンドルとの行き来（`os::nocturne::io`）：ハンドルから作った接続の値は既定から始まる。

use crate::fmt;
use crate::io::{self, BorrowedCursor, IoSlice, IoSliceMut};
use crate::mem::ManuallyDrop;
use crate::net::{IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, SocketAddrV4, SocketAddrV6, ToSocketAddrs};
use crate::os::nocturne::io::{BorrowedHandle, FromRawHandle, IntoRawHandle, OwnedHandle};
use crate::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use crate::sync::{Arc, Mutex};
use super::each_addr;
use crate::sys::pal::{cvt, error, failed_with, unsupported};
use crate::time::Duration;

/// カーネルが IPv4 の datagram に書く TTL（`kernel/src/net/ip.rs` の `DEFAULT_HOP`：IANA の既定の 64）。IPv6 の
/// Hop Limit は link の RA の CurHopLimit に従い、socket ごとの値は無い。
const TTL: u32 = 64;

/// 取り消しの channel を渡さない待ち。
const NO_CANCEL: libc::n_handle = -1;

fn ip_of(ip: &IpAddr) -> libc::kabi_net_ip {
    let mut out = libc::kabi_net_ip::default();
    match ip {
        IpAddr::V4(a) => {
            out.family = libc::KABI_NET_IPV4 as u8;
            out.bytes[..4].copy_from_slice(&a.octets());
        }
        IpAddr::V6(a) => {
            out.family = libc::KABI_NET_IPV6 as u8;
            out.bytes = a.octets();
        }
    }
    out
}

/// std の住所からカーネルの端へ。
fn endpoint(addr: &SocketAddr) -> libc::kabi_net_endpoint {
    let mut out = libc::kabi_net_endpoint::default();
    out.ip = ip_of(&addr.ip());
    if let SocketAddr::V6(a) = addr {
        out.ip.zone = a.scope_id();
    }
    out.port = addr.port();
    out
}

/// カーネルの住所と port から std の住所へ。住所の無い端（`KABI_NET_ANY`：両方の family の全部の住所）は `[::]`。
fn socket_addr(ip: &libc::kabi_net_ip, port: u16) -> SocketAddr {
    if ip.family as libc::kabi_net_family == libc::KABI_NET_IPV4 {
        let [a, b, c, d, ..] = ip.bytes;
        SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(a, b, c, d), port))
    } else {
        SocketAddr::V6(SocketAddrV6::new(Ipv6Addr::from(ip.bytes), port, 0, ip.zone))
    }
}

fn from_native(e: &libc::kabi_net_endpoint) -> SocketAddr {
    socket_addr(&e.ip, e.port)
}

/// 時間切れの値（ns、0 は無し）を、呼ぶたびの期限にする。待たない形は過ぎた期限 0。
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

    fn deadline(&self, nonblocking: bool) -> u64 {
        if nonblocking { 0 } else { crate::sys::pal::deadline(self.get()) }
    }
}

/// 過ぎた期限で戻った待ちは、待たない形では `WouldBlock`。
fn waited(r: libc::n_result, nonblocking: bool) -> io::Result<u64> {
    if nonblocking && (failed_with(r, libc::KABI_ERR_TIMEOUT) || failed_with(r, libc::KABI_ERR_NOT_READY)) {
        return Err(io::Error::from(io::ErrorKind::WouldBlock));
    }
    cvt(r)
}

/// ハンドルの local と remote の端（`n_net_endpoints`）。
fn endpoints(h: libc::n_handle) -> io::Result<(libc::kabi_net_endpoint, libc::kabi_net_endpoint)> {
    let mut local = libc::kabi_net_endpoint::default();
    let mut remote = libc::kabi_net_endpoint::default();
    cvt(unsafe { libc::n_net_endpoints(h, &mut local, &mut remote) })?;
    Ok((local, remote))
}

struct Connection {
    id: libc::n_handle,
    read_timeout: Timeout,
    write_timeout: Timeout,
    nonblocking: AtomicBool,
    /// shutdown(Read) の後：読みは終わり（0）。
    read_closed: AtomicBool,
}

impl Connection {
    fn with(id: libc::n_handle) -> Arc<Connection> {
        Arc::new(Connection {
            id,
            read_timeout: Timeout::new(),
            write_timeout: Timeout::new(),
            nonblocking: AtomicBool::new(false),
            read_closed: AtomicBool::new(false),
        })
    }

    /// 網の呼出しの結果（新しい接続のハンドル）から。
    fn open(h: libc::n_handle) -> io::Result<Arc<Connection>> {
        Ok(Connection::with(cvt(h as libc::n_result)? as libc::n_handle))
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
                let h = unsafe { libc::n_handle_duplicate(shared.id) };
                if h < 0 {
                    panic!("the connection's handle cannot be given a second number: {}", error(h as libc::n_result));
                }
                h
            }
        };
        unsafe { OwnedHandle::from_raw_handle(id) }
    }

    fn as_handle(&self) -> BorrowedHandle<'_> {
        unsafe { BorrowedHandle::borrow_raw(self.id) }
    }

    fn raw(&self) -> libc::n_handle {
        self.id
    }

    fn nonblocking(&self) -> bool {
        self.nonblocking.load(Ordering::Relaxed)
    }

    /// 今の TCP の選び（`tcp_options`）。
    fn options(&self) -> io::Result<libc::kabi_net_tcp_options> {
        let mut was = libc::kabi_net_tcp_options::default();
        cvt(unsafe { libc::tcp_options(self.id, crate::ptr::null(), &mut was) })?;
        Ok(was)
    }

    /// 選びの一つを変える。輪の大きさは 0（変えない）で渡し、網の設定に従う大きさはそのまま従う。
    fn change_options(&self, change: impl FnOnce(&mut libc::kabi_net_tcp_options)) -> io::Result<()> {
        let mut set = self.options()?;
        set.send_bytes = 0;
        set.receive_bytes = 0;
        change(&mut set);
        cvt(unsafe { libc::tcp_options(self.id, &set, crate::ptr::null_mut()) }).map(drop)
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        // ハンドルは開いた接続のもので、閉じる失敗は起きない。
        unsafe { libc::n_handle_close(self.id) };
    }
}

pub struct TcpStream(Arc<Connection>);

impl TcpStream {
    pub fn connect<A: ToSocketAddrs>(addr: A) -> io::Result<TcpStream> {
        each_addr(addr, |a| TcpStream::connect_until(a, libc::KABI_CLOCK_NEVER))
    }

    pub fn connect_timeout(addr: &SocketAddr, timeout: Duration) -> io::Result<TcpStream> {
        if timeout.is_zero() {
            return Err(io::const_error!(io::ErrorKind::InvalidInput, "cannot set a 0 duration timeout"));
        }
        TcpStream::connect_until(addr, crate::sys::pal::deadline(Some(timeout)))
    }

    /// 握手が終わるまで待つ（`tcp_connect`）。立たなければ socket は閉じてある。
    fn connect_until(addr: &SocketAddr, deadline: u64) -> io::Result<TcpStream> {
        let remote = endpoint(addr);
        let r = unsafe { libc::tcp_connect(&remote, deadline, NO_CANCEL) };
        Ok(TcpStream(Connection::open(r)?))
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

    /// カーネルの TCP は受けた内容を残して見せる口を持たない（`SYS_NET_TCP_RECEIVE` は取り出す）。
    pub fn peek(&self, _: &mut [u8]) -> io::Result<usize> {
        unsupported()
    }

    pub fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() || self.0.read_closed.load(Ordering::Relaxed) {
            return Ok(0);
        }
        let nonblocking = self.0.nonblocking();
        let deadline = self.0.read_timeout.deadline(nonblocking);
        let r = unsafe { libc::tcp_recv(self.0.raw(), buf.as_mut_ptr().cast(), buf.len(), deadline) };
        Ok(waited(r, nonblocking)? as usize)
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
        let r = if self.0.nonblocking() {
            unsafe { libc::tcp_send_some(self.0.raw(), buf.as_ptr().cast(), buf.len()) }
        } else {
            let deadline = self.0.write_timeout.deadline(false);
            unsafe { libc::tcp_send_until(self.0.raw(), buf.as_ptr().cast(), buf.len(), deadline) }
        };
        Ok(waited(r, self.0.nonblocking())? as usize)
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

    /// 書く側の終わりは FIN（`tcp_finish`）。読む側の終わりはこちらで読みを止める。
    pub fn shutdown(&self, how: Shutdown) -> io::Result<()> {
        if matches!(how, Shutdown::Write | Shutdown::Both) {
            cvt(unsafe { libc::tcp_finish(self.0.raw()) })?;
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

    /// keep-alive（RFC 9293 の 3.8.4）を入れるか切る。間隔と回数は socket の選び（`tcp_options`）のまま。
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

    /// 接続の終わりの理由（`tcp_result`）：握手の失敗や断たれた接続。立つ間と握手の間は無い。
    pub fn take_error(&self) -> io::Result<Option<io::Error>> {
        let r = unsafe { libc::tcp_result(self.0.raw()) };
        if r >= 0 || failed_with(r, libc::KABI_ERR_NOT_READY) { Ok(None) } else { Ok(Some(error(r))) }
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
            let r = unsafe { libc::tcp_listen(&endpoint(a), 0) };
            Ok(TcpListener(Connection::open(r)?))
        })
    }

    pub fn socket_addr(&self) -> io::Result<SocketAddr> {
        endpoints(self.0.raw()).map(|(local, _)| from_native(&local))
    }

    pub fn accept(&self) -> io::Result<(TcpStream, SocketAddr)> {
        let nonblocking = self.0.nonblocking();
        let deadline = if nonblocking { 0 } else { libc::KABI_CLOCK_NEVER };
        let mut remote = libc::kabi_net_endpoint::default();
        let r = unsafe { libc::tcp_accept(self.0.raw(), &mut remote, deadline) };
        let id = waited(r as libc::n_result, nonblocking)?;
        Ok((TcpStream(Connection::open(id as libc::n_handle)?), from_native(&remote)))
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
    /// 口はこの機械の住所の一つに載る（`udp_open`）。住所の bytes が 0 ならその family の全部の住所に立つ。
    pub fn bind<A: ToSocketAddrs>(addr: A) -> io::Result<UdpSocket> {
        each_addr(addr, |a| {
            let connection = Connection::open(unsafe { libc::udp_open(&endpoint(a)) })?;
            Ok(UdpSocket { connection, peer: Default::default() })
        })
    }

    fn raw(&self) -> libc::n_handle {
        self.connection.raw()
    }

    pub fn peer_addr(&self) -> io::Result<SocketAddr> {
        let peer = self.peer.lock().unwrap_or_else(|e| e.into_inner());
        peer.ok_or_else(|| error(-(libc::KABI_ERR_NOT_CONNECTED as libc::n_result)))
    }

    pub fn socket_addr(&self) -> io::Result<SocketAddr> {
        endpoints(self.raw()).map(|(local, _)| from_native(&local))
    }

    /// 次の datagram（入らない分は捨てる）。相手を決めていれば、ほかからの datagram は捨てて次を見る。
    fn receive(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        let nonblocking = self.connection.nonblocking();
        // 期限は時刻なので、捨てた datagram の後も同じ期限で待つ。
        let deadline = self.connection.read_timeout.deadline(nonblocking);
        loop {
            let mut info = libc::kabi_net_received::default();
            let r = unsafe {
                libc::udp_receive(self.raw(), buf.as_mut_ptr().cast(), buf.len(), &mut info, deadline, NO_CANCEL)
            };
            let n = (waited(r, nonblocking)? as usize).min(buf.len());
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
        let deadline = self.connection.write_timeout.deadline(nonblocking);
        loop {
            let r = unsafe { libc::udp_send_to(self.raw(), &to, buf.as_ptr().cast(), buf.len()) };
            if !failed_with(r, libc::KABI_ERR_NOT_READY) {
                return cvt(r).map(|n| n as usize);
            }
            if nonblocking {
                return Err(io::Error::from(io::ErrorKind::WouldBlock));
            }
            match unsafe { libc::n_net_wait(self.raw(), libc::KABI_EVENT_SENDABLE, deadline, NO_CANCEL) } {
                0 => return Err(error(-(libc::KABI_ERR_TIMEOUT as libc::n_result))),
                w => cvt(w)?,
            };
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

    /// カーネルは IPv4 の群を持たない（`SYS_NET_UDP_JOIN` は IPv6 の群だけ）。
    pub fn join_multicast_v4(&self, _: &Ipv4Addr, _: &Ipv4Addr) -> io::Result<()> {
        unsupported()
    }

    /// IPv6 の群に入る（MLDv2、RFC 3810）。`interface` は adapter の id で、0 はカーネルが選ぶ。
    pub fn join_multicast_v6(&self, group: &Ipv6Addr, interface: u32) -> io::Result<()> {
        self.multicast_v6(group, interface, true)
    }

    pub fn leave_multicast_v4(&self, _: &Ipv4Addr, _: &Ipv4Addr) -> io::Result<()> {
        unsupported()
    }

    pub fn leave_multicast_v6(&self, group: &Ipv6Addr, interface: u32) -> io::Result<()> {
        self.multicast_v6(group, interface, false)
    }

    fn multicast_v6(&self, group: &Ipv6Addr, interface: u32, enter: bool) -> io::Result<()> {
        let group = ip_of(&IpAddr::V6(*group));
        cvt(unsafe { libc::udp_join(self.raw(), &group, interface, enter) }).map(drop)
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
    addresses: crate::vec::IntoIter<libc::kabi_net_ip>,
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
    let name = crate::ffi::CString::new(host)
        .map_err(|_| io::const_error!(io::ErrorKind::InvalidInput, "host name contains NUL"))?;
    let mut ips = vec![libc::kabi_net_ip::default(); 16];
    loop {
        let mut result = libc::kabi_dns_result::default();
        cvt(unsafe {
            libc::net_resolve(name.as_ptr(), 0, ips.as_mut_ptr(), ips.len(), &mut result, crate::ptr::null(), NO_CANCEL)
        })?;
        let count = result.count as usize;
        if count <= ips.len() {
            ips.truncate(count);
            return Ok(LookupHost { addresses: ips.into_iter(), port });
        }
        ips.resize(count, libc::kabi_net_ip::default());
    }
}
