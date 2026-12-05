# lanlink 互联网与内网部署指南

## 一、公网中继服务器部署（Linux VPS / 云服务器 / 路由器端口映射）

只需将 `lanlink-server` 跑在一台有公网 IP（或域名）的机器上并放行 **TCP 21116** 端口，内网两端即可直接跨互联网远程控制（100% 穿透对称 NAT 与企业防火墙）：

```bash
# 强烈建议公网部署同时开启 --relay-key（防陌生人白嫖带宽）与 --no-list（禁止枚举机器列表）
./lanlink-server --bind 0.0.0.0:21116 --state /opt/lanlink/state/devices.json --relay-key "你的高强度中继密钥" --no-list
```

若使用 systemd 托管（`/etc/systemd/system/lanlink-server.service`），可在 `[Service]` 段增加：
```ini
Environment=LANLINK_RELAY_KEY=你的高强度中继密钥
```
然后执行 `sudo systemctl daemon-reload && sudo systemctl restart lanlink-server`。

## 二、控制端与被控端连接公网中继

1. 打开 `lanlink-gui`，在「**中继地址**」填公网地址或域名（如 `relay.example.com` 或 `120.79.x.x:21116`，可省略 `:21116`）。
2. 在「**中继密钥(可选)**」填入与服务端一致的密钥。
3. 被控端切到「本机（被控端）信息」点「让本机成为被控端」；控制端填入设备 ID 和凭据即可跨网直连。

> 安全提示：公网场景优先使用「一次性临时码 / 访问口令（PAKE）」，全程端到端加密，中继无法解密任何画面或密码。若经过公网中继使用「系统账户（OS 模式）」，由于会话密钥为纯 DH，中继服务器本身理论上具备中间人能力，仅建议在你完全可控的自建中继上使用。
