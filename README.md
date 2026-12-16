# F2P

[English](README.md) | [简体中文](README_zh-cn.md)

[![CI](https://github.com/Hexrotor/f2p/actions/workflows/ci.yml/badge.svg)](https://github.com/Hexrotor/f2p/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/Hexrotor/f2p)](https://github.com/Hexrotor/f2p/releases)
[![Downloads](https://img.shields.io/github/downloads/Hexrotor/f2p/total)](https://github.com/Hexrotor/f2p/releases)
[![MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](LICENSE)

F2P is a remote port forwarding tool built on [libp2p](https://libp2p.io/). It
supports TCP and UDP, uses the public [IPFS](https://ipfs.tech/)
[Kademlia DHT](https://libp2p.io/docs/dht/) for decentralized peer discovery,
and establishes a p2p direct connection over IPv6 or through UDP
[NAT hole punching](https://libp2p.io/docs/hole-punching/), so remote direct
port forwarding works even without a public IPv4 address.

## Installation

[Download F2P](https://github.com/Hexrotor/f2p/releases/latest) or [build from source](CONTRIBUTING.md#building-from-source).
Both hosts run the same `f2p` program and choose the role during setup.

> F2P v0.3 does not interoperate with v0.2.x or earlier; update both hosts to
> v0.3.x together. Existing configuration files remain readable and can be
> reused; unsupported listen entries are skipped with a warning at startup.

## Working

F2P uses a client/server (C/S) model. The server must be in the same network
environment as the backend services it forwards; the client connects to the
server over p2p, making those services available to the client machine through
forwarding. The client looks up the server's address in the DHT by the server's
Peer ID, or can be configured with addresses directly. The server can set a
master connection password; only authenticated clients can establish forwarding
sessions (individual services can also set their own service password).

### p2p connection principles

- **Peer discovery:** F2P joins the public IPFS Kademlia DHT, which uses libp2p
  for networking. The client resolves the server's Peer ID to its addresses in
  the DHT, or uses `client.server_addrs` when configured.
- **Connection establishment:** libp2p connects directly over IPv4 or IPv6 using
  TCP or QUIC when an address is reachable. Otherwise, it uses a
  [circuit relay](https://libp2p.io/docs/circuit-relay/) to coordinate NAT hole
  punching ([DCUtR](https://libp2p.io/docs/dcutr/)): the server uses
  [AutoRelay](https://libp2p.io/docs/hole-punching/#phase-i-preparation) to
  reserve relay circuits through relay peers in the network. A client often
  first connects through a relay circuit, then libp2p tries to upgrade it to a
  direct connection. Use
  [NatTypeTester](https://github.com/HMBSbige/NatTypeTester) to check your NAT
  type.
- **Custom UDP hole punching:** If DCUtR does not establish a direct connection,
  F2P falls back to its own IPv4 UDP hole punching. It uses
  [STUN](https://www.rfc-editor.org/rfc/rfc5389) to classify the NATs on both
  sides and picks a strategy:
  - **Cone-to-Cone:** both sides send to each other's known public endpoint.
  - **Symmetric-to-Cone:** the symmetric side uses a socket array. When it
    advertises its port window (easy-symmetric NAT), the cone side targets
    that window. When no window is known (hard-symmetric NAT), the sides use
    a birthday-attack port-probing strategy: the symmetric side sprays probes
    from its socket array while the cone side sends probes until a mapping
    matches.
  - **Easy Symmetric-to-Easy Symmetric:** both sides use socket arrays and
    exchange their STUN-observed port windows, then target each other's window
    without predicting a single port.

  The peers exchange compact fixed-length binary signaling messages. After
  punching succeeds, a direct QUIC connection is established over the UDP
  socket for the session's control and forwarded data. Custom STUN servers can
  be specified with `stun_servers` under `[common]`.
- **Current limitation:** Forwarding requires a direct connection. If the server
  has no reachable IPv4 or IPv6 address and hole punching fails, the connection
  cannot be established. Relays coordinate connections only and never carry
  forwarded data.

## Usage

At startup, F2P checks the configuration file: it uses `config.toml` in the current directory by default, or the path passed as the argument (for example, `f2p server.toml`). If the file does not exist, the interactive setup wizard starts, writes a configuration, and exits. **Modify the program-generated configuration file directly; do not copy the examples from this page.**

For first-time setup, run `f2p` on the server host first. Follow the wizard (choose Server, set authentication, and optionally create the first service); the server wizard prints the full `Server Peer ID` when it finishes. Then run `f2p` on each client host, choose Client, and enter the full Peer ID printed on the server host when prompted. After enabling the matching services on both ends, run `f2p` again to start.

### Command line

```
f2p -h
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

`f2p --change-pwd` and `f2p -r` apply to server configurations only: they update the configuration file, save it, and exit without starting F2P. `f2p -r` generates a new server Peer ID; update every client's `client.server_id` afterwards. See [Configuration](docs/configuration.md) for all settings and behaviors.

### Forward multiple services

Generate one TOML file per host with `f2p -g` and edit the generated files; do
not copy the examples from this page. Each `[[server.services]]` entry defines
a service, which the client selects by `name` in `[[client.services]]`. In the
example, `ssh` forwards TCP only, while `bedrock` forwards both TCP and UDP on
the same port and has its own service password.

Keep each host's own `[identity]` values instead of the placeholders shown
below. Replace `<bedrock-password>` on both hosts, or remove both
`password` lines for that service.

#### Server mode: `config.toml`

```toml
is_server = true

[identity]
private_key = "..."
peer_id = "..."

[server]
password_hash = ""  # Empty means no master connection password. Keep any hash the wizard generated.
compress = true     # Enable zstd by default for all services

[[server.services]]
name = "ssh"             # Service name; the client must use the same name
target = "127.0.0.1:22"  # Backend address reachable from the server
protocol = ["tcp"]
compress = false  # Encrypted SSH traffic; disable compression
enabled = true

[[server.services]]
name = "bedrock"
target = "192.168.1.100:19132"  # Backend address on the LAN, reachable from the server
password = "<bedrock-password>"  # Optional per-service password
protocol = ["tcp", "udp"]        # Multiple protocols on one service
enabled = true

[common]
protocol = "f2p-forward/0.2.0"  # libp2p protocol identifier; must match on both ends
listen = [                     # libp2p listen addresses between peers; port 0 is chosen by the OS
  "/ip4/0.0.0.0/tcp/0",
  "/ip6/::/tcp/0",
  "/ip4/0.0.0.0/udp/0/quic-v1",
  "/ip6/::/udp/0/quic-v1",
]
log_level = "info"  # Use debug temporarily when troubleshooting
# [] uses the built-in list; custom lists need at least two STUN servers.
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
private_key = "..."
peer_id = "..."

[client]
server_id = "<server-peer-id>"  # The server's full Peer ID, not this client's identity.peer_id
server_addrs = []               # Look up the server in the DHT, or supply known multiaddrs

[[client.services]]
name = "ssh"             # Must match the server's service name
local = "127.0.0.1:2222"  # Listen address on the client
protocol = ["tcp"]
enabled = true

[[client.services]]
name = "bedrock"
local = "0.0.0.0:19132"  # Listen on all interfaces; exposes the service to the LAN
password = "<bedrock-password>"  # Same as the server's service password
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
# [] uses the built-in list; custom lists need at least two STUN servers.
stun_servers = ["stun.l.google.com:19302", "stun.cloudflare.com:3478"]
allow_private_punch_targets = false
zstd_level = 15
zstd_min_size_b = 256
zstd_chunk_size_kb = 32
```

To set, change, or remove the master connection password, run
`f2p --change-pwd -c server.toml` with the server configuration. The command
saves the configuration and exits; restart F2P afterwards. The server stores
only the master connection password hash in `server.password_hash`. By default,
the client prompts for the master connection password when required. For
unattended use, set `password`, `password_env`, or `password_file` in
`[client]`. Each service can independently use its own
[service password](docs/configuration.md#passwords); a service password
configured with `password` is stored in plain text in TOML.

In this example, client `local` port `2222` forwards to server `target` port
`22`, while port `19132` forwards both TCP and UDP.

## zstd compression

On a bandwidth-limited connection, compression can trade CPU time for fewer
bytes on the wire. The server sets the default with `server.compress` and can
override it per service. The client follows that choice. Above, `ssh` disables compression and `bedrock` inherits the global setting
that enables it.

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

- [Configuration](docs/configuration.md) · [Troubleshooting](docs/troubleshooting.md)
- [Contributing](CONTRIBUTING.md) · [Reporting security issues](SECURITY.md)

## License and acknowledgments

[MIT](LICENSE). See [third-party notices](third_party/NOTICE.md) for bundled
components and their licenses. F2P's NAT traversal design draws on
[EasyTier](https://github.com/EasyTier/EasyTier).
