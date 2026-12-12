//! On-demand TCP/UDP connection and listening-port enumeration plus TCP disconnect
//! via dynamically loaded `iphlpapi.dll`.
//!
//! Uses `GetExtendedTcpTable` (`TCP_TABLE_OWNER_PID_ALL`), `GetExtendedUdpTable`
//! (`UDP_TABLE_OWNER_PID`), and `SetTcpEntry` (`MIB_TCP_STATE_DELETE_TCB`) across
//! `AF_INET` and `AF_INET6` without WMI/PDH or extra external crates.

use std::ffi::c_void;
use std::mem::{size_of, transmute};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::ptr;
use std::sync::Arc;

use loom_pal_api::PalError;
use loom_types::{ProcessSocketRecord, SocketProtocol, TcpConnectionState};
use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_ELEVATION_REQUIRED, ERROR_INSUFFICIENT_BUFFER,
    ERROR_MR_MID_NOT_FOUND, ERROR_NOT_FOUND, NO_ERROR,
};
use windows_sys::Win32::NetworkManagement::IpHelper::MIB_TCPROW_LH;
use windows_sys::core::BOOL;

use crate::handle::{OwnedModule, map_win32_error};

/// IPv4 address family (`AF_INET`).
const AF_INET: u32 = 2;
/// IPv6 address family (`AF_INET6`).
const AF_INET6: u32 = 23;

/// `TCP_TABLE_CLASS::TCP_TABLE_OWNER_PID_ALL` (`tcpmib.h`).
const TCP_TABLE_OWNER_PID_ALL: u32 = 5;
/// `UDP_TABLE_CLASS::UDP_TABLE_OWNER_PID` (`udpmib.h`).
const UDP_TABLE_OWNER_PID: u32 = 1;

/// `MIB_TCP_STATE::MIB_TCP_STATE_LISTEN` (`tcpmib.h`).
const MIB_TCP_STATE_LISTEN: u32 = 2;
/// `MIB_TCP_STATE::MIB_TCP_STATE_DELETE_TCB` (`tcpmib.h`).
const MIB_TCP_STATE_DELETE_TCB: u32 = 12;

/// Upper bound on table allocation (16 MiB) to guard against pathological responses.
const MAX_TABLE_BYTES: usize = 16 * 1024 * 1024;
/// Maximum retry iterations on `ERROR_INSUFFICIENT_BUFFER`.
const MAX_RETRIES: usize = 4;

type GetExtendedTcpTableFn = unsafe extern "system" fn(
    p_tcp_table: *mut c_void,
    pdw_size: *mut u32,
    b_order: BOOL,
    ul_af: u32,
    table_class: u32,
    reserved: u32,
) -> u32;

type GetExtendedUdpTableFn = unsafe extern "system" fn(
    p_udp_table: *mut c_void,
    pdw_size: *mut u32,
    b_order: BOOL,
    ul_af: u32,
    table_class: u32,
    reserved: u32,
) -> u32;

type SetTcpEntryFn = unsafe extern "system" fn(p_tcp_row: *const MibTcpRow) -> u32;

/// `MIB_TCPROW` (`tcpmib.h`, 20 bytes) passed to `SetTcpEntry`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // Fields are consumed across the Win32 `SetTcpEntry` FFI boundary.
struct MibTcpRow {
    dw_state: u32,
    dw_local_addr: u32,
    dw_local_port: u32,
    dw_remote_addr: u32,
    dw_remote_port: u32,
}

const _: () = {
    assert!(
        size_of::<MibTcpRow>() == size_of::<MIB_TCPROW_LH>(),
        "MibTcpRow size must match MIB_TCPROW_LH"
    );
};

/// `MIB_TCPROW_OWNER_PID` (`tcpmib.h`, 24 bytes).
#[repr(C)]
#[derive(Clone, Copy)]
struct MibTcpRowOwnerPid {
    dw_state: u32,
    dw_local_addr: u32,
    dw_local_port: u32,
    dw_remote_addr: u32,
    dw_remote_port: u32,
    dw_owning_pid: u32,
}

