# petri-guest.nix - generic NixOS guest for petri VMs.
#
# One image serves every VM: addressing comes from the host (per-VM bridge
# DHCP server + static lease by MAC), the workspace from Quickemu's
# public_dir share, and secrets are never baked in. The operator's public
# key is read from ./authorized_keys at image-build time (public key only;
# absent file = keyless image, rebuild to inject).
{ config, lib, pkgs, modulesPath, ... }:

let
  keyFile = ./authorized_keys;
  hasKey = builtins.pathExists keyFile
    && (lib.removePrefix "\n" (builtins.readFile keyFile)) != "";
  # Optional squid-bump CA: drop the proxy CA cert
  # at nix/guest/ca.crt before `petri image build` to trust bumped TLS.
  caFile = ./ca.crt;
  hasCa = builtins.pathExists caFile
    && (lib.removePrefix "\n" (builtins.readFile caFile)) != "";
in
{
  imports = [ (modulesPath + "/profiles/qemu-guest.nix") ];

  # The agent toolchain includes unfree packages (claude-code); allow them
  # in this disposable guest image.
  nixpkgs.config.allowUnfree = true;

  networking.hostName = "petri";
  networking.useDHCP = true; # address/DNS handed out by host networkd DHCPServer

  time.timeZone = lib.mkDefault "UTC";
  i18n.defaultLocale = lib.mkDefault "en_US.UTF-8";
  console.keyMap = "us";

  # --- control door: key-only ssh for the unprivileged agent user ---
  services.openssh = {
    enable = true;
    settings = {
      PasswordAuthentication = false;
      KbdInteractiveAuthentication = false;
      PermitRootLogin = "no";
      AllowUsers = [ "agent" ];
    };
  };

  users.users.agent = {
    isNormalUser = true;
    extraGroups = [ "wheel" ];
    openssh.authorizedKeys.keys = lib.optional hasKey (builtins.readFile keyFile);
  };
  security.sudo.wheelNeedsPassword = false; # convenience inside a disposable VM

  security.pki.certificates = lib.optional hasCa (builtins.readFile caFile);

  # --- coding-agent toolchain (installed in the image; nix store is the image) ---
  environment.systemPackages = with pkgs; [
    # Coding agents available to `petri agent --agent <name>` (neutral names;
    # each is a stock nixpkgs binary, petri contains no agent code).
    opencode
    claude-code # binary: claude
    codex
    goose
    aider-chat # binary: aider
    git
    tmux
    curl
    jq
    ripgrep
    fd
    htop
    util-linux # nsenter/mount helpers for debugging
  ];

  # Terminal copy/paste over ssh: tmux forwards clipboard via OSC 52.
  environment.etc."tmux.conf".text = ''
    set -g set-clipboard on
    set -g mouse on
    set -g allow-passthrough on
  '';

  # --- workspace share: Quickemu public_dir (virtiofs on Q5, 9p on Q4) ---
  # The mount tag is derived from the host username (Public-<user>), so read
  # it from sysfs instead of baking a per-host name into a generic image.
  systemd.services.petri-workspace = {
    description = "Mount host workspace share at /workspace";
    wantedBy = [ "multi-user.target" ];
    after = [ "local-fs.target" ];
    before = [ "sshd.service" ];
    serviceConfig = {
      Type = "oneshot";
      RemainAfterExit = true;
    };
    script = ''
      mkdir -p /workspace
      tag=""
      for d in /sys/bus/virtio/devices/*; do
        if [ -f "$d/tag" ]; then tag="$(cat "$d/tag")"; break; fi
      done
      if [ -n "$tag" ]; then
        mount -t virtiofs "$tag" /workspace \
          || mount -t 9p -o trans=virtio,version=9p2000.L,msize=104857600 "$tag" /workspace \
          || echo "petri-workspace: no share mounted (tag=$tag)"
      fi
      chown agent:users /workspace || true
    '';
  };

  # GUI clipboard/drag-drop parity when display="spice" (headless ssh does not need it).
  services.spice-vdagentd.enable = true;
  services.qemuGuest.enable = true;

  # --- defence in depth inside the guest (host nft remains authoritative) ---
  # DNS may be queried anywhere from here; the host forward chain pins the
  # destination resolver IP, so this cannot widen egress.
  networking.nftables = {
    enable = true;
    ruleset = ''
      table inet agent_guest {
        chain input {
          type filter hook input priority 0; policy drop;
          iif "lo" accept
          ct state established,related accept
          tcp dport 22 accept
          iif "lo" log prefix "guest-input: " drop
        }
        chain output {
          type filter hook output priority 0; policy drop;
          oif "lo" accept
          ct state established,related accept
          udp dport 53 accept
          tcp dport 53 accept
          log prefix "guest-egress-denied: " drop
        }
      }
    '';
  };
  networking.firewall.enable = false; # nftables table above is the guest policy

  # Agent dispatch: petri knows names, the image provides binaries.
  # Unknown names fall through as a bare command (e.g. a custom agent the
  # user dropped into /usr/local/bin), defaulting to opencode semantics
  # only for the literal template argument convention below.
  environment.etc."petri/agent-run.sh" = {
    mode = "0755";
    text = ''
      #!/bin/sh
      # $1 = agent name (spec `agent` field / --agent), rest = its args.
      agent="$1"; shift
      case "$agent" in
        claude|claude-code) exec claude "$@" ;;
        codex)              exec codex "$@" ;;
        goose)              exec goose run "$@" ;;
        aider)              exec aider "$@" ;;
        shell)              exec bash "$@" ;;
        opencode)           exec opencode run "$@" ;;
        *)                  exec "$agent" "$@" ;;
      esac
    '';
  };

  # --- bounded, hardened one-shot agent runs: petri ssh 'systemctl start agent-run@opencode' ---
  # Replaces the old firejail profile: systemd sandboxing needs no SUID helper.
  systemd.services."agent-run@" = {
    description = "One-shot coding agent run (%i) in /workspace";
    serviceConfig = {
      Type = "simple";
      User = "agent";
      WorkingDirectory = "/workspace";
      EnvironmentFile = "-/etc/agent.env"; # secrets injected at runtime, never baked
      ExecStart = "/etc/petri/agent-run.sh %i";
      NoNewPrivileges = true;
      ProtectSystem = "strict";
      ProtectHome = "read-only";
      PrivateTmp = true;
      ReadWritePaths = [ "/workspace" "/home/agent" ];
      MemoryMax = "4G";
      CPUQuota = "300%";
      TasksMax = 512;
    };
  };

  system.stateVersion = "25.05";
}
