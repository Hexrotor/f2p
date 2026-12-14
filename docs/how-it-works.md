# How F2P connects

[Quick start](../README.md) · [简体中文](how-it-works.zh-CN.md)

**Discovery.** The server's Peer ID identifies it independently of its current
IP address. The client looks up addresses in the libp2p Kademlia DHT or uses
`client.server_addrs`. Finding an address does not guarantee it is reachable.

**NAT traversal.** If an IPv4 or IPv6 address is reachable, the peers can connect
over TCP or QUIC directly. Otherwise, libp2p can use a circuit relay to exchange
addresses and coordinate hole punching (DCUtR).

**UDP hole punching.** If DCUtR does not establish a direct connection, F2P uses
STUN to observe how the two NATs map addresses and ports. It selects a strategy
for that pair of NAT types and establishes QUIC over the resulting UDP path.
The libp2p relay carries the coordination messages, not the forwarded traffic.

**Forwarding.** After authentication, the client checks each enabled service
and protocol with the server. The client binds `local`, while the server
connects to `target`. The application's protocol is independent of the peer
transport: a TCP service can travel over a QUIC connection. Optional zstd
compression sends a chunk uncompressed if compressing it would not save space.
