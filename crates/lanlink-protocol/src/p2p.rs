//! UDP P2P 公网端点反射（STUN）与双向打洞辅助模块。
//!
//! 用于公网环境下获取本端 NAT 映射后的 `ip:port`，并执行对称/锥形 NAT 双向 UDP 打洞，
//! 打洞成功后双方可直接点对点传输，绕开公网中继的往返延迟与带宽限制。

use std::collections::{BTreeMap, VecDeque};
use std::io;
use std::net::{SocketAddr, ToSocketAddrs};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chacha20poly1305::aead::AeadInPlace;
use chacha20poly1305::{ChaCha20Poly1305, KeyInit, Nonce, Tag};
use tokio::net::UdpSocket;

use crate::crypto::ChannelKeys;
use crate::rv::Role;

pub const STUN_REQ_MAGIC: &[u8] = b"LLSTUN1?";
pub const STUN_RSP_MAGIC: &[u8] = b"LLSTUN1!";
pub const PUNCH_PING_MAGIC: &[u8] = b"LLPUNCH?";
pub const PUNCH_PONG_MAGIC: &[u8] = b"LLPUNCH!";

const PKT_MAGIC: &[u8; 4] = b"LLP2";
const HDR_LEN: usize = 30;
const TAG_LEN: usize = 16;
const MAX_CHUNK_PAYLOAD: usize = 1120;
const PKT_KIND_VIDEO: u8 = 1;
const PKT_KIND_PING: u8 = 2;
const PKT_KIND_PONG: u8 = 3;
const MAX_INFLIGHT_FRAMES: usize = 8;

/// P2P UDP 视频帧。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct P2pVideoAu {
    pub ts_us: u64,
    pub keyframe: bool,
    pub data: Vec<u8>,
}

/// P2P UDP 通道收到的事件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum P2pEvent {
    Video(P2pVideoAu),
    Ping,
    Pong,
}

/// 从 `tls://host:port#fp=...` 或 `host:port` 中提取 STUN UDP 目标地址。
///
/// 若 `server` 带显式端口则复用该端口（中继默认可同端口监听 `--udp-stun`），
/// 否则使用 `default_port`。
pub fn resolve_stun_addr(server: &str, default_port: u16) -> Option<SocketAddr> {
    let raw = server.trim();
    let without_scheme = raw.strip_prefix("tls://").unwrap_or(raw);
    let host_port = without_scheme.split('#').next()?.trim();
    if host_port.is_empty() {
        return None;
    }
    if let Ok(addr) = host_port.parse::<SocketAddr>() {
        return Some(addr);
    }
    if host_port.contains(':') {
        return host_port.to_socket_addrs().ok()?.next();
    }
    format!("{host_port}:{default_port}")
        .to_socket_addrs()
        .ok()?
        .next()
}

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

    #[tokio::test]
    async fn p2p_udp_transport_encrypts_chunks_and_reassembles_large_au() {
        use crate::crypto::{client_handshake, host_handshake};
        use tokio::io::duplex;

        let (mut c_stream, mut h_stream) = duplex(8192);
        let (ck, hk) = tokio::join!(
            client_handshake(&mut c_stream),
            host_handshake(&mut h_stream),
        );
        let c_keys = ck.unwrap().p2p_udp();
        let h_keys = hk.unwrap().p2p_udp();

        let sock_h = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let sock_c = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr_h = sock_h.local_addr().unwrap();
        let addr_c = sock_c.local_addr().unwrap();

        let tx_h = P2pUdpTransport::new(sock_h, addr_c, &h_keys, Role::Host);
        let rx_c = P2pUdpTransport::new(sock_c, addr_h, &c_keys, Role::Client);

        // 构造一个 30 KiB 的模拟 IDR 关键帧，必将跨 27 个 UDP 分片发送
        let big_au: Vec<u8> = (0..30_720u32).map(|i| (i % 251) as u8).collect();
        tx_h.send_video_au(123_456, true, &big_au).await.unwrap();

        let ev = tokio::time::timeout(Duration::from_secs(2), rx_c.recv_event())
            .await
            .unwrap()
            .unwrap();
        match ev {
            P2pEvent::Video(au) => {
                assert_eq!(au.ts_us, 123_456);
                assert!(au.keyframe);
                assert_eq!(au.data, big_au);
            }
            other => panic!("期望 Video 事件，收到 {other:?}"),
        }

        // 心跳双向往返
        rx_c.send_ping().await.unwrap();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), tx_h.recv_event())
                .await
                .unwrap()
                .unwrap(),
            P2pEvent::Ping
        );
    }

    #[test]
    fn resolve_stun_addr_parses_tls_and_plain_host() {
        let a = resolve_stun_addr("tls://127.0.0.1:8443#fp=abcd", 8443).unwrap();
        assert_eq!(a, "127.0.0.1:8443".parse::<SocketAddr>().unwrap());
        let b = resolve_stun_addr("127.0.0.1", 8443).unwrap();
        assert_eq!(b, "127.0.0.1:8443".parse::<SocketAddr>().unwrap());
    }
}

