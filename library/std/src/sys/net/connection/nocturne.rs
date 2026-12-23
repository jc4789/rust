//! 網（docs/nocturne-native-abi.md §15）：カーネルの網の級（型 `"net"`）と TCP・UDP ソケット、
//! サービス `"network"` の名前引き。
//!
//! 網の級のハンドルは OS のサービス `"network"` から初回に受け取り（`KABI_NETWORK_OPEN_SCHEMA`）、
//! ソケットの作成と操作は `core.NLIB` の `n_handle_call` と `completion_queue` の見張りで行うため、
//! `std` 自体は `core.NLIB` だけで網の機能を持てる。IPv4 と IPv6 は同じ型（`NetEndpoint`）と同じ操作で扱う。

use crate::ffi::c_void;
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
use crate::sys::pal::{
    align_up_8, create_cq, cvt, error, error_code, failed_with, n_text, unsupported,
};
use crate::time::Duration;

/// カーネルが IPv4 の datagram に書く TTL（IANA の既定の 64）。
const TTL: u32 = 64;

/// 網の核・サービス `"network"` との安定 ABI 定義（`common/net_abi.h`・`common/services_abi.h` と同一）。
mod abi {
    use crate::ffi::c_void;
    use crate::mem::size_of;

    pub const NET_OK: u64 = 0;
    pub const NET_UNREACHABLE: u64 = 1;
    pub const NET_REFUSED: u64 = 2;
    pub const NET_RESET: u64 = 3;
    pub const NET_ADDRESS_IN_USE: u64 = 4;
    pub const NET_NO_TRANSPORT: u64 = 5;
    pub const NET_PROHIBITED: u64 = 6;
    pub const NET_TIMED_OUT: u64 = 7;
    pub const NET_PARAMETER: u64 = 8;
    pub const NET_TOO_BIG: u64 = 9;
    pub const NET_GONE: u64 = 10;

    pub const NET_ANY: u64 = 0;
    pub const NET_IPV4: u64 = 4;
    pub const NET_IPV6: u64 = 6;

    pub const NET_UDP_OPEN: u64 = 10;
    pub const NET_TCP_CONNECT: u64 = 11;
    pub const NET_TCP_LISTEN: u64 = 12;

    pub const SOCKET_RECEIVABLE: u64 = 1 << 0;
    pub const SOCKET_SENDABLE: u64 = 1 << 1;

    pub const SOCKET_ENDPOINTS: u64 = 1;

    pub const UDP_SEND: u64 = 4;
    pub const UDP_RECEIVE: u64 = 5;
    pub const UDP_JOIN: u64 = 6;

    pub const TCP_ACCEPT: u64 = 4;
    pub const TCP_SEND: u64 = 5;
    pub const TCP_RECEIVE: u64 = 6;
    pub const TCP_FINISH: u64 = 7;
    pub const TCP_STATUS: u64 = 9;
    pub const TCP_OPTIONS: u64 = 10;

    pub const TCP_SYN_SENT: u64 = 1;
    pub const TCP_SYN_RECEIVED: u64 = 2;
    pub const TCP_CLOSED: u64 = 10;

    pub const NETWORK_OPEN_SCHEMA: libc::n_schema =
        libc::n_schema { lo: 0x6c39b608f06b269e, hi: 0x096a0adab64fc275 };
    pub const NETWORK_RESOLVE_SCHEMA: libc::n_schema =
        libc::n_schema { lo: 0x6653224e749e5400, hi: 0x832a1fe1b16c71a4 };
    pub const NETWORK_RESOLVED_SCHEMA: libc::n_schema =
        libc::n_schema { lo: 0xab2877b6088c2112, hi: 0x85f6f955166f00a9 };

    pub const DNS_OK: u64 = 0;
    pub const DNS_TIMEOUT: u64 = 6;
    pub const DNS_UNREACHABLE: u64 = 7;

    #[repr(C)]
    #[derive(Copy, Clone, Default)]
    pub struct NetIp {
        pub family: u64,
        pub zone: u64,
        pub bytes: [u8; 16],
    }
    const _: () = assert!(size_of::<NetIp>() == 32);

