//! Per-VM spec (`petri.toml`) and renderers.
//!
//! One spec renders to every artefact the host needs, so the CLI/TUI,
//! Quickemu, nftables, networkd and WireGuard never drift apart:
//!   * `<name>.conf`               - Quickemu VM config
//!   * `/etc/systemd/network/…`    - per-VM bridge (.netdev) + DHCP server (.network)
//!   * `petri.nft`               - combined nftables ruleset for all VMs
//!   * WireGuard peer AllowedIPs   - cryptokey routing per guest /32
//!
//! Addressing: VM index `n` (2..=253) gets subnet `10.99.<n>.0/30` on its
//! own bridge `br-<name>`, host `.1`, guest `.2`. A /30 per VM means each
//! bridge has exactly two endpoints (host + one guest): guest-to-guest
//! traffic cannot exist at L2, and every rule keys on the stable bridge
//! name instead of QEMU's dynamically named tap device.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::error::Error;
use std::path::Path;

pub type Res<T> = Result<T, Box<dyn Error>>;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Allow {
    /// Hostname (resolved to IPs at `net apply` time) or literal IP.
    pub host: String,
    pub port: u16,
    #[serde(default = "tcp")]
    pub proto: String,
}

/// Path-based HTTP allowlist entry, enforced by the host Squid tier
/// (nftables is L3/L4 only and cannot see URL paths).
/// Plaintext HTTP: method+host+path enforced. HTTPS without bump: CONNECT
/// (host) only; with `http_bump`: full method+host+path after TLS termination.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HttpAllow {
    #[serde(default = "get_only")]
    pub method: String,
    pub host: String,
    #[serde(default)]
    pub path: String,
}

fn get_only() -> String { "GET".to_string() }

/// Squid listener port on the host bridge IP. Guest->host proxy traffic is
/// the ONLY guest->host TCP allowed when a spec uses http_allow entries.
pub const PROXY_PORT: u16 = 3128;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Service {
    /// Guest TCP/UDP port reachable from the host and (if `wg`) WireGuard peers.
    pub port: u16,
    #[serde(default = "tcp")]
    pub proto: String,
    #[serde(default = "tru_e")]
    pub wg: bool,
}

fn tcp() -> String { "tcp".to_string() }
fn tru_e() -> bool { true }
fn agent_user() -> String { "agent".to_string() }
fn default_agent() -> String { "opencode".to_string() }