/// 基于 ChaCha20-Poly1305 的 P2P UDP 加密视频与保活通道。
pub struct P2pUdpTransport {
    sock: Arc<UdpSocket>,
    peer: SocketAddr,
    send_cipher: ChaCha20Poly1305,
    recv_cipher: ChaCha20Poly1305,
    send_dir: u8,
    recv_dir: u8,
    next_pkt_seq: AtomicU64,
    next_frame_id: AtomicU32,
    state: Mutex<RecvState>,
}

struct RecvState {
    replay: ReplayWindow,
    frames: BTreeMap<u32, PartialFrame>,
    order: VecDeque<u32>,
}

struct PartialFrame {
    ts_us: u64,
    keyframe: bool,
    total: u16,
    received: u16,
    chunks: Vec<Option<Vec<u8>>>,
}

/// 64-bit 滑动窗口防重放（窗口宽度 256 包）。
struct ReplayWindow {
    highest: u64,
    bitmap: u128,
    initialized: bool,
}

impl ReplayWindow {
    fn new() -> Self {
        Self { highest: 0, bitmap: 0, initialized: false }
    }

    fn accept(&mut self, seq: u64) -> bool {
        if !self.initialized {
            self.initialized = true;
            self.highest = seq;
            self.bitmap = 1;
            return true;
        }
        if seq > self.highest {
            let shift = seq - self.highest;
            self.bitmap = if shift >= 128 { 1 } else { (self.bitmap << shift) | 1 };
            self.highest = seq;
            return true;
        }
        let diff = self.highest - seq;
        if diff >= 128 {
            return false;
        }
        let mask = 1u128 << diff;
        if self.bitmap & mask != 0 {
            return false;
        }
        self.bitmap |= mask;
        true
    }
}

fn make_nonce(dir: u8, seq: u64) -> Nonce {
    let mut b = [0u8; 12];
    b[0] = dir;
    b[4..12].copy_from_slice(&seq.to_le_bytes());
    *Nonce::from_slice(&b)
}

impl P2pUdpTransport {
    pub fn new(sock: UdpSocket, peer: SocketAddr, keys: &ChannelKeys, role: Role) -> Self {
        let send_key = keys.sending(role);
        let recv_key = keys.receiving(role);
        let (send_dir, recv_dir) = match role {
            Role::Client => (0x01, 0x02),
            Role::Host => (0x02, 0x01),
        };
        Self {
            sock: Arc::new(sock),
            peer,
            send_cipher: ChaCha20Poly1305::new_from_slice(&send_key).expect("32B key"),
            recv_cipher: ChaCha20Poly1305::new_from_slice(&recv_key).expect("32B key"),
            send_dir,
            recv_dir,
            next_pkt_seq: AtomicU64::new(1),
            next_frame_id: AtomicU32::new(1),
            state: Mutex::new(RecvState {
                replay: ReplayWindow::new(),
                frames: BTreeMap::new(),
                order: VecDeque::new(),
            }),
        }
    }

    pub fn peer(&self) -> SocketAddr {
        self.peer
    }

