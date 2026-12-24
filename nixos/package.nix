# dsnap for NixOS, built from source: programs from elsewhere do not find the
# loader and the libraries there.
{
  lib,
  pkgs,
  rustPlatform,
  makeWrapper,
  makeDesktopItem,
  copyDesktopItems,
  pkg-config,
  zstd,
}:

let
  # Loaded when the window opens, so the linker does not know about them.
  windowLibs = [
    pkgs.libGL
    pkgs.libxkbcommon
    pkgs.wayland
    pkgs.libx11
    pkgs.libxcursor
    pkgs.libxi
    pkgs.libxrender
  ];
in
rustPlatform.buildRustPackage {
  pname = "dsnap";
  version = (lib.importTOML ../Cargo.toml).workspace.package.version;

  src = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [
      ../Cargo.toml
      ../Cargo.lock
      ../crates
      ../linux-paket/dsnap.svg
    ];
  };
  cargoLock.lockFile = ../Cargo.lock;

  nativeBuildInputs = [
    makeWrapper
    copyDesktopItems
    pkg-config
  ];
  # Nixpkgs has zstd-sys use the library of the system.
  buildInputs = [ zstd ];

  # Several tests need FUSE, a home folder or file system tools, which the
  # build sandbox has not got. They are run before a release instead.
  doCheck = false;

  desktopItems = [
    (makeDesktopItem {
      name = "dsnap";
      desktopName = "dsnap";
      comment = "Back up and restore disks";
      exec = "dsnap-gui";
      icon = "dsnap";
      categories = [
        "System"
        "Utility"
      ];
    })
  ];

  # `--suffix`: fusermount3 has to be the one of the system, which has the
  # rights it needs, and it comes first in the PATH.
  postInstall = ''
    install -Dm644 linux-paket/dsnap.svg $out/share/icons/hicolor/scalable/apps/dsnap.svg
    wrapProgram $out/bin/dsnap \
      --suffix PATH : ${
        lib.makeBinPath [
          pkgs.lvm2
          pkgs.curl
          pkgs.openssh
        ]
      }
    wrapProgram $out/bin/dsnap-gui \
      --prefix LD_LIBRARY_PATH : ${lib.makeLibraryPath windowLibs} \
      --suffix PATH : ${
        lib.makeBinPath [
          pkgs.lvm2
          pkgs.xdg-utils
        ]
      }
  '';

  meta = {
    description = "Images of whole disks and partitions, with a window and a command line";
    license = with lib.licenses; [
      mit
      asl20
    ];
    mainProgram = "dsnap-gui";
    platforms = [ "x86_64-linux" ];
  };
}