    #[repr(C)]
    #[derive(Copy, Clone, Default)]
    pub struct NetEndpoint {
        pub ip: NetIp,
        pub port: u64,
    }
    const _: () = assert!(size_of::<NetEndpoint>() == 40);

    #[repr(C)]
    #[derive(Copy, Clone)]
    pub struct NetEndpoints {
        pub local: *mut NetEndpoint,
        pub remote: *mut NetEndpoint,
    }
    const _: () = assert!(size_of::<NetEndpoints>() == 16);

    #[repr(C)]
    #[derive(Copy, Clone, Default)]
    pub struct NetTcpConnect {
        pub remote: NetEndpoint,
        pub local: NetEndpoint,
    }
    const _: () = assert!(size_of::<NetTcpConnect>() == 80);

    #[repr(C)]
    #[derive(Copy, Clone, Default)]
    pub struct NetTcpListen {
        pub local: NetEndpoint,
        pub backlog: u64,
    }
    const _: () = assert!(size_of::<NetTcpListen>() == 48);

    #[repr(C)]
    #[derive(Copy, Clone)]
    pub struct NetTcpSend {
        pub data: *const c_void,
        pub bytes: u64,
        pub flags: u64,
    }
    const _: () = assert!(size_of::<NetTcpSend>() == 24);

    #[repr(C)]
    #[derive(Copy, Clone)]
    pub struct NetTcpReceive {
        pub data: *mut c_void,
        pub bytes: u64,
    }
    const _: () = assert!(size_of::<NetTcpReceive>() == 16);

    #[repr(C)]
    #[derive(Copy, Clone, Default)]
    pub struct NetTcpStatus {
        pub state: u64,
        pub reason: u64,
        pub mss: u64,
        pub cwnd: u64,
        pub send_window: u64,
        pub stalled: u64,
        pub srtt_ns: u64,
        pub rttvar_ns: u64,
        pub unsent: u64,
        pub in_flight: u64,
        pub readable: u64,
        pub retransmits: u64,
    }
    const _: () = assert!(size_of::<NetTcpStatus>() == 96);

    #[repr(C)]
    #[derive(Copy, Clone, Default)]
    pub struct NetTcpOptions {
        pub keepalive_idle: u64,
        pub keepalive_interval: u64,
        pub give_up: u64,
        pub keepalive_probes: u64,
        pub keepalive_on: u64,
        pub no_delay: u64,
        pub send_bytes: u64,
        pub receive_bytes: u64,
    }
    const _: () = assert!(size_of::<NetTcpOptions>() == 64);

    #[repr(C)]
    #[derive(Copy, Clone)]
    pub struct NetTcpOptionsRequest {
        pub set: *const NetTcpOptions,
        pub was: *mut NetTcpOptions,
    }
    const _: () = assert!(size_of::<NetTcpOptionsRequest>() == 16);

    #[repr(C)]
    #[derive(Copy, Clone, Default)]
    pub struct NetUdpOpen {
        pub local: NetEndpoint,
        pub adapter: u64,
        pub flags: u64,
        pub member: libc::n_handle,
        pub cpu: u64,
    }
    const _: () = assert!(size_of::<NetUdpOpen>() == 72);

    #[repr(C)]
    #[derive(Copy, Clone)]
    pub struct NetSend {
        pub to: NetEndpoint,
        pub data: *const c_void,
        pub bytes: u64,
    }
    const _: () = assert!(size_of::<NetSend>() == 56);

    #[repr(C)]
    #[derive(Copy, Clone)]
    pub struct NetSendList {
        pub list: *const NetSend,
        pub count: u64,
    }
    const _: () = assert!(size_of::<NetSendList>() == 16);

    #[repr(C)]
    #[derive(Copy, Clone)]
    pub struct NetReceived {
        pub from: NetEndpoint,
        pub to: NetIp,
        pub adapter: u64,
        pub reason: u64,
        pub data: *mut c_void,
        pub capacity: u64,
        pub bytes: u64,
        pub mtu: u64,
    }
    const _: () = assert!(size_of::<NetReceived>() == 120);

