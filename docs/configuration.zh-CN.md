# 配置参考

[快速开始](../README_zh-cn.md) · [English](configuration.md)

在解压目录运行时，将下列命令开头的 `f2p` 换成 `./f2p`（Linux、macOS）或 `.\f2p.exe`（Windows PowerShell）。

两端分别用 `f2p -g -c server.toml` 和 `f2p -g -c client.toml` 生成配置。角色由向导中的选择决定，与文件名无关。生成后程序会退出。编辑配置，再去掉 `-g` 启动。修改配置后需重启对应的实例。

读取配置时，程序会警告并忽略未知字段；修改现有配置的命令会拒绝覆盖含有未知字段的文件，`f2p -g` 仅在确认后覆盖已有文件。保存更改前，请先核对这些警告。配置文件还包含私钥和可能的内联密码，请像对待密钥一样保管。Unix 下生成的配置文件权限为 0600；Windows 下配置文件会继承所在目录的权限，请存放在私有目录中。

## 命令

| 命令 | 作用 |
| --- | --- |
| `f2p` | 读取当前工作目录下的 `config.toml`。文件不存在时，在终端中进入向导；非交互环境会提示如何创建。 |
| `f2p client.toml` | 等价于 `f2p -c client.toml`。 |
| `f2p -g -c server.toml` | 生成新配置和新身份，覆盖已有文件前会要求确认。 |
| `f2p --change-pwd -c server.toml` | 设置或修改服务端密码，保存后退出。回答 `n` 会移除密码。 |
| `f2p -r -c server.toml` | 更换服务端身份，保存后退出。更换后，所有客户端都需要更新 `server_id`。 |
| `f2p -h` / `f2p -V` | 显示帮助或版本号。 |

## 角色与身份

`is_server = true` 表示服务端，`false` 表示客户端。每台机器都有自己的 `identity.private_key` 和 `identity.peer_id`。身份为空时程序会在启动时生成并写回。只需将服务端的 Peer ID 告知客户端，不要分享私钥。生成的配置文件会给不能手动修改的字段加 `#` 注释，包括角色（`is_server`）、本机的 `identity` 身份字段、`client.server_id`（服务端的 Peer ID，不是本机的 Peer ID）、设置后的 `server.password_hash`，以及两端必须一致的字段。

在客户端将 `client.server_id` 设为服务端的 Peer ID。默认通过 DHT 查找地址。也可以在 `[client]` 中、第一条 `[[client.services]]` 之前填写已知地址。例如，服务端在局域网的 TCP 4001 端口监听：

```toml
# 放在 [client] 中，与 server_id 同级
server_addrs = ["/ip4/192.168.1.10/tcp/4001"]
```

这只会跳过对指定服务端的地址查询，不会关闭 DHT 引导，也不会切换到私有网络。请填写实际监听端口，不要填 `0`。

F2P 固定使用公共 IPFS DHT（`/ipfs`）及其内置引导节点和低流量维护配置。基于公共 DHT 的发现是 F2P 的核心设计，项目不提供私有 DHT 命名空间或自定义引导节点列表。

## 服务

同一角色内的服务名必须唯一，包括停用的条目。名称必须以 A-Z 或 a-z 开头，最多 64 个字符，只能包含 A-Z、a-z、0-9、`.`、`_` 或 `-`，不能包含空白字符。`target` 与 `local` 必须是有效的 `host:port` 地址，端口范围为 1 至 65535，地址最长 128 个字符。要让同一个服务同时转发 TCP 和 UDP，请在同一条目中设置 `protocol = ["tcp", "udp"]`。

