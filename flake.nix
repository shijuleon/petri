{
  description = "petri — disposable, network-restricted VMs for coding agents: a thin control layer over stock Linux tools (Quickemu/QEMU, nftables, WireGuard, SSH) with a CLI and tabbed TUI dashboard, throwaway overlay disks, a live workspace share, and default-deny egress. No custom hypervisor, kernel, firewall or VPN code.";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    # The guest image has ONE definition: nix/guest/flake.nix (its own stable
    # nixpkgs pin + lock). The root flake only re-exports it - see README.
    guest.url = "path:./nix/guest";
  };

  outputs = { self, nixpkgs, guest }:
    let
      system = "x86_64-linux";
      pkgs = nixpkgs.legacyPackages.${system};
      guestConfig = guest.nixosConfigurations.petri-guest;
      agentImage = guestConfig.config.system.build.images.qemu-efi;
      petriPkg = pkgs.rustPlatform.buildRustPackage {
        pname = "petri";
        version = "0.1.0";
        src = ./.;
        cargoLock.lockFile = ./Cargo.lock;
      };
      # NOTE: no petri-static package here. nixpkgs' musl rustc is built
      # from source (not substituted) - use ./build-static.sh, which fetches
      # the official prebuilt rustup toolchain with the musl target.
    in
    {
      packages.${system} = {
        petri = petriPkg;
        agent-image = agentImage;
        default = petriPkg;
      };

      apps.${system} = {
        petri = {
          type = "app";
          program = "${petriPkg}/bin/petri";
        };
        default = {
          type = "app";
          program = "${petriPkg}/bin/petri";
        };
      };

      devShells.${system}.default = pkgs.mkShell {
        packages = with pkgs; [
          cargo
          rustc
          rust-analyzer
          pkg-config
        ];
      };

      nixosConfigurations.petri-guest = guestConfig;
    };
}
