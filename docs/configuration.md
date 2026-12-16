# Configuration

[Quick start](../README.md) · [简体中文](configuration.zh-CN.md)

When running from the extracted directory, replace `f2p` in the commands
below with `./f2p` on Linux or macOS, or `.\f2p.exe` in Windows PowerShell.

Generate one TOML file per machine with `f2p -g -c server.toml` or `f2p -g -c client.toml`.
The wizard asks which role to use. The filename does not select the role.
Generation writes the file and exits. Edit it, then start F2P without `-g`.
Restart the affected instance after changing its configuration.

Unknown keys are ignored with a warning on load. Commands that save changes to
an existing configuration refuse to rewrite a file containing them; `f2p -g`
overwrites an existing file only after confirmation. Review the warnings before
saving changes. The file also contains the private key and possibly inline
passwords, so treat it as a secret. On Unix, F2P writes configuration files with
mode 0600. On Windows, keep the configuration in a private directory because it
inherits the folder's permissions.

## Commands

| Command | Effect |
| --- | --- |
| `f2p` | Use `config.toml` in the working directory. A missing file starts the wizard in a terminal; non-interactive runs report how to create it. |
| `f2p client.toml` | Same as `f2p -c client.toml`. |
| `f2p -g -c server.toml` | Generate a new file and identity. Prompts before overwriting. |
| `f2p --change-pwd -c server.toml` | Set or change the server password, save, and exit. Answering `n` removes it. |
| `f2p -r -c server.toml` | Replace the server identity, save, and exit. Update every client's `server_id` afterwards. |
| `f2p -h` / `f2p -V` | Print help or the version. |

## Roles and identity

`is_server = true` selects the server; `false` selects the client. Each peer
has its own `identity.private_key` and `identity.peer_id`. An empty identity
is generated and saved on startup. Share only the server's Peer ID. Generated
files comment the fields that must not be edited by hand: the role
(`is_server`), the local `identity` values, `client.server_id` (the server's
Peer ID, not the local one), `server.password_hash` when set, and fields that
must match on both ends.

Set `client.server_id` to that ID. By default, F2P looks up the address in the
DHT. If you know a reachable address, put `server_addrs` in `[client]`, **before**
the first `[[client.services]]`. For example, for a server listening on TCP 4001:

```toml
# Inside [client], alongside server_id
server_addrs = ["/ip4/192.168.1.10/tcp/4001"]
```

This replaces the address lookup for this server. It does not disable DHT
bootstrap or select a private network. Use the actual listening port, not `0`.

F2P always uses the public IPFS DHT (`/ipfs`) with its built-in bootstrap
peers and its low-traffic maintenance profile. Public DHT discovery is a core
part of the project; private DHT namespaces and custom bootstrap lists are not
supported.

## Services

Service names must be unique within each role, including disabled entries. Start with A-Z or a-z; use up to 64 characters in total from A-Z, a-z, 0-9, `.`, `_` or `-`. No whitespace is allowed. `target` and `local` must be valid `host:port` addresses with port 1 to 65535, at most 128 characters. To forward both TCP and UDP for one service, set `protocol = ["tcp", "udp"]` in a single entry.