    async fn send_packet(
        &self,
        kind: u8,
        flags: u8,
        frame_id: u32,
        ts_us: u64,
        chunk_idx: u16,
        chunk_total: u16,
        payload: &[u8],
    ) -> io::Result<()> {
        let seq = self.next_pkt_seq.fetch_add(1, Ordering::Relaxed);
        let mut pkt = Vec::with_capacity(HDR_LEN + payload.len() + TAG_LEN);
        pkt.extend_from_slice(PKT_MAGIC);
        pkt.push(kind);
        pkt.push(flags);
        pkt.extend_from_slice(&seq.to_le_bytes());
        pkt.extend_from_slice(&frame_id.to_le_bytes());
        pkt.extend_from_slice(&ts_us.to_le_bytes());
        pkt.extend_from_slice(&chunk_idx.to_le_bytes());
        pkt.extend_from_slice(&chunk_total.to_le_bytes());
        debug_assert_eq!(pkt.len(), HDR_LEN);

        let nonce = make_nonce(self.send_dir, seq);
        let mut buf = payload.to_vec();
        let tag = self
            .send_cipher
            .encrypt_in_place_detached(&nonce, &pkt[..HDR_LEN], &mut buf)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "P2P UDP 加密失败"))?;
        pkt.extend_from_slice(&buf);
        pkt.extend_from_slice(tag.as_slice());
        self.sock.send_to(&pkt, self.peer).await?;
        Ok(())
    }

    /// 发送一个 H.264 访问单元（自动切片加密发送）。
    pub async fn send_video_au(&self, ts_us: u64, keyframe: bool, data: &[u8]) -> io::Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        let frame_id = self.next_frame_id.fetch_add(1, Ordering::Relaxed);
        let total = data.len().div_ceil(MAX_CHUNK_PAYLOAD);
        if total > u16::MAX as usize {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "AU 过大"));
        }
        let total_u16 = total as u16;
        let flags = if keyframe { 1 } else { 0 };
        for (idx, chunk) in data.chunks(MAX_CHUNK_PAYLOAD).enumerate() {
            self.send_packet(
                PKT_KIND_VIDEO,
                flags,
                frame_id,
                ts_us,
                idx as u16,
                total_u16,
                chunk,
            )
            .await?;
        }
        Ok(())
    }

    pub async fn send_ping(&self) -> io::Result<()> {
        self.send_packet(PKT_KIND_PING, 0, 0, 0, 0, 1, &[]).await
    }

    pub async fn send_pong(&self) -> io::Result<()> {
        self.send_packet(PKT_KIND_PONG, 0, 0, 0, 0, 1, &[]).await
    }

    /// 接收并解密下一个完整事件（完整 AU 帧或心跳）。
    pub async fn recv_event(&self) -> io::Result<P2pEvent> {
        let mut buf = [0u8; 2048];
        loop {
            let (n, src) = self.sock.recv_from(&mut buf).await?;
            if src != self.peer || n < HDR_LEN + TAG_LEN || &buf[..4] != PKT_MAGIC {
                continue;
            }
            let kind = buf[4];
            let flags = buf[5];
            let seq = u64::from_le_bytes(buf[6..14].try_into().unwrap());
            let frame_id = u32::from_le_bytes(buf[14..18].try_into().unwrap());
            let ts_us = u64::from_le_bytes(buf[18..26].try_into().unwrap());
            let chunk_idx = u16::from_le_bytes(buf[26..28].try_into().unwrap());
            let chunk_total = u16::from_le_bytes(buf[28..30].try_into().unwrap());

            let aad = &buf[..HDR_LEN];
            let ct_end = n - TAG_LEN;
            let tag = Tag::from_slice(&buf[ct_end..n]);
            let mut plain = buf[HDR_LEN..ct_end].to_vec();
            let nonce = make_nonce(self.recv_dir, seq);
            if self
                .recv_cipher
                .decrypt_in_place_detached(&nonce, aad, &mut plain, tag)
                .is_err()
            {
                continue;
            }

            let mut guard = self.state.lock().unwrap();
            if !guard.replay.accept(seq) {
                continue;
            }

            match kind {
                PKT_KIND_PING => return Ok(P2pEvent::Ping),
                PKT_KIND_PONG => return Ok(P2pEvent::Pong),
                PKT_KIND_VIDEO => {
                    if chunk_total == 0 || chunk_idx >= chunk_total {
                        continue;
                    }
                    if chunk_total == 1 {
                        // 单包快速路径：无需入 map
                        guard.frames.retain(|&fid, _| fid > frame_id);
                        return Ok(P2pEvent::Video(P2pVideoAu {
                            ts_us,
                            keyframe: (flags & 1) != 0,
                            data: plain,
                        }));
                    }
                    if !guard.frames.contains_key(&frame_id) {
                        guard.order.push_back(frame_id);
                        while guard.order.len() > MAX_INFLIGHT_FRAMES {
                            if let Some(old) = guard.order.pop_front() {
                                guard.frames.remove(&old);
                            }
                        }
                    }
                    let pf = guard.frames.entry(frame_id).or_insert_with(|| PartialFrame {
                        ts_us,
                        keyframe: (flags & 1) != 0,
                        total: chunk_total,
                        received: 0,
                        chunks: vec![None; chunk_total as usize],
                    });
                    let slot = &mut pf.chunks[chunk_idx as usize];
                    if slot.is_none() {
                        *slot = Some(plain);
                        pf.received += 1;
                    }
                    if pf.received == pf.total {
                        let done = guard.frames.remove(&frame_id).unwrap();
                        guard.frames.retain(|&fid, _| fid > frame_id);
                        let total_len: usize =
                            done.chunks.iter().flatten().map(|c| c.len()).sum();
                        let mut full = Vec::with_capacity(total_len);
                        for c in done.chunks.into_iter().flatten() {
                            full.extend_from_slice(&c);
                        }
                        return Ok(P2pEvent::Video(P2pVideoAu {
                            ts_us: done.ts_us,
                            keyframe: done.keyframe,
                            data: full,
                        }));
                    }
                }
                _ => {}
            }
        }
    }
}
