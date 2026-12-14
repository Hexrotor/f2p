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
)

rustup target add "${targets[@]}"
sudo apt-get update
sudo apt-get install -y g++-aarch64-linux-gnu g++-arm-linux-gnueabihf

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
    python3 scripts/package-release.py "$target" "$GITHUB_REF_NAME"
  fi
  echo '::endgroup::'
)

for target in "${targets[@]}"; do
  build "$target"
done