    #[repr(C)]
    #[derive(Copy, Clone)]
    pub struct NetReceiveList {
        pub list: *mut NetReceived,
        pub count: u64,
    }
    const _: () = assert!(size_of::<NetReceiveList>() == 16);

    #[repr(C)]
    #[derive(Copy, Clone, Default)]
    pub struct NetJoin {
        pub group: NetIp,
        pub adapter: u64,
        pub join: u64,
    }
    const _: () = assert!(size_of::<NetJoin>() == 48);

    #[repr(C)]
    #[derive(Copy, Clone, Default)]
    pub struct NetworkOpen {
        pub tag: u64,
    }
    const _: () = assert!(size_of::<NetworkOpen>() == 8);

    #[repr(C)]
    #[derive(Copy, Clone, Default)]
    pub struct NetworkResolve {
        pub tag: u64,
        pub name: libc::n_frame_slice,
        pub families: u64,
        pub resolver: NetEndpoint,
    }
    const _: () = assert!(size_of::<NetworkResolve>() == 72);

    #[repr(C)]
    #[derive(Copy, Clone, Default)]
    pub struct NetworkResolved {
        pub tag: u64,
        pub status: u64,
        pub family: u64,
        pub ttl_ns: u64,
        pub last: u64,
        pub addresses: libc::n_frame_slice,
    }
    const _: () = assert!(size_of::<NetworkResolved>() == 56);
}

fn net_reason_error(reason: u64) -> io::Error {
    match reason {
        abi::NET_UNREACHABLE => io::Error::from(io::ErrorKind::HostUnreachable),
        abi::NET_REFUSED => io::Error::from(io::ErrorKind::ConnectionRefused),
        abi::NET_RESET => io::Error::from(io::ErrorKind::ConnectionReset),
        abi::NET_ADDRESS_IN_USE => io::Error::from(io::ErrorKind::AddrInUse),
        abi::NET_PROHIBITED => io::Error::from(io::ErrorKind::PermissionDenied),
        abi::NET_TIMED_OUT => io::Error::from(io::ErrorKind::TimedOut),
        abi::NET_GONE => io::Error::from(io::ErrorKind::NetworkDown),
        abi::NET_NO_TRANSPORT => io::Error::from(io::ErrorKind::ConnectionRefused),
        abi::NET_PARAMETER => io::Error::from(io::ErrorKind::InvalidInput),
        abi::NET_TOO_BIG => io::Error::from(io::ErrorKind::InvalidInput),
        _ => io::Error::from(io::ErrorKind::Other),
    }
}

/// サービス `"network"` から取得した網の級のハンドル（プロセス寿命の間保持する）。
fn net_class_handle() -> io::Result<libc::n_handle> {
    static NET_CLASS: Mutex<Option<OwnedHandle>> = Mutex::new(None);
    let mut guard = NET_CLASS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(ref h) = *guard {
        return Ok(h.as_raw_handle());
    }

    #[repr(C)]
    struct OpenReq {
        head: libc::n_frame,
        payload: abi::NetworkOpen,
    }
    #[repr(C)]
    struct OpenReply {
        head: libc::n_frame,
        result: libc::n_service_result,
        handles: [libc::n_handle; 2],
    }

    let mut req = OpenReq {
        head: unsafe {
            libc::n_frame_head(
                abi::NETWORK_OPEN_SCHEMA,
                size_of::<abi::NetworkOpen>() as u64,
                size_of::<abi::NetworkOpen>() as u64,
                0,
            )
        },
        payload: abi::NetworkOpen { tag: 0 },
    };
    let mut reply = OpenReply {
        head: libc::n_frame::default(),
        result: libc::n_service_result::default(),
        handles: [0; 2],
    };
    let mut answer: *mut libc::n_frame = ptr::null_mut();
    let r = unsafe {
        libc::n_service_call(
            0,
            n_text(b"network"),
            &mut req.head,
            size_of::<OpenReq>() as u64,
            &mut reply.head,
            size_of::<OpenReply>() as u64,
            &mut answer,
        )
    };
    let bytes = cvt(r)?;
    if answer.is_null() {
        return Err(error_code(libc::N_ERR_CORRUPT));
    }
    let count = unsafe { (*answer).handle_count };
    if count == 0 {
        unsafe { libc::n_service_answer_free(answer, bytes, &reply.head) };
        return Err(error_code(libc::N_ERR_CORRUPT));
    }
    let handles = unsafe { libc::n_frame_handles(answer) };
    let net_raw = unsafe { *handles };
    for i in 1..count as usize {
        let extra = unsafe { *handles.add(i) };
        if extra > 0 {
            unsafe { libc::n_handle_close(extra) };
        }
    }
    if answer != &raw mut reply.head {
        unsafe { libc::n_free(answer.cast()) };
    }
    if net_raw <= 0 {
        return Err(error_code(libc::N_ERR_CORRUPT));
    }
    let owned = unsafe { OwnedHandle::from_raw_handle(net_raw) };
    *guard = Some(owned);
    Ok(net_raw)
}

