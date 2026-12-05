//! 局域网直连自动判断与常用连接记录管理。
//!
//! 规则：若目标设备已记录局域网地址且 300ms 内直连端口可达，则自动优先走
//! 端到端加密内网直连（不经过公网中继），否则无缝回落至公网中继。

use serde::{Deserialize, Serialize};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::time::Duration;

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

/// 规范化内网直连地址（缺省端口补 `:21117`）。
pub fn normalize_direct_addr(raw: &str) -> String {
    let s = raw.trim();
    if s.is_empty() {
        return String::new();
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
}