/// Resolve an agent name to the command run in the guest. Unknown values
/// pass through verbatim (bare binary name or a full command line), so new
/// agents need no petri release - just install the binary in the guest.
pub fn agent_command(name: &str) -> String {
    match name.to_ascii_lowercase().as_str() {
        "claude" | "claude-code" => "claude".to_string(),
        "shell" => "bash".to_string(),
        other => other.to_string(),
    }
}
fn one_dns() -> String { "8.8.8.8".to_string() }
fn ram_default() -> String { "8G".to_string() }
fn cores_default() -> u16 { 4 }
fn disk_default() -> String { "40G".to_string() }
fn display_default() -> String { "none".to_string() }
fn boot_default() -> String { "efi".to_string() }
fn base_default() -> String { "nixos".to_string() }

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Spec {
    pub name: String,
    /// Allocation index 2..=253 -> 10.99.<index>.0/30, MAC …:AB:<index>:02.
    /// 0 (or omitted in a spec file) = allocate next free at `new` time.
    #[serde(default)]
    pub index: u32,
    #[serde(default = "ram_default")]
    pub ram: String,
    #[serde(default = "cores_default")]
    pub cores: u16,
    #[serde(default = "disk_default")]
    pub disk: String,
    #[serde(default = "agent_user")]
    pub user: String,
    /// Coding agent `petri agent` runs in the guest by default:
    /// opencode | claude | codex | goose | aider | shell | <command>.
    /// Override per invocation with `petri agent <vm> --agent <name>`.
    #[serde(default = "default_agent")]
    pub agent: String,
    /// Host directory shared into the guest at /workspace (virtiofs/9p).
    /// Empty = "~/vms/<name>/workspace", filled in by `new`.
    #[serde(default)]
    pub workspace: String,
    /// Base qcow2 to overlay (`disk.qcow2` is a qemu-img overlay on it),
    /// or a literal path to an existing disk image. Reset = recreate overlay.
    #[serde(default = "base_default")]
    pub base_image: String,
    /// Externally managed VM (registered via `petri import`): petri can
    /// ssh/agent/cp into it, but never boots, bridges, snapshots or resets it.
    #[serde(default)]
    pub imported: bool,
    /// Reachable IP for imported VMs; overrides the subnet-derived guest IP.
    #[serde(default)]
    pub external_ip: Option<String>,
    /// SSH port for imported VMs (e.g. Quickemu slirp hostfwd 22220 -> 22).
    #[serde(default)]
    pub ssh_port: Option<u16>,
    /// Egress allowlist: DNS + these host:port pairs only, everything else drops.
    #[serde(default)]
    pub allow: Vec<Allow>,
    /// Escape hatch: let this VM reach any outbound IPv4 destination
    /// (anti-spoof still enforced). Ignored allow/http lists stay harmless.
    #[serde(default)]
    pub allow_all: bool,
    /// Services bound in the guest, reachable routed (no DNAT/proxy).
    #[serde(default)]
    pub services: Vec<Service>,
    /// Path-based HTTP tier. Non-empty => host Squid proxy is the only route
    /// to these hosts (direct nft allow for the same hosts is suppressed).
    #[serde(default)]
    pub http_allow: Vec<HttpAllow>,
    /// Terminate TLS at Squid so HTTPS paths are inspectable. Requires a CA
    /// on the proxy + the CA trusted inside the guest (nix/guest/ca.crt at image
    /// build). Without it, HTTPS is CONNECT/host-level only - never path-level.
    #[serde(default)]
    pub http_bump: bool,
    /// Pinned resolver handed to the guest by DHCP; nft allows :53 only there.
    #[serde(default = "one_dns")]
    pub dns: String,
    #[serde(default = "display_default")]
    pub display: String,
    /// Firmware mode: "efi" (petri guest image, UEFI) or "legacy" (BIOS —
    /// use for disks installed without an EFI boot entry; otherwise Quickemu
    /// fails to boot the disk and drops to PXE).
    #[serde(default = "boot_default")]
    pub boot: String,
}

