//! Runtime: discover VMs and drive the stock tools they rely on
//! (Quickemu/QEMU, nft, wg, ssh).
//!
//! petri contains no hypervisor, firewall or VPN implementation. It
//! generates the small config files those tools already read, runs them,
//! and records state under `~/vms/<name>/` plus `~/.local/state/petri/`.

use crate::spec::*;
use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::net::ToSocketAddrs;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Clone)]
pub struct Ctx {
    pub root: PathBuf,
    pub dry: bool,
    /// TUI mode: never print to the terminal; capture subprocess output and
    /// surface failures through the returned error instead.
    pub quiet: bool,
    /// TUI worker thread progress messages (ignored by the CLI).
    pub notify: Option<std::sync::mpsc::Sender<String>>,
}

impl Ctx {
    pub fn state_dir(&self) -> PathBuf {
        let base = std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
                home.join(".local/state")
            });
        base.join("petri")
    }
    pub fn vm_dir(&self, name: &str) -> PathBuf { self.root.join(name) }

    /// Report progress to the TUI worker channel, if attached.
    pub fn note(&self, msg: impl Into<String>) {
        if let Some(tx) = &self.notify {
            let _ = tx.send(msg.into());
        }
    }
}

pub fn cmd_str(prog: &str, args: &[&str]) -> String {
    let mut s = prog.to_string();
    for a in args {
        if a.contains(|c: char| c.is_whitespace() || "\"'\\$`".contains(c)) {
            s.push_str(&format!(" '{}'", a.replace('\'', "'\\''")));
        } else {
            s.push_str(&format!(" {a}"));
        }
    }
    s
}

/// Run a command (optionally via sudo). In dry-run mode: print, don't run.
pub fn run(ctx: &Ctx, prog: &str, args: &[&str], sudo: bool) -> Res<()> {
    let shown = cmd_str(prog, args);
    if ctx.dry {
        if !ctx.quiet {
            println!("dry-run{}: {}", if sudo { " (sudo)" } else { "" }, shown);
        }
        return Ok(());
    }
    let mut cmd = if sudo {
        let mut c = Command::new("sudo");
        c.arg(prog).args(args);
        c
    } else {
        let mut c = Command::new(prog);
        c.args(args);
        c
    };
    if ctx.quiet {
        // Never let a subprocess scribble over the TUI or block on stdin.
        // Sudo credentials must have been primed (`sudo -S -v`) beforehand.
        let out = cmd.stdin(Stdio::null()).output()?;
        if !out.status.success() {
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let combined = format!("{stdout}{stderr}");
            let lines: Vec<&str> = combined.lines().collect();
            // Nix and friends print progress ("copying path ...") before the
            // real failure; surface from the first `error:` line, else the
            // tail so the first line the TUI shows is actually the problem.
            let start = lines
                .iter()
                .position(|l| {
                    let t = l.trim_start();
                    t.starts_with("error:") || t.starts_with("Error:") || t.starts_with("ERROR")
                })
                .unwrap_or_else(|| lines.len().saturating_sub(12));
            let relevant = lines[start..].join("\n").trim().to_string();
            return Err(if relevant.is_empty() {
                format!("command failed ({}): {shown}", out.status).into()
            } else if lines.iter().any(|l| l.trim_start().starts_with("error:") || l.trim_start().starts_with("ERROR")) {
                relevant.into()
            } else {
                format!("{}: {relevant}", out.status).into()
            });
        }
        return Ok(());
    }
    println!("+ {}", shown);
    let status = cmd.status()?;
    if !status.success() {
        return Err(format!("command failed ({status}): {shown}").into());
    }
    Ok(())
}

/// Run a long command (nix build) while streaming its output lines back as
/// `ctx.note("<label>: <line>")` so the TUI status keeps moving. The last
/// output lines are kept to build a useful error on failure.
pub fn run_streamed(ctx: &Ctx, prog: &str, args: &[&str], label: &str) -> Res<()> {
    let shown = cmd_str(prog, args);
    if ctx.dry {
        if !ctx.quiet {
            println!("dry-run: {shown}");
        }
        return Ok(());
    }
    let mut cmd = Command::new(prog);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn()?;
    let lines: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let mut readers = Vec::new();
    let pipes: [Option<Box<dyn Read + Send>>; 2] = [
        child.stdout.take().map(|r| Box::new(r) as Box<dyn Read + Send>),
        child.stderr.take().map(|r| Box::new(r) as Box<dyn Read + Send>),
    ];
    for pipe in pipes.into_iter().flatten() {
        let lines = Arc::clone(&lines);
        let tx = ctx.notify.clone();
        let label = label.to_string();
        readers.push(std::thread::spawn(move || {
            let reader = BufReader::new(pipe);
            for line in reader.lines().map_while(Result::ok) {
                let t = line.trim();
                if t.is_empty() {
                    continue;
                }
                if let Ok(mut buf) = lines.lock() {
                    if buf.len() >= 200 {
                        buf.remove(0);
                    }
                    buf.push(t.to_string());
                }
                if let Some(tx) = &tx {
                    // Short single-line progress note for the status bar.
                    let mut short: String = t.chars().take(78).collect();
                    if t.chars().count() > 78 {
                        short.push('…');
                    }
                    let _ = tx.send(format!("{label}: {short}"));
                }
            }
        }));
    }
    let status = child.wait()?;
    for r in readers {
        let _ = r.join();
    }
    if !status.success() {
        let all = lines.lock().map(|b| b.join("\n")).unwrap_or_default();
        let ls: Vec<&str> = all.lines().collect();
        let start = ls
            .iter()
            .position(|l| {
                let t = l.trim_start();
                t.starts_with("error:") || t.starts_with("Error:") || t.starts_with("ERROR")
            })
            .unwrap_or_else(|| ls.len().saturating_sub(12));
        let relevant = ls[start..].join("\n");
        return Err(if relevant.trim().is_empty() {
            format!("{prog} failed ({status}): {shown}").into()
        } else {
            relevant.into()
        });
    }
    Ok(())
}

