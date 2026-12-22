mod spec;
mod term;
mod tui;
mod vm;

use clap::{Parser, Subcommand};
use spec::{Allow, Res, Spec};
use std::path::PathBuf;
use vm::Ctx;

#[derive(Parser)]
#[command(name = "petri", version, about = "Disposable, network-restricted VMs for coding agents — a thin control layer over Quickemu/QEMU, nftables, WireGuard and SSH.")]
struct Cli {
    /// VM root directory (default ~/vms)
    #[arg(long, global = true)]
    vm_root: Option<PathBuf>,
    /// Print generated files/commands without changing the system
    #[arg(long, global = true)]
    dry_run: bool,
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Create a VM from a spec (NixOS base image overlay by default)
    New {
        /// VM name (optional when --spec names it)
        #[arg(required_unless_present = "spec")]
        name: Option<String>,
        /// Load the full spec from a TOML file (e.g. examples/reviewer.toml);
        /// flags below are ignored when set
        #[arg(long)]
        spec: Option<PathBuf>,
        #[arg(long, default_value = "8G")] ram: String,
        #[arg(long, default_value_t = 4)] cores: u16,
        #[arg(long, default_value = "40G")] disk: String,
        /// Egress allow entry host:port (repeatable)
        #[arg(long = "allow")] allow: Vec<String>,
        /// Allow all outbound IPv4 from this VM (ignore allowlist)
        #[arg(long)] allow_all: bool,
        /// Guest service port reachable from host/WG (repeatable)
        #[arg(long = "service")] services: Vec<String>,
        /// Path-based HTTP rule METHOD:host:/path (repeatable), e.g. POST:api.anthropic.com:/v1/messages
        #[arg(long = "http-allow")] http_allow: Vec<String>,
        /// Terminate TLS at the HTTP proxy so HTTPS paths are inspectable (needs guest CA trust)
        #[arg(long = "http-bump")] http_bump: bool,
        /// Base qcow2/raw path, or "nixos" for the built NixOS guest image.
        /// Default: an existing shared base if one is registered, else nixos.
        #[arg(long)] image: Option<String>,
        /// SSH user in the guest (default: from the shared base, else agent)
        #[arg(long)] user: Option<String>,
        /// Host workspace dir shared at guest /workspace
        #[arg(long)] workspace: Option<PathBuf>,
        #[arg(long, default_value = "none")] display: String,
        /// Firmware: efi (petri guest image) or legacy (BIOS-installed disks)
        #[arg(long)] boot: Option<String>,
        #[arg(long, default_value = "8.8.8.8")] dns: String,
        /// Default coding agent for `petri agent`: opencode|claude|codex|goose|aider|shell|<command>
        #[arg(long, default_value = "opencode")] agent: String,
    },
    /// Register an existing VM (no conf/disk/bridge created; ssh/agent/cp only)
    Import {
        name: String,
        /// Reachable IP/hostname of the existing VM (e.g. 127.0.0.1 with --ssh-port 22220)
        #[arg(long)] ip: String,
        /// SSH port (Quickemu slirp hostfwd port, e.g. 22220)
        #[arg(long)] ssh_port: Option<u16>,
        #[arg(long, default_value = "agent")] user: String,
        #[arg(long, default_value = "opencode")] agent: String,
    },
    /// List VMs and status
    List,
    /// Boot a VM (applies network first)
    Up { name: String },
    /// Kill a VM
    Down { name: String },
    /// Reset to clean base (fresh overlay / base snapshot) and boot
    Reset { name: String },
    /// Quickemu snapshot passthrough: create|apply|delete|info [tag]
    Snapshot { name: String, op: String, tag: Option<String> },
    /// SSH into the VM (optionally run a remote command)
    Ssh {
        name: String,
        #[arg(last = true)] command: Vec<String>,
        #[arg(long)] wait: bool,
    },
    /// Attach to the VM's coding agent in the guest (tmux session "agent",
    /// /workspace). Agent defaults to the spec's `agent` field; override
    /// with --agent opencode|claude|codex|goose|aider|shell|<command>.
    Agent {
        name: String,
        #[arg(long)] agent: Option<String>,
    },
    /// Write HTTP proxy env (/etc/agent.env) into a VM using http_allow rules
    Env { name: String },
    /// Copy files with scp: petri cp push|pull <vm> <src> <dst>
    Cp { direction: String, name: String, src: String, dst: String },
    /// Render/apply nftables + networkd for all VMs
    Net {
        #[command(subcommand)] sub: NetCmd,
    },
    /// WireGuard peer for a VM: petri wg peer <vm> [--label laptop] [--apply]
    Wg {
        #[command(subcommand)] sub: WgCmd,
    },
    /// Build the NixOS guest qcow2 (cached under the state dir)
    Image {
        #[command(subcommand)] sub: ImageCmd,
    },
    /// Check host prerequisites
    Doctor,
    /// Interactive TUI (default when run in a terminal with no subcommand)
    Ui,
}