每增加一个服务，就在两端分别增加一个 `[[server.services]]` 和 `[[client.services]]`。见[同时转发多个服务](../README_zh-cn.md#同时转发多个服务)，其中只有 `bedrock` 设置了服务密码，并同时使用 TCP 和 UDP。

| 字段 | 含义 |
| --- | --- |
| `name` | 同一角色内唯一。以 A-Z 或 a-z 开头，只能包含 A-Z、a-z、0-9、`.`、`_`、`-`，1 至 64 个字符，客户端需与服务端完全一致。 |
| `target` | 仅服务端。后端 `host:port` 地址，例如 `192.168.1.10:22` 或 `[2001:db8::1]:22`。 |
| `local` | 仅客户端。本机监听 `host:port` 地址，例如 `127.0.0.1:2222` 或 `[::1]:2222`。绑定到非回环地址时，其他机器也可能访问该端口。 |
| `protocol` | `["tcp"]`、`["udp"]` 或 `["tcp", "udp"]`。服务端必须支持客户端请求的每一种协议。 |
| `enabled` | 默认为 `false`。两端都要启用。 |
| `password`、`password_env`、`password_file` | 可选的[服务密码](#密码)。每个条目最多选一种来源，两端的密码值必须一致。 |
| `compress` | 仅服务端。省略时继承 `server.compress`，后者默认为 `true`。 |

## 密码

**连接密码**：使用服务端配置运行 `f2p --change-pwd` 设置。新设置的连接密码必须为 8 至 72 个可打印 ASCII 字符，已有的 ASCII 密码哈希仍然有效。服务端在 `server.password_hash` 中保存 bcrypt 哈希，留空表示不要求连接密码。设置向导也可以生成 16 个字符的随机连接密码，并在摘要页和保存完成后各显示一次，配置里只写入哈希。向导中标 `*` 的字段为必填，标 `(optional)` 的字段可留空。客户端的连接页可填写可选的连接密码，首个服务页可填写可选的服务密码；留空即跳过。客户端默认只在需要时提示输入，输入的密码仅在内存中保留供重连使用，不会写入 TOML。

无人值守时，在 `[client]` 中与 `server_id` 同级、第一条 `[[client.services]]` 之前，加入以下任意一行：

```toml
password_env = "F2P_PASSWORD"      # 环境变量名
# password_file = "secrets/f2p"   # 相对于此 TOML 文件的路径，或绝对路径
# password = "<your-password>"    # 明文保存在此文件中
```

**服务密码**：每个 `[[server.services]]` 和 `[[client.services]]` 条目也能单独选择这三种来源。例如，`bedrock` 可以在一端用 `password_file = "secrets/bedrock"`，另一端用 `password_env = "BEDROCK_PIN"`，只要读取到的密码相同即可。三项都不填表示不额外设置服务密码，不会继承连接密码。服务密码直接比较，不受连接密码的字符集与长度规则限制。

F2P 启动时只为当前模式和已启用的服务读取进程环境变量或密码文件，不自动加载 `.env`。密码文件只写一行 UTF-8 文本，最多 4096 字节（含可选的末尾 LF 或 CRLF），首尾空格会保留。外部密码缺失或为空会导致启动失败，读取的值不会写回 TOML。更改密码后请重启 F2P。只使用可信的配置文件，并妥善保管。

如果服务端拒绝了显式配置的连接密码，客户端会以非零状态码退出，不重试，也不提示输入。手动输错的密码会被清除，下次连接时可以重新输入。网络中断仍会自动重连。

## 通用设置

以下字段放在 `[common]` 下。某个服务是否启用压缩由服务端决定，客户端沿用服务端的选择。

| 字段 | 默认值与用途 |
| --- | --- |
| `protocol` | `f2p-forward/0.2.0`，两端需一致。这不是程序版本号，也不是服务的 TCP/UDP 列表。 |
| `listen` | 向导生成 IPv4 和 IPv6 的 TCP、QUIC v1 监听地址。端口 `0` 表示由系统分配。这里设置的是节点之间的通信地址，与转发的服务端口无关。 |
| `log_level` | `info`，排查问题时可以临时改为 `debug`。 |
| `zstd_level` | `15`，范围 1 至 20。级别越高，通常越消耗 CPU。 |
| `zstd_min_size_b` | `256` 字节，范围 32 至 2048。小于该值的数据块不压缩。 |
| `zstd_chunk_size_kb` | `32` KiB，范围 8 至 128。 |
| `stun_servers` | 默认使用公共 STUN 服务。自行指定时，NAT 分类需要至少两台服务器。 |
| `allow_private_punch_targets` | 默认 `false`。仅在确认双方处于同一私网或同一运营商 NAT 时考虑开启。 |

### STUN

在已有的 `[common]` 中设置 `stun_servers`。自定义时按 `主机:端口` 填写至少两个不同的地址，设为 `[]` 可恢复内置列表；内置列表同时包含 Google、Cloudflare 以及国内的小米、哔哩哔哩、芒果 TV 等服务器。若部分内置服务器在当前网络不可达，也可以手动选择至少两台可用的服务器；可用性取决于所在网络。

```toml
[common]
stun_servers = ["stun.miwifi.com:3478", "stun.chat.bilibili.com:3478"]
```

连接或监听异常时，请参阅[常见问题](troubleshooting.zh-CN.md)。
