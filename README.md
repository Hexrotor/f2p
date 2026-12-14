# F2P

[English](README.md) | [简体中文](README_zh-cn.md)

[![CI](https://github.com/Hexrotor/f2p/actions/workflows/ci.yml/badge.svg)](https://github.com/Hexrotor/f2p/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/Hexrotor/f2p)](https://github.com/Hexrotor/f2p/releases)
[![Downloads](https://img.shields.io/github/downloads/Hexrotor/f2p/total)](https://github.com/Hexrotor/f2p/releases)
[![MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](LICENSE)

F2P is a TCP and UDP port forwarding tool built on libp2p. It discovers peers
through the Kademlia DHT and uses IPv6 or UDP hole punching to connect them
directly. You can reach services on a remote network without running a public
server of your own.

## Installation

**Server and client are two modes of the same `f2p` program.** Choose a download
for each host by operating system and processor architecture, not by role.

Download the archive from [Releases](https://github.com/Hexrotor/f2p/releases)
or [build from source](CONTRIBUTING.md#building-from-source). Extract the archive,
open a terminal in the directory containing the executable and run the command
for your platform:

| Platform | Archive filename suffix | Start command |
| --- | --- | --- |
| Linux x86-64 | `linux_amd64.tar.gz` | `./f2p` |
| Linux ARM64 | `linux_arm64.tar.gz` | `./f2p` |
| Linux ARMv7 (hard-float) | `linux_armv7.tar.gz` | `./f2p` |
| Android ARM64 | `android_arm64.tar.gz` | `./f2p` |
| Android ARMv7 | `android_armv7.tar.gz` | `./f2p` |
| macOS on Apple silicon | `darwin_arm64.tar.gz` | `./f2p` |
| Windows x64 | `windows_amd64.zip` | `.\f2p.exe` (PowerShell) |

The Android archives contain a command-line executable, not an APK. Extract them in a terminal app's home directory. On Linux, Android and macOS, run `chmod +x ./f2p` if needed.

> F2P was rewritten in Rust in version 0.3. If you're using 0.2.x or earlier,
> we recommend upgrading both the server and client to the latest release and
> generating fresh configurations on both ends.

## How it works

Run the server on any host that can reach the target service. The client looks
up the server by its Peer ID, connects to it and maps a local port to the
remote service.

When both peers are behind NAT, libp2p can use its built-in relays to put them
in contact and coordinate hole punching (DCUtR). If that attempt fails, F2P
uses STUN to classify both NATs and selects a UDP hole-punching strategy for
that combination. Once the hole punch succeeds, traffic flows directly between
the two peers.

## Usage

F2P looks for `config.toml` in the **current working directory**. If the file
is missing, the setup wizard asks `Are you setting up a server? (y/n)`, writes
the configuration and exits. After editing it, repeat the start command above
from the same directory.

1. **Server:** On a host that can reach the target service, answer `y`
   (`is_server = true`). At the next prompt, answer `y` to set a connection
   password or `n` to skip it. In the generated file, set the service's
   `target` and change `enabled` to `true`. Start F2P again, note the printed
   `Peer ID` and leave it running.
2. **Client:** On the host where you want to use the service, answer `n`
   (`is_server = false`) and enter the server's Peer ID. Enable the service
   with the same name, set `local` and start F2P. Enter the server password
   if prompted.

The client starts listening on `local` after the first successful connection.
To verify forwarding, use the application that normally connects to the service.
For example, if SSH is running on port `22` of the target host and you enabled
the `ssh` mapping below, run `ssh -p 2222 your-user@127.0.0.1` in another client
terminal. You should be able to log in to the target host.

To use another configuration file, append `-c server.toml` or `-c client.toml`
to the start command. The `is_server` setting selects the mode, not the filename.

**Edit the files generated on each host.** The examples leave `[identity]`
blank for privacy. Keep each host's own private key and Peer ID. Do not copy
the server's configuration to the client.

### Forward multiple services

Each `[[server.services]]` entry defines a service. The client selects it by
`name` in a matching `[[client.services]]` entry. This example forwards SSH
and Minecraft Bedrock through one pair of F2P instances. `ssh` uses TCP only.
`bedrock` uses both TCP and UDP on one port and has its own service password.

The wizard creates both services disabled and without service passwords.
Enable only the services you need. You can usually leave `[common]` unchanged.
To protect `bedrock`, add the `password` line shown below to the `bedrock`
entry on each host. Replace `<bedrock-password>` with the same password on
both ends. Omit that line if you don't need a service password.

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
stun_servers = []                    # Use the defaults or specify at least two servers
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
stun_servers = []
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