pub fn run_out(prog: &str, args: &[&str]) -> Res<String> {
    let out = Command::new(prog).args(args).output()?;
    if !out.status.success() {
        return Err(format!("{} failed: {}", prog, String::from_utf8_lossy(&out.stderr).trim()).into());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

pub fn discover(ctx: &Ctx) -> Vec<(Spec, PathBuf)> {
    let mut v = Vec::new();
    if let Ok(rd) = fs::read_dir(&ctx.root) {
        for e in rd.flatten() {
            let p = e.path().join("petri.toml");
            if let Ok(text) = fs::read_to_string(&p) {
                if let Ok(spec) = toml::from_str::<Spec>(&text) {
                    v.push((spec, e.path()));
                }
            }
        }
    }
    v.sort_by(|a, b| a.0.name.cmp(&b.0.name));
    v
}

/// Defaults for a newly created VM. If any managed VM already uses an
/// existing shared base image (e.g. a converted Debian/base.qcow2 VM), new
/// VMs inherit that base plus its user/boot/agent/dns instead of building
/// the bundled NixOS guest image (and needing nix at all).
#[derive(Clone)]
pub struct VmDefaults {
    pub base_image: String,
    pub user: String,
    pub boot: String,
    pub dns: String,
    pub agent: String,
}

pub fn default_template(ctx: &Ctx) -> VmDefaults {
    let found = discover(ctx);
    // 1. A managed VM already points at an existing custom base image.
    // Prefer the shared file literally named `base.qcow2` (the clean shared
    // base) over per-VM preserved copies when both are registered.
    let mut fallback: Option<VmDefaults> = None;
    for (spec, _) in &found {
        if !spec.imported
            && spec.base_image != "nixos"
            && !spec.base_image.is_empty()
            && Path::new(&spec.base_image).is_file()
        {
            let d = VmDefaults {
                base_image: spec.base_image.clone(),
                user: spec.user.clone(),
                boot: spec.boot.clone(),
                dns: spec.dns.clone(),
                agent: spec.agent.clone(),
            };
            if Path::new(&spec.base_image)
                .file_name()
                .map(|f| f == "base.qcow2")
                .unwrap_or(false)
            {
                return d;
            }
            if fallback.is_none() {
                fallback = Some(d);
            }
        }
    }
    if let Some(d) = fallback {
        return d;
    }
    // 2. A VM directory contains base.qcow2 (e.g. a converted VM whose spec
    // still says nixos or is imported): reuse it too instead of rebuilding.
    for (spec, dir) in &found {
        let base = dir.join("base.qcow2");
        if base.is_file() {
            return VmDefaults {
                base_image: base.display().to_string(),
                user: if spec.imported { "nixos".into() } else { spec.user.clone() },
                boot: if spec.imported { "efi".into() } else { spec.boot.clone() },
                dns: spec.dns.clone(),
                agent: spec.agent.clone(),
            };
        }
    }
    // 3. No shared base anywhere: fall back to building the bundled image.
    VmDefaults {
        base_image: "nixos".into(),
        user: "agent".into(),
        boot: "efi".into(),
        dns: "8.8.8.8".into(),
        agent: "opencode".into(),
    }
}

pub fn load(ctx: &Ctx, name: &str) -> Res<(Spec, PathBuf)> {
    let dir = ctx.vm_dir(name);
    let text = fs::read_to_string(dir.join("petri.toml"))
        .map_err(|e| format!("no VM {name:?} under {} ({e}); try `petri new {name}`", dir.display()))?;
    let spec: Spec = toml::from_str(&text)?;
    spec.validate()?;
    Ok((spec, dir))
}

/// Quickemu writes `<vm>.pid` in the VM directory while QEMU runs.
pub fn is_running(dir: &Path, name: &str) -> Option<u32> {
    let pid_text = fs::read_to_string(dir.join(format!("{name}.pid"))).ok()?;
    let pid: u32 = pid_text.trim().parse().ok()?;
    if Path::new(&format!("/proc/{pid}")).exists() {
        Some(pid)
    } else {
        None
    }
}

pub fn wan_iface() -> String {
    run_out("ip", &["route", "show", "default"])
        .ok()
        .and_then(|s| {
            s.split_whitespace().find(|w| *w == "dev").and_then(|_| None::<String>)
                .or_else(|| {
                    let parts: Vec<&str> = s.split_whitespace().collect();
                    parts.windows(2).find(|w| w[0] == "dev").map(|w| w[1].to_string())
                })
        })
        .unwrap_or_else(|| "eth0".to_string())
}

pub fn resolve_hosts(specs: &[Spec], quiet: bool) -> HashMap<String, Vec<String>> {
    let mut map: HashMap<String, Vec<String>> = HashMap::new();
    for spec in specs {
        for a in &spec.allow {
            if map.contains_key(&a.host) { continue; }
            let mut ips: Vec<String> = Vec::new();
            if let Ok(addrs) = (a.host.as_str(), a.port).to_socket_addrs() {
                for addr in addrs {
                    let ip = addr.ip();
                    if ip.is_ipv4() {
                        let s = ip.to_string();
                        if !ips.contains(&s) { ips.push(s); }
                    }
                }
            }
            if ips.is_empty() && a.host.parse::<std::net::Ipv4Addr>().is_ok() {
                ips.push(a.host.clone());
            }
            if ips.is_empty() && !quiet {
                eprintln!("warning: could not resolve {} for nft set (refresh with `petri net apply`)", a.host);
            }
            map.insert(a.host.clone(), ips);
        }
    }
    map
}

/// Locate the guest flake exposing `packages.<system>.agent-image`.
pub fn find_flake() -> Res<PathBuf> {
    if let Ok(f) = std::env::var("PETRI_FLAKE") {
        return Ok(PathBuf::from(f));
    }
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("nix/guest"));
            candidates.push(dir.join("../nix/guest"));
        }
    }
    candidates.push(PathBuf::from("nix/guest"));
    for c in candidates {
        if c.join("flake.nix").exists() {
            return Ok(fs::canonicalize(&c).unwrap_or(c));
        }
    }
    Err("guest flake not found; set PETRI_FLAKE=/path/to/petri/nix/guest".into())
}