/// `MIB_TCP6ROW_OWNER_PID` (`tcpmib.h`, 56 bytes).
#[repr(C)]
#[derive(Clone, Copy)]
struct MibTcp6RowOwnerPid {
    uc_local_addr: [u8; 16],
    dw_local_scope_id: u32,
    dw_local_port: u32,
    uc_remote_addr: [u8; 16],
    dw_remote_scope_id: u32,
    dw_remote_port: u32,
    dw_state: u32,
    dw_owning_pid: u32,
}

/// `MIB_UDPROW_OWNER_PID` (`udpmib.h`, 12 bytes).
#[repr(C)]
#[derive(Clone, Copy)]
struct MibUdpRowOwnerPid {
    dw_local_addr: u32,
    dw_local_port: u32,
    dw_owning_pid: u32,
}

/// `MIB_UDP6ROW_OWNER_PID` (`udpmib.h`, 28 bytes).
#[repr(C)]
#[derive(Clone, Copy)]
struct MibUdp6RowOwnerPid {
    uc_local_addr: [u8; 16],
    dw_local_scope_id: u32,
    dw_local_port: u32,
    dw_owning_pid: u32,
}

/// Lists all listening TCP (`LISTEN`) and bound UDP endpoints across IPv4 and IPv6.
///
/// Results are sorted deterministically by `(local_port, protocol, pid, local_addr)`.
pub fn list_listening_ports() -> Result<Vec<ProcessSocketRecord>, PalError> {
    collect_socket_records(true, None)
}

/// Lists active TCP (all MIB states, with remote endpoint when connected) and UDP endpoints
/// across IPv4 and IPv6, optionally filtered to a single `pid_filter`.
///
/// Results are sorted deterministically and deduplicated.
pub(crate) fn list_network_connections(
    pid_filter: Option<u32>,
) -> Result<Vec<ProcessSocketRecord>, PalError> {
    collect_socket_records(false, pid_filter)
}

/// Terminates an active IPv4 TCP connection matching the 4-tuple via
/// `SetTcpEntry(MIB_TCP_STATE_DELETE_TCB)`.
///
/// - IPv6 endpoints return [`PalError::Unsupported`] (Windows `SetTcpEntry` is IPv4-only).
/// - Unprivileged calls (`ERROR_ACCESS_DENIED`, `ERROR_ELEVATION_REQUIRED`, or Windows's
///   `ERROR_MR_MID_NOT_FOUND` = `317`) return [`PalError::ElevationRequired`].
pub(crate) fn close_tcp_connection(
    local_addr: &str,
    local_port: u16,
    remote_addr: &str,
    remote_port: u16,
) -> Result<(), PalError> {
    let row = build_delete_tcb_row(local_addr, local_port, remote_addr, remote_port)?;

    let iphlpapi = OwnedModule::load("iphlpapi.dll")?;
    let set_entry_addr = iphlpapi
        .proc_addr(b"SetTcpEntry\0")
        .ok_or(PalError::Unsupported(
            "SetTcpEntry is unavailable in iphlpapi.dll",
        ))?;
    // SAFETY: Signature matches `ULONG WINAPI SetTcpEntry(PMIB_TCPROW pTcpRow)` in `iphlpapi.h`.
    let set_tcp_entry: SetTcpEntryFn = unsafe { transmute(set_entry_addr) };

    // SAFETY: `row` is a valid, stack-allocated `MIB_TCPROW` with `dwState = MIB_TCP_STATE_DELETE_TCB`.
    let rc = unsafe { set_tcp_entry(&row) };
    map_set_tcp_entry_error(rc)
}