impl Spec {
    pub fn validate(&self) -> Res<()> {
        if self.name.is_empty() || self.name.len() > 12 {
            return Err(format!("name must be 1-12 chars (bridge br-<name> <= 15): {:?}", self.name).into());
        }
        if !self.name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
            return Err(format!("name may only contain [a-zA-Z0-9-]: {:?}", self.name).into());
        }
        if !(2..=253).contains(&self.index) {
            return Err(format!("index {} out of range 2..=253", self.index).into());
        }
        if self.cores == 0 && !self.imported {
            return Err("cores must be >= 1".into());
        }
        if !matches!(self.boot.as_str(), "efi" | "legacy") {
            return Err(format!("boot must be \"efi\" or \"legacy\", got {:?}", self.boot).into());
        }
        if self.imported && self.external_ip.is_none() {
            return Err("imported VMs need external_ip".into());
        }
        Ok(())
    }

    pub fn ssh_port(&self) -> u16 { self.ssh_port.unwrap_or(22) }
    pub fn bridge(&self) -> String { format!("br-{}", self.name) }
    pub fn host_ip(&self) -> String { format!("10.99.{}.1", self.index) }
    pub fn guest_ip(&self) -> String {
        if let Some(ip) = &self.external_ip {
            return ip.clone();
        }
        format!("10.99.{}.2", self.index)
    }
    pub fn mac(&self) -> String { format!("52:54:00:AB:{:02X}:02", self.index) }
    pub fn set_name(&self) -> String { self.name.replace('-', "_") }

    pub fn quickemu_conf(&self, vm_dir: &Path) -> String {
        let dir = vm_dir.display();
        format!(
            "# {name}.conf - generated by petri from petri.toml. Do not edit by hand;\n# change the spec with `petri new` specs and re-render (`petri net apply`).\n\
             guest_os=\"linux\"\n\
             disk_img=\"{dir}/disk.qcow2\"\n\
             ram=\"{ram}\"\n\
             cpu_cores=\"{cores}\"\n\
             display=\"{display}\"\n\
             boot=\"{boot}\"\n\
             preallocation=\"metadata\"\n\
             network=\"{bridge}\"\n\
             macaddr=\"{mac}\"\n\
             public_dir=\"{workspace}\"\n\
             tpm=\"off\"\n\
             secureboot=\"off\"\n",
            name = self.name,
            dir = dir,
            ram = self.ram,
            cores = self.cores,
            display = self.display,
            boot = self.boot,
            bridge = self.bridge(),
            mac = self.mac(),
            workspace = self.workspace,
        )
    }

    /// systemd .netdev unit creating the per-VM bridge.
    pub fn networkd_netdev(&self) -> (String, String) {
        let file = format!("petri-{}.netdev", self.name);
        let content = format!(
            "[NetDev]\nName={}\nKind=bridge\n",
            self.bridge()
        );
        (file, content)
    }

    /// systemd .network unit: host address + DHCP server handing the guest
    /// exactly one address. The /30 subnet leaves only .2 usable, and
    /// PoolOffset=2/PoolSize=1 pins the pool to it. Kept to old, widely
    /// supported systemd-networkd keys (no [DHCPServerStaticLease], no
    /// PersistLeases) so Debian stable's networkd accepts the file too.
    pub fn networkd_network(&self) -> (String, String) {
        let file = format!("petri-{}.network", self.name);
        let content = format!(
            "[Match]\nName={bridge}\n\n\
             [Network]\nAddress={host}/30\nDHCPServer=yes\nLinkLocalAddressing=no\n\n\
             [DHCPServer]\nPoolOffset=2\nPoolSize=1\nDefaultLeaseTimeSec=12h\nEmitDNS=yes\nDNS={dns}\n",
            bridge = self.bridge(),
            host = self.host_ip(),
            dns = self.dns,
        );
        (file, content)
    }

    pub fn proxy_active(&self) -> bool { !self.http_allow.is_empty() }

    /// Hosts routed via the HTTP proxy tier (direct nft egress suppressed for these).
    pub fn http_hosts(&self) -> Vec<String> {
        let mut v: Vec<String> = self.http_allow.iter().map(|h| h.host.clone()).collect();
        v.sort();
        v.dedup();
        v
    }

    /// Guest ports reachable from WireGuard peers (SSH if any service asks, plus wg services).
    pub fn wg_ports(&self) -> Vec<u16> {
        let mut v: Vec<u16> = self.services.iter().filter(|s| s.wg && s.proto == "tcp").map(|s| s.port).collect();
        if !v.contains(&22) {
            v.push(22);
        }
        v.sort_unstable();
        v
    }
}

