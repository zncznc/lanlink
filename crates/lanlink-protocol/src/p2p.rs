//! UDP P2P 公网端点反射（STUN）与双向打洞辅助模块。
//!
//! 用于公网环境下获取本端 NAT 映射后的 `ip:port`，并执行对称/锥形 NAT 双向 UDP 打洞，
//! 打洞成功后双方可直接点对点传输，绕开公网中继的往返延迟与带宽限制。

use std::io;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use tokio::net::UdpSocket;

pub const STUN_REQ_MAGIC: &[u8] = b"LLSTUN1?";
pub const STUN_RSP_MAGIC: &[u8] = b"LLSTUN1!";
pub const PUNCH_PING_MAGIC: &[u8] = b"LLPUNCH?";
pub const PUNCH_PONG_MAGIC: &[u8] = b"LLPUNCH!";

/// 编码 STUN 响应包：`LLSTUN1!` + UTF-8 `SocketAddr`。
pub fn encode_stun_reply(peer: SocketAddr) -> Vec<u8> {
    let mut out = Vec::with_capacity(STUN_RSP_MAGIC.len() + 48);
    out.extend_from_slice(STUN_RSP_MAGIC);
    out.extend_from_slice(peer.to_string().as_bytes());
    out
}

/// 解码 STUN 响应包，返回观测到的公网 `SocketAddr`。
pub fn decode_stun_reply(raw: &[u8]) -> Option<SocketAddr> {
    let rest = raw.strip_prefix(STUN_RSP_MAGIC)?;
    let s = std::str::from_utf8(rest).ok()?.trim();
    s.parse::<SocketAddr>().ok()
}

/// 服务端 UDP STUN 反射循环：收到 `LLSTUN1?` 后立即回传对端真实观测到的 `SocketAddr`。
pub async fn serve_udp_stun(sock: UdpSocket) -> io::Result<()> {
    let mut buf = [0u8; 128];
    loop {
        let (n, peer) = sock.recv_from(&mut buf).await?;
        if &buf[..n] == STUN_REQ_MAGIC {
            let reply = encode_stun_reply(peer);
            let _ = sock.send_to(&reply, peer).await;
        }
    }
}

/// 向 STUN/中继 UDP 端口查询本套接字映射后的公网地址。
pub async fn query_public_addr(
    sock: &UdpSocket,
    stun_addr: SocketAddr,
    timeout: Duration,
) -> io::Result<SocketAddr> {
    sock.send_to(STUN_REQ_MAGIC, stun_addr).await?;
    let mut buf = [0u8; 128];
    let deadline = Instant::now() + timeout;
    loop {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "UDP STUN 查询超时"));
        }
        let (n, _) = tokio::time::timeout(rem, sock.recv_from(&mut buf))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "UDP STUN 查询超时"))??;
        if let Some(addr) = decode_stun_reply(&buf[..n]) {
            return Ok(addr);
        }
    }
}

/// 双向 UDP 打洞握手：在超时时间内向对端公网 `peer` 周期发包并等待对方探测包或回应。
pub async fn punch_udp(
    sock: &UdpSocket,
    peer: SocketAddr,
    timeout: Duration,
) -> io::Result<SocketAddr> {
    let deadline = Instant::now() + timeout;
    let mut buf = [0u8; 128];
    let mut next_send = Instant::now();
    loop {
        let now = Instant::now();
        if now >= deadline {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "UDP 打洞超时"));
        }
        if now >= next_send {
            let _ = sock.send_to(PUNCH_PING_MAGIC, peer).await;
            next_send = now + Duration::from_millis(80);
        }
        let wait = next_send.min(deadline).saturating_duration_since(Instant::now());
        if let Ok(Ok((n, src))) = tokio::time::timeout(wait, sock.recv_from(&mut buf)).await {
            if &buf[..n] == PUNCH_PING_MAGIC {
                let _ = sock.send_to(PUNCH_PONG_MAGIC, src).await;
                return Ok(src);
            }
            if &buf[..n] == PUNCH_PONG_MAGIC {
                return Ok(src);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn udp_stun_and_punch_roundtrip_on_localhost() {
        let stun_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let stun_addr = stun_sock.local_addr().unwrap();
        let stun_task = tokio::spawn(serve_udp_stun(stun_sock));

        let a = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let b = UdpSocket::bind("127.0.0.1:0").await.unwrap();

        let pub_a = query_public_addr(&a, stun_addr, Duration::from_secs(2)).await.unwrap();
        let pub_b = query_public_addr(&b, stun_addr, Duration::from_secs(2)).await.unwrap();
        assert_eq!(pub_a, a.local_addr().unwrap());
        assert_eq!(pub_b, b.local_addr().unwrap());

        let (ra, rb) = tokio::join!(
            punch_udp(&a, pub_b, Duration::from_secs(2)),
            punch_udp(&b, pub_a, Duration::from_secs(2)),
        );
        assert_eq!(ra.unwrap(), pub_b);
        assert_eq!(rb.unwrap(), pub_a);
        stun_task.abort();
    }
}
