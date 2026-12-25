use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use url::Url;

use crate::config::Config;

const DEFAULT_PROBE_TIMEOUT: Duration = Duration::from_millis(1500);
const PER_ADDR_CONNECT_CAP: Duration = Duration::from_millis(600);
const MAX_IN_FLIGHT_PROBES: usize = 3;
const FALLBACK_PROBE_TARGETS: [(&str, u16); 2] = [("open.feishu.cn", 443), ("api.github.com", 443)];

static IN_FLIGHT_PROBES: AtomicUsize = AtomicUsize::new(0);

struct ProbeSlotGuard;

impl ProbeSlotGuard {
    fn try_acquire() -> Option<Self> {
        let mut cur = IN_FLIGHT_PROBES.load(Ordering::Acquire);
        loop {
            if cur >= MAX_IN_FLIGHT_PROBES {
                return None;
            }
            match IN_FLIGHT_PROBES.compare_exchange_weak(
                cur,
                cur + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Some(Self),
                Err(next) => cur = next,
            }
        }
    }
}

impl Drop for ProbeSlotGuard {
    fn drop(&mut self) {
        IN_FLIGHT_PROBES.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Returns true if the host has at least one active, running, non-loopback,
/// non-link-local IPv4 or IPv6 interface address.
#[cfg(unix)]
pub fn has_active_external_interface() -> bool {
    struct IfAddrsGuard(*mut libc::ifaddrs);
    impl Drop for IfAddrsGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: self.0 was returned by libc::getifaddrs and is freed once here.
                unsafe { libc::freeifaddrs(self.0) };
            }
        }
    }

    let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: head is a valid out-pointer for libc::getifaddrs.
    if unsafe { libc::getifaddrs(&mut head) } != 0 || head.is_null() {
        // Fail open on unexpected OS syscall failure so a broken syscall doesn't freeze patrols.
        return true;
    }
    let _guard = IfAddrsGuard(head);

    let required_flags = (libc::IFF_UP | libc::IFF_RUNNING) as libc::c_uint;
    let mut cur = head;
    while !cur.is_null() {
        // SAFETY: cur traverses the null-terminated linked list returned by getifaddrs.
        let ifa = unsafe { &*cur };
        cur = ifa.ifa_next;

        if (ifa.ifa_flags & required_flags) != required_flags {
            continue;
        }
        if (ifa.ifa_flags & libc::IFF_LOOPBACK as libc::c_uint) != 0 {
            continue;
        }
        if ifa.ifa_addr.is_null() {
            continue;
        }

        // SAFETY: ifa.ifa_addr is non-null; sa_family is checked before casting.
        let family = unsafe { (*ifa.ifa_addr).sa_family } as i32;
        if family == libc::AF_INET {
            // SAFETY: check sa_len before reading sockaddr_in unaligned.
            let sa_len = unsafe { (*ifa.ifa_addr).sa_len } as usize;
            if sa_len < std::mem::size_of::<libc::sockaddr_in>() {
                continue;
            }
            let sin = unsafe { std::ptr::read_unaligned(ifa.ifa_addr as *const libc::sockaddr_in) };
            let octets = sin.sin_addr.s_addr.to_ne_bytes();
            let ip = std::net::Ipv4Addr::from(octets);
            if !ip.is_loopback() && !ip.is_unspecified() && !ip.is_link_local() {
                return true;
            }
        } else if family == libc::AF_INET6 {
            // SAFETY: check sa_len before reading sockaddr_in6 unaligned.
            let sa_len = unsafe { (*ifa.ifa_addr).sa_len } as usize;
            if sa_len < std::mem::size_of::<libc::sockaddr_in6>() {
                continue;
            }
            let sin6 =
                unsafe { std::ptr::read_unaligned(ifa.ifa_addr as *const libc::sockaddr_in6) };
            let ip = std::net::Ipv6Addr::from(sin6.sin6_addr.s6_addr);
            if !ip.is_loopback() && !ip.is_unspecified() && !ip.is_unicast_link_local() {
                return true;
            }
        }
    }
    false
}

#[cfg(not(unix))]
pub fn has_active_external_interface() -> bool {
    true
}

fn is_local_or_private_ipv4(v4: std::net::Ipv4Addr) -> bool {
    let octets = v4.octets();
    let is_cgnat = octets[0] == 100 && (64..=127).contains(&octets[1]);
    v4.is_loopback()
        || v4.is_private()
        || v4.is_link_local()
        || v4.is_unspecified()
        || v4.is_multicast()
        || is_cgnat
}

fn is_local_or_private_host(host: &str) -> bool {
    let trimmed = host.trim().trim_matches(['[', ']']).trim_end_matches('.');
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("localhost")
        || trimmed.to_ascii_lowercase().ends_with(".local")
    {
        return true;
    }
    if let Ok(ip) = trimmed.parse::<IpAddr>() {
        return match ip {
            IpAddr::V4(v4) => is_local_or_private_ipv4(v4),
            IpAddr::V6(v6) => {
                if let Some(mapped) = v6.to_ipv4_mapped() {
                    return is_local_or_private_ipv4(mapped);
                }
                v6.is_loopback()
                    || v6.is_unspecified()
                    || v6.is_unicast_link_local()
                    || v6.is_multicast()
                    || (v6.segments()[0] & 0xfe00) == 0xfc00
            }
        };
    }
    false
}