/// Render the combined nftables file for every VM. Applied atomically with
/// `nft -f`; re-running replaces the whole `inet petri` table only.
pub fn render_nft(specs: &[Spec], resolved: &HashMap<String, Vec<String>>, wan: &str) -> String {
    let mut out = String::new();
    out.push_str("# Rendered by petri. Default-deny forward: established/related,\n");
    out.push_str("# pinned DNS, per-VM allowlist sets, WireGuard -> guest service ports.\n");
    out.push_str("# Kernel routing/NAT only - no userspace proxy, no DNAT/port-forwards.\n\n");
    // Atomically replace the table on every `nft -f`: without deleting it
    // first, nft appends rules to the existing chains (duplicates multiply
    // on each net apply). add table ensures delete succeeds on first run.
    out.push_str("add table inet petri\n");
    out.push_str("delete table inet petri\n\n");
    out.push_str("table inet petri {\n");

    for spec in specs {
        let set = format!("allow4_{}", spec.set_name());
        // Hosts in the HTTP tier must NOT also be directly routable, or the
        // path ACLs could be bypassed with a plain TCP connection.
        let http_hosts = spec.http_hosts();
        let direct: Vec<&Allow> = spec.allow.iter().filter(|a| !http_hosts.contains(&a.host)).collect();
        let ips: Vec<String> = direct.iter()
            .flat_map(|a| resolved.get(&a.host).cloned().unwrap_or_default())
            .collect::<Vec<_>>();
        out.push_str(&format!("    set {} {{\n        type ipv4_addr\n        flags interval\n", set));
        if !ips.is_empty() {
            out.push_str(&format!("        elements = {{ {} }}\n", ips.join(", ")));
        }
        out.push_str("    }\n");
        let ports: Vec<String> = direct.iter().map(|a| a.port.to_string()).collect();
        out.push_str(&format!("    set allowports_{} {{\n        type inet_service\n", spec.set_name()));
        if !ports.is_empty() {
            out.push_str(&format!("        elements = {{ {} }}\n", ports.join(", ")));
        }
        out.push_str("    }\n");
    }

    if specs.iter().any(|s| s.proxy_active()) {
        // Guest -> host: only DHCP (networkd) and the HTTP proxy port.
        // Base policy stays accept so this table never owns host policy;
        // the host firewall's own input chain still applies on top.
        out.push_str("\n    chain input {\n        type filter hook input priority 0; policy accept;\n");
        out.push_str("        ct state established,related accept\n");
        for spec in specs.iter().filter(|s| s.proxy_active()) {
            out.push_str(&format!(
                "        # {name}: guest->host restricted to proxy :{port}\n        \
                 iifname \"{br}\" ip saddr != {guest} drop\n        \
                 iifname \"{br}\" udp dport 67 accept\n        \
                 iifname \"{br}\" ip saddr {guest} ip daddr {host} tcp dport {port} accept\n        \
                 iifname \"{br}\" ip saddr {guest} ip daddr {host} tcp dport != {port} drop\n",
                name = spec.name, br = spec.bridge(), guest = spec.guest_ip(), host = spec.host_ip(), port = PROXY_PORT
            ));
        }
        out.push_str("    }\n");
    }

    out.push_str("\n    chain forward {\n        type filter hook forward priority 0; policy drop;\n");
    out.push_str("        ct state established,related accept\n\n");
    for spec in specs {
        let br = spec.bridge();
        let guest = spec.guest_ip();
        let wg_ports: Vec<String> = spec.wg_ports().iter().map(|p| p.to_string()).collect();
        // WireGuard peer subnet -> guest service ports (routed, AllowedIPs-authenticated).
        out.push_str(&format!(
            "        # {name}: wireguard -> guest services\n        \
             iifname \"wg-agent\" oifname \"{br}\" ip daddr {guest} tcp dport {{ {ports} }} accept\n",
            name = spec.name, ports = wg_ports.join(", ")
        ));
        // Host -> guest always needs the control door + declared services.
        let host_ports: Vec<String> = {
            let mut v = vec![22u16];
            for s in &spec.services { if s.proto == "tcp" && !v.contains(&s.port) { v.push(s.port); } }
            v.iter().map(|p| p.to_string()).collect()
        };
        out.push_str(&format!(
            "        # {name}: host -> guest (ssh + services)\n        \
             oifname \"{br}\" ip daddr {guest} tcp dport {{ {ports} }} accept\n",
            name = spec.name, ports = host_ports.join(", ")
        ));
        // Anti-spoof: this bridge must only ever emit the assigned guest IP.
        out.push_str(&format!(
            "        # {name}: anti-spoof, DNS, egress allowlist\n        \
             iifname \"{br}\" ip saddr != {guest} drop\n",
            name = spec.name, br = br, guest = guest
        ));
        if spec.allow_all {
            out.push_str(&format!(
                "        # {name}: allow_all - unrestricted outbound IPv4\n        \
                 iifname \"{br}\" ip saddr {guest} accept\n",
                name = spec.name, br = br, guest = guest
            ));
        } else {
            out.push_str(&format!(
                "        iifname \"{br}\" ip saddr {guest} udp dport 53 ip daddr {dns} accept\n        \
                 iifname \"{br}\" ip saddr {guest} tcp dport 53 ip daddr {dns} accept\n        \
                 iifname \"{br}\" ip saddr {guest} tcp dport @allowports_{set} ip daddr @allow4_{set} accept\n",
                br = br, guest = guest, set = spec.set_name(), dns = spec.dns
            ));
        }
    }
    out.push_str("        log prefix \"petri-denied: \" level warn drop\n    }\n");

    out.push_str("\n    chain postrouting {\n        type nat hook postrouting priority 100; policy accept;\n");
    out.push_str(&format!(
        "        oifname \"{wan}\" iifname \"br-*\" masquerade\n    }}\n}}\n"
    ));
    out
}