pub fn ensure_base_image(ctx: &Ctx, spec: &Spec) -> Res<PathBuf> {
    if spec.base_image != "nixos" {
        let p = PathBuf::from(&spec.base_image);
        if ctx.dry {
            if !ctx.quiet {
                println!("dry-run: use base image {}", p.display());
            }
            return Ok(p);
        }
        if !p.exists() {
            return Err(format!("base image {} does not exist", p.display()).into());
        }
        return Ok(p);
    }
    let images = ctx.state_dir().join("images");
    let base = images.join("nixos-agent.qcow2");
    if base.exists() && !ctx.dry {
        return Ok(base);
    }
    if !which("nix") {
        return Err("base_image = \"nixos\" needs nix to build the guest image. On Debian without nix, point base_image at an existing qcow2/raw image instead (petri new --image /path/base.qcow2, or set base_image in petri.toml).".into());
    }
    let flake = find_flake()?;
    let link = ctx.state_dir().join("image-result");
    ctx.note(format!("building guest base image (first run, may take minutes)…"));
    if !ctx.quiet {
        println!("building NixOS guest image from {} (first build only)…", flake.display());
    }
    run_streamed(ctx, "nix",
        &["--extra-experimental-features", "nix-command flakes", "build",
          &flake.join("#agent-image").display().to_string(),
          "--out-link", &link.display().to_string()], "nix")?;
    if ctx.dry {
        if !ctx.quiet {
            println!("dry-run: copy result/*.qcow2 -> {}", base.display());
        }
        return Ok(base);
    }
    ctx.note("installing base image into petri state…");
    fs::create_dir_all(&images)?;
    let mut found: Option<PathBuf> = None;
    for e in fs::read_dir(&link)? {
        let p = e?.path();
        if p.extension().map(|x| x == "qcow2").unwrap_or(false) {
            found = Some(p);
            break;
        }
    }
    let src = found.ok_or("built image contains no .qcow2 file")?;
    fs::copy(&src, &base)?;
    Ok(base)
}

/// Detect a base image's on-disk format so overlays can use raw or qcow2
/// bases (Debian cloud images are often raw). Defaults to qcow2 when the
/// file isn't readable yet (e.g. dry-run before the base is copied).
fn base_format(base: &Path) -> String {
    run_out("qemu-img", &["info", &base.display().to_string()])
        .ok()
        .and_then(|out| {
            out.lines()
                .find_map(|l| l.strip_prefix("file format:").map(|v| v.trim().to_string()))
        })
        .filter(|f| !f.is_empty())
        .unwrap_or_else(|| "qcow2".to_string())
}

/// Every VM gets its own thin overlay (`disk.qcow2`) backed by the base
/// image read-only. The base is never copied per VM, so many VMs can share
/// one existing base qcow2/raw image; deleting an overlay (reset) leaves
/// the base untouched.
fn recreate_overlay(ctx: &Ctx, spec: &Spec, dir: &Path, base: &Path) -> Res<()> {
    let disk = dir.join("disk.qcow2");
    if disk.exists() {
        run(ctx, "rm", &[&disk.display().to_string()], false)?;
    }
    ctx.note("creating disk overlay on base image…");
    let fmt = base_format(base);
    run(ctx, "qemu-img",
        &["create", "-f", "qcow2", "-b", &base.display().to_string(), "-F", &fmt,
          &disk.display().to_string(), &spec.disk], false)
}

pub fn new_vm(ctx: &Ctx, mut spec: Spec) -> Res<()> {
    ctx.note(format!("preparing {} (base: {})…", spec.name, spec.base_image));
    let specs: Vec<Spec> = discover(ctx).into_iter().map(|(s, _)| s).collect();
    if specs.iter().any(|s| s.name == spec.name) {
        return Err(format!("VM {} already exists", spec.name).into());
    }
    // Allocate the addressing index before validation: 0 means "next free".
    if spec.index == 0 {
        spec.index = next_free_index(&specs);
    }
    spec.validate()?;
    if specs.iter().any(|s| s.index == spec.index) {
        return Err(format!("index {} already used by another VM (subnet 10.99.{}.0/30)", spec.index, spec.index).into());
    }
    let dir = ctx.vm_dir(&spec.name);
    if spec.workspace.is_empty() {
        spec.workspace = dir.join("workspace").display().to_string();
    }
    let toml_text = toml::to_string(&spec)?;
    let conf = spec.quickemu_conf(&dir);
    let (nd_file, nd) = spec.networkd_network();
    let (dev_file, dev) = spec.networkd_netdev();

    if ctx.dry {
        if !ctx.quiet {
            println!("=== {}/petri.toml ===\n{}", dir.display(), toml_text);
            println!("=== {}/{}.conf ===\n{}", dir.display(), spec.name, conf);
            println!("=== /etc/systemd/network/{dev_file} ===\n{dev}");
            println!("=== /etc/systemd/network/{nd_file} ===\n{nd}");
        }
        let base = ensure_base_image(ctx, &spec)?;
        recreate_overlay(ctx, &spec, &dir, &base)?;
        if !ctx.quiet {
            println!("dry-run: mkdir -p {} {}", dir.display(), spec.workspace);
        }
        return Ok(());
    }

    // Materialise the VM directory + spec right away so the VM appears in
    // the list (as creating) while a base-image build or overlay runs.
    fs::create_dir_all(&dir)?;
    fs::create_dir_all(&spec.workspace)?;
    fs::write(dir.join("petri.toml"), toml_text)?;
    fs::write(dir.join(format!("{}.conf", spec.name)), conf)?;
    let build_result: Res<()> = (|| {
        let base = ensure_base_image(ctx, &spec)?;
        recreate_overlay(ctx, &spec, &dir, &base)?;
        ctx.note("applying network configuration…");
        net_apply(ctx, None)?;
        Ok(())
    })();
    if let Err(e) = build_result {
        // Failed creations leave no half-made VM entry behind.
        let _ = fs::remove_dir_all(&dir);
        return Err(e);
    }
    if !ctx.quiet {
        println!(
            "created {} ({}, {} cores) - boot with: petri up {}",
            spec.name, spec.ram, spec.cores, spec.name
        );
    }
    Ok(())
}

