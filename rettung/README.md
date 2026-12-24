# dsnap-Rettungssystem

Ein bootbares Debian-Live-System mit `dsnap`, um eine Systemplatte
zurückzuschreiben, die Windows im Betrieb nicht überschreiben lässt.

**Belegt ist es in virtuellen Maschinen, auch mit einem echten Windows (siehe
„Wie weit geprüft“). Auf echter Hardware ist es noch nicht gelaufen.**

## Vorher: die Sicherung

In einer Eingabeaufforderung als Administrator, auf eine **andere** Platte:

```
dsnap list
dsnap backup HD1 E:\sicherung\pc.dsna -T
```

Statt `HD1` die Zeile aus `dsnap list` nehmen, die eine ganze Platte ist
(`HD…`) und mit `(system)` markiert ist. `E:` muss auf einer anderen
**physischen** Platte liegen, ein anderer Laufwerksbuchstabe derselben Platte
reicht nicht. Die Meldung, die EFI-Partition habe sich nicht sperren lassen und
sei direkt gelesen worden, ist dabei zu erwarten.

* Die Platte mit dem Abbild darf **nicht mit BitLocker verschlüsselt** sein;
  das Rettungssystem kann sie sonst nicht lesen. NTFS, exFAT, FAT, ext4, XFS
  und Btrfs gehen.
* Ist das Windows-Laufwerk mit BitLocker verschlüsselt, enthält das Abbild es
  **entschlüsselt**. Dann ein Kennwort setzen (`--ask-password`). Nach dem
  Zurückschreiben ist Windows unverschlüsselt, BitLocker muss neu eingeschaltet
  werden.

## Den Stick machen

1. `dsnap-rettung.iso` mit [Rufus](https://rufus.ie) (Frage beim Start: **im
   DD-Abbild-Modus** schreiben) oder balenaEtcher auf einen USB-Stick ab 4 GB
   schreiben. **Der Stick wird dabei gelöscht.**
2. Einmal ausprobieren, bevor es ernst wird: davon starten und

   ```
   lsblk -d -o NAME,SIZE,MODEL,SERIAL
   ```

   eingeben. Die eigenen Platten müssen mit richtigem Modell und Größe
   erscheinen. Wer schon ein Abbild hat, kann auch `sudo rettung` bis zur
   Auswahl des Ziels durchgehen (das Abbild wird dabei ganz geprüft, das dauert)
   und dort mit `q` abbrechen. Geschrieben wird in beiden Fällen nichts.

## Zurückschreiben

1. Vom Stick starten (Boot-Menü meist F12, F11, F8 oder Esc). Der erste
   Menüpunkt startet nach fünf Sekunden von selbst.
2. `sudo rettung` eingeben. Das Skript fragt der Reihe nach:
   welches Abbild, gegebenenfalls das Kennwort, bei einem Abbild einer ganzen
   Platte was zurückkommen soll, welches Ziel, und zuletzt eine ausgeschriebene
   Bestätigung wie `LOESCHEN nvme0n1`. Vorher wird das Abbild vollständig
   geprüft; bis zur Bestätigung wird nichts geschrieben.

   * **1) die ganze Platte** ist der übliche Fall.
   * **2) eine einzelne Partition**: die Nummer aus der Spalte `NR` der
     gezeigten Liste, dann die Ziel-Partition. Die übrigen Partitionen bleiben,
     wie sie sind.
   * **3) nur die Partitionstabelle**: wenn die Tabelle weg ist, die Daten aber
     noch auf der Platte liegen. Nur auf die Platte schreiben, von der das
     Abbild stammt, und nur, wenn sich seit der Sicherung an der Einteilung
     nichts geändert hat.
3. Danach `sudo poweroff`, Stick abziehen, starten.

Die Tastatur ist deutsch eingestellt.

## Wenn etwas nicht geht

* **Der Stick startet nicht:** Manche PCs vertrauen bei Secure Boot dem
  Debian-Startprogramm erst, wenn im UEFI „Microsoft 3rd Party UEFI CA“ erlaubt
  ist. Vor jeder Änderung an UEFI-Einstellungen den BitLocker-Wiederherstellungs­
  schlüssel bereitlegen.
* **Die Systemplatte erscheint nicht:** Steht der Speicher-Controller im
  UEFI auf RAID (Intel RST/VMD), sieht Linux die Platte unter Umständen nicht.
  Dann hilft dieses Medium so nicht. Den Modus nicht einfach umstellen, sonst
  startet das vorhandene Windows möglicherweise nicht mehr.
* **Die neue Platte ist kleiner:** Geht, wenn die Daten passen. Das Skript
  bietet sie dann an, und `dsnap` kürzt Partitionen bis auf ihr Dateisystem und
  verschiebt sie bei GPT nach vorn (`restore --fit`). Dateisysteme werden
  **nicht** verkleinert: Belegt das Windows-Laufwerk die ganze alte Platte, muss
  es vor der Sicherung in der Datenträgerverwaltung verkleinert werden. Passt es
  nicht, lehnt `dsnap` ab, ohne zu schreiben. Ob ein so angepasstes Windows
  startet, ist **nicht erprobt**; möglicherweise muss die Windows-Wiederherstellung
  oder der Start repariert werden.