fn regex_escape_path(p: &str) -> String {
    let mut out = String::new();
    for c in p.chars() {
        match c {
            'A'..='Z' | 'a'..='z' | '0'..='9' | '/' | '-' | '_' => out.push(c),
            _ => { out.push('\\'); out.push(c); }
        }
    }
    if out.is_empty() { "/".to_string() } else { out }
}

/// Render the host Squid config for every spec with `http_allow` entries.
/// Two-phase as Squid requires: CONNECT is authorized by domain only (it has
/// no path), then plaintext (or bumped) requests are authorized by
/// method+host+path. HTTPS without bump is therefore host-level only.
pub fn render_proxy_conf(specs: &[Spec]) -> String {
    let active: Vec<&Spec> = specs.iter().filter(|s| s.proxy_active()).collect();
    let any_bump = active.iter().any(|s| s.http_bump);
    let mut out = String::new();
    out.push_str("# Rendered by petri - path-based HTTP tier. Direct nft egress to\n");
    out.push_str("# these hosts is suppressed; this proxy is the only route.\n");
    out.push_str("# HTTPS: CONNECT (host) always; path only with http_bump=true.\n\n");
    if any_bump {
        out.push_str(&format!(
            "http_port {PROXY_PORT} ssl-bump generate-host-certificates=on dynamic_cert_mem_cache_size=20MB tls-cert=/etc/squid/petri-ca.crt tls-key=/etc/squid/petri-ca.key\n\
             sslcrtd_program __PETRI_SSLCRTD__ -s /var/lib/squid/petri-ssl-db -M 20MB\n\n"
        ));
    } else {
        out.push_str(&format!("http_port {PROXY_PORT}\n\n"));
    }
    out.push_str("acl SSL_ports port 443\nacl Safe_ports port 80\nacl Safe_ports port 443\nacl CONNECT method CONNECT\n\n");
    for (i, spec) in active.iter().enumerate() {
        let s = spec.set_name();
        out.push_str(&format!("acl vm{}_src src {}\n", i, spec.guest_ip()));
        for (j, h) in spec.http_allow.iter().enumerate() {
            out.push_str(&format!("acl vm{}_{}_host dstdomain {}\n", i, j, h.host));
            out.push_str(&format!("acl vm{}_{}_method method {}\n", i, j, h.method.to_ascii_uppercase()));
            out.push_str(&format!("acl vm{}_{}_path urlpath_regex -i ^{}\n", i, j, regex_escape_path(&h.path)));
        }
        let _ = s;
    }
    if any_bump {
        out.push_str("\nacl step1 at_step SslBump1\nssl_bump peek step1 all\n");
        for (i, spec) in active.iter().enumerate() {
            if !spec.http_bump { continue; }
            for j in 0..spec.http_allow.len() {
                out.push_str(&format!("ssl_bump bump vm{}_{}_host\n", i, j));
            }
        }
        out.push_str("ssl_bump splice all\n");
    }
    out.push_str("\nhttp_access deny !Safe_ports\nhttp_access deny CONNECT !SSL_ports\n");
    for (i, spec) in active.iter().enumerate() {
        for j in 0..spec.http_allow.len() {
            out.push_str(&format!("http_access allow CONNECT vm{}_src vm{}_{}_host\n", i, i, j));
        }
        for j in 0..spec.http_allow.len() {
            out.push_str(&format!("http_access allow vm{}_src vm{}_{}_method vm{}_{}_host vm{}_{}_path\n", i, i, j, i, j, i, j));
        }
    }
    out.push_str("http_access deny all\ncache deny all\naccess_log none\nforwarded_for delete\nvisible_hostname petri-proxy\n");
    out
}

