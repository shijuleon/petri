# Getting started

## Install on the host

### NixOS

Add petri's host module to your system flake and rebuild:

```nix
# module list in your flake:
./configuration.nix
./petri-host.nix          # copy from nix/host.nix in this repo

petri.enable = true;
petri.user = "your-user"; # the user that will run petri
```

The module installs the needed tools, enables KVM access for your user,
and turns on the system services petri uses. On AMD hosts, change
`kvm-intel` to `kvm-amd` in the module. Rebuild with
`sudo nixos-rebuild switch`.

### Debian

```bash
sudo apt install quickemu qemu-system-x86 virtiofsd nftables \
  wireguard-tools iproute2 openssh-client rsync
sudo systemctl enable --now systemd-networkd
```

If you use NetworkManager, mark `br-*` and `wg-agent` as unmanaged.
`petri doctor` will tell you if something is still missing.

On Debian, petri itself needs **no Nix**: everything at runtime uses the
apt-installed tools above. Nix is only needed to build the bundled NixOS
guest image (`base_image = "nixos"`). To avoid that, point a VM at any
existing base image (`qcow2` or `raw`):

```bash
petri new dev --image /path/to/base.qcow2
```

One base image can back many VMs: each VM gets its own thin overlay, and
`petri reset` discards only that overlay — the shared base is untouched.
The same works for a base you already downloaded (Debian cloud image,
another guest, etc.).

## First run

```bash
petri doctor                    # check host requirements
petri new reviewer --ram 8G --cores 4 --allow api.anthropic.com:443
petri up reviewer               # build the base image on first use, then boot
petri agent reviewer            # open opencode inside the VM (tmux)

# In the dashboard: Enter = agent session, s = plain ssh shell (both run
# inside the dashboard as tabs; Ctrl-] back to dashboard with tabs still
# connected, Ctrl-T new shell tab, Alt-1-9/Alt-[ ] switch, Ctrl-W close tab,
# t jumps back into a tab; tmux in the VM keeps the agent session alive),
# l = wrapped log panel, b/x/R/n as before.
```

Other ways to create a VM:

```bash
petri new --spec examples/reviewer.toml
petri new dev --agent claude --allow api.anthropic.com:443 --service 3000
```

Useful day-to-day commands:

```bash
petri                       # dashboard (TUI)
petri list                  # name, address, status
petri ssh reviewer          # plain shell in the VM
petri ssh reviewer -- ls    # run one command
petri cp push reviewer ./file /workspace/
petri cp pull reviewer /workspace/result.txt .
petri reset reviewer        # fresh disk, boots again
petri down reviewer         # stop the VM
petri agent reviewer --agent codex
```

## Opening the agent in another VM

If you already have a VM petri did not create, register it with the address
your host uses to reach it (for Quickemu's default ssh forward that is
`127.0.0.1` and the VM's ssh port):

```bash
petri import existing --ip 127.0.0.1 --ssh-port 22220 --user agent
petri list          # imported (ssh reachable)
petri ssh existing
```

petri can open its agent and copy files to/from an imported VM, but it will
not start, stop, reset or snapshot it.

To convert an existing Quickemu VM into a petri-managed one, stop it, copy
its qcow2 to a base-image path, and use a normal managed spec (see the
worked example in `examples/nixos.toml`, with the copying commands in its
comments).

## Notes and limits

- **Choosing an agent.** `--agent` / the `agent` field accepts `opencode`,
  `claude`, `codex`, `goose`, `aider`, `shell`, or any command available in
  the VM. The VM image includes the first five.
- **Secrets.** API keys belong in `/etc/agent.env` inside the VM, not in
  the spec or image.
- **Your workspace.** The host folder is mounted live at `/workspace`.
  Point it at a dedicated directory — the agent can modify anything there.
- **Changing a VM.** Edit `~/vms/<name>/petri.toml`, then run
  `petri net apply` so host networking is updated. Re-run it if a site's
  address changes and a VM suddenly can't reach it.
- **HTTPS and paths.** Per-path URL rules work for plain HTTP. HTTPS is
  checked per host unless full TLS inspection is enabled (requires trusting
  petri's CA inside the VM).
- **IPv4 only** for now.
- **A first boot on a new host** needs `petri doctor` to pass. A real VM
  boot is the final check that KVM and the bridge helper are working.
