# Troubleshooting

[Quick start](../README.md) · [简体中文](troubleshooting.zh-CN.md)

## The program exits after asking questions

The wizard only writes a file. Edit the generated service entries, then run
the same command from the same directory without `-g`. If you specified a
file with `-c`, keep that argument. If the wizard opens again, check the
working directory and filename.

## The client has not opened a port

The client waits for the first successful session before opening local ports.
Check the server's current Peer ID, the F2P password and any service errors.
The service names must match and `enabled = true` must be set on both ends.
If a configured connection password is rejected, the client exits. Check the
value supplied in `[client]` and restart. A service password belongs in the
matching `[[client.services]]` entry. See [Passwords](configuration.md#passwords).

Look for `local TCP listener started` or `local UDP listener started`. For a
dual-protocol service, expect both. If any enabled listener fails to bind, the
client exits and aborts the listeners it started, so the Ready summary never
reports a partial service set. Free the occupied port or change the client's
`local` address, then restart the client. The server's `target` can stay the same.

## The port is open, but the application cannot connect

First check that the F2P server machine can reach `target` using the requested
protocol. `127.0.0.1` means the server machine in `target` and the client
machine in `local`. Application authentication still applies.

The client keeps its listeners open while reconnecting. An open port does not
guarantee an active session. Retry the application connection once F2P reconnects.
Zero-length UDP datagrams are not forwarded.

## The server was found, but no direct connection was established

Discovery and connectivity are separate. A relay can help coordinate a direct
connection but cannot carry forwarded data. Some NAT or firewall combinations
prevent all direct paths. If you know a reachable server address, try
[`client.server_addrs`](configuration.md#roles-and-identity).

For a bug report, include versions, operating systems on both ends, the affected
protocols and a short redacted log excerpt. Never attach a complete configuration.
