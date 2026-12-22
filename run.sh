#!/usr/bin/env bash
# Launcher — run petri from this checkout, with no installation step.
#   ./run.sh            # TUI (no subcommand = TUI on a terminal)
#   ./run.sh list       # any CLI verb
#   ./run.sh --dry-run new reviewer
set -euo pipefail
cd "$(dirname "$0")"

if command -v petri >/dev/null 2>&1; then
  exec petri "$@"
fi

# Reuse an already-built binary in this checkout: no downloads, no rebuild.
# Probe first: a binary built under Nix links the Nix-store glibc loader and
# cannot execute on Debian (and vice versa) - skip it instead of dying cryptically.
for bin in ./petri ./target/release/petri; do
  if [ -x "$bin" ] && "$bin" --version >/dev/null 2>&1; then
    exec "$bin" "$@"
  fi
done

# Prefer the flake (works on a NixOS host with flakes enabled, no cargo needed).
if command -v nix >/dev/null 2>&1; then
  exec nix --extra-experimental-features 'nix-command flakes' run .#petri -- "$@"
fi

exec cargo run --release -- "$@"