/// Write networkd units + bridge.conf entry + combined nft ruleset, then apply.
/// `only` restricts the nft render to one VM's spec plus the rest unchanged:
/// the combined file is always rendered from every discovered spec.
fn ensure_managed(spec: &Spec) -> Res<()> {
    if spec.imported {
        return Err(format!("VM {} is externally managed (imported); petri can ssh/agent/cp into it, but not boot, bridge, snapshot or reset it", spec.name).into());
    }
    Ok(())
}

/// Register an existing VM. Writes only the spec - no conf, disk, bridge or
/// firewall state (that VM is someone else's to manage).
pub fn import_vm(ctx: &Ctx, name: &str, ip: &str, ssh_port: Option<u16>, user: &str, agent: &str) -> Res<()> {
    let existing: Vec<Spec> = discover(ctx).into_iter().map(|(s, _)| s).collect();
    if existing.iter().any(|s| s.name == name) {
        return Err(format!("VM {name} already registered").into());
    }
    let dir = ctx.vm_dir(name);
    let spec = Spec {
        name: name.to_string(),
        index: next_free_index(&existing),
        ram: "-".to_string(),
        cores: 0,
        disk: "-".to_string(),
        user: user.to_string(),
        agent: agent.to_string(),
        workspace: dir.join("workspace").display().to_string(),
        base_image: String::new(),
        imported: true,
        external_ip: Some(ip.to_string()),
        ssh_port,
        allow: vec![],
        allow_all: false,
        services: vec![],
        http_allow: vec![],
        http_bump: false,
        dns: "8.8.8.8".into(),
        display: "none".into(),
        boot: "efi".into(),
    };
    spec.validate()?;
    let text = toml::to_string(&spec)?;
    if ctx.dry {
        println!("=== {}/petri.toml ===\n{}", dir.display(), text);
        return Ok(());
    }
    fs::create_dir_all(&dir)?;
    fs::write(dir.join("petri.toml"), text)?;
    println!("imported {name} ({user}@{ip}) - `petri ssh {name}` / `petri agent {name}` work; boot/reset stay with its owner");
    Ok(())
}

/// Imported VMs have no pidfile; probe their sshd port instead.
pub fn is_reachable(spec: &Spec) -> bool {
    use std::net::{TcpStream, ToSocketAddrs};
    let addr = format!("{}:{}", spec.guest_ip(), spec.ssh_port());
    match addr.to_socket_addrs() {
        Ok(mut it) => match it.next() {
            Some(a) => TcpStream::connect_timeout(&a, Duration::from_millis(400)).is_ok(),
            None => false,
        },
        Err(_) => false,
    }
}

pub fn net_apply(ctx: &Ctx, _only: Option<&str>) -> Res<()> {
    ctx.note("applying network rules…");
    let found = discover(ctx);
    // Imported VMs are externally networked; never render bridges/rules for them.
    let specs: Vec<Spec> = found.into_iter().map(|(s, _)| s).filter(|s| !s.imported).collect();
    if specs.is_empty() {
        if !ctx.quiet {
            println!("no petri-managed VMs (imported VMs need no network apply)");
        }
        return Ok(());
    }
    let resolved = resolve_hosts(&specs, ctx.quiet);
    let wan = wan_iface();
    let nft = render_nft(&specs, &resolved, &wan);
    let nft_path = ctx.state_dir().join("petri.nft");
    let netdir = ctx.state_dir().join("networkd");
    if ctx.dry {
        if !ctx.quiet {
            println!("=== {} ===\n{nft}", nft_path.display());
            if specs.iter().any(|s| s.proxy_active()) {
                println!("=== /etc/squid/petri.conf ===\n{}", render_proxy_conf(&specs));
            }
            for s in &specs {
                let (f, c) = s.networkd_network();
                println!("=== /etc/systemd/network/{f} ===\n{c}");
                let (f, c) = s.networkd_netdev();
                println!("=== /etc/systemd/network/{f} ===\n{c}");
                println!("bridge.conf += {}", bridge_conf_line(s));
            }
        }
        run(ctx, "sudo", &["nft", "-c", "-f", &nft_path.display().to_string()], false)?;
        return Ok(());
    }
    // Prerequisites that fail early with a fixable message, before touching
    // anything: systemd-networkd must be running to own the bridges.
    let networkd = Command::new("systemctl")
        .args(["is-active", "--quiet", "systemd-networkd"])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !networkd {
        return Err("systemd-networkd is not running on this host — petri needs it for the per-VM bridges and DHCP.\n\
                    NixOS: import nix/host.nix into your system flake, set petri.enable = true, and rebuild.\n\
                    Debian/other: sudo systemctl enable --now systemd-networkd (and make NetworkManager ignore br-*)."
            .into());
    }

    fs::create_dir_all(&nft_path.parent().unwrap())?;
    fs::create_dir_all(&netdir)?;
    fs::write(&nft_path, &nft)?;
    // Ask for sudo once; subsequent privileged commands use the cached credential.
    run(ctx, "sudo", &["-v"], false)?;
    run(ctx, "nft", &["-c", "-f", &nft_path.display().to_string()], true)?;
    for s in &specs {
        let (f, c) = s.networkd_network();
        let p = netdir.join(&f);
        fs::write(&p, c)?;
        run(ctx, "install", &["-m644", &p.display().to_string(), &format!("/etc/systemd/network/{f}")], true)?;
        let (f, c) = s.networkd_netdev();
        let p = netdir.join(&f);
        fs::write(&p, c)?;
        run(ctx, "install", &["-m644", &p.display().to_string(), &format!("/etc/systemd/network/{f}")], true)?;
        // qemu-bridge-helper serves only bridges named in its config.
        bridge_conf_ensure(ctx, s)?;
    }
    run(ctx, "nft", &["-f", &nft_path.display().to_string()], true)?;
    run(ctx, "networkctl", &["reload"], true)?;
    // Reload only re-reads files; nudge each bridge so a newly-written
    // .network/.netdev is actually applied even if the link already exists.
    for s in &specs {
        run(ctx, "networkctl", &["reconfigure", &s.bridge()], true)?;
    }

    // Path-based HTTP tier: install the Squid config and (re)start the
    // proxy unit (defined by nix/host.nix). Best-effort: a missing
    // unit means the host module was not applied - say so, don't fail nft.
    if specs.iter().any(|s| s.proxy_active()) {
        let proxy_path = ctx.state_dir().join("squid").join("petri.conf");
        if let Some(p) = proxy_path.parent() { fs::create_dir_all(p)?; }
        fs::write(&proxy_path, render_proxy_conf(&specs))?;
        run(ctx, "install", &["-m644", &proxy_path.display().to_string(), "/etc/squid/petri.conf"], true)?;
        match run(ctx, "systemctl", &["restart", "petri-proxy"], true) {
            Ok(()) => { if !ctx.quiet { println!("http proxy (squid :{PROXY_PORT}) restarted"); } }
            Err(e) => { if !ctx.quiet { eprintln!("warning: petri-proxy not restarted ({e}); import nix/host.nix and rebuild"); } }
        }
    }
    if !ctx.quiet {
        println!("network applied for {} VM(s) (wan: {wan})", specs.len());
    }
    Ok(())
}

