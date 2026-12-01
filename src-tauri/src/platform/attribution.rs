//! Windows process attribution for loopback capture clients.
//!
//! The proxy sees a client's ephemeral TCP port, not its PID. On Windows the
//! owning PID is available through the extended TCP table (owner-PID class), and
//! the image name through `QueryFullProcessImageNameW`. We only attribute
//! loopback peers: a remote LAN client cannot be resolved to a local process.
//!
//! Lookups are cached for one second (bounded to 256 ports) so a burst of flows
//! does not snapshot the table for every request. Failures are never fatal — an
//! unattributable flow simply has no `app` value.

use std::net::SocketAddr;
#[cfg(windows)]
use std::{
    collections::HashMap,
    path::Path,
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};

/// How long one port → executable mapping is reused.
#[cfg(windows)]
const CACHE_TTL: Duration = Duration::from_secs(1);
/// Hard cap on cached ports; the cache is cleared when it fills.
#[cfg(windows)]
const CACHE_CAP: usize = 256;

/// Resolve the executable file name (for example `chrome.exe`) that owns a
/// loopback client endpoint. Returns `None` for remote peers and any failure.
#[cfg(windows)]
pub fn application_for_peer(peer: SocketAddr) -> Option<String> {
    if !peer.ip().is_loopback() {
        return None;
    }
    process_name_for_port(peer.port())
}

/// Resolve the owning executable name for a local TCP port.
#[cfg(windows)]
pub fn process_name_for_port(port: u16) -> Option<String> {
    if port == 0 {
        return None;
    }
    let cache = cache();
    if let Ok(entries) = cache.lock() {
        if let Some((stamp, value)) = entries.get(&port) {
            if stamp.elapsed() < CACHE_TTL {
                return value.clone();
            }
        }
    }
    let resolved = loopback_pid(port).and_then(process_name);
    if let Ok(mut entries) = cache.lock() {
        if entries.len() >= CACHE_CAP {
            entries.clear();
        }
        entries.insert(port, (Instant::now(), resolved.clone()));
    }
    resolved
}

#[cfg(windows)]
fn cache() -> &'static Mutex<HashMap<u16, (Instant, Option<String>)>> {
    static CACHE: OnceLock<Mutex<HashMap<u16, (Instant, Option<String>)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Find the PID owning a loopback TCP endpoint with `port` (IPv4 first, IPv6
/// second). Rows are validated against the returned buffer length.
#[cfg(windows)]
fn loopback_pid(port: u16) -> Option<u32> {
    use windows_sys::Win32::Foundation::ERROR_INSUFFICIENT_BUFFER;
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GetExtendedTcpTable, MIB_TCP6ROW_OWNER_PID, MIB_TCPROW_OWNER_PID, TCP_TABLE_OWNER_PID_ALL,
    };
    use windows_sys::Win32::Networking::WinSock::{AF_INET, AF_INET6};

    fn table(size: &mut u32, family: u32) -> Option<bool> {
        // SAFETY: a null table pointer with a valid size pointer is the documented
        // way to probe the required buffer size; the call writes only `size`.
        let result = unsafe {
            GetExtendedTcpTable(
                std::ptr::null_mut(),
                size,
                0,
                family,
                TCP_TABLE_OWNER_PID_ALL,
                0,
            )
        };
        if result == 0 {
            return Some(false);
        }
        (result == ERROR_INSUFFICIENT_BUFFER).then_some(true)
    }

    fn fill(buffer: &mut [u8], size: &mut u32, family: u32) -> bool {
        // SAFETY: `buffer` is writable for `buffer.len()` bytes and `size` starts
        // at that length, as required by GetExtendedTcpTable.
        unsafe {
            GetExtendedTcpTable(
                buffer.as_mut_ptr() as *mut _,
                size,
                0,
                family,
                TCP_TABLE_OWNER_PID_ALL,
                0,
            ) == 0
        }
    }

    let mut size = 0u32;
    if table(&mut size, AF_INET as u32)? && size as usize >= 4 {
        let mut buffer = vec![0u8; size as usize];
        if fill(&mut buffer, &mut size, AF_INET as u32) {
            let count = u32::from_ne_bytes(buffer[0..4].try_into().ok()?) as usize;
            let stride = std::mem::size_of::<MIB_TCPROW_OWNER_PID>();
            let end = 4usize.checked_add(count.checked_mul(stride)?)?;
            if end <= buffer.len() {
                for index in 0..count {
                    let offset = 4 + index * stride;
                    // SAFETY: the offset is within `buffer` (checked above) and the
                    // byte buffer is read with `read_unaligned`, so alignment cannot
                    // be violated.
                    let row = unsafe {
                        std::ptr::read_unaligned(
                            buffer.as_ptr().add(offset) as *const MIB_TCPROW_OWNER_PID
                        )
                    };
                    if u16::from_be((row.dwLocalPort & 0xffff) as u16) != port {
                        continue;
                    }
                    if row.dwLocalAddr.to_ne_bytes() != [127, 0, 0, 1] {
                        continue;
                    }
                    if row.dwOwningPid > 4 {
                        return Some(row.dwOwningPid);
                    }
                }
            }
        }
    }

    let mut size = 0u32;
    if table(&mut size, AF_INET6 as u32)? && size as usize >= 4 {
        let mut buffer = vec![0u8; size as usize];
        if fill(&mut buffer, &mut size, AF_INET6 as u32) {
            let count = u32::from_ne_bytes(buffer[0..4].try_into().ok()?) as usize;
            let stride = std::mem::size_of::<MIB_TCP6ROW_OWNER_PID>();
            let end = 4usize.checked_add(count.checked_mul(stride)?)?;
            if end <= buffer.len() {
                for index in 0..count {
                    let offset = 4 + index * stride;
                    // SAFETY: same bounds/alignment reasoning as the IPv4 table.
                    let row = unsafe {
                        std::ptr::read_unaligned(
                            buffer.as_ptr().add(offset) as *const MIB_TCP6ROW_OWNER_PID
                        )
                    };
                    if u16::from_be((row.dwLocalPort & 0xffff) as u16) != port {
                        continue;
                    }
                    if row.ucLocalAddr != [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1] {
                        continue;
                    }
                    if row.dwOwningPid > 4 {
                        return Some(row.dwOwningPid);
                    }
                }
            }
        }
    }
    None
}

