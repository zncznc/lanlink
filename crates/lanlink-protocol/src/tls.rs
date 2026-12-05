//! TLS 1.3 传输伪装与证书指纹固定模块。
//!
//! - 外层流量走标准 TLS 1.3（常见 HTTPS 端口如 8443/443），消除裸 TCP 固定端口的随机加密流特征。
//! - 客户端支持 `#fp=<sha256>` 或 `LANLINK_RELAY_TLS_FP` 证书指纹固定校验（未指定时回落标准 WebPKI 根证书校验）。
//! - 服务端支持主动探测回落：遇到 `GET /`、`HEAD /` 等 HTTP 探测请求时返回标准伪装网页并断开。

use std::io;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use tokio_rustls::rustls::{
    self,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::{ring::default_provider, verify_tls12_signature, verify_tls13_signature},
    pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime},
    ClientConfig, DigitallySignedStruct, RootCertStore, ServerConfig, SignatureScheme,
};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf, ReadHalf, WriteHalf};
use tokio::net::TcpStream;
use tokio_rustls::{TlsAcceptor, TlsConnector};

use crate::rv::normalize_addr;
use crate::DEFAULT_PORT;

/// 统一的异步网络流：兼容裸 TCP（局域网直连/普通中继）与 TLS 1.3（公网抗封锁中继）。
pub enum NetStream {
    Tcp(TcpStream),
    TlsClient(Box<tokio_rustls::client::TlsStream<TcpStream>>),
    TlsServer(Box<tokio_rustls::server::TlsStream<TcpStream>>),
}

impl From<TcpStream> for NetStream {
    fn from(s: TcpStream) -> Self {
        Self::Tcp(s)
    }
}

impl NetStream {
    pub fn into_split(self) -> (ReadHalf<Self>, WriteHalf<Self>) {
        tokio::io::split(self)
    }
}

impl AsyncRead for NetStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Tcp(s) => Pin::new(s).poll_read(cx, buf),
            Self::TlsClient(s) => Pin::new(s.as_mut()).poll_read(cx, buf),
            Self::TlsServer(s) => Pin::new(s.as_mut()).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for NetStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Tcp(s) => Pin::new(s).poll_write(cx, data),
            Self::TlsClient(s) => Pin::new(s.as_mut()).poll_write(cx, data),
            Self::TlsServer(s) => Pin::new(s.as_mut()).poll_write(cx, data),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Tcp(s) => Pin::new(s).poll_flush(cx),
            Self::TlsClient(s) => Pin::new(s.as_mut()).poll_flush(cx),
            Self::TlsServer(s) => Pin::new(s.as_mut()).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Tcp(s) => Pin::new(s).poll_shutdown(cx),
            Self::TlsClient(s) => Pin::new(s.as_mut()).poll_shutdown(cx),
            Self::TlsServer(s) => Pin::new(s.as_mut()).poll_shutdown(cx),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelayTarget {
    pub use_tls: bool,
    pub addr: String,
    pub host: String,
    pub fp_sha256: Option<String>,
}

/// 解析中继目标地址：
/// - `tls://host:8443#fp=<hex>` -> `use_tls=true`, `addr="host:8443"`, `fp_sha256=Some(...)`
/// - `host:8443` 或 `host:443` -> 自动 `use_tls=true`
/// - 其它 `host:21116` -> `use_tls=false`
pub fn parse_relay_target(raw: &str) -> RelayTarget {
    let s = raw.trim();
    let (explicit_tls, rest) = if let Some(r) = s.strip_prefix("tls://") {
        (true, r)
    } else {
        (false, s)
    };
    let (addr_part, fp) = match rest.split_once("#fp=") {
        Some((a, f)) => {
            let clean = f.trim().replace(':', "").to_ascii_lowercase();
            (a.trim(), (!clean.is_empty()).then_some(clean))
        }
        None => (rest.trim(), None),
    };
    let default_port = if explicit_tls { 8443 } else { DEFAULT_PORT };
    let norm = normalize_addr(addr_part, default_port);
    let host = norm
        .rsplit_once(':')
        .map(|(h, _)| h.trim_matches(|c| c == '[' || c == ']').to_string())
        .unwrap_or_else(|| norm.clone());
    let port = norm
        .rsplit_once(':')
        .and_then(|(_, p)| p.parse::<u16>().ok())
        .unwrap_or(default_port);
    let use_tls = explicit_tls || port == 443 || port == 8443;
    RelayTarget {
        use_tls,
        addr: norm,
        host,
        fp_sha256: fp,
    }
}

