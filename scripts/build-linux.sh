#!/usr/bin/env bash
# Run on the Ubuntu builder. Native Linux tests are handled by ci.yml.
set -euo pipefail

case ${1:-} in
  ci|release) mode=$1 ;;
  *) echo "usage: $0 ci|release" >&2; exit 2 ;;
esac

targets=(
  aarch64-unknown-linux-gnu
  armv7-unknown-linux-gnueabihf
  aarch64-linux-android
  armv7-linux-androideabi
  x86_64-unknown-linux-musl
  aarch64-unknown-linux-musl
  armv7-unknown-linux-musleabihf
)

rustup target add "${targets[@]}"
sudo apt-get update
sudo apt-get install -y g++-aarch64-linux-gnu g++-arm-linux-gnueabihf musl-tools

# Static ARM Linux targets use the musl.cc cross toolchains mirrored in the
# musl-cc/musl.cc GitHub release. x86_64 musl uses musl-gcc from musl-tools.
# Checksums are the release's SHA-256 digests.
musl_root="${MUSL_CROSS_ROOT:-${RUNNER_TEMP:-${TMPDIR:-/tmp}}/f2p-musl-cross}"
musl_base_url="https://github.com/musl-cc/musl.cc/releases/download/v0.0.1"

install_musl_toolchain() {
  local archive=$1 dir=$2 prefix=$3 checksum=$4
  if [[ -x "$musl_root/$dir/bin/$prefix-gcc" ]]; then
    return
  fi
  mkdir -p "$musl_root"
  local downloaded="$musl_root/$archive"
  curl -fsSL "$musl_base_url/$archive" -o "$downloaded"
  printf '%s  %s\n' "$checksum" "$downloaded" | sha256sum -c -
  tar -xzf "$downloaded" -C "$musl_root"
  rm -f "$downloaded"
}

install_musl_toolchain \
  aarch64-linux-musl-cross.tgz aarch64-linux-musl-cross aarch64-linux-musl \
  c909817856d6ceda86aa510894fa3527eac7989f0ef6e87b5721c58737a06c38
install_musl_toolchain \
  armv7l-linux-musleabihf-cross.tgz armv7l-linux-musleabihf-cross armv7l-linux-musleabihf \
  f49f1a15ec62364ef5e4edb4e3990c0e1d2d1a54c90153b8f3869dad63328a10

# Keep the target's compiler, linker and flags local to this build.
build() (
  target=$1
  key=${target//-/_}
  echo "::group::$target"
  case $target in
    *android*)
      bin="$ANDROID_NDK_HOME/toolchains/llvm/prebuilt/linux-x86_64/bin"
      triple=${target/armv7-/armv7a-}
      # Android's libc provides getifaddrs and freeifaddrs starting at API 24.
      cc="$bin/${triple}24-clang"
      cxx="${cc}++"
      ar="$bin/llvm-ar"
      ;;
    x86_64-unknown-linux-musl)
      cc=musl-gcc
      cxx="$cc"
      ar=ar
      ;;
    aarch64-unknown-linux-musl)
      prefix="$musl_root/aarch64-linux-musl-cross/bin/aarch64-linux-musl"
      cc="$prefix-gcc"
      cxx="$prefix-g++"
      ar="$prefix-ar"
      ;;
    armv7-unknown-linux-musleabihf)
      prefix="$musl_root/armv7l-linux-musleabihf-cross/bin/armv7l-linux-musleabihf"
      cc="$prefix-gcc"
      cxx="$prefix-g++"
      ar="$prefix-ar"
      ;;
    *)
      prefix=${target/-unknown/}
      prefix=${prefix/armv7-/arm-}
      cc="$prefix-gcc"
      cxx="$prefix-g++"
      ar="$prefix-ar"
      ;;
  esac
  export "CC_$key=$cc" "CXX_$key=$cxx" "AR_$key=$ar"
  export "CARGO_TARGET_${key^^}_LINKER=$cc"

  if [[ $mode == ci ]]; then
    CARGO_PROFILE_DEV_DEBUG=0 CARGO_INCREMENTAL=0 cargo build --locked -p f2p-cli --target "$target"
  else
    cargo build --release --locked -p f2p-cli --target "$target"
    python3 scripts/check-release-paths.py "target/$target/release/f2p" "$GITHUB_WORKSPACE" "$HOME"
    if [[ $target == *-linux-musl* ]]; then
      if ! dynamic=$(readelf -d "target/$target/release/f2p" 2>&1); then
        echo "readelf -d failed for $target: $dynamic" >&2
        exit 1
      fi
      if [[ $dynamic == *NEEDED* ]]; then
        echo "$target binary is not statically linked" >&2
        exit 1
      fi
      if ! program_headers=$(readelf -l "target/$target/release/f2p" 2>&1); then
        echo "readelf -l failed for $target: $program_headers" >&2
        exit 1
      fi
      if [[ $program_headers == *INTERP* ]]; then
        echo "$target binary requires a program interpreter" >&2
        exit 1
      fi
    fi
    python3 scripts/package-release.py "$target" "$GITHUB_REF_NAME"
  fi
  echo '::endgroup::'
)

for target in "${targets[@]}"; do
  build "$target"
done
