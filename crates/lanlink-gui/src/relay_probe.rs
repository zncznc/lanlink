//! 多 VPS 中继节点管理与并发测速选优。

use serde::{Deserialize, Serialize};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelayNode {
    pub name: String,
    pub addr: String,
    #[serde(default)]
    pub key: String,
}

#[derive(Debug, Clone)]
pub struct ProbeResult {
    pub node: RelayNode,
    pub rtt_ms: Option<u32>,
}

/// 规范化中继地址（缺省端口补 `:21116`）。
pub fn normalize_relay_addr(raw: &str) -> String {
    let s = raw.trim();
    if s.is_empty() {
        return String::new();
    }
    if s.contains(':') {
        s.to_string()
    } else {
        format!("{s}:21116")
    }
}

/// 合并编译期内置节点与用户配置的节点列表（按规范化地址去重）。
pub fn merge_relay_nodes(
    builtin: Vec<RelayNode>,
    saved: &[RelayNode],
) -> Vec<RelayNode> {
    let mut out: Vec<RelayNode> = Vec::new();
    let mut push_unique = |n: RelayNode| {
        let addr = normalize_relay_addr(&n.addr);
        if addr.is_empty() {
            return;
        }
        if !out.iter().any(|x| normalize_relay_addr(&x.addr) == addr) {
            out.push(RelayNode {
                name: if n.name.trim().is_empty() {
                    addr.clone()
                } else {
                    n.name.trim().to_string()
                },
                addr,
                key: n.key.trim().to_string(),
            });
        }
    };
    for n in builtin {
        push_unique(n);
    }
    for n in saved {
        push_unique(n.clone());
    }
    out
}

/// 按中继地址匹配已内置/已保存节点的非空密钥（解决旧配置中继密钥为空的问题）。
pub fn resolve_key_for_addr(addr: &str, current_key: &str, nodes: &[RelayNode]) -> String {
    let k = current_key.trim();
    if !k.is_empty() {
        return k.to_string();
    }
    let norm = normalize_relay_addr(addr);
    nodes
        .iter()
        .find(|n| normalize_relay_addr(&n.addr) == norm && !n.key.trim().is_empty())
        .map(|n| n.key.trim().to_string())
        .unwrap_or_default()
}

/// 对单个中继地址做 TCP 建连往返测速（毫秒）。
pub fn probe_tcp_rtt_ms(raw_addr: &str, timeout: Duration) -> Option<u32> {
    let addr = normalize_relay_addr(raw_addr);
    let sock: SocketAddr = addr.to_socket_addrs().ok()?.next()?;
    let t0 = Instant::now();
    TcpStream::connect_timeout(&sock, timeout).ok()?;
    Some(t0.elapsed().as_millis().max(1) as u32)
}

/// 在列表里选出最佳（可达且 RTT 最低）的节点索引。
pub fn pick_best_index(results: &[ProbeResult]) -> Option<usize> {
    results
        .iter()
        .enumerate()
        .filter_map(|(i, r)| r.rtt_ms.map(|ms| (i, ms)))
        .min_by_key(|&(_, ms)| ms)
        .map(|(i, _)| i)
}

/// 异步并发对多个中继节点测速。
pub fn spawn_probe(nodes: Vec<RelayNode>) -> Receiver<Vec<ProbeResult>> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut handles = Vec::with_capacity(nodes.len());
        for node in nodes {
            handles.push(std::thread::spawn(move || {
                let rtt_ms = probe_tcp_rtt_ms(&node.addr, Duration::from_millis(1800));
                ProbeResult { node, rtt_ms }
            }));
        }
        let mut results: Vec<ProbeResult> = handles
            .into_iter()
            .filter_map(|h| h.join().ok())
            .collect();
        results.sort_by_key(|r| r.rtt_ms.unwrap_or(u32::MAX));
        let _ = tx.send(results);
    });
    rx
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merges_and_deduplicates_relay_nodes() {
        let builtin = vec![RelayNode {
            name: "主节点".into(),
            addr: "1.2.3.4".into(),
            key: "k1".into(),
        }];
        let saved = vec![
            RelayNode {
                name: "重复".into(),
                addr: "1.2.3.4:21116".into(),
                key: "k1".into(),
            },
            RelayNode {
                name: "备节点".into(),
                addr: "5.6.7.8:21116".into(),
                key: "k2".into(),
            },
        ];
        let merged = merge_relay_nodes(builtin, &saved);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].addr, "1.2.3.4:21116");
        assert_eq!(merged[1].addr, "5.6.7.8:21116");
    }

    #[test]
    fn picks_lowest_rtt_reachable_node() {
        let res = vec![
            ProbeResult {
                node: RelayNode { name: "离线".into(), addr: "10.0.0.1:21116".into(), key: "".into() },
                rtt_ms: None,
            },
            ProbeResult {
                node: RelayNode { name: "较慢".into(), addr: "10.0.0.2:21116".into(), key: "".into() },
                rtt_ms: Some(140),
            },
            ProbeResult {
                node: RelayNode { name: "最快".into(), addr: "10.0.0.3:21116".into(), key: "".into() },
                rtt_ms: Some(26),
            },
        ];
        assert_eq!(pick_best_index(&res), Some(2));
    }

    #[test]
    fn resolves_builtin_key_when_saved_key_is_empty() {
        let nodes = vec![RelayNode {
            name: "主力".into(),
            addr: "1.2.3.4:21116".into(),
            key: "builtin-secret".into(),
        }];
        assert_eq!(resolve_key_for_addr("1.2.3.4", "", &nodes), "builtin-secret");
        assert_eq!(resolve_key_for_addr("1.2.3.4:21116", "user-key", &nodes), "user-key");
    }
}