/// Validates and encodes a TCP 4-tuple into a `MIB_TCPROW` ready for `SetTcpEntry`.
fn build_delete_tcb_row(
    local_addr: &str,
    local_port: u16,
    remote_addr: &str,
    remote_port: u16,
) -> Result<MibTcpRow, PalError> {
    if local_port == 0 || remote_port == 0 {
        return Err(PalError::InvalidArgument(
            "TCP local and remote ports must be non-zero".into(),
        ));
    }

    let local_ip: IpAddr = local_addr.trim().parse().map_err(|_| {
        PalError::InvalidArgument(format!("invalid local IP address: '{local_addr}'"))
    })?;
    let remote_ip: IpAddr = remote_addr.trim().parse().map_err(|_| {
        PalError::InvalidArgument(format!("invalid remote IP address: '{remote_addr}'"))
    })?;

    let (local_v4, remote_v4) = match (local_ip, remote_ip) {
        (IpAddr::V4(l), IpAddr::V4(r)) => (l, r),
        (IpAddr::V6(_), _) | (_, IpAddr::V6(_)) => {
            return Err(PalError::Unsupported(
                "Windows SetTcpEntry only supports IPv4 TCP connections",
            ));
        }
    };

    Ok(MibTcpRow {
        dw_state: MIB_TCP_STATE_DELETE_TCB,
        dw_local_addr: encode_ipv4(local_v4),
        dw_local_port: encode_port(local_port),
        dw_remote_addr: encode_ipv4(remote_v4),
        dw_remote_port: encode_port(remote_port),
    })
}

/// Maps `SetTcpEntry` Win32 return codes into structured [`PalError`] values.
///
/// Windows returns `ERROR_MR_MID_NOT_FOUND` (`317`) alongside `ERROR_ACCESS_DENIED` (`5`) when
/// `SetTcpEntry` is invoked without Administrator privileges.
fn map_set_tcp_entry_error(rc: u32) -> Result<(), PalError> {
    match rc {
        NO_ERROR => Ok(()),
        ERROR_ACCESS_DENIED | ERROR_ELEVATION_REQUIRED | ERROR_MR_MID_NOT_FOUND => {
            Err(PalError::ElevationRequired)
        }
        ERROR_NOT_FOUND => Err(PalError::InvalidArgument(
            "TCP connection not found (may have already closed)".into(),
        )),
        other => Err(map_win32_error(other, None, "SetTcpEntry")),
    }
}

