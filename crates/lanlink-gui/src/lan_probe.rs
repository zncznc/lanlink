//! 局域网直连自动判断与常用连接记录管理。
//!
//! 规则：若目标设备已记录局域网地址且 300ms 内直连端口可达，则自动优先走
//! 端到端加密内网直连（不经过公网中继），否则无缝回落至公网中继。

use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream, ToSocketAddrs, UdpSocket};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

pub const LAN_DISCOVER_PORT: u16 = 21118;
pub const LAN_DISCOVER_MAGIC: &[u8] = b"LANLINK_DISCOVER_V1";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LanPeer {
    pub device_id: String,
    pub name: String,
    pub addr: String,
    pub online: bool,
}

#[derive(Deserialize)]
struct LanDiscoverReply {
    #[serde(default)]
    device_id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    port: u16,
}

pub fn parse_lan_reply(raw: &[u8], src_ip: IpAddr) -> Option<LanPeer> {
    let r: LanDiscoverReply = serde_json::from_slice(raw).ok()?;
    if r.port == 0 {
        return None;
    }
    let id = r.device_id.trim().to_string();
    let name = r.name.trim().to_string();
    if id.is_empty() && name.is_empty() {
        return None;
    }
    let addr = match src_ip {
        IpAddr::V4(v4) => format!("{v4}:{}", r.port),
        IpAddr::V6(v6) => format!("[{v6}]:{}", r.port),
    };
    Some(LanPeer { device_id: id, name, addr, online: true })
}

fn candidate_broadcast_addrs() -> Vec<SocketAddr> {
    let mut addrs = Vec::new();
    let mut seen = HashSet::new();
    let mut push_ip = |ip: Ipv4Addr| {
        if seen.insert(ip) {
            addrs.push(SocketAddr::new(IpAddr::V4(ip), LAN_DISCOVER_PORT));
        }
    };
    push_ip(Ipv4Addr::BROADCAST);
    for probe_target in ["192.168.255.255:80", "10.255.255.255:80", "172.16.255.255:80"] {
        if let Ok(s) = UdpSocket::bind("0.0.0.0:0") {
            if s.connect(probe_target).is_ok() {
                if let Ok(SocketAddr::V4(local)) = s.local_addr() {
                    let o = local.ip().octets();
                    if o[0] != 127 {
                        push_ip(Ipv4Addr::new(o[0], o[1], o[2], 255));
                    }
                }
            }
        }
    }
    addrs
}

/// 判断 IPv4 是否属于 Tailscale 使用的 CGNAT 网段（`100.64.0.0/10`）。
pub fn is_tailscale_ipv4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    o[0] == 100 && (64..=127).contains(&o[1])
}

/// 探测本机当前的 Tailscale IPv4（通过路由到 `100.100.100.100:53` 的 UDP `local_addr`，不发送任何数据包）。
pub fn detect_tailscale_ip() -> Option<String> {
    let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("100.100.100.100:53").ok()?;
    match sock.local_addr().ok()?.ip() {
        IpAddr::V4(v4) if is_tailscale_ipv4(v4) => Some(v4.to_string()),
        _ => None,
    }
}

/// 判断目标 IP 是否属于本机网卡（含回环地址），用于在扫描列表与已保存列表过滤掉本机自身。
pub fn is_local_ip(ip: IpAddr) -> bool {
    ip.is_loopback() || UdpSocket::bind((ip, 0)).is_ok()
}

fn is_local_addr_str(addr: &str) -> bool {
    let host = addr
        .trim()
        .strip_prefix('[')
        .and_then(|s| s.split(']').next())
        .unwrap_or_else(|| addr.trim().rsplit_once(':').map(|(h, _)| h).unwrap_or(addr.trim()));
    host.parse::<IpAddr>().is_ok_and(is_local_ip)
}