fn bridge_conf_ensure(ctx: &Ctx, spec: &Spec) -> Res<()> {
    let line = bridge_conf_line(spec);
    let path = Path::new("/etc/qemu/bridge.conf");
    let existing = fs::read_to_string(path).unwrap_or_default();
    if existing.lines().any(|l| l.trim() == line) {
        return Ok(());
    }
    let mut content = existing;
    if !content.is_empty() && !content.ends_with('\n') { content.push('\n'); }
    content.push_str(&line);
    content.push('\n');
    let tmp = std::env::temp_dir().join("petri-bridge.conf");
    fs::write(&tmp, content)?;
    // On NixOS /etc/qemu doesn't exist by default; create it first.
    run(ctx, "install", &["-d", "-m755", "/etc/qemu"], true)?;
    run(ctx, "install", &["-m644", &tmp.display().to_string(), "/etc/qemu/bridge.conf"], true)?;
    Ok(())
}

/// Make sure a managed VM's generated Quickemu conf matches its spec and
/// that the disk overlay exists on top of base_image. This lets a hand-written
/// or imported-then-converted spec boot with `petri up` without `petri new`.
fn ensure_boot_artifacts(ctx: &Ctx, spec: &Spec, dir: &Path) -> Res<()> {
    if !dir.exists() {
        return Err(format!("VM directory {} does not exist", dir.display()).into());
    }
    let conf = dir.join(format!("{}.conf", spec.name));
    let conf_text = spec.quickemu_conf(dir);
    if fs::read_to_string(&conf).ok().as_deref() != Some(conf_text.as_str()) {
        if ctx.dry {
            if !ctx.quiet {
                println!("dry-run: render {}:\n{}", conf.display(), conf_text);
            }
        } else {
            fs::write(&conf, conf_text)?;
        }
    }
    let disk = dir.join("disk.qcow2");
    if !disk.exists() {
        let base = ensure_base_image(ctx, spec)?;
        if !base.exists() && !ctx.dry {
            return Err(format!("base image {} not found (copy the qcow2 there first)", base.display()).into());
        }
        recreate_overlay(ctx, spec, dir, &base)?;
    }
    Ok(())
}

pub fn up(ctx: &Ctx, name: &str) -> Res<()> {
    let (spec, dir) = load(ctx, name)?;
    ensure_managed(&spec)?;
    if is_running(&dir, name).is_some() {
        if !ctx.quiet {
            println!("{name} already running");
        }
        return Ok(());
    }
    ensure_boot_artifacts(ctx, &spec, &dir)?;
    net_apply(ctx, Some(name))?;
    ctx.note(format!("starting {name}…"));
    let conf = dir.join(format!("{name}.conf"));
    let log = dir.join(format!("{name}.log"));
    if ctx.dry {
        run(ctx, "setsid", &["quickemu", "--vm", &conf.display().to_string()], false)?;
        if !ctx.quiet {
            println!("dry-run: quickemu output -> {}", log.display());
        }
        return Ok(());
    }
    let stdout = fs::OpenOptions::new().create(true).append(true).open(&log)?;
    let stderr = fs::OpenOptions::new().create(true).append(true).open(&log)?;
    let child = Command::new("setsid")
        .args(["quickemu", "--vm", &conf.display().to_string()])
        .stdin(Stdio::null())
        .stdout(stdout)
        .stderr(stderr)
        .spawn()?;
    if !ctx.quiet {
        println!("{name} booting (quickemu pid {}, log {})", child.id(), log.display());
    }
    let _ = spec; // guest_ip is spec.guest_ip()
    Ok(())
}

pub fn down(ctx: &Ctx, name: &str) -> Res<()> {
    let (spec, dir) = load(ctx, name)?;
    ensure_managed(&spec)?;
    let conf = dir.join(format!("{name}.conf"));
    run(ctx, "quickemu", &["--vm", &conf.display().to_string(), "--kill"], false)?;
    Ok(())
}