Repeat `[[server.services]]` and `[[client.services]]` for each mapping.
See [Forward multiple services](../README.md#forward-multiple-services) for an
example where only `bedrock` requires a service password and uses both protocols.

| Field | Meaning |
| --- | --- |
| `name` | Unique per role. Starts with A-Z or a-z; only A-Z, a-z, 0-9, `.`, `_` or `-`; 1 to 64 characters; the client must match the server exactly. |
| `target` | Server only. Backend `host:port` address, such as `192.168.1.10:22` or `[2001:db8::1]:22`. |
| `local` | Client only. Listen `host:port` address, such as `127.0.0.1:2222` or `[::1]:2222`. A non-loopback address can expose the service to other machines. |
| `protocol` | `["tcp"]`, `["udp"]` or `["tcp", "udp"]`. The server must offer every requested protocol. |
| `enabled` | Defaults to `false`. Enable the service on both ends. |
| `password`, `password_env`, `password_file` | Optional [service password](#passwords). Choose at most one source per entry. Both ends must use the same value. |
| `compress` | Server service only. Omit to inherit `server.compress`, which defaults to `true`. |

## Passwords

**Connection password.** Run `f2p --change-pwd` with the server configuration.
The server stores a bcrypt hash in `server.password_hash` (empty means no password).
New connection passwords must be 8 to 72 printable ASCII characters; existing
ASCII-password hashes remain valid, and a client's stored connection password
may be shorter when matching an existing hash.
The setup wizard can also generate a random 16-character connection password,
which it shows on the summary screen and once after saving; only the hash is
written to the file. Wizard labels mark required fields with `*` and optional
fields with `(optional)`. The client connection page can store an optional
connection password, and the first-service page can store an optional service
password; leave the field empty to skip it. By default, the client prompts only when
required and keeps the entered password in memory for reconnects, never in TOML.

For unattended use, add **one** of these lines to `[client]`, alongside `server_id`
and before the first `[[client.services]]`:

```toml
password_env = "F2P_PASSWORD"      # Name of an environment variable
# password_file = "secrets/f2p"   # Path relative to this TOML file or absolute
# password = "<your-password>"    # Plain text in this file
```

**Service passwords.** Each `[[server.services]]` and `[[client.services]]` entry
accepts the same three options. For example, `bedrock` can use
`password_file = "secrets/bedrock"` on one end and `password_env = "BEDROCK_PIN"`
on the other. The values must match. Omitting all three leaves the service without
an extra password; it does not inherit the connection password. Service passwords
are compared directly and do not use the connection-password character or length rules.
The setup wizards accept up to 128 printable ASCII characters for a service password;
a configuration file can store longer or non-ASCII values.

F2P reads the process environment (not `.env`) and password files at startup for
the active mode and enabled services. A password file must be one UTF-8 line,
at most 4096 bytes including the optional final LF or CRLF. Spaces are preserved.
Missing or empty external values stop startup. F2P never copies them into TOML.
Restart after changing a value. Use only trusted configurations and keep them private.

If the server rejects a configured connection password, the client exits with a
nonzero status without prompting or retrying. An incorrect interactive password
is cleared so you can try again. Network interruptions still trigger reconnection.

## Shared settings

These keys belong in `[common]`. The client follows the server's compression
choice for each service. The wire protocol version is built into the program;
both ends must support the same wire protocol version (use matching f2p
releases). A `common.protocol` entry in an older configuration file is ignored
and logged at WARN level.

| Key | Default and use |
| --- | --- |
| `listen` | Generated files listen on IPv4 and IPv6 over TCP and QUIC v1. Port `0` lets the OS choose. These are peer addresses, not service ports. |
| `log_level` | `info`. Use `debug` temporarily when troubleshooting. |
| `zstd_level` | `15` (1 to 20). Higher levels use more CPU. |
| `zstd_min_size_b` | `256` bytes (32 to 2048). Smaller chunks skip compression. |
| `zstd_chunk_size_kb` | `32` KiB (8 to 128). |
| `stun_servers` | Public defaults. Provide at least two STUN servers for NAT classification when overriding. |
| `allow_private_punch_targets` | `false`. Only enable for peers known to share a private network or carrier NAT. |

### STUN

Set `stun_servers` in the existing `[common]` section. Use at least two different `host:port` entries, or `[]` for the built-in list, which includes Google, Cloudflare, and mainland-China servers (miwifi, Bilibili and Mango TV). If some built-in servers are unreachable on your network, you can select a shorter list of at least two servers manually; availability varies by network.

```toml
[common]
stun_servers = ["stun.miwifi.com:3478", "stun.chat.bilibili.com:3478"]
```

See [Troubleshooting](troubleshooting.md) for listener and connection problems.