* **Die neue Platte ist größer:** Geht; der Rest bleibt unpartitioniert und
  lässt sich danach in der Datenträgerverwaltung nutzen.
* **Anderer PC:** Ob das zurückgeschriebene Windows dort startet, hängt an den
  Treibern und ist nicht geprüft.

## Ohne Linux: über den Windows-Installationsstick

Geht auch, ist aber weniger sicher: `dsnap` zeigt dort weder Modell noch
Seriennummer an, und es fragt nicht noch einmal nach.

Vorher eine `dsnap.exe` bauen, die ohne die Visual-C++-Laufzeit läuft (die
fehlt unter WinPE vermutlich), und sie neben das Abbild legen. PowerShell, im
Ordner `dsnap`:

```powershell
$env:RUSTFLAGS='-C target-feature=+crt-static'; cargo build --release -p dsnap-cli --target-dir target-rettung; Remove-Item Env:RUSTFLAGS
```

Die Datei liegt danach unter `target-rettung\release\dsnap.exe`.

Dann vom Windows-Installationsstick starten und mit **Umschalt+F10** die
Eingabeaufforderung öffnen. Die Laufwerksbuchstaben sind dort andere als
gewohnt; `dsnap.exe list` zeigt sie. Die Zielplatte mit `diskpart`
bestimmen (`list disk`, `select disk 0`, `detail disk`; Datenträger 0 heißt bei
`dsnap` `HD1`, Datenträger 1 `HD2`). Dann, mit den eigenen Buchstaben:

```
E:\dsnap.exe restore E:\sicherung\pc.dsna HD1 --yes-overwrite-device
```

## Selbst bauen

In WSL oder Linux, im Ordner `dsnap`, mit `xorriso` installiert:

```sh
RUSTFLAGS="-C target-feature=+crt-static" CARGO_TARGET_DIR=~/dsnap-static \
    cargo build --release -p dsnap-cli --target x86_64-unknown-linux-gnu
sh rettung/build-iso.sh debian-live-13.8.0-amd64-standard.iso \
    ~/dsnap-static/x86_64-unknown-linux-gnu/release/dsnap dsnap-rettung.iso
```

Das Debian-ISO „standard“ gibt es unter
<https://cdimage.debian.org/debian-cd/current-live/amd64/iso-hybrid/>; dort
liegt auch `SHA256SUMS` zum Prüfen. Am signierten Startpfad von Debian wird
nichts geändert; hinzu kommen `dsnap`, `rettung.sh` und ein Menüeintrag. Debians
Menüpunkt „Verify integrity of the boot medium“ kennt die geänderten
Menüdateien nicht und kann sie deshalb als fehlerhaft melden.

## Wie weit geprüft

Alles in virtuellen Maschinen (QEMU), mit `dsnap-test/rettung-test.py` und
`dsnap-test/rettung-windows-test.py`, Stand 23.12.:

* Das Rettungssystem startet unter UEFI mit aktivem Secure Boot als DVD und als
  USB-Stick, unter BIOS als USB-Stick.
* **Windows Server 2025** (deutsch) hat sich im laufenden Betrieb mit
  `dsnap.exe backup HD1` selbst gesichert. Das Abbild wurde auf eine leere
  Platte zurückgeschrieben; diese startete mit Secure Boot und frischer
  Firmware, die Markendatei war da, `chkdsk` ohne Befund. So mit dem
  Rettungssystem auf eine gleich große (40 GB) und eine größere Platte (60 GB),
  und mit `dsnap.exe` unter WinPE auf eine gleich große.
  Beide Wege auch **über das vorhandene Windows** (der übliche Ernstfall).
  Nach dem Umbau des Zurückschreibens (Teile eines Abbilds) wiederholt wurde
  davon nur ein Durchgang: Rettungssystem, leere größere Platte (60 GB). WinPE,
  die gleich große Platte und das Schreiben über ein vorhandenes Windows stammen
  vom Stand davor.
* Linux-Platte (GPT mit FAT32 und ext4): Byte für Byte gleich, auch aus einem
  geteilten Abbild und aus einer Differenzsicherung, auch auf eine NVMe-Platte
  (in der VM); verschlüsseltes Abbild auf eine größere Platte; Abbild eines
  einzelnen Volumes auf eine Partition; eine falsche Bestätigung schreibt
  nichts.
* Aus dem Abbild einer Linux-Platte: **eine einzelne Partition** zurück (die
  Nachbarpartition blieb unberührt), **nur die Partitionstabelle** (die Platte
  war danach wieder wie vorher) und **auf eine kleinere Platte** (eine Partition
  gekürzt, eine verschoben, beide ext4 ohne Befund, Dateien unverändert).

**Nicht nachgewiesen:** echte Hardware (Stick beschreiben und davon starten,
eine echte NVMe-Platte, die Firmware eines echten PCs), ob **Windows nach dem
Anpassen auf eine kleinere Platte startet**, Windows 10 und 11, ein verschlüsseltes
Windows-Laufwerk, TPM, Dual-Boot, ein anderer PC als der gesicherte, ein
Abbild auf einer exFAT-Platte (der Treiber ist vorhanden).