pub fn snapshot(ctx: &Ctx, name: &str, op: &str, tag: Option<&str>) -> Res<()> {
    let (spec, dir) = load(ctx, name)?;
    ensure_managed(&spec)?;
    let conf = dir.join(format!("{name}.conf"));
    let mut args = vec!["--vm".to_string(), conf.display().to_string(), "--snapshot".to_string(), op.to_string()];
    if let Some(t) = tag { args.push(t.to_string()); }
    let refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    run(ctx, "quickemu", &refs, false)
}

/// Reset to the clean base: recreate the qcow2 overlay from the base image,
/// or fall back to Quickemu's `base` snapshot if no overlay base is recorded.
pub fn reset(ctx: &Ctx, name: &str) -> Res<()> {
    let (spec, dir) = load(ctx, name)?;
    ensure_managed(&spec)?;
    down(ctx, name)?;
    ctx.note(format!("resetting {name} to clean base…"));
    std::thread::sleep(Duration::from_millis(500));
    if spec.base_image != "nixos" || ctx.state_dir().join("images/nixos-agent.qcow2").exists() || ctx.dry {
        let base = ensure_base_image(ctx, &spec)?;
        recreate_overlay(ctx, &spec, &dir, &base)?;
    } else {
        snapshot(ctx, name, "apply", Some("base"))?;
    }
    if !ctx.quiet {
        println!("{name} reset to clean base");
    }
    up(ctx, name)
}

pub fn ssh_command(spec: &Spec, dir: &Path, tty: bool, remote: &str) -> Command {
    let mut c = Command::new("ssh");
    if tty { c.arg("-tt"); }
    let port = spec.ssh_port().to_string();
    if spec.ssh_port() != 22 { c.args(["-p", &port]); }
    c.args([
        "-o", "StrictHostKeyChecking=accept-new",
        "-o", &format!("UserKnownHostsFile={}", dir.join("known_hosts").display()),
        "-o", "ConnectTimeout=5",
        &format!("{}@{}", spec.user, spec.guest_ip()),
        remote,
    ]);
    c
}

