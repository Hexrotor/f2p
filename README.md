# F2P

[[中文]](README_zh-cn.md)

[![CI](https://github.com/Hexrotor/f2p/actions/workflows/testBuild.yml/badge.svg)](https://github.com/Hexrotor/f2p/actions/workflows/testBuild.yml) [![Release](https://img.shields.io/github/v/release/Hexrotor/f2p)](https://github.com/Hexrotor/f2p/releases/latest) [![Downloads](https://img.shields.io/github/downloads/Hexrotor/f2p/total)](https://github.com/Hexrotor/f2p/releases) [![Go Report Card](https://goreportcard.com/badge/github.com/Hexrotor/f2p)](https://goreportcard.com/report/github.com/Hexrotor/f2p) [![Go Version](https://img.shields.io/github/go-mod/go-version/Hexrotor/f2p)](go.mod) [![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](LICENSE)

![Platform](https://img.shields.io/badge/platform-Linux%20%7C%20Windows%20%7C%20Android-blue)

F2P is a remote port forwarding tool built on libp2p. It supports TCP + UDP and uses the Kademlia DHT for decentralized peer discovery; with IPv6 or UDP NAT hole punching it establishes direct connections, enabling port forwarding without public IP.

## Installation

Download from [Releases](https://github.com/Hexrotor/f2p/releases) or build from source.

### Build

This project uses CGO zstd for compression. Requires **Go 1.26+** and a working C toolchain.

#### Windows
1. Install [MinGW-w64](https://www.mingw-w64.org/) and add it to PATH.
2. Build:
   ```powershell
   $env:CGO_ENABLED=1; go build -ldflags="-s -w" -o build\f2p.exe .\cmd\f2p
   ```

#### Linux
1. Install toolchain:
   ```bash
   sudo apt update && sudo apt install build-essential
   ```
2. Build:
   ```bash
   CGO_ENABLED=1 go build -ldflags="-s -w" -o build/f2p ./cmd/f2p
   ```

## Working

This program follows a Client/Server architecture. The server and backend services reside in the same network environment. The client connects to the server over p2p to access backend services. Through the DHT, a client can find and dial the server via its PeerID. A password can be configured on the server; only authenticated clients can establish forwarding sessions.

### p2p Connection Principles

- Peer Discovery: libp2p (derived from IPFS) can join the IPFS DHT. In the DHT, a client resolves a server's `PeerID` to its `multiaddr` list, then attempts a connection.
- Connection Establishment: libp2p provides automatic relay and NAT hole punching. The server registers some peers as relays. A client often first connects via a relay multiaddr, then libp2p attempts to upgrade to a direct hole-punched connection. **Use [NatTypeTester](https://github.com/HMBSbige/NatTypeTester) to test whether your network environment supports NAT hole punching.**
- Custom NAT4 Hole Punching: When libp2p's built-in DCUtR fails to upgrade a relay connection to direct, F2P falls back to its own UDP hole punching implementation. It uses STUN to detect NAT type, then chooses an appropriate strategy:
  - **Cone-to-Cone**: Both sides send to each other's known public endpoint.
  - **Symmetric-to-Cone (birthday attack)**: The Symmetric side opens many sockets; the Cone side sends to random ports; any match yields a punched path.
  - **Easy Symmetric-to-Easy Symmetric**: Both sides open a socket array and exchange the fresh STUN-observed mapping windows over the relay, then aim at each other's window — no single-point prediction.

  NAT type and the socket window are exchanged over a compact binary signaling codec (16-30 bytes per message, far below relay traffic limits). Once punched, a direct QUIC connection is established over the UDP socket for all subsequent data transfer. Custom STUN servers can be specified via `stun_servers` under `[common]` in the config file.
- Current Limitation: If the server has no public IPv4 and also cannot be reached via IPv6 or hole punching, the connection fails. libp2p relays impose a total traffic limit with high latency, so this project does not use relay for data transfer.

## Command Line

```
> f2p.exe -h
F2P - Service forwarding over p2p connection, based on libp2p

Usage:
  f2p [options] [config_file]

Options:
  --config, -c <file>      Specify config file (default: config.toml)
  --generate, -g           Generate new configuration interactively (Will overwrite existing config)
  --change-pwd             Change server password
  --regenerate-id, -r      Regenerate server identity (Will change server's peerID but keep other configs)
  --help, -h               Show this help message

Examples:
  f2p                      # Run with config.toml
  f2p server.toml          # Run with server.toml
```

### Testing hooks

These are only for automated testing; production users should ignore them.

- `F2P_TEST_FORCE_RELAY=1` + `F2P_TEST_CIRCUIT_ADDR=<multiaddr>`: skip DHT lookup and
  dial the server only via the given relay circuit address, forcing the DCUtR /
  custom hole-punch fallback path (used for same-machine punch tests).

## Configuration File

At startup the program checks for a configuration file. If it doesn't exist, an interactive setup wizard starts. **Please modify the configuration file generated by the program directly; do not copy from here.**

### Config Example

Server:

```toml
is_server = true          # Indicates whether the program runs as a server or client

[identity]
private_key = "..."
peer_id = "..."

[server]
password_hash = "..."
compress = true           # Enable zstd by default, controlled by server-side

[[server.services]]
name = "ssh"              # Service name; client must match this name with server
target = "127.0.0.1:22"   # Backend target
protocol = ["tcp"]
enabled = false

[[server.services]]
name = "something"
target = "127.0.0.1:5432"
password = "123"          # Optional per-service password
protocol = ["tcp", "udp"] # Multi-protocol support
compress = false          # Override compression at service level
enabled = false

[common]
protocol = "f2p-forward/0.2.0" # libp2p protocol, MUST match between server and client
listen = ["/ip4/0.0.0.0/tcp/0", "/ip6/::/tcp/0", "/ip4/0.0.0.0/udp/0/webrtc-direct", "/ip4/0.0.0.0/udp/0/quic-v1", "/ip4/0.0.0.0/udp/0/quic-v1/webtransport", "/ip6/::/udp/0/webrtc-direct", "/ip6/::/udp/0/quic-v1", "/ip6/::/udp/0/quic-v1/webtransport"]
log_level = "info"
zstd_level = 15           # 1-20: higher = better compression + higher CPU; 15+ gains are negligible
zstd_min_size_b = 256     # Minimum payload size to trigger compression
zstd_chunk_size_kb = 32   # Chunk size
```

Client:

```toml
is_server = false

[identity]
private_key = "..."
peer_id = "..."

[client]
server_id = "..."         # Server's peer ID

[[client.services]]
name = "ssh"
local = "127.0.0.1:2222"
protocol = ["tcp"]
enabled = false

[[client.services]]       # Client passively accepts server compression settings, no selection for now
name = "something"
local = "127.0.0.1:15432"
protocol = ["tcp", "udp"]
password = "123"
enabled = false

[common]
protocol = "f2p-forward/0.2.0" # libp2p protocol, MUST match between server and client
listen = ["/ip4/0.0.0.0/tcp/0", "/ip6/::/tcp/0", "/ip4/0.0.0.0/udp/0/webrtc-direct", "/ip4/0.0.0.0/udp/0/quic-v1", "/ip4/0.0.0.0/udp/0/quic-v1/webtransport", "/ip6/::/udp/0/webrtc-direct", "/ip6/::/udp/0/quic-v1", "/ip6/::/udp/0/quic-v1/webtransport"]
log_level = "info"
zstd_level = 15           # 1-20: higher = better compression + higher CPU; 15+ gains are negligible
zstd_min_size_b = 256     # Minimum payload size to trigger compression
zstd_chunk_size_kb = 32   # Chunk size
```

# zstd

Considering p2p may have constrained bandwidth, zstd compression is used. The project chooses the CGO-based zstd implementation; pure Go variants retain large RAM until GC. Each data frame is evaluated—if compression yields larger output the raw data is sent instead (CPU spent is lost but generally reduced bandwidth). Default level is currently 20, may adjust for low-CPU devices later. Suggestions welcome via issue/PR.

## Acknowledgments

- The NAT4 hole punching implementation is inspired by the design of [EasyTier](https://github.com/EasyTier/EasyTier).

## License

[LICENSE](LICENSE)