fn collect_socket_records(
    listening_only: bool,
    pid_filter: Option<u32>,
) -> Result<Vec<ProcessSocketRecord>, PalError> {
    let iphlpapi = OwnedModule::load("iphlpapi.dll")?;

    let tcp_addr = iphlpapi
        .proc_addr(b"GetExtendedTcpTable\0")
        .ok_or(PalError::Unsupported(
            "GetExtendedTcpTable is unavailable in iphlpapi.dll",
        ))?;
    let udp_addr = iphlpapi
        .proc_addr(b"GetExtendedUdpTable\0")
        .ok_or(PalError::Unsupported(
            "GetExtendedUdpTable is unavailable in iphlpapi.dll",
        ))?;

    // SAFETY: Function signatures match `iphlpapi.h` definitions for `GetExtendedTcpTable` and `GetExtendedUdpTable`.
    let get_tcp_table: GetExtendedTcpTableFn = unsafe { transmute(tcp_addr) };
    let get_udp_table: GetExtendedUdpTableFn = unsafe { transmute(udp_addr) };

    let mut records = Vec::with_capacity(if pid_filter.is_some() { 16 } else { 64 });
    let state_udp: Arc<str> = Arc::from(TcpConnectionState::Udp.as_str());

    // 1. IPv4 TCP endpoints.
    if let Some(buf) = query_iphlpapi_table(
        get_tcp_table,
        AF_INET,
        TCP_TABLE_OWNER_PID_ALL,
        "GetExtendedTcpTable",
    )? {
        for_each_table_row::<MibTcpRowOwnerPid>(&buf, |row| {
            if pid_filter.is_some_and(|pid| row.dw_owning_pid != pid) {
                return;
            }
            if listening_only && row.dw_state != MIB_TCP_STATE_LISTEN {
                return;
            }
            records.push(tcp4_row_to_record(row));
        });
    }

    // 2. IPv6 TCP endpoints.
    if let Some(buf) = query_iphlpapi_table(
        get_tcp_table,
        AF_INET6,
        TCP_TABLE_OWNER_PID_ALL,
        "GetExtendedTcpTable",
    )? {
        for_each_table_row::<MibTcp6RowOwnerPid>(&buf, |row| {
            if pid_filter.is_some_and(|pid| row.dw_owning_pid != pid) {
                return;
            }
            if listening_only && row.dw_state != MIB_TCP_STATE_LISTEN {
                return;
            }
            records.push(tcp6_row_to_record(row));
        });
    }

    // 3. IPv4 UDP bound endpoints.
    if let Some(buf) = query_iphlpapi_table(
        get_udp_table,
        AF_INET,
        UDP_TABLE_OWNER_PID,
        "GetExtendedUdpTable",
    )? {
        for_each_table_row::<MibUdpRowOwnerPid>(&buf, |row| {
            if pid_filter.is_some_and(|pid| row.dw_owning_pid != pid) {
                return;
            }
            records.push(ProcessSocketRecord {
                protocol: SocketProtocol::Udp,
                local_addr: Arc::from(decode_ipv4(row.dw_local_addr)),
                local_port: decode_port(row.dw_local_port),
                remote_addr: None,
                remote_port: None,
                state: Arc::clone(&state_udp),
                pid: row.dw_owning_pid,
            });
        });
    }

    // 4. IPv6 UDP bound endpoints.
    if let Some(buf) = query_iphlpapi_table(
        get_udp_table,
        AF_INET6,
        UDP_TABLE_OWNER_PID,
        "GetExtendedUdpTable",
    )? {
        for_each_table_row::<MibUdp6RowOwnerPid>(&buf, |row| {
            if pid_filter.is_some_and(|pid| row.dw_owning_pid != pid) {
                return;
            }
            records.push(ProcessSocketRecord {
                protocol: SocketProtocol::Udp6,
                local_addr: Arc::from(decode_ipv6(row.uc_local_addr)),
                local_port: decode_port(row.dw_local_port),
                remote_addr: None,
                remote_port: None,
                state: Arc::clone(&state_udp),
                pid: row.dw_owning_pid,
            });
        });
    }

    records.sort_by(|a, b| {
        (
            a.local_port,
            a.protocol,
            a.pid,
            a.local_addr.as_ref(),
            a.remote_addr.as_deref(),
            a.remote_port,
            a.state.as_ref(),
        )
            .cmp(&(
                b.local_port,
                b.protocol,
                b.pid,
                b.local_addr.as_ref(),
                b.remote_addr.as_deref(),
                b.remote_port,
                b.state.as_ref(),
            ))
    });
    records.dedup();
    Ok(records)
}

fn tcp4_row_to_record(row: MibTcpRowOwnerPid) -> ProcessSocketRecord {
    let state = TcpConnectionState::from_mib_state(row.dw_state);
    let remote_port = decode_port(row.dw_remote_port);
    let has_remote =
        state != TcpConnectionState::Listen && !(row.dw_remote_addr == 0 && remote_port == 0);
    ProcessSocketRecord {
        protocol: SocketProtocol::Tcp,
        local_addr: Arc::from(decode_ipv4(row.dw_local_addr)),
        local_port: decode_port(row.dw_local_port),
        remote_addr: has_remote.then(|| Arc::from(decode_ipv4(row.dw_remote_addr))),
        remote_port: has_remote.then_some(remote_port),
        state: Arc::from(state.as_str()),
        pid: row.dw_owning_pid,
    }
}

fn tcp6_row_to_record(row: MibTcp6RowOwnerPid) -> ProcessSocketRecord {
    let state = TcpConnectionState::from_mib_state(row.dw_state);
    let remote_port = decode_port(row.dw_remote_port);
    let has_remote = state != TcpConnectionState::Listen
        && !(row.uc_remote_addr == [0u8; 16] && remote_port == 0);
    ProcessSocketRecord {
        protocol: SocketProtocol::Tcp6,
        local_addr: Arc::from(decode_ipv6(row.uc_local_addr)),
        local_port: decode_port(row.dw_local_port),
        remote_addr: has_remote.then(|| Arc::from(decode_ipv6(row.uc_remote_addr))),
        remote_port: has_remote.then_some(remote_port),
        state: Arc::from(state.as_str()),
        pid: row.dw_owning_pid,
    }
}

