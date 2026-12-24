{
  description = "dsnap: images of whole disks and partitions";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { self, nixpkgs }:
    let
      pkgs = nixpkgs.legacyPackages.x86_64-linux;
      dsnap = pkgs.callPackage ./nixos/package.nix { };
    in
    {
      packages.x86_64-linux = {
        inherit dsnap;
        default = dsnap;
      };
      apps.x86_64-linux = {
        default = {
          type = "app";
          program = "${dsnap}/bin/dsnap-gui";
        };
        cli = {
          type = "app";
          program = "${dsnap}/bin/dsnap";
        };
      };
      nixosModules.default = ./nixos/module.nix;
      checks.x86_64-linux = {
        inherit dsnap;
      };
    };
}
