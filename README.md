# petri

**Let the agent wreck the VM, not your machine.**

petri runs coding agents in disposable VMs: a fresh disk on every reset,
network locked to the sites you allow, your project live at `/workspace`.

```bash
petri new reviewer --ram 8G --cores 4 --service 3000
petri up reviewer
petri agent reviewer
petri reset reviewer   # clean slate, whenever
petri                  # dashboard — tabs, logs, the lot
```

Open the dashboard and poke around. Same goes for `--help`.

## Setup

- **NixOS:** import `nix/host.nix`, set `petri.enable = true`, rebuild.
- **Elsewhere:** install the packages in `docs/getting-started.md`.

```bash
./run.sh                     # dashboard, no install needed
./build-static.sh            # portable static binary, if you prefer
petri doctor                 # everything in place?
```

> Point `/workspace` at a dedicated folder — it's live-mounted, and the
> agent can change anything in it.

petri is a thin control layer over stock Linux tools — no custom
hypervisor, kernel, firewall, or VPN. Every primitive underneath is
auditable, and usable without petri.

Docs: [`docs/getting-started.md`](docs/getting-started.md) ·
[`AGENTS.md`](AGENTS.md)
