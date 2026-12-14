# F2P

[English](README.md) | [简体中文](README_zh-cn.md)

[![CI](https://github.com/Hexrotor/f2p/actions/workflows/ci.yml/badge.svg)](https://github.com/Hexrotor/f2p/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/Hexrotor/f2p)](https://github.com/Hexrotor/f2p/releases)
[![Downloads](https://img.shields.io/github/downloads/Hexrotor/f2p/total)](https://github.com/Hexrotor/f2p/releases)
[![MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](LICENSE)

F2P 是一个基于 libp2p 的远程端口转发工具，支持 TCP 和 UDP。F2P 通过 Kademlia DHT 发现节点，利用 IPv6 或 UDP 打洞建立点对点连接，无需自建公网服务器即可远程访问内网服务。

## 安装

**服务端和客户端是 `f2p` 的两种运行模式。** 两端都使用同一个程序，下载时只需区分操作系统和处理器架构。

从 [Releases](https://github.com/Hexrotor/f2p/releases) 下载各自主机对应的压缩包，或[从源码构建](CONTRIBUTING.md#building-from-source)。解压后，在终端中进入可执行文件所在的目录，按下表运行：

| 系统与架构 | 压缩包文件名后缀 | 启动命令 |
| --- | --- | --- |
| Linux x86-64 | `linux_amd64.tar.gz` | `./f2p` |
| Linux ARM64 | `linux_arm64.tar.gz` | `./f2p` |
| Linux ARMv7（硬浮点） | `linux_armv7.tar.gz` | `./f2p` |
| Android ARM64 | `android_arm64.tar.gz` | `./f2p` |
| Android ARMv7 | `android_armv7.tar.gz` | `./f2p` |
| macOS Apple 芯片 | `darwin_arm64.tar.gz` | `./f2p` |
| Windows x64 | `windows_amd64.zip` | `.\f2p.exe`（PowerShell） |

Android 压缩包内是命令行程序，不是 APK，请在终端应用的主目录中解压。Linux、Android 和 macOS 下若缺少执行权限，先运行 `chmod +x ./f2p`。

> F2P 自 0.3 起已用 Rust 重写。若仍在使用 0.2.x 或更早版本，建议将服务端和客户端一起升级到最新版，并重新生成配置。

## 工作原理

服务端部署在能访问目标服务的任意主机上。客户端通过服务端的 Peer ID 查找并连接服务端，将本地端口映射到远端服务。

当双方都在 NAT 后面时，libp2p 可以先通过内置的中继机制让两端取得联系，再协调双方打洞（DCUtR）。如果打洞未成功，F2P 会通过 STUN 判断两端的 NAT 类型，选择相应的策略再次尝试 UDP 打洞。打洞成功后，转发流量直接在两端之间传输。

## 使用

F2P 默认读取**当前工作目录**下的 `config.toml`。首次启动时若文件不存在，向导会询问 `Are you setting up a server? (y/n)`，生成配置后退出。编辑配置后，在同一目录再次执行上表中的启动命令。

1. **服务端**：在能访问目标服务的主机上选 `y`（`is_server = true`）。向导接着会询问是否设置连接密码，选 `y` 设置或 `n` 跳过。生成配置后，设置服务的 `target`，将 `enabled` 改为 `true`。再次启动，记下打印的 `Peer ID`，保持程序运行。
2. **客户端**：在需要访问服务的主机上选 `n`（`is_server = false`），填入上一步的 Peer ID。启用同名服务，设置本地监听地址 `local`，再启动程序。若服务端设有连接密码，按提示输入。

客户端首次连上后才开始监听 `local`。用对应的应用访问这个地址即可验证转发。例如，若下例中的 SSH 服务已经在目标主机的 `22` 端口运行，在客户端另开终端执行 `ssh -p 2222 用户名@127.0.0.1`，应能登录目标主机。

要指定其他配置文件，可在启动命令后加 `-c server.toml` 或 `-c client.toml`。运行模式由文件里的 `is_server` 决定，与文件名无关。

**请直接编辑各自生成的配置文件。** 下例将 `[identity]` 留空以隐藏身份信息。保留两端各自的私钥和 Peer ID，不要将服务端的配置复制到客户端。

### 同时转发多个服务

每个 `[[server.services]]` 定义一个服务，客户端用 `[[client.services]]` 按 `name` 引用。下面用同一对 F2P 实例转发 SSH 和 Minecraft 基岩版。`ssh` 只转发 TCP，`bedrock` 在同一端口转发 TCP 和 UDP，并单独设置服务密码。

向导生成的配置包含这两个服务，默认都未启用，也没有服务密码。只启用需要的服务即可，通常不必修改 `[common]`。要为 `bedrock` 设置服务密码，按下例在两端的 `bedrock` 条目中各加一行 `password`，将 `<bedrock-password>` 换成相同的自定义密码。不需要时省略这一行。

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
stun_servers = []                    # 留空使用默认服务器，自定义时至少填两台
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
stun_servers = []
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
