//! lanlink-server 命令行入口。
//!
//! 用法：
//!   lanlink-server                          # 监听 0.0.0.0:21116，台账落在当前目录
//!   lanlink-server --bind 10.0.0.1:21116
//!   lanlink-server --state /var/lib/lanlink/devices.json
//!   lanlink-server --list                   # 打印台账里登记过的设备
//!   lanlink-server --no-list                # 不许控制端远程拉设备目录（默认许）
//!   lanlink-server --forget 123456789       # 从台账里摘掉一台设备

use std::path::PathBuf;

use anyhow::{bail, Result};
use lanlink_protocol::DEFAULT_PORT;
use lanlink_server::{DeviceBook, Server};

struct Args {
    bind: String,
    tls_bind: Option<String>,
    tls_cert: Option<PathBuf>,
    tls_key: Option<PathBuf>,
    state: PathBuf,
    list: bool,
    forget: Option<String>,
    /// 关掉「控制端远程拉设备目录」（`ToServer::ListDevices`）。
    no_list: bool,
    /// 公网中继访问密钥（或环境变量 `LANLINK_RELAY_KEY`）。
    relay_key: Option<String>,
    /// 可选 UDP STUN 公网端点反射监听地址（用于 P2P 打洞探测，如 `0.0.0.0:8443`）。
    udp_stun: Option<String>,
}

fn parse_args() -> Result<Args> {
    let mut bind = format!("0.0.0.0:{DEFAULT_PORT}");
    let mut tls_bind = None;
    let mut tls_cert = None;
    let mut tls_key = None;
    let mut state = PathBuf::from("lanlink-devices.json");
    let mut list = false;
    let mut forget = None;
    let mut no_list = false;
    let mut udp_stun = None;
    let mut relay_key = std::env::var("LANLINK_RELAY_KEY")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        match a.as_str() {
            "--bind" => bind = it.next().unwrap_or_default(),
            "--tls-bind" => tls_bind = Some(it.next().unwrap_or_default()),
            "--tls-cert" => tls_cert = Some(PathBuf::from(it.next().unwrap_or_default())),
            "--tls-key" => tls_key = Some(PathBuf::from(it.next().unwrap_or_default())),
            "--state" => state = PathBuf::from(it.next().unwrap_or_default()),
            "--list" => list = true,
            "--forget" => forget = it.next(),
            "--no-list" => no_list = true,
            "--udp-stun" => udp_stun = Some(it.next().unwrap_or_default()),
            "--relay-key" => {
                relay_key = Some(it.next().unwrap_or_default());
            }
            "-h" | "--help" => {
                println!("{}", HELP);
                std::process::exit(0);
            }
            other => bail!("未知参数 {other}（用 --help 查看用法）"),
        }
    }
    if bind.is_empty() && tls_bind.is_none() {
        bail!("--bind 需要一个地址，例如 --bind 0.0.0.0:{DEFAULT_PORT}");
    }
    Ok(Args { bind, tls_bind, tls_cert, tls_key, state, list, forget, no_list, relay_key, udp_stun })
}

const HELP: &str = "\
lanlink-server —— lanlink 内网/互联网远控的中继/会合服务器

  --bind <addr>      监听地址（默认 0.0.0.0:21116）
  --state <path>     设备台账 JSON 路径（默认 ./lanlink-devices.json）
  --relay-key <key>  中继访问密钥（公网部署强烈建议设置；也可设环境变量 LANLINK_RELAY_KEY）
  --list             打印台账里登记过的设备后退出
  --forget <id>      从台账里摘掉一台设备后退出
  --no-list          关掉「控制端远程拉设备目录」（默认开放；公网部署建议开启）
  -h, --help         显示本帮助

服务器是盲转发的：它不认识屏幕内容、键盘、剪贴板、文件，
也不知道任何设备密码。访问控制由被控端自己做。

--relay-key 说明：部署在公网 VPS / 路由器端口映射时，设置 --relay-key 后，
只有配置了相同中继密钥的控制端与被控端才能注册、查询或发起中继会话，防止陌生人占用公网带宽。
";

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let args = parse_args()?;

    if args.list || args.forget.is_some() {
        let mut book = DeviceBook::load(&args.state).unwrap_or_default();
        if let Some(id) = &args.forget {
            if book.forget(id) {
                book.save(&args.state)?;
                println!("已摘除设备 {id}");
            } else {
                println!("台账里没有设备 {id}");
            }
            return Ok(());
        }
        let rows = book.list();
        if rows.is_empty() {
            println!("台账为空：{}", args.state.display());
        } else {
            println!("{} 台设备（{}）:", rows.len(), args.state.display());
            for (id, name) in rows {
                println!("  {id}  {name}");
            }
        }
        return Ok(());
    }

    if args.relay_key.is_none() && args.bind.starts_with("0.0.0.0:") {
        tracing::warn!("未设置 --relay-key：若此中继暴露在公网，任何人都可注册或枚举设备，建议加 --relay-key 与 --no-list");
    }
    let server = Server::new_with_options(Some(args.state), !args.no_list, args.relay_key.as_deref())?;
    let tcp_l = if args.bind.trim().is_empty() || args.bind.trim() == "none" {
        None
    } else {
        Some(server.bind(&args.bind).await?)
    };
    let tls_l = if let Some(ref addr) = args.tls_bind {
        let cert = args.tls_cert.as_deref().ok_or_else(|| anyhow::anyhow!("启用 --tls-bind 时必须指定 --tls-cert"))?;
        let key = args.tls_key.as_deref().ok_or_else(|| anyhow::anyhow!("启用 --tls-bind 时必须指定 --tls-key"))?;
        let acc = lanlink_protocol::tls::load_tls_acceptor(cert, key)?;
        let l = server.bind(addr).await?;
        Some((l, acc))
    } else {
        None
    };
    if let Some(ref udp_addr) = args.udp_stun {
        let sock = tokio::net::UdpSocket::bind(udp_addr).await?;
        tracing::info!(addr = %udp_addr, "UDP STUN 公网端点反射已开启（P2P 打洞辅助）");
        tokio::spawn(async move {
            if let Err(e) = lanlink_protocol::p2p::serve_udp_stun(sock).await {
                tracing::warn!(error = %e, "UDP STUN 服务退出");
            }
        });
    }
    server.serve_dual(tcp_l, tls_l).await
}