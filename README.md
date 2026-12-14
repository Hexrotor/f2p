# F2P

[English](README.md) | [简体中文](README_zh-cn.md)

[![CI](https://github.com/Hexrotor/f2p/actions/workflows/ci.yml/badge.svg)](https://github.com/Hexrotor/f2p/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/Hexrotor/f2p)](https://github.com/Hexrotor/f2p/releases)
[![Downloads](https://img.shields.io/github/downloads/Hexrotor/f2p/total)](https://github.com/Hexrotor/f2p/releases)
[![MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](LICENSE)

F2P lets you access remote TCP and UDP services over a direct peer-to-peer connection.
It uses libp2p to find peers and connects them over IPv6 or through UDP hole punching.
You don't need to run a public server.

## Installation

[Download F2P](https://github.com/Hexrotor/f2p/releases/latest) or [build from source](CONTRIBUTING.md#building-from-source).
**Both hosts run the same `f2p` program.** Choose the mode during setup.

> F2P was rewritten in Rust in v0.3. If you're upgrading from v0.2.x or earlier, update both hosts and generate fresh configurations.

## Usage

Run `f2p` on each host. If the current directory has no `config.toml`, the setup wizard asks
`Are you setting up a server? (y/n)`, writes the configuration and exits.

1. **On the host that can reach the service**, answer `y` and choose whether to require a connection password. In `config.toml`, set the service's `target` and `enabled = true`. Run `f2p` again and copy its `Peer ID`.
2. **On the host where you want to use the service**, answer `n` and enter that Peer ID. Enable the service with the same `name`, set `local` and run `f2p` again. Enter the password if prompted.

Once connected, use the service at its `local` address. For example, the SSH mapping below lets you run `ssh -p 2222 user@127.0.0.1`.

Use `f2p -c <path>` to select another configuration file. The `is_server` field determines the mode.

### Forward multiple services

Each `[[server.services]]` entry defines a service. The client selects it by `name` in `[[client.services]]`.
Here `ssh` forwards TCP only, while `bedrock` forwards both TCP and UDP on the same port and has its own password.

Edit the file generated on **each host**. Keep its `[identity]` values, shown blank below.
Replace `<bedrock-password>` on both hosts or omit both `password` lines for that service.

#### Server mode: `config.toml`

```toml
is_server = true

[identity]
private_key = ""
peer_id = ""

[server]
password_hash = ""  # Empty means no connection password. Keep any hash the wizard generated.
compress = true     # Enable zstd by default for all services

[[server.services]]
name = "ssh"
target = "127.0.0.1:22"  # Backend address as seen by the server
protocol = ["tcp"]
enabled = true

[[server.services]]
name = "bedrock"
target = "127.0.0.1:19132"
protocol = ["tcp", "udp"]
password = "<bedrock-password>"
compress = false  # Only bedrock overrides server.compress; ssh inherits it
enabled = true

[common]
protocol = "f2p-forward/0.2.0"  # Match both ends, not the application version
listen = [                     # Peer addresses; port 0 lets the OS choose
  "/ip4/0.0.0.0/tcp/0",
  "/ip6/::/tcp/0",
  "/ip4/0.0.0.0/udp/0/quic-v1",
  "/ip6/::/udp/0/quic-v1",
]
log_level = "info"
# [] uses the built-in list. Custom lists need at least two servers.
stun_servers = ["stun.l.google.com:19302", "stun.cloudflare.com:3478"]
allow_private_punch_targets = false  # Exclude private and CGNAT addresses by default
zstd_level = 15
zstd_min_size_b = 256
zstd_chunk_size_kb = 32
```

#### Client mode: `config.toml`

```toml
is_server = false

[identity]
private_key = ""
peer_id = ""

[client]
server_id = "<server-peer-id>"  # The server's Peer ID, not the client's own peer_id
server_addrs = []               # Look up the server in the DHT or supply known multiaddrs

[[client.services]]
name = "ssh"
local = "127.0.0.1:2222"  # Listen address on the client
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
# [] uses the built-in list. Custom lists need at least two servers.
stun_servers = ["stun.l.google.com:19302", "stun.cloudflare.com:3478"]
allow_private_punch_targets = false
zstd_level = 15
zstd_min_size_b = 256
zstd_chunk_size_kb = 32
```

To set or change the connection password, append `--change-pwd` to the
server's start command, then restart F2P. The server stores only the hash.
By default, the client prompts when a password is required.
For unattended use, set `password`, `password_env` or `password_file` in `[client]`.
Each service can independently use the same [password options](docs/configuration.md#passwords).
Only `password` stores the value in plain text in TOML.

In this example, client port `2222` maps to server port `22`, while port
`19132` carries both TCP and UDP.

## zstd compression

On a bandwidth-limited connection, compression can trade CPU time for fewer
bytes on the wire. The server sets the default with `server.compress` and can
override it per service. The client follows that choice. Above, `ssh` inherits
the default and `bedrock` disables compression.

F2P processes data in chunks. By default, it skips chunks smaller than 256 bytes.
For larger chunks, it uses the compressed form only if the result, including
the frame header, is smaller than the original. Trying to compress a chunk
still costs CPU time. For encrypted traffic such as SSH, or data that is already
compressed, consider disabling compression for that service.

Each end can tune its outgoing compression in `[common]`:

| Setting | Default | Range | Effect |
| --- | ---: | --- | --- |
| `zstd_level` | 15 | 1–20 | Compression level. Lower it to reduce CPU usage. |
| `zstd_min_size_b` | 256 B | 32–2048 B | Minimum chunk size to compress. Raise it to skip more small chunks. |
| `zstd_chunk_size_kb` | 32 KiB | 8–128 KiB | Maximum amount of data compressed at a time. |

## Documentation

- [Configuration](docs/configuration.md) · [How connections work](docs/how-it-works.md) · [Troubleshooting](docs/troubleshooting.md)
- [Contributing](CONTRIBUTING.md) · [Reporting security issues](SECURITY.md)

## License and acknowledgments

[MIT](LICENSE). The networking crate is dual-licensed under MIT or Apache-2.0.
See [third-party notices](third_party/NOTICE.md). F2P's NAT traversal design
draws on [EasyTier](https://github.com/EasyTier/EasyTier).
