# dsnap für NixOS

Direkt von GitHub, mit den mitgelieferten Demo-Platten:

    nix --extra-experimental-features "nix-command flakes" run github:FrozenAssassine/dsnap -- --demo

Oder das Archiv aus dem Release kopieren und auspacken:

    tar xzf dsnap-nixos.tar.gz && cd dsnap

**Ausprobieren**, ohne etwas zu installieren (der erste Bau dauert, in der
Testbox mit 4 Kernen und 3 GB RAM knapp 14 Minuten):

    nix --extra-experimental-features "nix-command flakes" build path:.
    ./result/bin/dsnap-gui --demo        # erfundene Platten
    sudo -E ./result/bin/dsnap-gui       # echte Platten

**Fest installieren**, in der `flake.nix` des Systems:

    inputs.dsnap.url = "github:FrozenAssassine/dsnap";
    # und bei den modules, wo `dsnap` als Eingang bekannt ist:
    dsnap.nixosModules.default
    { programs.dsnap.enable = true; }

Ohne Flakes in `configuration.nix`:

    imports = [ /pfad/zu/dsnap/nixos/module.nix ];
    programs.dsnap.enable = true;

Zeitpläne: `dsnap schedule` schreibt nach `/etc/systemd/system`, das NixOS
selbst verwaltet und nicht beschreiben lässt. Stattdessen einen
`systemd.timers`-Eintrag in der Systemkonfiguration anlegen.

## Wie weit geprüft (24.12.2026)

Auf einem NixOS 26.11 in einer virtuellen Maschine: Bau; eine ext4-Partition
gesichert (lz4 und zstd), geprüft, in eine Datei zurückgeschrieben und als root
eingebunden, jedes Mal alle 162 Dateien gleich; eine ganze virtuelle Platte
gesichert und geprüft; das Fenster mit `--demo` auf einem virtuellen Bildschirm.
Das Modul wurde ausgewertet, aber kein System damit gebaut.
**Nicht geprüft:** ein echter NixOS-Rechner mit Desktop und echten Platten,
Einbinden ohne root, die Einbindung ohne Flakes.