#[derive(Subcommand)]
enum NetCmd { Apply, Show }
#[derive(Subcommand)]
enum WgCmd {
    Peer {
        name: String,
        #[arg(long, default_value = "laptop")] label: String,
        #[arg(long)] apply: bool,
    },
}
#[derive(Subcommand)]
enum ImageCmd { Build }

fn parse_http_allow(s: &str) -> Res<spec::HttpAllow> {
    let mut it = s.splitn(3, ':');
    let method = it.next().ok_or("http-allow needs METHOD:host:/path")?;
    let host = it.next().ok_or("http-allow needs METHOD:host:/path")?;
    let path = it.next().ok_or("http-allow needs METHOD:host:/path")?;
    if method.is_empty() || host.is_empty() || !path.starts_with('/') {
        return Err(format!("http-allow must be METHOD:host:/path, got {s:?}").into());
    }
    Ok(spec::HttpAllow { method: method.to_ascii_uppercase(), host: host.to_string(), path: path.to_string() })
}

fn parse_allow(s: &str) -> Res<Allow> {
    let (host, port) = s.rsplit_once(':').ok_or_else(|| format!("allow must be host:port, got {s:?}"))?;
    Ok(Allow { host: host.to_string(), port: port.parse()?, proto: "tcp".into() })
}