fn collect_allowed_fps(inline_fp: Option<&str>) -> Vec<String> {
    let mut fps = Vec::new();
    if let Some(f) = inline_fp {
        let clean = f.trim().replace(':', "").to_ascii_lowercase();
        if !clean.is_empty() {
            fps.push(clean);
        }
    }
    if let Ok(env_fps) = std::env::var("LANLINK_RELAY_TLS_FP") {
        for item in env_fps.split([',', ';', ' ']) {
            let clean = item.trim().replace(':', "").to_ascii_lowercase();
            if !clean.is_empty() && !fps.contains(&clean) {
                fps.push(clean);
            }
        }
    }
    fps
}

#[derive(Debug)]
struct PinnedCertVerifier {
    allowed_sha256: Vec<String>,
    algs: rustls::crypto::WebPkiSupportedAlgorithms,
}

impl ServerCertVerifier for PinnedCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let mut h = Sha256::new();
        h.update(end_entity.as_ref());
        let got = hex::encode(h.finalize());
        if self.allowed_sha256.iter().any(|fp| fp == &got) {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General(format!(
                "中继 TLS 证书指纹不匹配（got={got}）"
            )))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(message, cert, dss, &self.algs)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(message, cert, dss, &self.algs)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algs.supported_schemes()
    }
}

fn build_client_config(allowed_fps: Vec<String>) -> Arc<ClientConfig> {
    let provider = Arc::new(default_provider());
    if !allowed_fps.is_empty() {
        let verifier = Arc::new(PinnedCertVerifier {
            allowed_sha256: allowed_fps,
            algs: provider.signature_verification_algorithms,
        });
        let cfg = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("TLS 协议版本配置")
            .dangerous()
            .with_custom_certificate_verifier(verifier)
            .with_no_client_auth();
        Arc::new(cfg)
    } else {
        let mut roots = RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let cfg = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("TLS 协议版本配置")
            .with_root_certificates(roots)
            .with_no_client_auth();
        Arc::new(cfg)
    }
}

/// 连接中继地址：自动根据 `tls://` 或 443/8443 端口建立裸 TCP 或 TLS 1.3 会话。
pub async fn dial_relay(raw_addr: &str, timeout: Duration) -> io::Result<(NetStream, String)> {
    let target = parse_relay_target(raw_addr);
    let tcp = match tokio::time::timeout(timeout, TcpStream::connect(&target.addr)).await {
        Err(_) => {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("连接中继超时（{}）", target.addr),
            ))
        }
        Ok(r) => r?,
    };
    tcp.set_nodelay(true).ok();
    if !target.use_tls {
        return Ok((NetStream::Tcp(tcp), target.addr));
    }

    let fps = collect_allowed_fps(target.fp_sha256.as_deref());
    let cfg = build_client_config(fps);
    let connector = TlsConnector::from(cfg);
    let sni_host = if let Ok(ip) = target.host.parse::<std::net::IpAddr>() {
        ServerName::IpAddress(ip.into())
    } else {
        ServerName::try_from(target.host.clone()).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, format!("无效 TLS 主机名: {}", target.host))
        })?
    };
    let tls = match tokio::time::timeout(timeout, connector.connect(sni_host, tcp)).await {
        Err(_) => {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("TLS 握手超时（{}）", target.addr),
            ))
        }
        Ok(r) => r.map_err(|e| io::Error::new(io::ErrorKind::ConnectionRefused, format!("TLS 握手失败: {e}")))?,
    };
    Ok((NetStream::TlsClient(Box::new(tls)), target.addr))
}

/// 加载服务端 PEM 证书与私钥，构造 `TlsAcceptor`。
pub fn load_tls_acceptor(cert_path: &Path, key_path: &Path) -> io::Result<TlsAcceptor> {
    let cert_bytes = std::fs::read(cert_path)?;
    let key_bytes = std::fs::read(key_path)?;
    let mut cert_rd = io::BufReader::new(cert_bytes.as_slice());
    let certs: Vec<CertificateDer<'static>> = rustls_pemfile::certs(&mut cert_rd)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("解析证书失败: {e}")))?;
    if certs.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "证书文件为空"));
    }
    let mut key_rd = io::BufReader::new(key_bytes.as_slice());
    let key: PrivateKeyDer<'static> = rustls_pemfile::private_key(&mut key_rd)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("解析私钥失败: {e}")))?
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "私钥文件为空"))?;

    let provider = Arc::new(default_provider());
    let cfg = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, format!("TLS 版本配置失败: {e}")))?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("TLS 证书与私钥不匹配: {e}")))?;
    Ok(TlsAcceptor::from(Arc::new(cfg)))
}