/// Builds deduplicated external TCP probe targets from config plus core integration hosts.
/// Localhost / private LAN gateways (e.g. `http://127.0.0.1:8080`) are intentionally skipped
/// so they never report false "online" when the Mac has no internet.
pub fn network_probe_targets(config: &Config) -> Vec<(String, u16)> {
    network_probe_targets_for_llm_url(&config.llm.base_url)
}

fn network_probe_targets_for_llm_url(llm_base_url: &str) -> Vec<(String, u16)> {
    let mut targets: Vec<(String, u16)> = Vec::with_capacity(3);
    if let Ok(url) = Url::parse(llm_base_url.trim()) {
        if matches!(url.scheme(), "http" | "https") {
            if let (Some(host), Some(port)) = (url.host_str(), url.port_or_known_default()) {
                if !is_local_or_private_host(host) {
                    let norm_host = host.trim_matches(['[', ']']).to_ascii_lowercase();
                    targets.push((norm_host, port));
                }
            }
        }
    }
    for (host, port) in FALLBACK_PROBE_TARGETS {
        let h = host.to_owned();
        if !targets
            .iter()
            .any(|(eh, ep)| eh.eq_ignore_ascii_case(&h) && *ep == port)
        {
            targets.push((h, port));
        }
    }
    targets
}

/// Attempts a DNS resolve + TCP connect within `timeout` total wall time.
/// Caps concurrent detached probe threads so a stalled OS DNS lookup cannot exhaust OS threads.
pub fn probe_tcp_reachable(host: &str, port: u16, timeout: Duration) -> bool {
    let Some(slot) = ProbeSlotGuard::try_acquire() else {
        return false;
    };
    let (tx, rx) = mpsc::sync_channel::<bool>(1);
    let owned_host = host.to_owned();
    if std::thread::Builder::new()
        .name("wb-net-probe".into())
        .spawn(move || {
            let _slot = slot;
            let reachable = resolve_and_connect(&owned_host, port, timeout);
            let _ = tx.send(reachable);
        })
        .is_err()
    {
        return false;
    }
    rx.recv_timeout(timeout).unwrap_or(false)
}

fn resolve_and_connect(host: &str, port: u16, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    let addrs: Vec<SocketAddr> = match (host, port).to_socket_addrs() {
        Ok(iter) => iter.take(4).collect(),
        Err(_) => return false,
    };
    for addr in addrs {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        let attempt_timeout = remaining.min(PER_ADDR_CONNECT_CAP);
        if TcpStream::connect_timeout(&addr, attempt_timeout).is_ok() {
            return true;
        }
    }
    false
}

/// Checks whether the Mac currently has usable external network connectivity.
/// Fast-fails in <0.1ms when no active non-loopback IP interface exists.
pub fn is_network_online(config: &Config) -> bool {
    if !has_active_external_interface() {
        return false;
    }
    for (host, port) in network_probe_targets(config) {
        if probe_tcp_reachable(&host, port, DEFAULT_PROBE_TIMEOUT) {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn probe_targets_skip_loopback_and_private_llm_hosts() {
        let targets = network_probe_targets_for_llm_url("http://127.0.0.1:8317/v1");
        assert_eq!(
            targets,
            vec![
                ("open.feishu.cn".to_owned(), 443),
                ("api.github.com".to_owned(), 443),
            ]
        );

        assert_eq!(
            network_probe_targets_for_llm_url("http://192.168.1.50:11434/v1").len(),
            2
        );
        assert_eq!(
            network_probe_targets_for_llm_url("http://[::ffff:127.0.0.1]:8317/v1").len(),
            2
        );
        assert_eq!(
            network_probe_targets_for_llm_url("http://localhost.:8317/v1").len(),
            2
        );
        assert_eq!(
            network_probe_targets_for_llm_url("http://100.64.0.1:8080/v1").len(),
            2
        );

        let remote = network_probe_targets_for_llm_url("https://api.example.com/v1");
        assert_eq!(remote[0], ("api.example.com".to_owned(), 443));
        assert_eq!(remote.len(), 3);
    }

    #[test]
    fn probe_tcp_reachable_distinguishes_open_and_closed_ports() {
        let listener = TcpListener::bind("127.0.0.1:0");
        assert!(listener.is_ok());
        let Ok(listener) = listener else { return };
        let Ok(addr) = listener.local_addr() else {
            return;
        };
        let port = addr.port();
        assert!(probe_tcp_reachable(
            "127.0.0.1",
            port,
            Duration::from_millis(500)
        ));
        drop(listener);
        assert!(!probe_tcp_reachable(
            "127.0.0.1",
            port,
            Duration::from_millis(500)
        ));
    }
}