fn main() -> Res<()> {
    let cli = Cli::parse();
    let root = cli.vm_root.unwrap_or_else(|| {
        let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
        home.join("vms")
    });
    let ctx = Ctx { root, dry: cli.dry_run, quiet: false, notify: None };

    match cli.cmd {
        None => {
            // No subcommand: TUI in a terminal, plain list otherwise.
            if std::io::IsTerminal::is_terminal(&std::io::stdout()) {
                tui::run(&ctx)
            } else {
                list(&ctx)
            }
        }
        Some(Cmd::Ui) => tui::run(&ctx),
        Some(Cmd::Doctor) => std::process::exit(vm::doctor()?),
        Some(Cmd::List) => list(&ctx),
        Some(Cmd::Import { name, ip, ssh_port, user, agent }) => vm::import_vm(&ctx, &name, &ip, ssh_port, &user, &agent),
        Some(Cmd::New { name, spec, ram, cores, disk, allow, allow_all, services, http_allow, http_bump, image, user, workspace, display, boot, dns, agent }) => {
            if let Some(spec_path) = spec {
                let text = std::fs::read_to_string(&spec_path)
                    .map_err(|e| format!("cannot read spec {}: {e}", spec_path.display()))?;
                let file_spec: Spec = toml::from_str(&text)
                    .map_err(|e| format!("invalid spec {}: {e}", spec_path.display()))?;
                if let Some(n) = &name {
                    if *n != file_spec.name {
                        return Err(format!("name {n:?} does not match spec name {:?} in {}", file_spec.name, spec_path.display()).into());
                    }
                }
                return vm::new_vm(&ctx, file_spec);
            }
            let name = name.expect("clap ensures name or --spec");
            let vm_dir = ctx.vm_dir(&name);
            let mut allow_v: Vec<Allow> = allow.iter().map(|a| parse_allow(a)).collect::<Res<Vec<_>>>()?;
            if allow_v.is_empty() { allow_v = tui::default_allows(); }
            let services_v = services.iter().map(|s| {
                let port: u16 = s.parse().map_err(|_| format!("service must be a port number, got {s:?}"))?;
                Ok(spec::Service { port, proto: "tcp".into(), wg: true })
            }).collect::<Res<Vec<_>>>()?;
            let http_v: Vec<spec::HttpAllow> = http_allow.iter().map(|a| parse_http_allow(a)).collect::<Res<Vec<_>>>()?;
            let d = vm::default_template(&ctx);
            let spec = Spec {
                name, index: 0, ram, cores, disk,
                user: user.unwrap_or(d.user),
                agent,
                workspace: workspace.unwrap_or_else(|| vm_dir.join("workspace")).display().to_string(),
                base_image: image.unwrap_or(d.base_image),
                imported: false, external_ip: None, ssh_port: None,
                allow: allow_v, allow_all, services: services_v,
                http_allow: http_v, http_bump, dns, display,
                boot: boot.unwrap_or(d.boot),
            };
            vm::new_vm(&ctx, spec)
        }
        Some(Cmd::Up { name }) => vm::up(&ctx, &name),
        Some(Cmd::Down { name }) => vm::down(&ctx, &name),
        Some(Cmd::Reset { name }) => vm::reset(&ctx, &name),
        Some(Cmd::Snapshot { name, op, tag }) => vm::snapshot(&ctx, &name, &op, tag.as_deref()),
        Some(Cmd::Ssh { name, command, wait }) => {
            let (spec, dir) = vm::load(&ctx, &name)?;
            if command.is_empty() {
                vm::ssh_exec(&ctx, &name, &vm::shell_remote(), true, wait)
            } else {
                let _ = (&spec, &dir);
                vm::ssh_exec(&ctx, &name, &command.join(" "), false, wait)
            }
        }
        Some(Cmd::Agent { name, agent }) => vm::agent_exec(&ctx, &name, agent.as_deref()),
        Some(Cmd::Env { name }) => vm::write_proxy_env(&ctx, &name),
        Some(Cmd::Cp { direction, name, src, dst }) => match direction.as_str() {
            "push" => vm::cp(&ctx, &name, false, &src, &dst),
            "pull" => vm::cp(&ctx, &name, true, &src, &dst),
            other => Err(format!("cp direction must be push|pull, got {other}").into()),
        },
        Some(Cmd::Net { sub }) => match sub {
            NetCmd::Apply => vm::net_apply(&ctx, None),
            NetCmd::Show => {
                let mut dry = ctx.clone();
                dry.dry = true;
                vm::net_apply(&dry, None)
            }
        },
        Some(Cmd::Wg { sub }) => match sub {
            WgCmd::Peer { name, label, apply } => vm::wg_peer(&ctx, &name, &label, apply),
        },
        Some(Cmd::Image { sub }) => match sub {
            ImageCmd::Build => {
                let probe = Spec {
                    name: "image".into(), index: 2, ram: "8G".into(), cores: 4, disk: "40G".into(),
                    user: "agent".into(), agent: "opencode".into(), workspace: "/tmp".into(), base_image: "nixos".into(), imported: false, external_ip: None, ssh_port: None,
                    allow: vec![], allow_all: false, services: vec![], http_allow: vec![], http_bump: false, dns: "8.8.8.8".into(), display: "none".into(), boot: "efi".into(),
                };
                let p = vm::ensure_base_image(&ctx, &probe)?;
                println!("base image: {}", p.display());
                Ok(())
            }
        },
    }
}

fn list(ctx: &Ctx) -> Res<()> {
    let found = vm::discover(ctx);
    if found.is_empty() {
        println!("no VMs under {} - create one with `petri new <name>`", ctx.root.display());
        return Ok(());
    }
    println!("{:<14} {:<12} {:<6} {:<7} {}", "NAME", "GUEST IP", "CORES", "RAM", "STATUS");
    for (spec, dir) in &found {
        let status = if spec.imported {
            if vm::is_reachable(spec) {
                "imported (ssh reachable)".to_string()
            } else {
                "imported (unreachable)".to_string()
            }
        } else {
            match vm::is_running(dir, &spec.name) {
                Some(pid) => format!("running (pid {pid})"),
                None => "stopped".to_string(),
            }
        };
        println!("{:<14} {:<12} {:<6} {:<7} {}", spec.name, spec.guest_ip(), spec.cores, spec.ram, status);
    }
    Ok(())
}