/// Executable file name for a PID (lossy UTF-8, file name only).
#[cfg(windows)]
fn process_name(pid: u32) -> Option<String> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };

    let mut buffer = [0u16; 1024];
    let mut length = buffer.len() as u32;
    // SAFETY: the handle is opened with query-only rights and closed below. The
    // buffer pointer is valid for `length` UTF-16 code units.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return None;
        }
        let ok = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            buffer.as_mut_ptr(),
            &mut length,
        );
        CloseHandle(handle);
        if ok == 0 || length == 0 {
            return None;
        }
        let path = String::from_utf16_lossy(&buffer[..length as usize]);
        Path::new(&path)
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
    }
}

#[cfg(not(windows))]
pub fn application_for_peer(_: SocketAddr) -> Option<String> {
    None
}

#[cfg(not(windows))]
pub fn process_name_for_port(_: u16) -> Option<String> {
    None
}

/// True when a lookup can work on this platform (used by status/diagnostics).
#[allow(dead_code)] // kept for platform reporting/tests; unused on non-Windows callers today
pub const fn supported() -> bool {
    cfg!(windows)
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::net::{TcpListener, TcpStream};

    #[test]
    fn loopback_client_resolves_to_this_test_executable() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let peer = client.local_addr().unwrap();
        let expected = std::env::current_exe()
            .unwrap()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert_eq!(
            application_for_peer(peer).as_deref(),
            Some(expected.as_str())
        );
        assert_eq!(
            process_name_for_port(peer.port()).as_deref(),
            Some(expected.as_str())
        );
        // Cached second lookup must be stable.
        assert_eq!(
            process_name_for_port(peer.port()).as_deref(),
            Some(expected.as_str())
        );
    }

    #[test]
    fn remote_and_unused_peers_have_no_application() {
        assert_eq!(
            application_for_peer("192.0.2.1:4567".parse().unwrap()),
            None
        );
        assert_eq!(process_name_for_port(0), None);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        assert_eq!(process_name_for_port(port), None);
    }

    #[test]
    fn platform_is_supported_on_windows() {
        assert!(supported());
    }
}