/// 通过 UDP 广播扫描同一局域网内开启直连监听的终端设备。
pub fn discover_lan_peers(timeout: Duration, exclude_device_id: Option<&str>) -> Vec<LanPeer> {
    let Ok(sock) = UdpSocket::bind("0.0.0.0:0") else {
        return Vec::new();
    };
    let _ = sock.set_broadcast(true);
    let _ = sock.set_read_timeout(Some(Duration::from_millis(80)));
    for dst in candidate_broadcast_addrs() {
        let _ = sock.send_to(LAN_DISCOVER_MAGIC, dst);
    }

    let exclude = exclude_device_id.map(str::trim).filter(|s| !s.is_empty());
    let mut out = Vec::new();
    let mut seen_addrs = HashSet::new();
    let mut buf = [0u8; 1024];
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        match sock.recv_from(&mut buf) {
            Ok((n, src)) => {
                if is_local_ip(src.ip()) {
                    continue;
                }
                if let Some(peer) = parse_lan_reply(&buf[..n], src.ip()) {
                    if let Some(ex) = exclude {
                        if peer.device_id == ex {
                            continue;
                        }
                    }
                    if seen_addrs.insert(peer.addr.clone()) {
                        out.push(peer);
                    }
                }
            }
            Err(_) => {}
        }
    }
    out.sort_by(|a, b| {
        b.online
            .cmp(&a.online)
            .then(a.name.cmp(&b.name))
            .then(a.device_id.cmp(&b.device_id))
            .then(a.addr.cmp(&b.addr))
    });
    out
}

