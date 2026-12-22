# petri — notes for coding agents and contributors

petri runs a coding agent inside a disposable virtual machine instead of on
the host. Each VM boots from a clean base image with a throwaway disk
overlay, reaches only the network destinations its spec allows, and shares
one host folder live at `/workspace` inside the guest.

## Principles

- **Thin control layer over stock tools.** petri contains no hypervisor,
  kernel, firewall, VPN, or filesystem implementation. It generates the
  small configuration files those tools already read (Quickemu/QEMU config,
  networkd units, an nftables ruleset, a Squid config, WireGuard peers),
  runs the tools, and records per-VM state. Every primitive underneath
  petri is stock, auditable, and usable without petri.
- **Disposable by default.** One reusable base image; each VM is an overlay
  with its own RAM/cores/disk. `petri reset` discards the overlay and boots
  fresh from the base.
- **Default-deny networking.** A VM can reach only the hosts/ports (and,
  optionally, HTTP method+path rules) listed in its spec. Everything else
  is blocked at the host firewall.
- **Agent-agnostic.** The `agent` field is a name (`opencode`, `claude`,
  `codex`, `goose`, `aider`, `shell`) or any command available in the guest.
  petri only needs to know how to launch it in tmux; it never speaks the
  agent's protocol.
- **Plain language in user-facing text.** Describe outcomes ("starting…",
  "session ended"), not internals (bridges, subnets, nft sets), in the TUI
  and CLI messages. Technical state belongs in specs, configs, and logs.

## Layout

- `src/main.rs` — clap CLI: `new`, `import`, `list`, `up`, `down`, `reset`,
  `snapshot`, `ssh`, `agent`, `env`, `cp`, `net`, `wg`, `image`, `doctor`,
  and `ui` (the no-subcommand default on a terminal).
- `src/spec.rs` — the `Spec` type (one `petri.toml` per VM) and every
  renderer that turns a spec into host artifacts: Quickemu config, networkd
  units, nftables rules, Squid config. Unit tests live here.
- `src/vm.rs` — runtime operations: discovery (`~/vms/<name>/petri.toml`,
  override with `--vm-root`), state under `~/.local/state/petri/`, and the
  verbs above. Subprocess output is captured in TUI mode (`Ctx.quiet`, with
  progress on `Ctx.notify`) so nothing prints over the dashboard.
- `src/tui.rs` — the ratatui dashboard. Long actions (create/boot/reset)
  run on a worker thread with a spinner; sudo authentication happens in a
  modal inside the TUI (`sudo -S -v`), never by blocking on a host prompt.
- `src/term.rs` — embedded SSH sessions, one PTY `Session` per dashboard
  tab (`openpty` + `setsid` + `TIOCSCTTY`, a reader thread feeding a vt100
  parser). `term::draw` renders the tab bar as its first row.
- `nix/host.nix` — NixOS host module: installs the tools and permissions
  once, declaratively. Per-VM bridges/rules/peers are owned by the CLI and
  re-rendered by `petri net apply`.
- `nix/guest/` — the single NixOS guest image definition (its own flake and
  nixpkgs pin). The root `flake.nix` re-exports it; do not fork the image
  definition in a second place.
- `docs/getting-started.md` — host setup and day-to-day usage.
- `examples/` — worked `petri.toml` specs.

## Dashboard and session keys

Dashboard: `j/k` move, `Enter`/`a` agent, `s` shell, `t` next tab, `T` new
shell tab for the selected VM, `b` boot, `x` stop, `R` reset, `B` snapshot,
`n` new VM, `l` logs, `r` refresh, `q` quit.

SSH tabs stay connected in the background while detached or while another
tab is in front. Inside a session, petri intercepts these chords before
forwarding keys to the guest: `Ctrl-]` back to the dashboard (tabs stay
alive), `Ctrl-T`/`Alt-T` new shell tab for the active tab's VM, `Alt-A` new
agent tab, `Ctrl-W`/`Alt-W` close tab, `Alt-1..9` jump,
`Alt-[`/`Alt-]` and `Ctrl-PgUp`/`Ctrl-PgDn` switch.

Gotcha: crossterm reports the legacy `Ctrl-]` byte (0x1d) as
`Char('5')` + CONTROL (bytes 0x1c–0x1f map to `'4'..'7'`). Accept both
spellings for detach; this is already handled in `src/tui.rs`.

## Building and verifying

```bash
nix develop          # or have cargo/rustc installed
cargo test           # unit tests (spec rendering, addressing, config)
cargo build
./run.sh             # installed petri → ./petri → target/release → nix/cargo
./build-static.sh    # portable static-musl ./petri (the binary is gitignored)
petri doctor         # host prerequisite check
```

- Always run `cargo test` after changing `src/spec.rs` renderers.
- `petri --dry-run …` renders specs/commands without touching the system;
  prefer it when checking network or config changes.
- A real VM boot needs KVM and the host prerequisites from
  `docs/getting-started.md`; that boot is the final check on a new host.

## Safety rules to preserve

- The workspace is a **live** host mount at guest `/workspace`: the agent
  can change anything in it. Keep requiring a dedicated folder, and keep
  the warning in the README/docs.
- API keys and other secrets belong in `/etc/agent.env` **inside the
  guest**, never in a spec, the image, or the repo.
- Imported VMs (`petri import`) are never booted, stopped, reset,
  snapshotted, or network-applied by petri: ssh/agent/cp only.
- Changing a spec requires `petri net apply` to take host-network effect.
- IPv4 only for now; guest addressing is deterministic per VM index
  (`10.99.<index>.0/30`, see `src/spec.rs`).

## Conventions

- Keep the dependency list minimal; reach for a stock host tool (ssh, nft,
  wg, tmux in the guest) before adding a crate or a daemon.
- Errors bubble up as `Res<T>`; the TUI surfaces the first line in the
  status bar and the full text in the log pane.
- In TUI mode nothing may print to the terminal: run subprocesses captured
  and report through the status line / worker progress channel.
- Do not commit build artifacts: the `./petri` binary, `./petri.new`,
  `target/`, and flake `result` links are gitignored.
