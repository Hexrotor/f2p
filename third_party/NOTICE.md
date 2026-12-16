# Third-party notices

F2P is distributed under the [MIT license](../LICENSE). The `f2p-p2p`
network layer is available under MIT OR Apache-2.0. Its license texts are
in `crates/f2p-p2p/` in the source tree and `third_party/f2p-p2p/` in release
archives.

Each release archive includes `third_party/DEPENDENCIES.txt` with the names,
versions, license declarations and source locations of the runtime crates for
that target. It includes the license files shipped by those crates, grouping
identical texts. Where upstream ships source headers instead, see the notices
in that list. Additional third-party license texts are included under
`third_party/LICENSE-*`. The `f2p-p2p` license texts are included at
`third_party/f2p-p2p/LICENSE-MIT` and `third_party/f2p-p2p/LICENSE-APACHE`.
The source for unmodified registry dependencies, including the MPL-2.0
component `attohttpc`, is available from the versioned crates.io links there.

Static Linux builds link musl libc under the MIT license. Its copyright and
license text is included as `third_party/LICENSE-musl` in musl release
archives.

## Vendored and patched crates

The following sources are maintained under `crates/f2p-p2p/vendor/` with
local modifications. The `libp2p-*` crates come from
[rust-libp2p](https://github.com/libp2p/rust-libp2p); `yamux` comes from
[paritytech/yamux](https://github.com/paritytech/yamux). Original copyright
notices are retained in the source files.

| Crate | Version | License |
|---|---|---|
| libp2p-kad | 0.49.0 | MIT |
| libp2p-dcutr | 0.15.0 | MIT |
| libp2p-identify | 0.48.0 | MIT |
| libp2p-autonat | 0.16.0 | MIT |
| libp2p-quic | 0.14.0 | MIT |
| libp2p-relay | 0.22.0 | MIT |
| libp2p-tcp | 0.45.0 | MIT |
| libp2p-dns | 0.45.0 | MIT |
| yamux | 0.14.1 | Apache-2.0 OR MIT |
| libp2p-yamux | 0.48.0 | MIT |

See `Cargo.lock` in the source repository for the full dependency resolution,
including build and test dependencies that are not part of the runtime list.
