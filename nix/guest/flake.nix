{
  description = "petri generic NixOS guest image (qemu-efi qcow2)";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-25.11";
  };

  outputs = { self, nixpkgs }:
    let
      system = "x86_64-linux";
      guest = nixpkgs.lib.nixosSystem {
        inherit system;
        modules = [
          "${nixpkgs}/nixos/modules/image/images.nix"
          ./petri-guest.nix
          # EFI variant: systemd-boot instead of the BIOS/GRUB default.
          { image.modules.qemu-efi.boot.loader.systemd-boot.enable = true; }
        ];
      };
      agentImage = guest.config.system.build.images.qemu-efi;
    in
    {
      nixosConfigurations.petri-guest = guest;

      # `petri image build` / `ensure_base_image` run: nix build .#agent-image
      packages.${system} = {
        agent-image = agentImage;
        default = agentImage;
      };
    };
}