fn query_iphlpapi_table(
    query_fn: GetExtendedTcpTableFn,
    af: u32,
    table_class: u32,
    api_name: &str,
) -> Result<Option<Vec<u32>>, PalError> {
    let mut size: u32 = 0;
    // SAFETY: Null buffer queries required byte count.
    let rc = unsafe { query_fn(ptr::null_mut(), &mut size, 0, af, table_class, 0) };
    if rc == NO_ERROR || size == 0 {
        return Ok(None);
    }
    if rc != ERROR_INSUFFICIENT_BUFFER {
        // IPv6 may be disabled on some hosts; treat unsupported address family gracefully.
        if af == AF_INET6 {
            return Ok(None);
        }
        return Err(map_win32_error(rc, None, api_name));
    }

    for _ in 0..MAX_RETRIES {
        let alloc_bytes = (size as usize).min(MAX_TABLE_BYTES);
        if alloc_bytes < size_of::<u32>() {
            return Ok(None);
        }
        let mut buf = vec![0u32; alloc_bytes.div_ceil(size_of::<u32>())];
        let mut buf_bytes = (buf.len() * size_of::<u32>()) as u32;
        // SAFETY: `buf` is 4-byte aligned and writable for `buf_bytes`.
        let rc = unsafe {
            query_fn(
                buf.as_mut_ptr().cast::<c_void>(),
                &mut buf_bytes,
                0,
                af,
                table_class,
                0,
            )
        };
        if rc == NO_ERROR {
            return Ok(Some(buf));
        }
        if rc == ERROR_INSUFFICIENT_BUFFER && (buf_bytes as usize) <= MAX_TABLE_BYTES {
            size = buf_bytes;
            continue;
        }
        if af == AF_INET6 {
            return Ok(None);
        }
        return Err(map_win32_error(rc, None, api_name));
    }

    Ok(None)
}

/// Visits each `T` row in a `MIB_*TABLE_OWNER_PID` buffer (`dwNumEntries: u32` followed by `T` rows)
/// without allocating an intermediate `Vec<T>`.
fn for_each_table_row<T: Copy>(buf: &[u32], mut visit: impl FnMut(T)) {
    if buf.is_empty() {
        return;
    }
    let count = buf[0] as usize;
    let payload_bytes = (buf.len() - 1) * size_of::<u32>();
    let max_fit = payload_bytes / size_of::<T>();
    let n = count.min(max_fit);
    // SAFETY: `buf[1..]` is 4-byte aligned and has at least `n * size_of::<T>()` readable bytes.
    let base_ptr = unsafe { buf.as_ptr().add(1).cast::<T>() };
    for i in 0..n {
        // SAFETY: `i < n <= max_fit`, so reading `T` at `base_ptr.add(i)` is strictly in bounds.
        let row = unsafe { ptr::read_unaligned(base_ptr.add(i)) };
        visit(row);
    }
}

/// Decodes a Windows MIB port word (network byte order stored in the low 16 bits of a `u32`).
#[inline]
pub(crate) fn decode_port(raw_port: u32) -> u16 {
    u16::from_be((raw_port & 0xFFFF) as u16)
}

/// Encodes a host-order port into a Windows MIB port word (network byte order in the low 16 bits).
#[inline]
pub(crate) fn encode_port(port: u16) -> u32 {
    u32::from(port.to_be())
}

/// Formats a Windows MIB IPv4 address (`u32` in network byte order in memory) into dotted-quad text.
#[inline]
pub(crate) fn decode_ipv4(raw_addr: u32) -> String {
    Ipv4Addr::from(raw_addr.to_ne_bytes()).to_string()
}

/// Encodes an IPv4 address into a Windows MIB IPv4 `u32` (network byte order in memory).
#[inline]
pub(crate) fn encode_ipv4(addr: Ipv4Addr) -> u32 {
    u32::from_ne_bytes(addr.octets())
}

/// Formats a 16-byte IPv6 address into canonical RFC 5952 text.
#[inline]
pub(crate) fn decode_ipv6(raw_addr: [u8; 16]) -> String {
    Ipv6Addr::from(raw_addr).to_string()
}

#[cfg(test)]
mod tests {
    use std::mem::{align_of, size_of};
    use std::net::{TcpListener, TcpStream};

