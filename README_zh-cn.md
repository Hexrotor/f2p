# F2P

[English](README.md) | [简体中文](README_zh-cn.md)

[![CI](https://github.com/Hexrotor/f2p/actions/workflows/ci.yml/badge.svg)](https://github.com/Hexrotor/f2p/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/Hexrotor/f2p)](https://github.com/Hexrotor/f2p/releases)
[![Downloads](https://img.shields.io/github/downloads/Hexrotor/f2p/total)](https://github.com/Hexrotor/f2p/releases)
[![MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](LICENSE)

F2P 用于远程访问 TCP 和 UDP 服务。它通过 libp2p 发现节点，利用 IPv6 或 UDP 打洞建立点对点直连，无需自建公网服务器。

## 安装

从 [Releases](https://github.com/Hexrotor/f2p/releases/latest) 下载 F2P，或[从源码构建](CONTRIBUTING.md#building-from-source)。**两端使用同一个 `f2p` 程序**，首次运行时选择模式。

> F2P 自 0.3 起已用 Rust 重写。若仍在使用 0.2.x 或更早版本，建议两端一起升级并重新生成配置。

## 使用

在两台主机上分别运行 `f2p`。若当前目录下没有 `config.toml`，向导会询问 `Are you setting up a server? (y/n)`，生成配置后退出。

1. **在能访问目标服务的主机上**选 `y`，按提示决定是否设置连接密码。在 `config.toml` 中填写服务的 `target`，将 `enabled` 设为 `true`。再次运行 `f2p`，记下输出的 `Peer ID`。
2. **在需要使用服务的主机上**选 `n`，输入上一步的 Peer ID。启用同名服务，设置本地监听地址 `local`，再次运行 `f2p`。若设置了连接密码，按提示输入。

连接成功后，通过 `local` 地址访问服务。例如，按下方的 SSH 配置，可以执行 `ssh -p 2222 用户名@127.0.0.1` 登录目标主机。

可用 `f2p -c <路径>` 指定配置文件。运行模式由 `is_server` 决定。

### 同时转发多个服务

每个 `[[server.services]]` 定义一个服务，客户端在 `[[client.services]]` 中按 `name` 引用。下例中，`ssh` 只转发 TCP，`bedrock` 在同一端口同时转发 TCP 和 UDP，并设有独立的服务密码。

请分别编辑两端生成的配置文件，保留各自的 `[identity]`，示例中已留空。将两端的 `<bedrock-password>` 换成相同的密码；不需要服务密码时，删除两端该服务的 `password` 行。

#### 服务端模式的 `config.toml`

```toml
is_server = true

[identity]
private_key = ""
peer_id = ""

[server]
password_hash = ""  # 留空表示不要求连接密码；已设置时保留向导生成的哈希
compress = true     # 所有服务默认启用 zstd

[[server.services]]
name = "ssh"
target = "127.0.0.1:22"  # 服务端访问的后端地址，也可以是另一台主机
protocol = ["tcp"]
enabled = true

[[server.services]]
name = "bedrock"
target = "127.0.0.1:19132"
protocol = ["tcp", "udp"]
password = "<bedrock-password>"
compress = false  # 仅关闭 bedrock 的压缩，ssh 继承 server.compress
enabled = true

[common]
protocol = "f2p-forward/0.2.0"  # 两端保持一致，不随程序版本修改
listen = [                     # 节点监听地址，端口 0 由系统分配
  "/ip4/0.0.0.0/tcp/0",
  "/ip6/::/tcp/0",
  "/ip4/0.0.0.0/udp/0/quic-v1",
  "/ip6/::/udp/0/quic-v1",
]
log_level = "info"
# [] 使用内置列表；自定义时至少填写两个地址。
stun_servers = ["stun.l.google.com:19302", "stun.cloudflare.com:3478"]
allow_private_punch_targets = false  # 默认不向私网或 CGNAT 地址打洞
zstd_level = 15
zstd_min_size_b = 256
zstd_chunk_size_kb = 32
```

#### 客户端模式的 `config.toml`

```toml
is_server = false

[identity]
private_key = ""
peer_id = ""

[client]
server_id = "<server-peer-id>"  # 服务端的 Peer ID，不是客户端自己的 peer_id
server_addrs = []               # 留空通过 DHT 查找，也可指定服务端的 multiaddr

[[client.services]]
name = "ssh"
local = "127.0.0.1:2222"  # 客户端的本地监听地址
protocol = ["tcp"]
enabled = true

[[client.services]]
name = "bedrock"
local = "127.0.0.1:19132"
protocol = ["tcp", "udp"]
password = "<bedrock-password>"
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
# [] 使用内置列表；自定义时至少填写两个地址。
stun_servers = ["stun.l.google.com:19302", "stun.cloudflare.com:3478"]
allow_private_punch_targets = false
zstd_level = 15
zstd_min_size_b = 256
zstd_chunk_size_kb = 32
```

要设置或修改连接密码，在服务端的启动命令后加 `--change-pwd`，按提示操作后重启 F2P。服务端配置中只保存哈希。客户端默认按提示输入；无人值守时，可在 `[client]` 中设置 `password`、`password_env` 或 `password_file`。每个服务也可以独立选择这三种[密码配置方式](docs/configuration.zh-CN.md#密码)，其中 `password` 会把明文写在 TOML 里。

上例将客户端的 `2222` 端口转发到服务端的 `22` 端口，`19132` 端口则同时转发 TCP 和 UDP。

## zstd 压缩

带宽有限时，可以用 CPU 时间换取更少的传输量。是否压缩由服务端决定：`server.compress` 设定默认值，单个服务的 `compress` 可以覆盖它，客户端自动沿用该选择。上例中 `ssh` 继承全局设置，`bedrock` 不压缩。

启用压缩后，F2P 按块处理数据。默认小于 256 字节的块直接发送；其余块尝试压缩，只有压缩结果连同帧头比原数据更小时才采用。即使最后发送原数据，尝试压缩也消耗了 CPU。对于已压缩或加密的流量（例如 SSH），通常可以单独关闭压缩。

两端都可以在 `[common]` 中调整本端发送数据时使用的参数：

| 参数 | 默认值 | 范围 | 作用 |
| --- | ---: | --- | --- |
| `zstd_level` | 15 | 1–20 | 压缩等级。CPU 负载较高时可先调低。 |
| `zstd_min_size_b` | 256 B | 32–2048 B | 尝试压缩的最小数据块大小。调高可跳过更多小块。 |
| `zstd_chunk_size_kb` | 32 KiB | 8–128 KiB | 每次压缩处理的数据块上限。 |

## 文档

- [配置参考](docs/configuration.zh-CN.md) · [连接原理](docs/how-it-works.zh-CN.md) · [常见问题](docs/troubleshooting.zh-CN.md)
- [参与贡献](CONTRIBUTING.md) · [报告安全问题](SECURITY.md)

## 许可证与致谢

F2P 使用 [MIT 许可证](LICENSE)，网络层可选 MIT 或 Apache-2.0。详见[第三方声明](third_party/NOTICE.md)。NAT 穿透设计借鉴了 [EasyTier](https://github.com/EasyTier/EasyTier)。