/// 主动探测伪装：如果 TLS 隧道内前 4 个字节是明文 HTTP 动词（如 `GET ` / `HEAD` / `POST`），
/// 立即回复标准 HTTPS 静态页后返回 `Ok(true)`（由调用方关闭连接）。
pub fn is_http_probe_prefix(buf: &[u8; 4]) -> bool {
    matches!(buf, b"GET " | b"HEAD" | b"POST" | b"PUT " | b"OPTI")
}

/// 发送伪装 HTTP 响应给主动探测者。
pub async fn send_http_decoy(stream: &mut NetStream) -> io::Result<()> {
    let body = "<!doctype html><html><head><meta charset=\"utf-8\"><title>Welcome</title></head><body><h1>It works!</h1></body></html>";
    let resp = format!(
        "HTTP/1.1 200 OK\r\nServer: nginx/1.24.0\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    stream.write_all(resp.as_bytes()).await?;
    stream.flush().await?;
    let _ = stream.shutdown().await;
    Ok(())
}

/// 读取流前 4 字节判断是否为 HTTP 主动探测；非探测则返回 `[u8; 4]` 供帧解析继续使用。
pub async fn sniff_http_or_read_prefix(stream: &mut NetStream) -> io::Result<Option<[u8; 4]>> {
    let mut head = [0u8; 4];
    match stream.read_exact(&mut head).await {
        Ok(_) => {
            if is_http_probe_prefix(&head) {
                let _ = send_http_decoy(stream).await;
                Ok(None)
            } else {
                Ok(Some(head))
            }
        }
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_tls_and_plain_relay_targets() {
        let t1 = parse_relay_target("tls://50.114.5.249:8443#fp=AA:BB:CC");
        assert!(t1.use_tls);
        assert_eq!(t1.addr, "50.114.5.249:8443");
        assert_eq!(t1.host, "50.114.5.249");
        assert_eq!(t1.fp_sha256.as_deref(), Some("aabbcc"));

        let t2 = parse_relay_target("38.49.36.227:8443");
        assert!(t2.use_tls);
        assert_eq!(t2.addr, "38.49.36.227:8443");

        let t3 = parse_relay_target("192.168.1.10");
        assert!(!t3.use_tls);
        assert_eq!(t3.addr, "192.168.1.10:21116");
    }

    #[test]
    fn detects_http_probe_prefixes() {
        assert!(is_http_probe_prefix(b"GET "));
        assert!(is_http_probe_prefix(b"HEAD"));
        assert!(is_http_probe_prefix(b"POST"));
        assert!(!is_http_probe_prefix(&[0, 0, 0, 42]));
    }

    #[tokio::test]
    async fn local_tls_roundtrip_works() {
        // 用本机自签 PEM 测环回 TLS 1.3 加密解密
        let dir = std::env::temp_dir().join("lanlink_tls_test");
        let _ = std::fs::create_dir_all(&dir);
        let crt = dir.join("c.crt");
        let key = dir.join("c.key");
        let status = std::process::Command::new("openssl")
            .args([
                "req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:prime256v1",
                "-nodes", "-days", "1", "-subj", "/CN=localhost",
                "-addext", "subjectAltName=IP:127.0.0.1",
                "-keyout", key.to_str().unwrap(),
                "-out", crt.to_str().unwrap(),
            ])
            .status();
        if !matches!(status, Ok(s) if s.success()) {
            return;
        }
        let acc = load_tls_acceptor(&crt, &key).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let crt_bytes = std::fs::read(&crt).unwrap();
        let mut rd = std::io::BufReader::new(crt_bytes.as_slice());
        let der = rustls_pemfile::certs(&mut rd).next().unwrap().unwrap();
        let fp = hex::encode(Sha256::digest(der.as_ref()));

        let srv = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut tls = NetStream::TlsServer(Box::new(acc.accept(tcp).await.unwrap()));
            let mut buf = [0u8; 4];
            tls.read_exact(&mut buf).await.unwrap();
            assert_eq!(&buf, b"PING");
            tls.write_all(b"PONG").await.unwrap();
            tls.flush().await.unwrap();
            let _ = tls.shutdown().await;
        });

        let target = format!("tls://{addr}#fp={fp}");
        let (mut cli, _) = dial_relay(&target, Duration::from_secs(5)).await.unwrap();
        cli.write_all(b"PING").await.unwrap();
        cli.flush().await.unwrap();
        let mut got = [0u8; 4];
        cli.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"PONG");
        srv.await.unwrap();
    }
}