    use super::*;

    #[test]
    fn abi_mib_row_layouts_match_windows_sdk() {
        assert_eq!(size_of::<MibTcpRow>(), 20);
        assert_eq!(align_of::<MibTcpRow>(), 4);
        assert_eq!(size_of::<MibTcpRowOwnerPid>(), 24);
        assert_eq!(align_of::<MibTcpRowOwnerPid>(), 4);
        assert_eq!(size_of::<MibTcp6RowOwnerPid>(), 56);
        assert_eq!(align_of::<MibTcp6RowOwnerPid>(), 4);
        assert_eq!(size_of::<MibUdpRowOwnerPid>(), 12);
        assert_eq!(align_of::<MibUdpRowOwnerPid>(), 4);
        assert_eq!(size_of::<MibUdp6RowOwnerPid>(), 28);
        assert_eq!(align_of::<MibUdp6RowOwnerPid>(), 4);
    }

    #[test]
    fn ipv4_ipv6_and_port_encoding_round_trips() {
        // Port 8080 (0x1F90) in network byte order stored in low 16 bits -> 0x901F.
        assert_eq!(decode_port(encode_port(8080)), 8080);
        assert_eq!(decode_port(encode_port(443)), 443);

        // 127.0.0.1 in memory bytes [127, 0, 0, 1].
        let loopback = encode_ipv4(Ipv4Addr::new(127, 0, 0, 1));
        assert_eq!(decode_ipv4(loopback), "127.0.0.1");
        assert_eq!(decode_ipv4(0), "0.0.0.0");

        let mut v6_loopback = [0u8; 16];
        v6_loopback[15] = 1;
        assert_eq!(decode_ipv6(v6_loopback), "::1");
    }

    #[test]
    fn tcp_row_conversion_maps_all_mib_states_and_remote_endpoints() {
        let local = encode_ipv4(Ipv4Addr::new(10, 0, 0, 2));
        let remote = encode_ipv4(Ipv4Addr::new(93, 184, 216, 34));

        // LISTEN omits remote endpoint and is not disconnectable.
        let listen = tcp4_row_to_record(MibTcpRowOwnerPid {
            dw_state: 2,
            dw_local_addr: local,
            dw_local_port: encode_port(8080),
            dw_remote_addr: 0,
            dw_remote_port: 0,
            dw_owning_pid: 42,
        });
        assert_eq!(listen.state.as_ref(), "LISTEN");
        assert_eq!(listen.tcp_state(), TcpConnectionState::Listen);
        assert!(listen.remote_addr.is_none());
        assert!(listen.remote_port.is_none());
        assert!(!listen.can_disconnect());

        // ESTABLISHED populates remote endpoint and is disconnectable.
        let estab = tcp4_row_to_record(MibTcpRowOwnerPid {
            dw_state: 5,
            dw_local_addr: local,
            dw_local_port: encode_port(51234),
            dw_remote_addr: remote,
            dw_remote_port: encode_port(443),
            dw_owning_pid: 42,
        });
        assert_eq!(estab.state.as_ref(), "ESTABLISHED");
        assert_eq!(estab.tcp_state(), TcpConnectionState::Established);
        assert_eq!(estab.remote_addr.as_deref(), Some("93.184.216.34"));
        assert_eq!(estab.remote_port, Some(443));
        assert!(estab.can_disconnect());

        // IPv6 TIME_WAIT maps properly.
        let mut v6 = [0u8; 16];
        v6[15] = 1;
        let tw6 = tcp6_row_to_record(MibTcp6RowOwnerPid {
            uc_local_addr: v6,
            dw_local_scope_id: 0,
            dw_local_port: encode_port(55000),
            uc_remote_addr: v6,
            dw_remote_scope_id: 0,
            dw_remote_port: encode_port(8443),
            dw_state: 11,
            dw_owning_pid: 99,
        });
        assert_eq!(tw6.protocol, SocketProtocol::Tcp6);
        assert_eq!(tw6.state.as_ref(), "TIME_WAIT");
        assert_eq!(tw6.tcp_state(), TcpConnectionState::TimeWait);
        assert_eq!(tw6.remote_addr.as_deref(), Some("::1"));
        assert_eq!(tw6.remote_port, Some(8443));
    }