/// Wait until the guest's sshd accepts SSH. Uses BatchMode (no prompts);
/// if the host is answering but rejects our key (Permission denied), stop
/// waiting at once - the following interactive ssh will prompt instead.
pub fn wait_ssh(spec: &Spec, dir: &Path, timeout_secs: u64) -> Res<()> {
    let deadline = std::time::Instant::now() + Duration::from_secs(timeout_secs);
    let port = spec.ssh_port().to_string();
    let mut args: Vec<String> = vec!["-o".into(), "BatchMode=yes".into(), "-o".into(), "ConnectTimeout=3".into()];
    if spec.ssh_port() != 22 { args.extend(["-p".into(), port]); }
    args.extend([
        "-o".into(), format!("UserKnownHostsFile={}", dir.join("known_hosts").display()),
        format!("{}@{}", spec.user, spec.guest_ip()), "true".into(),
    ]);
    let started = std::time::Instant::now();
    let mut announced = false;
    loop {
        let out = Command::new("ssh").args(&args).output()?;
        if out.status.success() { return Ok(()); }
        let err = String::from_utf8_lossy(&out.stderr);
        // Reachable but needs a password/key: don't spin, let ssh prompt.
        if err.contains("Permission denied") || err.contains("Too many authentication failures") {
            if !spec.imported {
                return Ok(());
            }
            eprintln!("note: ssh key not accepted by {}@{}:{} - ssh will prompt for a password (fix once with: ssh-copy-id -p {} {}@{})",
                spec.user, spec.guest_ip(), spec.ssh_port(), spec.ssh_port(), spec.user, spec.guest_ip());
            return Ok(());
        }
        if !announced {
            eprintln!("waiting for ssh on {}@{}:{} ...", spec.user, spec.guest_ip(), spec.ssh_port());
            announced = true;
        }
        // Managed VM whose QEMU process vanished: fail fast with the log path
        // instead of waiting out the whole timeout.
        if !spec.imported
            && started.elapsed() > Duration::from_secs(10)
            && is_running(dir, &spec.name).is_none()
        {
            return Err(format!(
                "VM {} is not running (QEMU exited) — see {}",
                spec.name,
                dir.join(format!("{}.log", spec.name)).display()
            )
            .into());
        }
        if std::time::Instant::now() > deadline {
            return Err(format!("timed out after {}s waiting for ssh on {} (last error: {})",
                started.elapsed().as_secs(), spec.guest_ip(), err.trim()).into());
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}

pub fn ssh_exec(ctx: &Ctx, name: &str, remote: &str, tty: bool, wait: bool) -> Res<()> {
    let (spec, dir) = load(ctx, name)?;
    if wait { wait_ssh(&spec, &dir, 180)?; }
    if ctx.dry {
        println!("dry-run: ssh {}@{} {:?}", spec.user, spec.guest_ip(), remote);
        return Ok(());
    }
    let mut cmd = ssh_command(&spec, &dir, tty, remote);
    let err = cmd.exec();
    Err(format!("exec ssh failed: {err}").into())
}

/// Write HTTP(S)_PROXY (+ bump CA env) into the guest's /etc/agent.env,
/// which the guest `agent-run@` unit and interactive shells read. Direct
/// egress to http-tier hosts is already suppressed by nft, so processes
/// that ignore the env simply fail closed for those hosts.
pub fn write_proxy_env(ctx: &Ctx, name: &str) -> Res<()> {
    let (spec, dir) = load(ctx, name)?;
    if !spec.proxy_active() {
        return Err(format!("VM {name} has no http_allow entries; nothing to configure").into());
    }
    let proxy = format!("http://{}:{}", spec.host_ip(), PROXY_PORT);
    let mut env = format!(
        "HTTP_PROXY={proxy}\nHTTPS_PROXY={proxy}\nhttp_proxy={proxy}\nhttps_proxy={proxy}\nNO_PROXY=localhost,{},{}\n",
        spec.host_ip(), spec.guest_ip()
    );
    if spec.http_bump {
        env.push_str("SSL_CERT_FILE=/etc/petri/ca.crt\nNODE_EXTRA_CA_CERTS=/etc/petri/ca.crt\n");
    }
    if ctx.dry {
        println!("dry-run: ssh {}@{} -> /etc/agent.env:\n{}", spec.user, spec.guest_ip(), env);
        return Ok(());
    }
    let remote = format!("sudo tee /etc/agent.env >/dev/null <<'PETRI_EOF'\n{env}PETRI_EOF");
    let mut cmd = ssh_command(&spec, &dir, false, &remote);
    let st = cmd.status()?;
    if !st.success() {
        return Err(format!("writing /etc/agent.env in {name} failed (is the VM up? try `petri up {name}`)").into());
    }
    println!("proxy env written to {name}:/etc/agent.env (restart the agent/agent-run unit to pick it up)");
    Ok(())
}

/// Wrap a shell script so it runs under POSIX sh regardless of the remote
/// user's login shell (fish chokes on some syntax), quoting for both that
/// shell and sh.
fn posix_remote(script: &str) -> String {
    let quoted = script.replace('\'', "'\\''");
    format!("sh -lc '{quoted}'")
}

/// Remote command for an interactive login shell: tmux session "shell" if
/// the guest has tmux, otherwise the user's plain login shell.
pub fn shell_remote() -> String {
    posix_remote("if command -v tmux >/dev/null 2>&1; then exec tmux new-session -A -s shell; else exec \"${SHELL:-/bin/sh}\" -l; fi")
}

/// Remote command for an agent session: tmux session "agent" in /workspace
/// if tmux exists, else run the agent directly in /workspace.
pub fn agent_remote(agent_cmd: &str, cwd: &str) -> String {
    let cwd_q = cwd.replace('\'', "'\\''");
    posix_remote(&format!(
        "if command -v tmux >/dev/null 2>&1; then exec tmux new-session -A -s agent -c '{cwd_q}' {agent_cmd}; else cd '{cwd_q}' 2>/dev/null || true; exec {agent_cmd}; fi"
    ))
}

/// Attach to the VM's coding agent: tmux session "agent" in /workspace
/// running the spec's agent (or the --agent override). Agent-neutral:
/// petri knows agent *names*, the guest image provides the binaries.
/// Copy/paste is the local terminal's job (OSC 52 via tmux); the guest
/// tmux config enables set-clipboard. No SPICE/proxy involved.
pub fn agent_exec(ctx: &Ctx, name: &str, override_agent: Option<&str>) -> Res<()> {
    let (spec, _dir) = load(ctx, name)?;
    let agent = override_agent.unwrap_or(&spec.agent);
    let cmd = agent_command(agent);
    let cwd = if spec.imported { &spec.workspace } else { "/workspace" };
    ssh_exec(ctx, name, &agent_remote(&cmd, cwd), true, true)
}

pub fn cp(ctx: &Ctx, name: &str, pull: bool, src: &str, dst: &str) -> Res<()> {
    let (spec, dir) = load(ctx, name)?;
    let target = format!("{}@{}:{}", spec.user, spec.guest_ip(), if pull { src } else { dst });
    let (from, to) = if pull { (target.clone(), dst.to_string()) } else { (src.to_string(), target) };
    let mut args: Vec<String> = vec![
        "-o".into(), "StrictHostKeyChecking=accept-new".into(),
        "-o".into(), format!("UserKnownHostsFile={}", dir.join("known_hosts").display()),
    ];
    if spec.ssh_port() != 22 { args.extend(["-P".into(), spec.ssh_port().to_string()]); }
    args.extend(["-r".into(), from, to]);
    if ctx.dry {
        println!("dry-run: scp {}", args.join(" "));
        return Ok(());
    }
    let st = Command::new("scp").args(&args).status()?;
    args.clear();
    if !st.success() { return Err("scp failed".into()); }
    Ok(())
}

/// WireGuard: one host interface `wg-agent`; each operator device is a peer
/// whose AllowedIPs are exactly the guest /32s it may reach (cryptokey
/// routing). Keys live under the state dir, mode 0600, never printed.
pub fn wg_peer(ctx: &Ctx, vm_name: &str, label: &str, apply: bool) -> Res<()> {
    let (spec, _dir) = load(ctx, vm_name)?;
    let wgdir = ctx.state_dir().join("wg");
    fs::create_dir_all(&wgdir)?;
    let priv_key = wgdir.join(format!("{label}.key"));
    let pub_key = wgdir.join(format!("{label}.pub"));
    if !priv_key.exists() && !ctx.dry {
        let out = run_out("wg", &["genkey"])?;
        fs::write(&priv_key, &out)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&priv_key, fs::Permissions::from_mode(0o600));
        }
        let mut child = Command::new("wg").args(["pubkey"])
            .stdin(Stdio::piped()).stdout(Stdio::piped()).spawn()?;
        use std::io::Write;
        child.stdin.take().unwrap().write_all(out.as_bytes())?;
        let o = child.wait_with_output()?;
        fs::write(&pub_key, String::from_utf8_lossy(&o.stdout).into_owned())?;
    }
    let pub_text = if pub_key.exists() { fs::read_to_string(&pub_key)?.trim().to_string() } else { "<generated-on-apply>".to_string() };
    let peer_ip = wg_peer_ip(ctx, label)?;
    let peer_conf = format!(
        "[Interface]\nPrivateKey = <from {label}.key on host>\nAddress = {peer_ip}/32\nDNS = {dns}\n\n\
         [Peer]\n# host wg-agent endpoint - fill in with `wg show wg-agent`\nPublicKey = <host-public-key>\n\
         Endpoint = <host>:51820\nAllowedIPs = {guest}/32\nPersistentKeepalive = 25\n",
        dns = spec.dns, guest = spec.guest_ip()
    );
    let host_conf = format!(
        "# /etc/wireguard/wg-agent.conf (rendered)\n[Interface]\nAddress = 10.253.0.1/24\nListenPort = 51820\nPrivateKey = <host key>\n\n\
         [Peer]\n# {label}\nPublicKey = {pub_text}\nAllowedIPs = {peer_ip}, {guest}/32\n",
        guest = spec.guest_ip()
    );
    println!("=== peer config for {label} (give this to the device) ===\n{peer_conf}");
    println!("=== host fragment ===\n{host_conf}");
    if apply {
        run(ctx, "wg-quick", &["up", "wg-agent"], true)?;
    } else {
        println!("not applied; re-run with --apply to install /etc/wireguard/wg-agent.conf and `wg-quick up wg-agent`");
    }
    Ok(())
}

