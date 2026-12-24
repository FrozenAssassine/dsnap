# `programs.dsnap.enable = true;` installs dsnap and what it needs to show an
# image as a folder.
{
  config,
  lib,
  pkgs,
  ...
}:

{
  options.programs.dsnap.enable = lib.mkEnableOption "dsnap, images of disks and partitions";

  config = lib.mkIf config.programs.dsnap.enable {
    environment.systemPackages = [ (pkgs.callPackage ./package.nix { }) ];
    programs.fuse.enable = lib.mkDefault true;
  };
}
