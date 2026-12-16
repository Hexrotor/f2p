# Contributing to F2P

For a bug report, include the F2P version and operating system on **both**
machines, the affected protocol and what happened. Use a minimal example with
fictional addresses. Never attach your generated configuration. For sensitive
reports, see [SECURITY.md](SECURITY.md).

## Building from source

Use stable Rust with edition 2024 support, a C toolchain and CMake. On Windows,
use the MSVC toolchain. From the workspace root, run:

```sh
cargo build --release --locked -p f2p-cli
```

The executable is `target/release/f2p` (`f2p.exe` on Windows). Windows release
builds use the static C runtime; Linux release archives include both the
standard glibc builds and statically linked musl builds.

## Working on the code

Run these checks from the workspace root:

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
```

`cargo test -p f2p-core --locked --test forwarding` runs the loopback tests
for separate services and for a single port shared by TCP and UDP.

- `f2p-cli` handles commands and prompts. `f2p-config` owns configuration,
  generated examples and identity management.
- `f2p-core` runs client and server sessions. `f2p-proto` defines the messages
  and framing they exchange.
- `f2p-net` configures the `f2p-p2p` host. `f2p-punch` coordinates NAT traversal
  and sets up direct QUIC connections.

Keep changes focused. Include a regression test for a bug fix and update both
READMEs and the relevant guides when changing user-visible behavior. If you
change a vendored dependency, describe the upstream version and the reason for
the patch. Check the workspace patches, lockfile and [notices](third_party/NOTICE.md).

## Checking a release build

CI builds and tests Linux x86-64, Windows x64 and macOS ARM64 natively.
The same Ubuntu runner cross-compiles Linux and Android for ARM64 and ARMv7
without executing the cross-built binaries, and builds statically linked musl
Linux binaries for x86-64, ARM64 and ARMv7. CI does not package releases.

Before tagging a release, add `.github/releases/v<version>.md` with the
English and Chinese release notes. Only a pushed tag matching the workspace
version can publish a release. The workflow uses that file as the release body.
After CI passes, three release builders produce ten archives: eight on Ubuntu
and one each on Windows and macOS. The publish job checksums all ten.

To reproduce a package locally, build for the native target explicitly and
use Python 3.10 or later. For example, on Linux x86-64:

```sh
cargo build --release --locked -p f2p-cli --target x86_64-unknown-linux-gnu
python3 scripts/package-release.py x86_64-unknown-linux-gnu v0.3.3
```

The archive in `dist/` includes a `third_party/DEPENDENCIES.txt` generated
from the target's locked runtime dependency tree. Check it when dependencies
change, especially crates that distribute copyright notices only in source.