pub fn spawn_lan_scan(exclude_device_id: String, saved_peers: Vec<SavedPeer>) -> Receiver<Vec<LanPeer>> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut peers = discover_lan_peers(Duration::from_millis(450), Some(&exclude_device_id));
        let mut seen: HashSet<String> = peers.iter().map(|p| p.addr.clone()).collect();
        for sp in saved_peers {
            let norm = normalize_direct_addr(&sp.lan_addr);
            if norm.is_empty() || seen.contains(&norm) || is_local_addr_str(&norm) {
                continue;
            }
            if !exclude_device_id.trim().is_empty() && sp.device_id == exclude_device_id.trim() {
                continue;
            }
            seen.insert(norm.clone());
            let online = probe_lan_reachable(&norm).is_some();
            peers.push(LanPeer {
                device_id: sp.device_id,
                name: sp.name,
                addr: norm,
                online,
            });
        }
        peers.sort_by(|a, b| {
            b.online
                .cmp(&a.online)
                .then(a.name.cmp(&b.name))
                .then(a.device_id.cmp(&b.device_id))
                .then(a.addr.cmp(&b.addr))
        });
        let _ = tx.send(peers);
    });
    rx
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedPeer {
    pub device_id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub lan_addr: String,
    #[serde(default)]
    pub os_user: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouteDecision {
    LanDirect(String),
    Relay,
}

/// 规范化内网直连地址（缺省端口补 `:21117`，兼容裸 IPv4 / IPv6 / 域名）。
pub fn normalize_direct_addr(raw: &str) -> String {
    let s = raw.trim();
    if s.is_empty() {
        return String::new();
    }
    if s.parse::<std::net::Ipv6Addr>().is_ok() {
        return format!("[{s}]:21117");
    }
    if s.contains(':') {
        s.to_string()
    } else {
        format!("{s}:21117")
    }
}

/// 300ms 内快速探测目标内网直连端口是否可达。
pub fn probe_lan_reachable(raw_addr: &str) -> Option<String> {
    let addr = normalize_direct_addr(raw_addr);
    if addr.is_empty() {
        return None;
    }
    let sock: SocketAddr = addr.to_socket_addrs().ok()?.next()?;
    if TcpStream::connect_timeout(&sock, Duration::from_millis(300)).is_ok() {
        Some(addr)
    } else {
        None
    }
}

/// 决策连接路由：优先使用用户显式填的直连地址，否则若局域网探活可达则自动走内网直连。
pub fn choose_connection_route<F>(
    explicit_direct: &str,
    device_id: &str,
    peers: &[SavedPeer],
    probe_fn: F,
) -> RouteDecision
where
    F: Fn(&str) -> Option<String>,
{
    let d = normalize_direct_addr(explicit_direct);
    if !d.is_empty() {
        return RouteDecision::LanDirect(d);
    }
    if let Some(peer) = peers.iter().find(|p| p.device_id == device_id.trim()) {
        if let Some(reachable) = probe_fn(&peer.lan_addr) {
            return RouteDecision::LanDirect(reachable);
        }
    }
    RouteDecision::Relay
}

/// 更新或插入历史连接记录（最多保留最近 12 条，最近连接排最前）。
pub fn upsert_saved_peer(peers: &mut Vec<SavedPeer>, peer: SavedPeer) {
    if peer.device_id.trim().is_empty() && peer.lan_addr.trim().is_empty() {
        return;
    }
    let norm_lan = normalize_direct_addr(&peer.lan_addr);
    let existing = peers.iter().position(|p| {
        (!peer.device_id.is_empty() && p.device_id == peer.device_id)
            || (!norm_lan.is_empty() && normalize_direct_addr(&p.lan_addr) == norm_lan)
    });
    let merged = if let Some(idx) = existing {
        let old = peers.remove(idx);
        SavedPeer {
            device_id: if peer.device_id.is_empty() { old.device_id } else { peer.device_id },
            name: if peer.name.is_empty() { old.name } else { peer.name },
            lan_addr: if norm_lan.is_empty() { old.lan_addr } else { norm_lan },
            os_user: if peer.os_user.is_empty() { old.os_user } else { peer.os_user },
        }
    } else {
        SavedPeer {
            device_id: peer.device_id.trim().to_string(),
            name: peer.name.trim().to_string(),
            lan_addr: norm_lan,
            os_user: peer.os_user.trim().to_string(),
        }
    };
    peers.insert(0, merged);
    peers.truncate(12);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefers_lan_direct_when_peer_is_reachable_on_lan() {
        let peers = vec![SavedPeer {
            device_id: "857134618".into(),
            name: "麒麟真机".into(),
            lan_addr: "192.168.223.15:21117".into(),
            os_user: "mis".into(),
        }];
        let r = choose_connection_route("", "857134618", &peers, |a| Some(a.to_string()));
        assert_eq!(r, RouteDecision::LanDirect("192.168.223.15:21117".into()));
    }

    #[test]
    fn falls_back_to_relay_when_lan_is_unreachable() {
        let peers = vec![SavedPeer {
            device_id: "857134618".into(),
            name: "麒麟真机".into(),
            lan_addr: "192.168.223.15:21117".into(),
            os_user: "mis".into(),
        }];
        let r = choose_connection_route("", "857134618", &peers, |_| None);
        assert_eq!(r, RouteDecision::Relay);
    }

    #[test]
    fn upserts_and_preserves_most_recent_peer_at_front() {
        let mut peers = vec![SavedPeer {
            device_id: "111".into(),
            name: "A".into(),
            lan_addr: "192.168.1.10:21117".into(),
            os_user: "".into(),
        }];
        upsert_saved_peer(
            &mut peers,
            SavedPeer {
                device_id: "111".into(),
                name: "".into(),
                lan_addr: "".into(),
                os_user: "mis".into(),
            },
        );
        assert_eq!(peers.len(), 1);
        assert_eq!(peers[0].name, "A");
        assert_eq!(peers[0].lan_addr, "192.168.1.10:21117");
        assert_eq!(peers[0].os_user, "mis");
    }

    #[test]
    fn parses_lan_discovery_reply_json() {
        let raw = r#"{"device_id":"857134618","name":"麒麟真机","port":21117}"#.as_bytes();
        let p = parse_lan_reply(raw, IpAddr::V4(Ipv4Addr::new(192, 168, 223, 15))).unwrap();
        assert_eq!(p.device_id, "857134618");
        assert_eq!(p.name, "麒麟真机");
        assert_eq!(p.addr, "192.168.223.15:21117");
        assert!(parse_lan_reply(br#"{"device_id":"1","name":"x","port":0}"#, IpAddr::V4(Ipv4Addr::LOCALHOST)).is_none());
    }

    #[test]
    fn identifies_loopback_as_local_and_remote_as_nonlocal() {
        assert!(is_local_ip(IpAddr::V4(Ipv4Addr::LOCALHOST)));
        assert!(is_local_addr_str("127.0.0.1:21117"));
        assert!(!is_local_ip(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1))));
        assert!(!is_local_addr_str("192.0.2.1:21117"));
    }

    #[test]
    fn detects_tailscale_cgnat_range_accurately() {
        assert!(is_tailscale_ipv4(Ipv4Addr::new(100, 64, 0, 1)));
        assert!(is_tailscale_ipv4(Ipv4Addr::new(100, 95, 228, 76)));
        assert!(is_tailscale_ipv4(Ipv4Addr::new(100, 127, 255, 254)));
        assert!(!is_tailscale_ipv4(Ipv4Addr::new(100, 63, 255, 254)));
        assert!(!is_tailscale_ipv4(Ipv4Addr::new(192, 168, 223, 7)));
    }
}
