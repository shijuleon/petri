# host.nix — host prerequisites for petri (Quickemu coding-agent VMs).
#
# Import into the host flake:
#   modules = [ ./configuration.nix ./petri-host.nix ];
#   petri.enable = true;
#   petri.user = "nixos";   # user that runs quickemu / petri
#   nixos-rebuild switch
#
# Per-VM state (bridges, nft sets, networkd units, WG peers) is owned by the
# `petri` CLI and re-rendered with `petri net apply`. This module only
# installs the primitives and permissions once, declaratively.
{ config, lib, pkgs, ... }:

let
  cfg = config.petri;
in
{
  options.petri = {
    enable = lib.mkEnableOption "petri host prerequisites (Quickemu agent VMs)";

    user = lib.mkOption {
      type = lib.types.str;
      default = "nixos";
      description = "User that runs quickemu/petri; added to the kvm group.";
    };
  };

  config = lib.mkIf cfg.enable {
    # --- tools the CLI shells out to (no custom daemons) ---
    environment.systemPackages = with pkgs; [
      quickemu # QEMU wrapper; boots the generated .conf files
      qemu # qemu-img overlays, qemu-bridge-helper
      virtiofsd # workspace share on Quickemu 5 (9p fallback on 4.x)
      wireguard-tools # wg/wg-quick for exposing guest services
      squid # path-based HTTP tier; CLI renders its config
      nftables # kernel firewall (inet family); the CLI renders the ruleset
      iproute2 # ip / bridge primitives
    ];

    # --- KVM backend for Quickemu on Linux ---
    boot.kernelModules = [ "kvm-intel" ]; # use "kvm-amd" on AMD hosts
    users.groups.kvm = { };
    users.users.${cfg.user}.extraGroups = [ "kvm" ];

    # QEMU's bridge helper creates the tap device Quickemu attaches to the
    # per-VM bridge. It needs CAP_NET_ADMIN; the setuid/caps wrapper is the
    # standard distribution mechanism (bridge.conf allow-list is CLI-owned).
    security.wrappers.qemu-bridge-helper = {
      source = "${lib.getBin pkgs.qemu}/libexec/qemu-bridge-helper";
      owner = "root";
      group = "root";
      permissions = "4755";
    };

    # --- routed networking: host acts as router between br-<vm> bridges ---
    boot.kernel.sysctl."net.ipv4.ip_forward" = 1;

    # networkd owns the per-VM bridges (DHCP server + static lease per VM,
    # written by `petri net apply`). NetworkManager must ignore br-*.
    systemd.network.enable = true;
    networking.networkmanager.unmanaged = [ "br-*" "wg-agent" ];

    # `petri net apply` writes /etc/qemu/bridge.conf lines (allow br-<vm>)
    # and loads /run/petri/petri.nft via `nft -f`. Nothing else to persist:
    # specs under ~/vms/<name>/petri.toml re-render on every boot via
    # `petri net apply` (add it to a systemd oneshot if desired).

    # --- path-based HTTP tier -------------------------------------------------
    # `petri net apply` installs /etc/squid/petri.conf and restarts this
    # unit (only when some VM has http_allow entries). Not wantedBy default:
    # hosts with no http_allow specs never start a proxy.
    networking.firewall.extraCommands = ''
      # Guest -> host proxy port (3128) on its bridge. The petri table's
      # input chain restricts this further per-VM; this only opens the door
      # in the stock NixOS firewall chain when it is enabled.
      ${pkgs.nftables}/bin/nft insert rule inet nixos-fw iifname "br-*" tcp dport 3128 accept 2>/dev/null || true
    '';

    systemd.services.petri-proxy = {
      description = "petri path-based HTTP proxy (squid)";
      after = [ "network.target" ];
      serviceConfig = {
        Type = "simple";
        Restart = "on-failure";
        ExecStartPre = pkgs.writeShellScript "petri-proxy-prep" ''
          install -d -m755 /run/petri /var/lib/squid/petri-ssl-db
          helper=$(find ${lib.getBin pkgs.squid} -name security_file_certgen -type f 2>/dev/null | head -n1)
          [ -n "$helper" ] || helper=/usr/lib/squid/security_file_certgen
          sed "s|__PETRI_SSLCRTD__|$helper|g" /etc/squid/petri.conf > /run/petri/squid.conf
        '';
        ExecStart = "${lib.getBin pkgs.squid}/bin/squid -f /run/petri/squid.conf -N";
      };
    };

    # VM storage convention.
    systemd.tmpfiles.rules = [
      "d /home/${cfg.user}/vms 0755 ${cfg.user} users -"
      "d /etc/squid 0755 root root -"
      # qemu-bridge-helper's allow-list lives here; the petri CLI appends
      # `allow br-<vm>` lines (root), so the directory must exist.
      "d /etc/qemu 0755 root root -"
      "d /etc/systemd/network 0755 root root -"
    ];
  };
}