fn wg_peer_ip(ctx: &Ctx, label: &str) -> Res<String> {
    let file = ctx.state_dir().join("wg-peers.tsv");
    let text = fs::read_to_string(&file).unwrap_or_default();
    for line in text.lines() {
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.len() == 2 && parts[0] == label {
            return Ok(parts[1].to_string());
        }
    }
    let used: Vec<&str> = text.lines().filter_map(|l| l.split('\t').nth(1)).collect();
    let mut n = 10;
    while used.contains(&format!("10.253.0.{n}").as_str()) { n += 1; }
    let ip = format!("10.253.0.{n}");
    if !ctx.dry {
        if let Some(p) = file.parent() { let _ = fs::create_dir_all(p); }
        let mut t = text;
        if !t.is_empty() && !t.ends_with('\n') { t.push('\n'); }
        t.push_str(&format!("{label}\t{ip}\n"));
        fs::write(&file, t)?;
    }
    Ok(ip)
}

pub fn doctor() -> Res<i32> {
    let mut missing = 0;
    let mut check = |label: &str, ok: bool, hint: &str| {
        println!("{} {label}{}", if ok { "✓" } else { "✗" }, if ok { String::new() } else { format!("  ({hint})") });
        if !ok { missing += 1; }
    };
    let optional = |label: &str, ok: bool, hint: &str| {
        if ok {
            println!("✓ {label}");
        } else {
            println!("• {label} — optional ({hint})");
        }
    };

    let apt = "Debian: sudo apt install quickemu qemu-system-x86 qemu-utils nftables wireguard-tools openssh-client iproute2";
    for bin in [
        "quickemu",
        "qemu-img",
        "qemu-system-x86_64",
        "nft",
        "wg",
        "ssh",
        "scp",
        "ip",
        "networkctl",
    ] {
        let ok = which(bin);
        check(bin, ok, if ok { "" } else { apt });
    }
    optional("virtiofsd", which("virtiofsd"), "only needed for Quickemu 5 / virtiofs guest images");
    optional("nix", which("nix"), "needed to build the NixOS guest image on this host");
    optional("/sys/kernel/btf/vmlinux", Path::new("/sys/kernel/btf/vmlinux").exists(), "only for the future eBPF phase");

    check("/dev/kvm", Path::new("/dev/kvm").exists(), "enable virtualization in firmware/BIOS (vmx/svm) and load kvm_intel/kvm_amd");
    let in_kvm = in_group("kvm");
    check("user in kvm group", in_kvm, "sudo usermod -aG kvm \"$USER\" (then log out and back in)");
    let networkd = Command::new("systemctl")
        .args(["is-active", "--quiet", "systemd-networkd"])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    check("systemd-networkd running", networkd,
        "Debian: sudo systemctl enable --now systemd-networkd; NixOS: import nix/host.nix and rebuild");
    let forward = fs::read_to_string("/proc/sys/net/ipv4/ip_forward").map(|s| s.trim() == "1").unwrap_or(false);
    check("IPv4 forwarding", forward,
        "echo 'net.ipv4.ip_forward=1' | sudo tee /etc/sysctl.d/90-petri.conf && sudo sysctl --system");

    match find_bridge_helper() {
        Some(path) => {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).map(|m| m.permissions().mode()).unwrap_or(0);
            let setuid = mode & 0o4000 != 0;
            check("qemu-bridge-helper (setuid)", setuid,
                &format!("sudo chmod u+s {} (Debian) or install nix/host.nix (NixOS)", path.display()));
        }
        None => check("qemu-bridge-helper", false,
            "Debian: sudo apt install qemu-system-common; NixOS: nix/host.nix installs the wrapper"),
    }

    println!("{}", if missing == 0 {
        "doctor: ready".to_string()
    } else {
        format!("doctor: {missing} item(s) missing — see hints above (Debian setup: docs/getting-started.md; NixOS: nix/host.nix)")
    });
    Ok(if missing == 0 { 0 } else { 1 })
}

fn which(prog: &str) -> bool {
    find_in_path(prog).is_some()
}

fn find_in_path(prog: &str) -> Option<PathBuf> {
    if let Ok(path) = std::env::var("PATH") {
        for dir in path.split(':') {
            let p = Path::new(dir).join(prog);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

fn find_bridge_helper() -> Option<PathBuf> {
    if let Some(p) = find_in_path("qemu-bridge-helper") {
        return Some(p);
    }
    // Debian/Ubuntu/Arch install it outside PATH.
    for p in [
        "/usr/lib/qemu/qemu-bridge-helper",
        "/usr/libexec/qemu-bridge-helper",
        "/usr/lib/x86_64-linux-gnu/qemu/qemu-bridge-helper",
        "/usr/lib/qemu/qemu-bridge-helper",
    ] {
        if Path::new(p).is_file() {
            return Some(PathBuf::from(p));
        }
    }
    None
}

/// True if the current process's supplementary groups include `name`.
fn in_group(name: &str) -> bool {
    Command::new("id")
        .args(["-nG"])
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).split_whitespace().any(|g| g == name))
        .unwrap_or(false)
}
