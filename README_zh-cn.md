# F2P

[English](README.md) | [简体中文](README_zh-cn.md)

[![CI](https://github.com/Hexrotor/f2p/actions/workflows/ci.yml/badge.svg)](https://github.com/Hexrotor/f2p/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/Hexrotor/f2p)](https://github.com/Hexrotor/f2p/releases)
[![Downloads](https://img.shields.io/github/downloads/Hexrotor/f2p/total)](https://github.com/Hexrotor/f2p/releases)
[![MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](LICENSE)

F2P 是一个基于 [libp2p](https://libp2p.io/) 的远程端口转发工具，支持 TCP+UDP。它使用公共 [IPFS](https://ipfs.tech/) [Kademlia DHT](https://libp2p.io/docs/dht/) 进行去中心化节点发现，并借助 IPv6 或 UDP [NAT 打洞](https://libp2p.io/docs/hole-punching/)建立 p2p 直连，因此即使没有公网 IPv4 地址，也能实现远程直连端口转发。

## 安装

从 [Releases](https://github.com/Hexrotor/f2p/releases/latest) 下载或[从源码构建](CONTRIBUTING.md#building-from-source)。两端运行同一个 `f2p` 程序，首次运行时选择角色。

> F2P v0.3 无法与 v0.2.x 或更早版本互通；请将两端一起升级到 v0.3.x。旧配置文件仍可读取和复用；启动时不支持的监听地址会被跳过并给出告警。

## 工作模式

F2P 采用 C/S 架构（客户端/服务端模式）。服务端需要与被转发的后端服务位于同一网络环境中，客户端通过 p2p 连接到服务端，从而将这些服务转发后暴露给客户机使用。客户端通过服务端的 Peer ID 在 DHT 中查找地址，也可以直接配置地址。服务端可设置连接主密码，只有通过认证的客户端才能建立转发会话（单个服务也可以设置独立的服务密码）。

### p2p 连接原理

- **节点发现：** F2P 接入公共 IPFS Kademlia DHT；该 DHT 使用 libp2p 网络栈。客户端通过服务端的 Peer ID 在 DHT 中解析地址，也可以使用 `client.server_addrs` 直接指定地址。
- **建立连接：** 存在可达的 IPv4 或 IPv6 地址时，libp2p 直接通过 TCP 或 QUIC 建立连接。否则，它使用[电路中继（circuit relay）](https://libp2p.io/docs/circuit-relay/)协调 NAT 打洞（[DCUtR](https://libp2p.io/docs/dcutr/)）：服务端通过 [AutoRelay](https://libp2p.io/docs/hole-punching/#phase-i-preparation) 向网络中的中继节点预留中继电路。客户端往往先经中继电路连接，再由 libp2p 尝试升级为直连。可以用 [NatTypeTester](https://github.com/HMBSbige/NatTypeTester) 查看 NAT 类型并判断是否适合打洞。中继不承载转发流量。
- **自定义 UDP 打洞：** DCUtR 没有建立直连时，F2P 回退到自有的 IPv4 UDP 打洞。它通过 [STUN](https://www.rfc-editor.org/rfc/rfc5389) 判断两端 NAT 类型，并选择合适的策略：
  - **Cone-to-Cone：** 双方互相发送到对方已知的公网地址。
  - **Symmetric-to-Cone：** Symmetric 端使用套接字数组。若能公布端口窗口（easy-symmetric NAT），Cone 端直接向该窗口发送；若窗口未知（hard-symmetric NAT），双方采用生日攻击（birthday attack）式的端口探测策略：Symmetric 端从套接字数组发出探测包，Cone 端持续发送探测包，直到命中对方的映射端口。
  - **Easy Symmetric-to-Easy Symmetric：** 双方各自使用套接字数组，并交换 STUN 观测到的端口窗口，再互相瞄准对方的窗口，不依赖单点预测。

  双方通过固定长度的二进制信令交换信息。打洞成功后，在该 UDP 套接字上建立 QUIC 直连，承载本次会话的控制与转发数据。可在 `[common]` 下通过 `stun_servers` 指定自定义 STUN 服务器。
- **当前限制：** 转发必须走直连。如果服务端没有可达的 IPv4 或 IPv6 地址，且打洞失败，则无法建立连接。中继只用于协调连接，不承载转发数据。

## 使用

程序启动时会检查配置文件：默认使用当前目录的 `config.toml`，也可以把其他配置文件的路径直接作为参数传入（例如 `f2p server.toml`）。若配置文件不存在，会启动交互式创建流程，生成带已停用示例服务的配置后退出。**请直接修改程序生成的配置文件，勿从此页复制。**

首次使用时，先在服务端主机运行 `f2p`。向导询问 `Are you setting up a server? (y/n)` 时选 `y`，完成后会打印完整的服务端 Peer ID。随后在每台客户端主机运行 `f2p`，选 `n`，按提示输入服务端主机打印的完整 Peer ID。编辑并启用两端的同名服务后，再次运行 `f2p` 启动。

### 命令参数

> f2p -h

```
Forward TCP and UDP services over a peer-to-peer connection

Usage: f2p [OPTIONS] [CONFIG_FILE]

Arguments:
  [CONFIG_FILE]  Configuration file (alternative to --config)

Options:
  -c, --config <FILE>  Configuration file [default: config.toml]
      --change-pwd     Change the server password and exit
  -r, --regenerate-id  Regenerate the server identity key pair and exit
  -g, --generate       Generate a configuration interactively, overwriting an existing file after confirmation
  -h, --help           Print help
  -V, --version        Print version

Examples:
  f2p              # Run with config.toml
  f2p server.toml  # Run with server.toml
```

`f2p --change-pwd` 和 `f2p -r` 仅适用于服务端配置：它们修改配置文件，保存后退出，不会启动服务。`f2p -r` 会生成新的服务端 Peer ID，之后所有客户端都要更新 `client.server_id`。全部配置项和行为说明见[配置参考](docs/configuration.zh-CN.md)。

### 同时转发多个服务

在每台主机上使用 `f2p -g` 生成 TOML 配置并直接编辑，不要照抄本页示例。每个 `[[server.services]]` 定义一个服务，客户端在 `[[client.services]]` 中按 `name` 引用。示例中 `ssh` 只转发 TCP，`bedrock` 在同一端口同时转发 TCP 和 UDP，并设有独立的服务密码。

保留各主机自己的 `[identity]`，不要使用示例中的占位符。将两端的 `<bedrock-password>` 换成相同的密码；不需要该服务密码时，删除两端的 `password` 行。

#### 服务端模式的 `config.toml`

```toml
is_server = true

[identity]
private_key = "..."
peer_id = "..."

[server]
password_hash = ""  # 留空表示不要求连接主密码；已设置时保留向导生成的哈希
compress = true     # 所有服务默认启用 zstd 压缩

[[server.services]]
name = "ssh"             # 服务名；客户端必须与服务端保持一致
target = "127.0.0.1:22"  # 服务端可访问的本地后端地址
protocol = ["tcp"]
compress = false  # SSH 流量已加密，关闭压缩
enabled = true

[[server.services]]
name = "bedrock"
target = "192.168.1.100:19132"  # 局域网中的后端地址，服务端可访问
password = "<bedrock-password>"  # 可选的服务级密码
protocol = ["tcp", "udp"]        # 单服务支持多种协议
enabled = true

[common]
protocol = "f2p-forward/0.2.0"  # libp2p 协议标识，两端必须保持一致
listen = [                     # 节点间的 libp2p 监听地址；端口 0 表示由系统随机分配，不是服务端口，建议保持 0 随机
  "/ip4/0.0.0.0/tcp/0",
  "/ip6/::/tcp/0",
  "/ip4/0.0.0.0/udp/0/quic-v1",
  "/ip6/::/udp/0/quic-v1",
]
log_level = "info"  # 排查问题时可以临时改为 debug
stun_servers = ["stun.l.google.com:19302", "stun.cloudflare.com:3478"] # [] 使用内置列表；自定义时至少填写两台 STUN 服务器。
allow_private_punch_targets = false  # 默认不向私网或 CGNAT 地址打洞
zstd_level = 15
zstd_min_size_b = 256
zstd_chunk_size_kb = 32
```

#### 客户端模式的 `config.toml`

```toml
is_server = false

[identity]
private_key = "..."
peer_id = "..."

[client]
server_id = "<server-peer-id>"  # 服务端的完整 Peer ID，不是本客户端的 identity.peer_id
server_addrs = []               # 留空通过 DHT 查找，也可指定服务端的 multiaddr

[[client.services]]
name = "ssh"             # 必须与服务端的服务名一致
local = "127.0.0.1:2222"  # 客户端的本地监听地址
protocol = ["tcp"]
enabled = true

[[client.services]]
name = "bedrock"
local = "0.0.0.0:19132"  # 监听所有网卡，向局域网开放
password = "<bedrock-password>"  # 与服务端的服务密码一致
protocol = ["tcp", "udp"]
enabled = true

[common]
protocol = "f2p-forward/0.2.0"
listen = [
  "/ip4/0.0.0.0/tcp/0",
  "/ip6/::/tcp/0",
  "/ip4/0.0.0.0/udp/0/quic-v1",
  "/ip6/::/udp/0/quic-v1",
]
log_level = "info"
stun_servers = ["stun.l.google.com:19302", "stun.cloudflare.com:3478"] # [] 使用内置列表；自定义时至少填写两台 STUN 服务器。
allow_private_punch_targets = false
zstd_level = 15
zstd_min_size_b = 256
zstd_chunk_size_kb = 32
```

要设置、修改或移除连接主密码，使用服务端配置运行 `f2p --change-pwd -c server.toml`，按提示操作；命令保存配置后退出，之后重新启动 F2P。服务端只在 `server.password_hash` 中保存连接主密码的哈希。客户端默认在需要时提示输入连接主密码；无人值守时，可在 `[client]` 中设置 `password`、`password_env` 或 `password_file`。每个服务也可以独立选择[服务密码配置方式](docs/configuration.zh-CN.md#密码)；以 `password` 配置的服务密码会明文保存在 TOML 中。

上例将客户端的 `local` 端口 `2222` 转发到服务端的 `target` 端口 `22`，`19132` 端口同时转发 TCP 和 UDP。

## zstd 压缩

带宽有限时，可以用 CPU 时间换取更少的传输量。是否压缩由服务端决定：`server.compress` 设定默认值，单个服务的 `compress` 可以覆盖它，客户端自动沿用该选择。上例中 `ssh` 关闭压缩，`bedrock` 继承全局设置启用压缩。

启用压缩后，F2P 按块处理数据。默认小于 256 字节的块直接发送；其余块尝试压缩，只有压缩结果连同帧头比原数据更小时才采用。对于已压缩或加密的高熵流量（例如 SSH），通常可以单独关闭压缩。

两端都可以在 `[common]` 中调整本端发送数据时使用的参数：

| 参数 | 默认值 | 范围 | 作用 |
| --- | ---: | --- | --- |
| `zstd_level` | 15 | 1–20 | 压缩等级。CPU 负载较高时可先调低。 |
| `zstd_min_size_b` | 256 B | 32–2048 B | 尝试压缩的最小数据块大小。调高可跳过更多小块。 |
| `zstd_chunk_size_kb` | 32 KiB | 8–128 KiB | 每次压缩处理的数据块上限。 |

## 文档

- [配置参考](docs/configuration.zh-CN.md) · [常见问题](docs/troubleshooting.zh-CN.md)
- [参与贡献](CONTRIBUTING.md) · [报告安全问题](SECURITY.md)

## 许可证与致谢

F2P 采用 [MIT 许可证](LICENSE)。随附组件及其许可证见[第三方声明](third_party/NOTICE.md)。NAT 穿透设计参考了 [EasyTier](https://github.com/EasyTier/EasyTier) 的设计。