/// qemu-bridge-helper only serves bridges listed in its config. One line per bridge.
pub fn bridge_conf_line(spec: &Spec) -> String { format!("allow {}", spec.bridge()) }

pub fn next_free_index(specs: &[Spec]) -> u32 {
    (2..=253).find(|n| !specs.iter().any(|s| s.index == *n)).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn sample() -> Spec {
        Spec {
            name: "reviewer".into(),
            index: 7,
            ram: "8G".into(), cores: 4, disk: "40G".into(),
            user: "agent".into(),
            agent: "opencode".into(),
            workspace: "/home/user/vms/reviewer/workspace".into(),
            base_image: "nixos".into(),
            imported: false,
            external_ip: None,
            ssh_port: None,
            allow: vec![Allow { host: "api.anthropic.com".into(), port: 443, proto: "tcp".into() }],
            allow_all: false,
            services: vec![Service { port: 3000, proto: "tcp".into(), wg: true }],
            http_allow: vec![],
            http_bump: false,
            dns: "8.8.8.8".into(),
            display: "none".into(),
            boot: "efi".into(),
        }
    }

    #[test]
    fn addressing_is_deterministic() {
        let s = sample();
        assert_eq!(format!("10.99.{}.0/30", s.index), "10.99.7.0/30");
        assert_eq!(s.guest_ip(), "10.99.7.2");
        assert_eq!(s.host_ip(), "10.99.7.1");
        assert_eq!(s.mac(), "52:54:00:AB:07:02");
        assert_eq!(s.bridge(), "br-reviewer");
    }

    #[test]
    fn conf_uses_bridge_not_hostfwd() {
        let s = sample();
        let c = s.quickemu_conf(&PathBuf::from("/home/user/vms/reviewer"));
        assert!(c.contains("network=\"br-reviewer\""), "{c}");
        assert!(c.contains("public_dir=\"/home/user/vms/reviewer/workspace\""), "{c}");
        assert!(!c.contains("ssh_port"), "no slirp hostfwd: traffic is routed");
        assert!(!c.contains("port_forwards"), "no DNAT port forwards");
    }

    #[test]
    fn networkd_reserves_guest_by_mac() {
        let s = sample();
        let (_f, n) = s.networkd_network();
        assert!(n.contains("PoolOffset=2"), "{n}");
        assert!(n.contains("PoolSize=1"), "{n}");
        assert!(n.contains("Address=10.99.7.1/30"), "{n}");
        assert!(n.contains("DHCPServer=yes"), "{n}");
        assert!(!n.contains("DHCPServerStaticLease"), "keep keys portable: {n}");
    }

    #[test]
    fn nft_is_default_deny_with_antispf() {
        let s = sample();
        let mut resolved = HashMap::new();
        resolved.insert("api.anthropic.com".to_string(), vec!["160.79.104.10".to_string()]);
        let nft = render_nft(&[s], &resolved, "enp0s7");
        assert!(nft.contains("policy drop"), "{nft}");
        assert!(nft.contains("add table inet petri\ndelete table inet petri"), "atomic replace: {nft}");
        assert!(nft.contains("ct state established,related accept"), "return traffic needs conntrack: {nft}");
        assert!(nft.contains("ip saddr != 10.99.7.2 drop"), "{nft}");
        assert!(nft.contains("160.79.104.10"), "{nft}");
        assert!(nft.contains("masquerade"), "{nft}");
        assert!(nft.contains("wg-agent"), "{nft}");
    }

    #[test]
    fn spec_file_minimal_parses() {
        let s: Spec = toml::from_str("name = \"fromfile\"\n").expect("minimal spec parses");
        assert_eq!(s.name, "fromfile");
        assert_eq!(s.index, 0); // allocated at `new` time
        assert!(s.workspace.is_empty()); // filled as ~/vms/<name>/workspace
        assert_eq!(s.ram, "8G");
    }

    #[test]
    fn http_tier_suppresses_direct_and_renders_proxy() {
        let mut s = sample();
        s.http_allow = vec![HttpAllow { method: "POST".into(), host: "api.anthropic.com".into(), path: "/v1/messages".into() }];
        let mut resolved = HashMap::new();
        resolved.insert("api.anthropic.com".to_string(), vec!["160.79.104.10".to_string()]);
        let nft = render_nft(std::slice::from_ref(&s), &resolved, "enp0s7");
        assert!(!nft.contains("160.79.104.10"), "direct route to http-tier host must be suppressed: {nft}");
        assert!(nft.contains("tcp dport 3128 accept"), "{nft}");
        assert!(nft.contains("chain input"), "{nft}");
        let proxy = render_proxy_conf(std::slice::from_ref(&s));
        assert!(proxy.contains("urlpath_regex -i ^/v1/messages"), "{proxy}");
        assert!(proxy.contains("method POST"), "{proxy}");
        assert!(proxy.contains("dstdomain api.anthropic.com"), "{proxy}");
        assert!(proxy.contains("http_access deny all"), "{proxy}");
        assert!(proxy.contains("access_log none"), "URLs must not be logged by default: {proxy}");
        // CONNECT (host-only) must be authorized before path rules exist.
        let connect_pos = proxy.find("http_access allow CONNECT").unwrap();
        let path_pos = proxy.find("urlpath_regex").unwrap();
        assert!(path_pos < connect_pos, "path ACLs defined before CONNECT rule: {proxy}");
    }

    #[test]
    fn imported_vm_uses_external_ip() {
        let s: Spec = toml::from_str(
            "name = \"nixos\"\nindex = 2\nuser = \"nixos\"\nimported = true\nexternal_ip = \"127.0.0.1\"\nssh_port = 22220\ncores = 0\n",
        )
        .expect("imported spec parses");
        assert_eq!(s.guest_ip(), "127.0.0.1");
        assert_eq!(s.ssh_port(), 22220);
        s.validate().expect("imported spec validates");
    }

    #[test]
    fn allow_all_accepts_guest_egress() {
        let mut s = sample();
        s.allow_all = true;
        let nft = render_nft(&[s], &HashMap::new(), "enp0s7");
        assert!(nft.contains("allow_all - unrestricted outbound IPv4"), "{nft}");
        assert!(nft.contains("iifname \"br-reviewer\" ip saddr 10.99.7.2 accept"), "{nft}");
        assert!(nft.contains("ip saddr != 10.99.7.2 drop"), "anti-spoof stays: {nft}");
    }

    #[test]
    fn bad_names_rejected() {
        let mut s = sample();
        s.name = "waytoolongname1".into();
        assert!(s.validate().is_err());
        s.name = "bad name".into();
        assert!(s.validate().is_err());
    }
}
