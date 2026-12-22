#!/usr/bin/env bash
# Build a fully static (musl) petri binary: ./petri
#
# Uses an official rustup toolchain (prebuilt) rather than nixpkgs' musl
# rustc, which is built from source and not cached. Works on Debian/NixOS.
# First run downloads the toolchain + musl std (~300 MB) to $RUSTUP_HOME;
# dependencies come from crates.io (cached in $CARGO_HOME afterwards).
#
#   ./build-static.sh            # uses rustup if present, else installs it locally
#   RUSTUP_HOME=/tmp/rustup CARGO_HOME=/tmp/cargo ./build-static.sh
set -euo pipefail
cd "$(dirname "$0")"

# NixOS: generic rustup binaries cannot exec (no /lib64 loader). Re-exec
# inside a nix shell providing nixpkgs' patched rustup + patchelf, then
# rewrite the downloaded toolchain's interpreters below.
if [ -z "${PETRI_STATIC_IN_NIX:-}" ] && [ -e /run/current-system/sw/bin/nixos-rebuild ] \
   && command -v nix >/dev/null 2>&1; then
  exec nix --extra-experimental-features 'nix-command flakes' shell \
    nixpkgs#rustup nixpkgs#gcc nixpkgs#patchelf nixpkgs#curl \
    --command env PETRI_STATIC_IN_NIX=1 CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-2}" "$0" "$@"
fi

export RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}"
export CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}"
TARGET=x86_64-unknown-linux-musl

if ! command -v rustup >/dev/null 2>&1 && [ ! -x "$CARGO_HOME/bin/rustup" ]; then
  echo "installing rustup into $CARGO_HOME (local toolchain, no sudo)..."
  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs \
    | sh -s -- -y --profile minimal --default-toolchain stable
fi
export PATH="$CARGO_HOME/bin:$PATH"

rustup toolchain install stable --profile minimal --target "$TARGET"
rustup target add "$TARGET" >/dev/null 2>&1 || true

# NixOS: point downloaded toolchain binaries at the Nix loader.
if command -v patchelf >/dev/null 2>&1 && [ -e /run/current-system/sw/bin/nixos-rebuild ]; then
  loader=$(ldd "$(command -v ls)" 2>/dev/null | awk '/ld-linux/{print $1; exit}')
  if [ -n "$loader" ]; then
    echo "patching toolchain interpreters -> $loader"
    find "$RUSTUP_HOME/toolchains" -type f -perm -u+x \
      -exec patchelf --set-interpreter "$loader" --force-rpath {} + 2>/dev/null || true
  fi
fi

# Host build scripts (proc-macros) compile for gnu with cc; the musl target
# itself links self-contained via rust-lld (no musl-gcc needed).
command -v cc >/dev/null 2>&1 || {
  echo "error: cc not found - install a C compiler first:" >&2
  echo "  Debian: sudo apt install build-essential" >&2
  echo "  NixOS:  nix shell nixpkgs#gcc nixpkgs#cargo --command ./build-static.sh" >&2
  exit 1
}

echo "building $TARGET (release)..."
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_RUSTFLAGS="-C link-self-contained=yes"
# Keep artifacts on local disk rather than in the checkout: cargo writes
# thousands of small files. Override if unwanted.
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$HOME/.cache/petri-target}"
cargo +stable build --release --locked --target "$TARGET"

# Atomic replace: `cp` directly can fail with "Text file busy" while an old
# ./petri is still running.
cp "$CARGO_TARGET_DIR/$TARGET/release/petri" ./petri.new
chmod +x ./petri.new
mv -f ./petri.new ./petri
echo "built ./petri (static musl):"
file ./petri || true
./petri --version