    #[test]
    fn close_tcp_connection_validation_and_error_mapping() {
        let row = build_delete_tcb_row("127.0.0.1", 50000, "127.0.0.1", 443).expect("valid IPv4");
        assert_eq!(row.dw_state, MIB_TCP_STATE_DELETE_TCB);
        assert_eq!(decode_ipv4(row.dw_local_addr), "127.0.0.1");
        assert_eq!(decode_port(row.dw_local_port), 50000);
        assert_eq!(decode_ipv4(row.dw_remote_addr), "127.0.0.1");
        assert_eq!(decode_port(row.dw_remote_port), 443);

        // IPv6 must return Unsupported.
        assert!(matches!(
            close_tcp_connection("::1", 50000, "::1", 443),
            Err(PalError::Unsupported(_))
        ));
        assert!(matches!(
            close_tcp_connection("127.0.0.1", 50000, "::1", 443),
            Err(PalError::Unsupported(_))
        ));

        // Zero ports and invalid IP strings return InvalidArgument.
        assert!(matches!(
            close_tcp_connection("127.0.0.1", 0, "127.0.0.1", 443),
            Err(PalError::InvalidArgument(_))
        ));
        assert!(matches!(
            close_tcp_connection("not-an-ip", 50000, "127.0.0.1", 443),
            Err(PalError::InvalidArgument(_))
        ));

        // Error mapping: access denied / 317 -> ElevationRequired, NO_ERROR -> Ok.
        assert!(map_set_tcp_entry_error(NO_ERROR).is_ok());
        assert!(matches!(
            map_set_tcp_entry_error(ERROR_ACCESS_DENIED),
            Err(PalError::ElevationRequired)
        ));
        assert!(matches!(
            map_set_tcp_entry_error(ERROR_ELEVATION_REQUIRED),
            Err(PalError::ElevationRequired)
        ));
        assert!(matches!(
            map_set_tcp_entry_error(ERROR_MR_MID_NOT_FOUND),
            Err(PalError::ElevationRequired)
        ));
        assert!(matches!(
            map_set_tcp_entry_error(ERROR_NOT_FOUND),
            Err(PalError::InvalidArgument(_))
        ));
    }

    #[test]
    fn list_listening_ports_and_network_connections_detect_live_sockets() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral loopback port");
        let bound_port = listener.local_addr().expect("local_addr").port();
        let my_pid = std::process::id();

        let ports = list_listening_ports().expect("list_listening_ports");
        let found = ports.iter().find(|r| {
            r.pid == my_pid && r.local_port == bound_port && r.protocol == SocketProtocol::Tcp
        });
        let record = found.expect("current test process ephemeral TCP listener must be reported");
        assert_eq!(record.local_addr.as_ref(), "127.0.0.1");
        assert_eq!(record.state.as_ref(), "LISTEN");
        assert!(record.remote_addr.is_none());
        assert!(record.remote_port.is_none());

        // Establish a loopback TCP connection and verify full-state PID-filtered listing sees it.
        let client = TcpStream::connect(("127.0.0.1", bound_port)).expect("connect loopback");
        let client_port = client.local_addr().expect("client local_addr").port();
        let (_server, _peer) = listener.accept().expect("accept loopback");

        let pid_conns =
            list_network_connections(Some(my_pid)).expect("list_network_connections(Some(self))");
        assert!(
            pid_conns.iter().all(|r| r.pid == my_pid),
            "pid_filter must return only matching PID rows"
        );
        let established = pid_conns.iter().find(|r| {
            r.protocol == SocketProtocol::Tcp
                && r.local_port == client_port
                && r.remote_port == Some(bound_port)
                && r.tcp_state() == TcpConnectionState::Established
        });
        let conn = established.expect("established loopback TCP connection must be listed");
        assert_eq!(conn.remote_addr.as_deref(), Some("127.0.0.1"));
        assert!(conn.can_disconnect());

        drop(client);
        drop(listener);
    }
}