fn ip_of(ip: &IpAddr) -> abi::NetIp {
    let mut out = abi::NetIp::default();
    match ip {
        IpAddr::V4(a) => {
            out.family = abi::NET_IPV4;
            out.bytes[..4].copy_from_slice(&a.octets());
        }
        IpAddr::V6(a) => {
            out.family = abi::NET_IPV6;
            out.bytes = a.octets();
        }
    }
    out
}

/// std の住所からカーネルの端へ。
fn endpoint(addr: &SocketAddr) -> abi::NetEndpoint {
    let mut out = abi::NetEndpoint::default();
    out.ip = ip_of(&addr.ip());
    if let SocketAddr::V6(a) = addr {
        out.ip.zone = u64::from(a.scope_id());
    }
    out.port = u64::from(addr.port());
    out
}

/// カーネルの住所と port から std の住所へ。
fn socket_addr(ip: &abi::NetIp, port: u16) -> SocketAddr {
    if ip.family == abi::NET_IPV4 {
        let [a, b, c, d, ..] = ip.bytes;
        SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(a, b, c, d), port))
    } else {
        SocketAddr::V6(SocketAddrV6::new(Ipv6Addr::from(ip.bytes), port, 0, ip.zone as u32))
    }
}

fn from_native(e: &abi::NetEndpoint) -> SocketAddr {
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

/// ハンドルの local と remote の端（`N_SOCKET_ENDPOINTS`）。
fn endpoints(h: libc::n_handle) -> io::Result<(abi::NetEndpoint, abi::NetEndpoint)> {
    let mut local = abi::NetEndpoint::default();
    let mut remote = abi::NetEndpoint::default();
    let mut req = abi::NetEndpoints { local: &mut local, remote: &mut remote };
    cvt(unsafe {
        libc::n_handle_call(
            h,
            abi::SOCKET_ENDPOINTS,
            (&raw mut req).cast(),
            size_of::<abi::NetEndpoints>() as u64,
        )
    })?;
    Ok((local, remote))
}

fn tcp_status(h: libc::n_handle) -> io::Result<abi::NetTcpStatus> {
    let mut st = abi::NetTcpStatus::default();
    cvt(unsafe {
        libc::n_handle_call(
            h,
            abi::TCP_STATUS,
            (&raw mut st).cast(),
            size_of::<abi::NetTcpStatus>() as u64,
        )
    })?;
    Ok(st)
}

struct Connection {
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
                let mut dup: libc::n_handle = 0;
                let r = unsafe { libc::n_handle_duplicate(shared.id, 0, &mut dup) };
                if r < 0 {
                    panic!("the connection's handle cannot be duplicated: {}", error(r));
                }
                dup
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

    /// 今の TCP の選び（`N_TCP_OPTIONS`）。
    fn options(&self) -> io::Result<abi::NetTcpOptions> {
        let mut was = abi::NetTcpOptions::default();
        let mut req = abi::NetTcpOptionsRequest { set: ptr::null(), was: &mut was };
        cvt(unsafe {
            libc::n_handle_call(
                self.id,
                abi::TCP_OPTIONS,
                (&raw mut req).cast(),
                size_of::<abi::NetTcpOptionsRequest>() as u64,
            )
        })?;
        Ok(was)
    }

    /// 選びの一つを変える。輪の大きさは 0（変えない）で渡す。
    fn change_options(&self, change: impl FnOnce(&mut abi::NetTcpOptions)) -> io::Result<()> {
        let mut set = self.options()?;
        set.send_bytes = 0;
        set.receive_bytes = 0;
        change(&mut set);
        let mut req = abi::NetTcpOptionsRequest { set: &set, was: ptr::null_mut() };
        cvt(unsafe {
            libc::n_handle_call(
                self.id,
                abi::TCP_OPTIONS,
                (&raw mut req).cast(),
                size_of::<abi::NetTcpOptionsRequest>() as u64,
            )
        })
        .map(drop)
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
        let mut req = abi::NetTcpConnect {
            remote: endpoint(addr),
            local: abi::NetEndpoint {
                ip: abi::NetIp { family: abi::NET_ANY, zone: 0, bytes: [0; 16] },
                port: 0,
            },
        };
        let sock_raw = cvt(unsafe {
            libc::n_handle_call(
                net,
                abi::NET_TCP_CONNECT,
                (&raw mut req).cast(),
                size_of::<abi::NetTcpConnect>() as u64,
            )
        })? as libc::n_handle;
        let sock = unsafe { OwnedHandle::from_raw_handle(sock_raw) };

        let cq = create_cq()?;
        cvt(unsafe {
            libc::n_handle_watch(
                sock.as_raw_handle(),
                abi::SOCKET_SENDABLE | libc::N_EVENT_CLOSED,
                cq.as_raw_handle(),
                0,
            )
        })?;
        loop {
            let st = tcp_status(sock.as_raw_handle())?;
            if st.state == abi::TCP_CLOSED {
                return Err(if st.reason != abi::NET_OK {
                    net_reason_error(st.reason)
                } else {
                    io::Error::from(io::ErrorKind::ConnectionAborted)
                });
            }
            if st.state != abi::TCP_SYN_SENT && st.state != abi::TCP_SYN_RECEIVED {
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

    /// カーネルの TCP は受けた内容を残して見せる口を持たない。
    pub fn peek(&self, _: &mut [u8]) -> io::Result<usize> {
        unsupported()
    }

    pub fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() || self.0.read_closed.load(Ordering::Relaxed) {
            return Ok(0);
        }
        let h = self.0.raw();
        let deadline = self.0.read_timeout.deadline();
        let mut arg = abi::NetTcpReceive { data: buf.as_mut_ptr().cast(), bytes: buf.len() as u64 };
        let res = retry_socket(h, abi::SOCKET_RECEIVABLE, self.0.nonblocking(), deadline, || unsafe {
            libc::n_handle_call(
                h,
                abi::TCP_RECEIVE,
                (&raw mut arg).cast(),
                size_of::<abi::NetTcpReceive>() as u64,
            )
        });
        match res {
            Ok(n) => Ok(n as usize),
            Err(e) if e.raw_os_error() == Some(libc::N_ERR_CLOSED as i32) => {
                if let Ok(st) = tcp_status(h) {
                    if st.reason != abi::NET_OK {
                        return Err(net_reason_error(st.reason));
                    }
                }
                Err(e)
            }
            Err(e) => Err(e),
        }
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
        let mut arg = abi::NetTcpSend { data: buf.as_ptr().cast(), bytes: buf.len() as u64, flags: 0 };
        let res = retry_socket(h, abi::SOCKET_SENDABLE, self.0.nonblocking(), deadline, || unsafe {
            libc::n_handle_call(
                h,
                abi::TCP_SEND,
                (&raw mut arg).cast(),
                size_of::<abi::NetTcpSend>() as u64,
            )
        });
        match res {
            Ok(n) => Ok(n as usize),
            Err(e) if e.raw_os_error() == Some(libc::N_ERR_CLOSED as i32) => {
                if let Ok(st) = tcp_status(h) {
                    if st.reason != abi::NET_OK {
                        return Err(net_reason_error(st.reason));
                    }
                }
                Err(e)
            }
            Err(e) => Err(e),
        }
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

    /// 書く側の終わりは FIN（`N_TCP_FINISH`）。読む側の終わりはこちらで読みを止める。
    pub fn shutdown(&self, how: Shutdown) -> io::Result<()> {
        if matches!(how, Shutdown::Write | Shutdown::Both) {
            cvt(unsafe { libc::n_handle_call(self.0.raw(), abi::TCP_FINISH, ptr::null_mut(), 0) })?;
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

    /// 接続の終わりの理由（`N_TCP_STATUS` の `reason`）。
    pub fn take_error(&self) -> io::Result<Option<io::Error>> {
        let st = tcp_status(self.0.raw())?;
        if st.state == abi::TCP_CLOSED && st.reason != abi::NET_OK {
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
            let net = net_class_handle()?;
            let mut req = abi::NetTcpListen { local: endpoint(a), backlog: 0 };
            let h = cvt(unsafe {
                libc::n_handle_call(
                    net,
                    abi::NET_TCP_LISTEN,
                    (&raw mut req).cast(),
                    size_of::<abi::NetTcpListen>() as u64,
                )
            })? as RawHandle;
            Ok(TcpListener(Connection::open(h)))
        })
    }

    pub fn socket_addr(&self) -> io::Result<SocketAddr> {
        endpoints(self.0.raw()).map(|(local, _)| from_native(&local))
    }

    pub fn accept(&self) -> io::Result<(TcpStream, SocketAddr)> {
        let h = self.0.raw();
        let mut remote = abi::NetEndpoint::default();
        let accepted = retry_socket(
            h,
            abi::SOCKET_RECEIVABLE,
            self.0.nonblocking(),
            libc::N_CLOCK_NEVER,
            || unsafe {
                libc::n_handle_call(
                    h,
                    abi::TCP_ACCEPT,
                    (&raw mut remote).cast(),
                    size_of::<abi::NetEndpoint>() as u64,
                )
            },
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
            let mut req = abi::NetUdpOpen {
                local: endpoint(a),
                adapter: 0,
                flags: 0,
                member: 0,
                cpu: 0,
            };
            let h = cvt(unsafe {
                libc::n_handle_call(
                    net,
                    abi::NET_UDP_OPEN,
                    (&raw mut req).cast(),
                    size_of::<abi::NetUdpOpen>() as u64,
                )
            })? as RawHandle;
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
        endpoints(self.raw()).map(|(local, _)| from_native(&local))
    }

    /// 次の datagram（入らない分は捨てる）。ICMP の誤り知らせや相手以外の datagram は読み飛ばす。
    fn receive(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        let h = self.raw();
        let nonblocking = self.connection.nonblocking();
        let deadline = self.connection.read_timeout.deadline();
        loop {
            let mut item = abi::NetReceived {
                from: abi::NetEndpoint::default(),
                to: abi::NetIp::default(),
                adapter: 0,
                reason: 0,
                data: buf.as_mut_ptr().cast(),
                capacity: buf.len() as u64,
                bytes: 0,
                mtu: 0,
            };
            let mut list = abi::NetReceiveList { list: &mut item, count: 1 };
            let got = retry_socket(h, abi::SOCKET_RECEIVABLE, nonblocking, deadline, || unsafe {
                libc::n_handle_call(
                    h,
                    abi::UDP_RECEIVE,
                    (&raw mut list).cast(),
                    size_of::<abi::NetReceiveList>() as u64,
                )
            })?;
            if got == 0 || item.reason != abi::NET_OK {
                continue;
            }
            let n = (item.bytes as usize).min(buf.len());
            let from = from_native(&item.from);
            let peer = *self.peer.lock().unwrap_or_else(|e| e.into_inner());
            if peer.is_none_or(|p| p == from) {
                return Ok((n, from));
            }
        }
    }

    pub fn recv_from(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        self.receive(buf)
    }

    pub fn peek_from(&self, _: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        unsupported()
    }

    /// 一つの datagram を送る。
    pub fn send_to(&self, buf: &[u8], addr: &SocketAddr) -> io::Result<usize> {
        let h = self.raw();
        let nonblocking = self.connection.nonblocking();
        let deadline = self.connection.write_timeout.deadline();
        let item = abi::NetSend { to: endpoint(addr), data: buf.as_ptr().cast(), bytes: buf.len() as u64 };
        let mut list = abi::NetSendList { list: &item, count: 1 };
        retry_socket(h, abi::SOCKET_SENDABLE, nonblocking, deadline, || unsafe {
            libc::n_handle_call(
                h,
                abi::UDP_SEND,
                (&raw mut list).cast(),
                size_of::<abi::NetSendList>() as u64,
            )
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
        let mut arg = abi::NetJoin { group: ip_of(&IpAddr::V4(*group)), adapter: 0, join: enter as u64 };
        cvt(unsafe {
            libc::n_handle_call(
                self.raw(),
                abi::UDP_JOIN,
                (&raw mut arg).cast(),
                size_of::<abi::NetJoin>() as u64,
            )
        })
        .map(drop)
    }

    pub fn leave_multicast_v6(&self, group: &Ipv6Addr, interface: u32) -> io::Result<()> {
        self.multicast_v6(group, interface, false)
    }

    fn multicast_v6(&self, group: &Ipv6Addr, interface: u32, enter: bool) -> io::Result<()> {
        let mut arg = abi::NetJoin {
            group: ip_of(&IpAddr::V6(*group)),
            adapter: u64::from(interface),
            join: enter as u64,
        };
        cvt(unsafe {
            libc::n_handle_call(
                self.raw(),
                abi::UDP_JOIN,
                (&raw mut arg).cast(),
                size_of::<abi::NetJoin>() as u64,
            )
        })
        .map(drop)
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
        f.debug_struct("UdpSocket")
            .field("addr", &self.socket_addr().ok())
            .field("id", &self.raw())
            .finish()
    }
}

pub struct LookupHost {
    addresses: crate::vec::IntoIter<abi::NetIp>,
    port: u16,
}

impl Iterator for LookupHost {
    type Item = SocketAddr;
    fn next(&mut self) -> Option<SocketAddr> {
        self.addresses.next().map(|ip| socket_addr(&ip, self.port))
    }
}

/// 名前を住所へ（サービス `"network"` へ `KABI_NETWORK_RESOLVE_SCHEMA` を送って A・AAAA を受ける）。
pub fn lookup_host(host: &str, port: u16) -> io::Result<LookupHost> {
    if let Ok(v4) = host.parse::<Ipv4Addr>() {
        return Ok(LookupHost { addresses: vec![ip_of(&IpAddr::V4(v4))].into_iter(), port });
    }
    if let Ok(v6) = host.parse::<Ipv6Addr>() {
        return Ok(LookupHost { addresses: vec![ip_of(&IpAddr::V6(v6))].into_iter(), port });
    }
    if host.eq_ignore_ascii_case("localhost") {
        let ips = vec![ip_of(&IpAddr::V6(Ipv6Addr::LOCALHOST)), ip_of(&IpAddr::V4(Ipv4Addr::LOCALHOST))];
        return Ok(LookupHost { addresses: ips.into_iter(), port });
    }

    let mut chan_raw: libc::n_handle = 0;
    cvt(unsafe { libc::n_service_connect_system(n_text(b"network"), &mut chan_raw) })?;
    let chan = unsafe { OwnedHandle::from_raw_handle(chan_raw) };

    let name_bytes = host.as_bytes();
    let head_len = size_of::<libc::n_frame>();
    let fixed_len = size_of::<abi::NetworkResolve>();
    let payload_len = align_up_8(fixed_len + name_bytes.len());
    let total_len = head_len + payload_len;
    let mut words = vec![0u64; total_len / size_of::<u64>()];
    let raw = words.as_mut_ptr().cast::<u8>();
    unsafe {
        ptr::write(
            raw.cast::<libc::n_frame>(),
            libc::n_frame_head(abi::NETWORK_RESOLVE_SCHEMA, fixed_len as u64, payload_len as u64, 0),
        );
        ptr::write(
            raw.add(head_len).cast::<abi::NetworkResolve>(),
            abi::NetworkResolve {
                tag: 1,
                name: libc::n_frame_slice {
                    at: if name_bytes.is_empty() { 0 } else { (head_len + fixed_len) as u64 },
                    count: name_bytes.len() as u64,
                },
                families: 0,
                resolver: abi::NetEndpoint::default(),
            },
        );
        if !name_bytes.is_empty() {
            ptr::copy_nonoverlapping(name_bytes.as_ptr(), raw.add(head_len + fixed_len), name_bytes.len());
        }
    }
    cvt(unsafe {
        libc::n_channel_send(chan.as_raw_handle(), raw.cast::<libc::n_frame>(), total_len as u64)
    })?;

    let mut ips: Vec<abi::NetIp> = Vec::new();
    let mut last_status = abi::DNS_OK;
    let mut buf: *mut libc::n_frame = ptr::null_mut();
    let mut cap: u64 = 0;

    let result: io::Result<()> = (|| {
        loop {
            let got = cvt(unsafe {
                libc::n_channel_take(chan.as_raw_handle(), true, ptr::null_mut(), &mut buf, &mut cap)
            })?;
            if buf.is_null() || !unsafe { libc::n_frame_fits(buf, got) } {
                return Err(error_code(libc::N_ERR_CORRUPT));
            }
            if unsafe { libc::n_frame_is(buf, libc::N_SERVICE_RESULT_SCHEMA) }
                && unsafe { (*buf).payload_bytes } >= size_of::<libc::n_service_result>() as u64
            {
                let res = unsafe { &*libc::n_frame_payload(buf).cast::<libc::n_service_result>() };
                unsafe { libc::n_frame_close(buf, got) };
                if res.result < 0 {
                    return Err(error(res.result));
                }
                break;
            }
            if unsafe { libc::n_frame_is(buf, abi::NETWORK_RESOLVED_SCHEMA) }
                && unsafe { (*buf).payload_bytes } >= size_of::<abi::NetworkResolved>() as u64
            {
                let ans = unsafe { &*libc::n_frame_payload(buf).cast::<abi::NetworkResolved>() };
                if ans.tag == 1 {
                    if ans.status == abi::DNS_OK && ans.addresses.count > 0 {
                        let ptr = unsafe {
                            libc::n_frame_array(buf, ans.addresses, size_of::<abi::NetIp>() as u64)
                        };
                        if !ptr.is_null() {
                            let slice = unsafe {
                                crate::slice::from_raw_parts(
                                    ptr.cast::<abi::NetIp>(),
                                    ans.addresses.count as usize,
                                )
                            };
                            ips.extend_from_slice(slice);
                        }
                    } else if ans.status != abi::DNS_OK {
                        last_status = ans.status;
                    }
                    let done = ans.last != 0;
                    unsafe { libc::n_frame_close(buf, got) };
                    if done {
                        break;
                    }
                    continue;
                }
            }
            unsafe { libc::n_frame_close(buf, got) };
        }
        Ok(())
    })();

    if !buf.is_null() {
        unsafe { libc::n_free(buf.cast()) };
    }
    result?;

    if ips.is_empty() && last_status != abi::DNS_OK {
        return Err(match last_status {
            abi::DNS_TIMEOUT => io::Error::from(io::ErrorKind::TimedOut),
            abi::DNS_UNREACHABLE => io::Error::from(io::ErrorKind::HostUnreachable),
            _ => io::const_error!(io::ErrorKind::Other, "failed to lookup address information"),
        });
    }
    Ok(LookupHost { addresses: ips.into_iter(), port })
}
