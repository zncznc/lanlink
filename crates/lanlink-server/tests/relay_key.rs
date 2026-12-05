//! 公网中继访问密钥（`--relay-key`）端到端测试：
//! - 服务端开启密钥时，无密钥 / 错密钥的连接必须被明确拒绝（Denied）
//! - 正确密钥可以完成注册、拉列表、查询与建立转发会话
//! - 未开启密钥时，老客户端（不发 RelayAuth）照常可用

use lanlink_protocol::rv::{ErrCode, Role};
use lanlink_protocol::rvclient::{RvConn, RvError};
use lanlink_server::Server;

async fn spawn_server(relay_key: Option<&str>) -> std::net::SocketAddr {
    let srv = Server::new_with_options(None, true, relay_key).unwrap();
    let l = srv.bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = srv.serve(l).await;
    });
    addr
}

#[tokio::test]
async fn relay_key_blocks_unauthenticated_and_allows_matching_key() {
    let addr = spawn_server(Some("my-internet-secret")).await;
    let addr_s = addr.to_string();

    // 1) 无密钥被拒
    let mut no_key = RvConn::connect(&addr_s).await.unwrap();
    let err = no_key.list_devices().await.unwrap_err();
    assert!(
        matches!(err, RvError::Server { code: ErrCode::Denied, .. }),
        "无密钥应当被 Denied，实际: {err:?}"
    );

    // 2) 错密钥被拒
    let mut bad_key = RvConn::connect(&addr_s).await.unwrap().with_relay_key(Some("wrong"));
    let err = bad_key
        .host_register(None, "HostA".into(), None)
        .await
        .unwrap_err();
    assert!(
        matches!(err, RvError::Server { code: ErrCode::Denied, .. }),
        "错密钥应当被 Denied，实际: {err:?}"
    );

    // 3) 正确密钥：被控端注册 + 控制端拉目录 + 建连
    let mut host = RvConn::connect(&addr_s)
        .await
        .unwrap()
        .with_relay_key(Some("my-internet-secret"));
    let (id, fresh) = host.host_register(None, "PublicHost".into(), None).await.unwrap();
    assert!(fresh);

    let mut client = RvConn::connect(&addr_s)
        .await
        .unwrap()
        .with_relay_key(Some("my-internet-secret"));
    let list = client.list_devices().await.unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].device_id, id);

    let mut client2 = RvConn::connect(&addr_s)
        .await
        .unwrap()
        .with_relay_key(Some("my-internet-secret"));
    let (session, back_id, _) = client2.client_connect(&id, "WinClient").await.unwrap();
    assert_eq!(back_id, id);

    // RelayOpen 凭随机高熵 session 票据配对，双端能正常接通
    let (hr, cr) = tokio::join!(
        host.relay_open_all(&session, Role::Host),
        client2.relay_open_all(&session, Role::Client)
    );
    assert!(hr.is_ok() && cr.is_ok());
}

#[tokio::test]
async fn relay_without_key_keeps_legacy_clients_working() {
    let addr = spawn_server(None).await;
    let addr_s = addr.to_string();

    let mut host = RvConn::connect(&addr_s).await.unwrap();
    let (id, _) = host.host_register(None, "LanHost".into(), None).await.unwrap();

    // 即使客户端多发了 RelayAuth，未配密钥的老服务端也兼容放行
    let mut client = RvConn::connect(&addr_s)
        .await
        .unwrap()
        .with_relay_key(Some("ignored-when-server-open"));
    let (online, _) = client.query(&id).await.unwrap();
    assert!(online);
}
