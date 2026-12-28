# dsnap

Block-level disk imaging for Windows and Linux, written in Rust.

An independent reimplementation of the way **Drive Snapshot** works — read a
volume block by block, skip the clusters the file system reports as free,
compress and optionally encrypt the rest — with its own documented image
format, a command line tool and a small desktop interface.

`dsnap` writes its own images, `.dsna`. Images made by the original program
(`.sna`) can be **mounted and browsed**, and nothing else: see
[Images of Drive Snapshot](#images-of-drive-snapshot-sna).

```
dsnap backup  C:  D:\backup\$computername-$disk-$date.dsna -T
dsnap verify  D:\backup\PC-C-261216.dsna
dsnap restore D:\backup\PC-C-261216.dsna  E:\restored.img
```

---

## Why it is fast

A 500 GB volume holding 40 GB of files is roughly 40 GB of work, not 500.
`dsnap` asks the file system which clusters are actually in use and reads
only those. Everything else is recorded as "free" and is not written back on
restore (see `--write-free`).

Measured on a real 96 MiB ext4 volume with ~11 MiB of files:

```
source           96.0 MiB (ext2/3/4)
stored           296.6 KiB  (0.3% of the source)
blocks           1536 total, 171 read, 1365 free, 158 zero
```

Used-cluster information comes from, in order of preference:

1. `FSCTL_GET_VOLUME_BITMAP` on a mounted Windows **NTFS** volume —
   authoritative, and it reflects the volume's live state.
2. Parsing the file system off the raw bytes — NTFS `$Bitmap` (via `$MFT`,
   following its data runs), ext2/3/4 group bitmaps (not `bigalloc`, not `meta_bg`,
   not with a journal waiting to be replayed: those are read in full;
   `sparse_super2` is understood), **XFS free-space trees** and **Btrfs chunks** (details below), **Linux
   swap** (header only; a hibernation image is read in full), the **FAT12/16/32
   allocation table** and the **exFAT allocation bitmap**. This is what works
   on Linux, and on image files. FAT and exFAT always keep everything in
   front of the first data cluster (boot sectors, reserved sectors, FAT
   copies, the FAT12/16 root directory; for exFAT both boot regions), and
   `FSCTL_GET_VOLUME_BITMAP` is deliberately *not* used for them: it counts
   data clusters only.
3. Nothing recognised, or a file system whose own bookkeeping does not add
   up (an implausible boot sector, a FAT that does not repeat the media
   byte, an exFAT volume flagged dirty) — every block is read, and all-zero
   blocks are still skipped. Such a backup is correct, just larger and
   slower. Bad-cluster markers on FAT are treated as free: they hold no data
   and reading known-bad sectors can stall.

---

## Install

Finished programs are on the [releases page](https://github.com/FrozenAssassine/dsnap/releases):

| System | File |
| --- | --- |
| Windows | `dsnap-gui.exe` (window), `dsnap.exe` (command line). Single files that need nothing installed. |
| Debian, Ubuntu | `dsnap_<version>_amd64.deb`: `sudo apt install ./dsnap_<version>_amd64.deb`, then `sudo -E dsnap-gui` |
| Other Linux | `dsnap-linux-x86_64.tar.gz`, needs glibc 2.35 or newer |
| NixOS | `nix run github:FrozenAssassine/dsnap`, or the module in `nixos/`; see `nixos/README.md` |

`SHA256SUMS` lists the checksums. The window needs a desktop session with
OpenGL; if it does not open, try `LIBGL_ALWAYS_SOFTWARE=1`.

The scripts under `dsnap-test` that this document mentions are test helpers of
one computer and not part of this repository.

To build from source you need a Rust toolchain. There are no external C libraries to install; the
only native code compiled is BLAKE3's bundled x86-64 assembly and the bundled
Zstandard library, with the C toolchain Rust already relies on (MSVC on
Windows, cc on Linux).

```
cargo build --release
```

For a cross-build where no C toolchain is available,
`--no-default-features --features pure-rust` drops both. Hashing is slower,
and such a build **cannot read or write images made with `-c zstd`**; it says
so when it meets one. Everything else is unchanged.

Binaries land in `target/release/`: `dsnap` (command line) and `dsnap-gui`.

Reading or writing a raw volume needs **Administrator** on Windows and
**root** on Linux. Reading or writing an image *file* needs neither.

---

## Command line

### Back up

```
dsnap backup <SOURCE> <IMAGE> [options]
```

`SOURCE` is `C:` or `HD1` on Windows, `/dev/sda2` on Linux, or the path of
an image file. `IMAGE` may contain placeholders (see below).

| Option | Meaning |
| --- | --- |
| `-c, --codec <lz4\|zstd\|deflate\|store>` | Compression. Default `lz4`; `zstd` makes smaller images. |
| `-b, --block-size <SIZE>` | Unit of compression and of differential comparison. Default 1M. |
| `-L, --split <SIZE>` | Split into parts. A bare number means **MiB** (`-L1450`), `0` means no limit, suffixes work (`2G`). Minimum 1 MiB. |
| `--all-blocks` | Read free space too. |
| `--partitions <LIST>` | Of a whole disk, only these: `C:,D:` or numbers. The table comes along, so a restore gives the disk its structure back; the other partitions are left alone. |
| `--diff <IMAGE>` | Store only what changed since that image, full or itself differential. |
| `--diff-hashes <DSH>` | As `--diff`, but read hashes from the sidecar. |
| `--no-hash-file` | Do not write the `.dsh` sidecar. |
| `--label <TEXT>` | Description stored in the image. |
| `-T, --verify-after` | Re-read and check the image after writing it. |
| `--no-vss` | Read the volume directly instead of taking a shadow copy (Linux: an LVM snapshot). |
| `--require-vss` | Always take a shadow copy or snapshot, even of an unmounted source; fail if the source cannot have one. |
| `--unmount` | Linux: unmount what is in the way, and mount it again once the image is written (see [Linux: LVM snapshots](#linux-lvm-snapshots)). |
| `--snapshot-size <SIZE>` | Linux: room for changes while the LVM snapshot is read. Default a fifth of the volume, limited by the free space of the group. |
| `--vss-no-writers` | Do not involve VSS writers (crash-consistent only). |
| `--exclude <PATTERN>` | Leave files out, see [below](#leaving-files-out). Repeat it for more. |
| `--retries <N>` | How often a read that fails is tried again. Default 2. |
| `--skip-bad-sectors` | Go on where the disk cannot be read, see [below](#disks-with-bad-sectors). |
| `--full-every <N>`, `--keep <N>` | Sets of images that come and go, see [below](#backups-that-run-by-themselves). |
| `--before <CMD>`, `--after <CMD>` | Commands around the backup, see [below](#backups-that-run-by-themselves). |
| `--upload <URL>` | Then bring the image to a server, see [below](#to-a-server). |
| `--create-dir` | Make the folder of the image if it is missing. |

#### Leaving files out

```
dsnap backup C: D:\c.dsna --exclude \pagefile.sys --exclude \hiberfil.sys --exclude "\Users\*\AppData\Local\Temp"
```

A pattern without a separator is a name looked for in every directory
(`*.tmp`, `node_modules`); one with a separator is a path from the root of the
volume. `*` and `?` stand for characters within a name, `**` for any number of
directories. A pattern that matches a directory covers everything in it. For
the image of a whole disk the patterns apply to every partition. Works on NTFS,
FAT, exFAT and ext2/3/4; on anything else everything is backed up and a warning
says so, as it does for a pattern that matches nothing.

**The files do not vanish from the image, their contents do.** After a restore
such a file is there with its name and size and holds only zeros. That suits
page files and caches; delete the rest after a restore. What stays in all the same:
files so small that the file system keeps them in its own records, a file with
further names (hard links) that no pattern matches, and anything the file
system itself needs. Do not rely on `--exclude` to keep a secret out of an image.
`compare` and `extract` know what was left out.

#### Disks with bad sectors

A read that fails is repeated twice (`--retries`). If it keeps failing the
backup stops and leaves no image behind. With `--skip-bad-sectors` it goes on:
the failing stretch is read in ever smaller pieces, so only the sectors that
really cannot be read are lost. They become zeros in the image and are listed in
`<image>.bad-sectors.txt`, in the image itself (`dsnap info`) and by `verify`;
`extract` names the files they lie in. The backup gives up if nothing can be read any more, and
beyond 256 MiB of bad sectors. This was tested with simulated read
errors, not with a failing disk.

#### Backups that run by themselves

```
dsnap backup C: "\\nas\backup\pc\$disk-$date-$time-$type.dsna" --full-every 7 --keep 2
```

* `--full-every 7` makes a full image and then six differentials against it.
  If the source has another size since, a full image is made instead.
* `--keep 2` deletes older images afterwards, except the two newest full ones
  and what builds on them. The new image is read back and checked first.

**What is deleted** is only an image in the same folder whose name fits the
template, made on this computer from this source: the same label *and* the same
number on it (the GUID or signature of the disk, the serial number of the
volume). `HD4` can be another disk after the next restart; its images are then
left alone, and so are those of dsnap versions that did not record the number.
So are images made with other `--partitions` or `--exclude`: they may hold what the
new ones do not. Nothing is deleted if any image outside the set still builds on it, if parts of
the source could not be read, or if by its date the new image is not the newest.

`--before` runs a command first, and no backup is made if it fails. `--after`
runs one at the end, also after a failure, with `DSNAP_RESULT` (`ok` or
`failed`), `DSNAP_IMAGE` and `DSNAP_ERROR` set. `--log FILE`, with any command,
appends everything that is said to a file, without passwords.

```
dsnap schedule create night --at 02:30 --on Mo,We,Fr -- C: "D:\backup\$disk-$date-$type.dsna" --full-every 7 --keep 2
dsnap schedule list
dsnap schedule delete night
```

sets up a task in the Windows Task Scheduler (run as SYSTEM, made up for when
the computer was off) or a systemd timer. Everything after `--` is what `backup`
takes, and it is checked at once. `--day 1` is monthly, neither `--on` nor
`--day` is daily, `--print` only shows the definition. The output goes to
`dsnap-night.log` beside the images. Relative paths, mapped network drives and
passwords on the command line are refused, because the run would not have them;
a network share has to let the *computer* in, not your account. The Task
Scheduler has accepted the definitions when asked to check them; **no task was
registered or has run**, and the systemd side is tested as text only.

#### To a server

```
dsnap upload D:\c.dsna sftp://me@nas/backup --upload-key C:\keys\id_ed25519
dsnap upload D:\c.dsna ftps://me@nas/backup --upload-password-file C:\keys\ftp.txt
```

or `--upload URL` with `backup`. The image is made locally first; all its parts
and the `.dsh` go along. A broken transfer is taken up where it ended, up to
three times, and in the end the size on the server is compared (its contents are not
read back). `--keep` clears away local images only. dsnap leaves the transfer to
`curl` (FTP) and OpenSSH's `sftp`, which Windows 10 and later and most Linux systems
have. SFTP logs in with a key, and the server has to be known already: connect once by hand.
Tried against a small FTP server of the test suite and OpenSSH's own `sftp-server` on the same machine,
both with a transfer breaking off; not against a real network, and FTPS not at all.

### Restore

```
dsnap restore <IMAGE> <TARGET> [options]
```

| Option | Meaning |
| --- | --- |
| `--parent <FULL_IMAGE>` | Required for a differential image. |
| `--yes-overwrite-device` | **Required** to write to a real device. |
| `--write-free` | Also write zeros over space that was free on the source. |
| `--no-verify` | Skip the per-block checksum while restoring. |
| `--partition <N>` | Restore one partition of a whole-disk image. |
| `--table-only` | Write only the partition table of a whole-disk image. |
| `--fit` | Adapt the partitions to a smaller or larger disk. |
| `--grow <N>` | With `--fit`: give partition N the free room behind it. |

The last four are described under
[Parts of a whole-disk image](#parts-of-a-whole-disk-image).

Without `--yes-overwrite-device`, a device target is refused outright. In
the desktop interface you must type the drive's name to confirm.

A restore writes only what was in use, plus the first and last block, so its
duration follows the amount of data rather than the size of the disk. The
rest of the target is **not erased**: whatever it held there stays readable
with recovery tools. This applies to an existing image file as a target too.
Use `--write-free` when old contents must not survive; it writes as much as
the source is large. Areas that are in use but contain only zeros are always
written.

**Restoring a whole disk that still holds BitLocker volumes** (Windows): a
write that lands inside such a volume goes through BitLocker, so a locked one
refuses it and an unlocked one encrypts it a second time. `dsnap` therefore
deletes the partition table of such a disk before the first block, so that the
volumes are gone when the data arrives, and says so in the report. If the
restore then fails part way (a damaged image, a cable), the disk is left
without a partition table. A BitLocker volume covering a whole disk that has no
partition table is refused; restore onto the volume, or clear the disk first.

### Parts of a whole-disk image

An image of a whole disk can be taken apart again:

```
dsnap list-image <IMAGE>                              the partitions in it
dsnap restore <IMAGE> <VOLUME|FILE> --partition 3     one of them
dsnap restore <IMAGE> <DISK|FILE> --table-only        only the partition table
dsnap restore <IMAGE> <DISK|FILE> --fit [--grow 3]    onto a disk of another size
```

The numbers are those `list-image` shows: the table's own entries (GPT), or the
four primary slots and the logical partitions from 5 on (MBR). Disk Management
and `diskpart` may count differently. A target file or device is given as for
any restore, and a device needs `--yes-overwrite-device`.

* **`--partition`** writes that partition's bytes and nothing else. The target
  is a volume or partition, or a file; a whole disk is refused. It has to be at
  least as large as the file system in the partition. On Linux, loop devices
  and software RAID arrays count as whole disks and are refused (read from the
  code, not tried).
* **`--table-only`** writes the partition table and, for MBR, the extended boot
  records, so that partitions whose contents are still on the disk are found
  again. A GPT is adjusted to the size of the target, with its backup copy at
  the end. The table is only written if every partition ends within the target.
* **`--fit`** restores the whole disk onto one of another size. Onto a smaller
  one, partitions that no longer end on the disk are cut down to their file
  system, and on GPT moved towards the front; an NTFS or FAT volume that is
  moved gets its new start written into its boot sector. The plan is made
  before anything is written: if it cannot be done, the target is not touched.
  `--grow N` gives partition N the free room behind it (GPT: what lies behind
  is moved to the end of the disk; MBR: the last primary partition only).
  A file target that already exists keeps its size, as a disk would.

**File systems are never made smaller or larger.** Shrinking works only if the
volume itself is small enough (shrink it in Windows or with the usual tools,
then back it up); after `--grow` the file system still has its old size until
you extend it. MBR partitions are not moved. Refused: dynamic disks (LDM), and
with `--fit` or `--table-only` also a broken chain of logical partitions; a
hybrid MBR is only written back as it was, onto a disk of the same size. A
moved partition that is needed for booting (Windows recovery, a BIOS boot
loader) may need the boot configuration repaired; that Windows starts after
`--fit` has **not** been tried.

Run on Windows against VHDX disks with NTFS data volumes, GPT and MBR (23
December, `dsnap-test\mbr-test.ps1`): one partition back onto its volume, the
table alone after `diskpart clean`, `--fit` onto a smaller disk, and on GPT
`--fit --grow` onto a larger one followed by `extend`. All files came back
identical and `chkdsk` was clean. Real disks and 4 KiB sectors have not been
tried with these.

### Onto another disk directly

```
dsnap clone <SOURCE> <TARGET> --yes-overwrite-device
```

copies a disk onto a disk or a volume onto a volume, reading as a backup does
(shadow copies, used space only) and writing under the same safety checks as a
restore. The target has to be at least as large; for a smaller one, make an
image and restore it with `--fit`. On a larger one the backup copy of a GPT goes to its end,
and the partitions stay as they are. There is no checksum pass afterwards.
**Both disks then carry the same identity**: Windows takes one of them offline
while both are connected. Disconnect the original before starting from the copy.
Tested against files (`tests/clone.rs`); for virtual disks see below.
On 23 December an MBR and a GPT disk were also cloned onto a larger virtual disk in
Windows, with every file identical afterwards.

### Single files

```
dsnap ls      <IMAGE> [PATH] [-r]            list a directory in the image
dsnap extract <IMAGE> <PATH> <DEST>          copy a file or directory out of it
```

Nothing is mounted and no rights are needed. `PATH` starts at the root of the
volume (`\Users\me\letter.docx`, `/etc/fstab`; `/` is everything) and `DEST` is a
directory, created if need be. For the image of a whole disk add
`--partition N` (numbers from `list-image`) unless only one partition holds
readable files; for a differential image `--parent`. Existing files are left
alone unless `--overwrite` is given.

Reads NTFS (including compressed and sparse files), FAT12/16/32, exFAT and
ext2/3/4. Modification times are kept; access rights, owners, alternate data
streams and extended attributes are not. Links are listed, not created. Names
Windows does not allow are changed, and the report says how.

A file that cannot be had in full is reported and not written: encrypted by
Windows (EFS), compressed by CompactOS, deduplicated, or only in the cloud
(OneDrive); left out with `--exclude`; or damaged. The rest is still extracted,
and the exit status is 2. Files with unreadable sectors are written, and named.
Not read: `bigalloc` and `meta_bg` ext4, XFS, Btrfs, and an ext4 journal that still has
to be replayed (a warning is given; the newest changes may be missing).

### An image as a drive

```
dsnap mount <IMAGE> [X:]                     Windows: by default the next free letter
dsnap mount <IMAGE> /mnt/backup              Linux: an empty directory
```

Shows the contents of an image in the Explorer or any other program, read-only,
until Ctrl+C. Nothing is unpacked beforehand; only what is opened is read.
`--partition`, `--parent` and the password options are those of `ls`.
In the interface it is the page "As a drive".

**Windows: nothing to install, but administrator rights.** `dsnap` offers the
image as a read-only disk, and the iSCSI initiator that is part of Windows
connects to it. Windows then reads the file systems itself.

* An image of a whole disk shows all its volumes at once, each with a letter of its own.
* The connection is on `127.0.0.1` only, with a random password for each mount.
  `dsnap` starts the Windows service *Microsoft iSCSI Initiator* if it is not running.
  Without any network connection it adds an address to the loopback adapter
  (192.0.2.77) while the image is mounted.
* The disk gets another identity than the original, which may stay connected.
  The same image can be mounted once at a time.
* Windows applies the access rights stored on an NTFS volume. Folders of other
  users may refuse to open.
* An NTFS volume that Windows has never had open for writing, such as one made under
  Linux, may be refused ("Windows cannot read any file system in this image"): Windows does
  the same with a read-only VHD. `dsnap extract` and WinFsp still read it.
* If a program still has a file open, unmounting takes five seconds and then takes the disk away.
  After a crash, the next mount clears up what was left. If a program still has a file
  open on the dead drive, its letter stays taken until that program is closed; take another letter.

**Windows without administrator rights**, for a folder instead of a letter, and
for ext2/3/4: optional, with [WinFsp](https://github.com/winfsp/winfsp)
(WinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos).
`dsnap` uses it by itself where it is installed.

**Linux** uses FUSE: `fusermount3` from the package `fuse3`, or root.
The files are only for who mounts. Under `sudo` (or `pkexec`) that is the user who
typed it, so that their file manager can copy them; root can read them too.

With WinFsp and FUSE the file systems and limits are those of `ls` and `extract`: no XFS, Btrfs or
volume stored encrypted by BitLocker, and links do not open on Windows. In every case, what the
image does not hold (left out, or unreadable at backup time) is a read error, never zeros.

> **How far this is proven:** the way through the Windows initiator ran in a
> **virtual machine with Windows Server 2025**; on a real Windows 11 PC only once, with a small
> NTFS image (24.12.: 480 files identical, writing refused, nothing left behind); not on Windows 10.
> In the virtual machine: a volume (400 of 400 files identical), an MBR disk with NTFS and FAT32 while its
> original was connected, and the image of the running system disk; writing refused; an
> excluded file gives a read error; two images at once; a file held open; a
> killed `dsnap`; no network connection, and no network adapter; an encrypted differential image
> (120 of 120 files, a wrong password refused). Not tried: images of disks with 4 KiB sectors. With WinFsp on Windows 11 and FUSE on Linux, images of
> NTFS, FAT12/16/32, exFAT, ext2 and ext4 were mounted and every file compared
> with its checksum.

### Images of Drive Snapshot (`.sna`)

```
dsnap mount   C-Drive.sna Z:                  as a drive, see above
dsnap ls      C-Drive.sna [PATH] [-r]
dsnap extract C-Drive.sna <PATH> <DEST>
dsnap info    C-Drive.sna
```

In the interface they can be chosen on the page "As a drive". They are read
only: there is no restoring, verifying, comparing, merging or exporting them,
and `dsnap` writes none. For that, use the original program.

* One `.sna` holds one volume. A backup of a whole disk is one file per partition.
* A split image is opened by its `.sna`; the `.sn1`, `.sn2`, … lie beside it.
* A differential image needs its full image. It is looked for in the same
  folder, by name or else by the time it was made; `--parent` names it.
* An encrypted image takes the password options of `ls`. A differential one
  and its full image must have the same password.
* Each stored block carries a checksum, which is checked when the block is
  read. A damaged or missing piece is an error, not zeros. What the image never
  stored (free space) reads as zeros.
* Not read: images encrypted with a public key or key file, and any kind of
  chunk or block this reader does not know. It says so and stops.

The format is not published. It was worked out by disassembling the original
program; no code of it is included. The reader was tried on images made with
Drive Snapshot 1.48 (32-bit, May 2020)
in a virtual machine: NTFS (4 KiB and 64 KiB clusters), FAT12/16/32, exFAT, a
volume with data beyond 4 GiB, split, differential (of NTFS) and encrypted
images. Images of other versions of the program have not been tried, nor
differential images of FAT or exFAT volumes. Mounting as a drive was tried in the
virtual machine, with the files read from the drive compared by SHA-256.

### Everything else

```
dsnap verify  <IMAGE>            check every block against its checksum
dsnap info    <IMAGE|DSH>        what an image contains
dsnap compare <IMAGE> <SOURCE>   compare an image against a live volume
dsnap list                       the volumes and disks on this machine
dsnap export  <IMAGE> <FILE>     write out a plain raw disk image
dsnap merge   <IMAGE> <NEW>      one full image of a differential and all it builds on
dsnap keygen  <FILE>             write a new key file
dsnap placeholders               list the file name placeholders
```

Add `--json` to any command for machine-readable output, `--quiet` to drop
the progress bar. `verify` and `compare` exit with status 2 on a mismatch.

### Passwords

Choose one of `--ask-password` (prompts), `--password-file <FILE>`,
`--password-stdin`, or `--password <PW>`. The last is visible to anything
that can list processes; prefer the others.

`--key-file <FILE>` uses a file as the key, alone or together with a password;
then both are needed. `dsnap keygen` makes one, but any file of 16 bytes or more
will do as long as it never changes. Keep a copy of it apart from the images.

There is no recovery. Lose the password or the key file and the image is gone.

### File name placeholders

`$disk` `$date` `$time` `$computername` `$weekday` `$year` `$month` `$day`
`$week` `$type` — the same set the original tool understands, with the
same meanings.

The switches of the original are translated by `dsnap original`:

```
dsnap original C: X:\$disk.sna -L0 --UseVSS -W -T
dsnap original --print C: X:\$disk.sna -L0 -T        only show the dsnap command
```

| Original | dsnap |
| --- | --- |
| `-L1450`, `-T` | the same |
| `-h backup.dsna.dsh` (differential) | `--diff-hashes`; a `.hsh` file of the original cannot be read |
| `-PW=secret` | `--password` (visible to others; better `--password-file`) |
| `--NoVSS`, `--ForceVSS` | `--no-vss`, `--require-vss` |
| `--exclude:a,b` | `--exclude`, once per pattern; lists in a file (`@`) are refused |
| `--CreateDir`, `--LogFile:x` | `--create-dir`, `--log x` |
| `HD1:*` | the whole disk in **one** image |
| `-W`, `-Go`/`-Gm`/`-Gx`, `--UseVSS`, `--AllWriters` | nothing to do |
| `snapshot img.sna D:` (restore) | refused, with the `dsnap restore` command to type |
| `snapshot img.sna Z: -V`, `-VM`, `-VQ` (mount) | `dsnap mount img.sna Z:`, see [Images of Drive Snapshot](#images-of-drive-snapshot-sna) |

Anything else (`-R`, `C:+D:`, `--FastDiff`, …) is an error rather than a guess.

```
dsnap backup C: "D:\backup\$computername-$disk-$date.dsna" -L1450M -T --quiet
```

---

## Volumes that are in use

Imaging a volume while Windows writes to it is the normal case, and
reading it directly is not sound: the cluster bitmap is read at the start
and the data over the minutes that follow, so the image can hold a file
system that never existed at any one moment.

So on Windows, when the source is a mounted volume, `dsnap` takes a
**Volume Shadow Copy** — a frozen, point-in-time view — images that, and
releases it afterwards, including when the backup fails or is stopped.
If a shadow copy cannot be made, the backup **stops** rather than quietly
producing something unreliable. `--no-vss` overrides that and says so in
the output.

`dsnap` talks to the shadow copy service directly (`IVssBackupComponents`,
loaded from `VssApi.dll`; no `powershell`, no WMI, no extra library). The
copies are asked for as a *copy backup*, so they do not mark files as backed
up or truncate database logs, and **VSS writers** (SQL Server, Exchange and
so on) are told to flush first. Afterwards each writer is asked how it went,
and a failed one is named in a warning (the backup continues). If a writer
stops the snapshot itself, `dsnap` takes the copy without writers and says
so; `--vss-no-writers` leaves them out from the start. Whether a given
application's data is consistent in an image has not been tested.

The copies are not persistent and `dsnap` releases them when it ends. If it is
killed outright (Task Manager, a scheduler timeout), the copy does **not**
vanish at once: in two test runs Windows had removed it after 371, 395 and 436
seconds (two measurements, not a promise; the documentation gives no time). To
look, and to remove one by hand, as Administrator:

```powershell
vssadmin list shadows
```

```powershell
vssadmin delete shadows /shadow={THE-ID}
```

**FAT and exFAT volumes get no shadow copy from `dsnap`; they are locked.**
In the test run `vssadmin list volumes` did not list the FAT32 volume, and a
snapshot set that contained one failed with "not enough free space for the
shadow copy storage" (the cause of that wording was not pinned down). So
`dsnap` flushes such a volume, locks it, dismounts it, and reads it while the
lock lasts. The lock is held for the whole backup and let go at the end;
Windows mounts the volume again by itself. While it lasts, no program can use
the volume. If a program has a file open on it, the lock fails after about ten
seconds and the backup stops, naming the volume (close the program, or pass
`--no-vss`, which locks nothing and reads the volume as it is). The volume
Windows runs from is never locked. `--require-vss` does not accept a lock in
place of a shadow copy. A volume the service refuses for another reason (some
removable media) is read directly with a warning when it is the only source.
Every other VSS failure stops the backup.

A locked volume shows the moment it was locked, not the moment of the shadow
copies taken of the other volumes in the same backup; the report says so.

> **How far this is proven:** this COM path is new. It ran elevated on VHDX
> disks (18, 20 and 21 December): sets of two and three NTFS volumes with drive
> letters, 512 and 4096 byte sectors (`mbr-test.ps1`); a single-volume backup,
> with and without writers; a set of two lettered volumes plus one NTFS volume
> *without* a drive letter, taken as one set while a writer kept writing, with
> Windows itself showing a single set ID; restored files identical and `chkdsk`
> clean; nothing left over after a normal end (`vss-test.ps1`).
>
> Locking (21 December, two runs): an **exFAT and a FAT32 volume, each with a
> drive letter**, were locked in a disk backup; freshly written files came back
> identical from the restore, `chkdsk` was clean, the volume was writable
> afterwards, and an open file on it stopped the backup. Each was also backed up
> on its own (image verified, not restored). A FAT32 volume *without* a letter
> was locked and restored identically. A disk with a volume mounted only in a
> folder was backed up (one set, two copies) and restored identically.
>
> **A lock does not always work.** In the first run the FAT32 volume with a
> letter could not be locked (still Windows error 5 after about ten seconds),
> and the restore onto the disk with the folder mount failed with the same error
> on what was then its only attempt. Both worked in the second, shorter run
> (those two cases only). What held the volumes is not known. When it happens,
> `dsnap` stops and names the volume (a backup can still be made with
> `--no-vss`, which locks nothing). The restore now retries its lock; whether
> that helps is not shown, as every lock worked at the first attempt in the
> second run.
>
> **Not proven:** a system disk on real hardware (in a virtual machine see
> [Restoring the system disk](#restoring-the-system-disk)), anything else on real
> hardware (BitLocker: see below), and the
> graphical interface (`dsnap-gui`), which uses the same code inside a process
> that has set up COM for itself.

### A whole disk while Windows is running

`dsnap backup HD2 …` with volumes mounted puts the disk together from two
sources:

* every partition that carries a volume — with a drive letter, a folder or
  neither — is read from a shadow copy of that volume — its data **and** its
  cluster bitmap, so the two cannot disagree;
* everything else (partition table, gaps, partitions without a volume) is
  read from the disk itself.

For NTFS the shadow copy is used up to the end of the file system; the
sectors behind it, where the backup boot sector lives, come from the disk.

What to expect of such an image:

* **All volumes of the disk are one snapshot set**: they show the same
  moment, and the report names the set.
* **A FAT or exFAT volume** is locked and dismounted while it is read from the
  disk (see above), whether it has a drive letter or not. One with no drive
  letter and no folder that cannot be locked — the EFI system partition,
  typically — is read directly with a warning.
* A **locked BitLocker** volume (the disk shows BitLocker and Windows reports
  it locked) is read from the disk and stored **encrypted**, as the disk holds
  it: nothing can write to it, so this is complete and consistent. After a
  restore it needs its password or recovery key. The volume must still be
  locked after the last read, or no image is written. `--require-vss` refuses
  it, and so does a backup of that volume alone (there is nothing to read
  through it). The shadow copy service is not asked: it calls such a volume
  supported and then fails with "not enough free space".
* Spanned or striped volumes, and a volume that does not sit exactly on a
  partition of the table, are refused.
* An **unlocked BitLocker** volume is stored decrypted, as a single-volume
  backup stores it: an NTFS one from the shadow copy as a whole, tail
  included, a FAT or exFAT one through the handle that locks it. Use a
  password on the image; the report says when this applies. A mounted
  BitLocker volume that a live disk backup reads from the disk instead is
  stored encrypted, and the report says that too. (A backup of an offline disk
  or with `--no-vss` stores what the disk holds; only locked volumes are
  mentioned there.)
* A BitLocker volume seen from underneath — locked, on an offline disk, in an
  image file — is read in full. That includes **BitLocker To Go**, whose boot
  sector pretends to be FAT32; `dsnap` knows it by the identifier and does not
  trust its file allocation table.
* **How far BitLocker is proven:** one elevated run of `bitlocker-probe.ps1`
  on VHDX (NTFS, FAT32, exFAT with password protectors) showed: a live disk
  backup of the unlocked volumes restores to an **unencrypted** disk with
  identical files and a clean `chkdsk`; the locked disk, taken with `--no-vss`
  and restored, unlocks with the same password and holds identical files; and
  unlocked volumes were unchanged after lock and unlock. The handling of
  locked volumes above was written afterwards from those measurements. An
  elevated `bitlocker-test.ps1` run on 22.12. then passed all ten cases on a
  VHDX: backups unlocked, locked and offline; restores onto a cleared disk and
  over locked and unlocked BitLocker volumes; single images onto plain and
  unlocked BitLocker volumes (FAT32 and exFAT refuse the final flush, and the
  disk is flushed instead). In two of three runs `chkdsk` reported one broken
  temporary entry under `System Volume Information` on the FAT32 volume of the
  offline case; all files were identical, and the cause is not known. Not
  covered: real disks, a system disk, TPM protectors, and a BitLocker volume
  without a partition table. BitLocker To Go
  and the used-space-only identifier did not occur in the run.
  **Open:** in three later runs on 22.12. Windows each time refused once to
  lock an unlocked volume (error 5), twice while backing up and once while
  restoring, and `dsnap` stopped with that message. What held the volume is not
  known, and no remedy has been shown.

This path is covered by tests against files. The earlier WMI version of it was
run once on a real disk: a USB SSD with three mounted NTFS volumes, written to during the backup,
restored, all files identical, `chkdsk` clean (see below). A system disk has been tried in a virtual machine only; FAT and exFAT volumes have, on VHDX. MBR disks (including logical partitions) are
covered by tests against files, and a VHDX script (`dsnap-test\mbr-test.ps1`)
backed up and restored an MBR disk with logical partitions, a GPT disk and an
MBR disk with 4096-byte sectors, with the volumes mounted and offline: layout,
partition types and all file hashes came back identical, `chkdsk` clean. A
second run with 64 KiB blocks, where each extended boot record has a block of
its own, also restored the logical drives.

### Linux: LVM snapshots

When the source is a mounted **LVM logical volume** (given as `/dev/vg/lv`,
`/dev/mapper/…` or `/dev/dm-N`), `dsnap` takes an LVM snapshot, reads that
and removes it, also when the backup fails or is stopped with Ctrl+C, SIGTERM
or SIGHUP. It calls `lvs`, `lvcreate` and `lvremove`, so lvm2 and root are
needed.

* A **thick** volume needs free space in its volume group: the snapshot takes
  a fifth of the volume (`--snapshot-size` to change it), or what is free. A
  snapshot that runs full makes the backup fail and no image is written. A
  **thin** volume needs no size; a pool 90 % full or more is refused.
* If no snapshot can be taken, the backup **stops**. `--no-vss` reads the
  volume while it changes and says so.
* A run killed outright (`kill -9`, a second Ctrl+C or signal while it is
  still cleaning up, power loss) leaves its snapshot behind.
  The next backup of that volume names it, with the command that removes it;
  `dsnap` does not remove it itself.
* **Everything else gets no snapshot**: plain partitions and whole disks,
  whatever file system is on them. A mounted source is read as it is, with a
  warning. That includes Btrfs outside LVM (a Btrfs subvolume snapshot is not
  a block device).
* A **whole disk** is refused while a file system on a partition it takes is
  mounted, unless `--no-vss` is given. Partitions left out (`--partitions`, or
  not ticked in the interface) may stay mounted: for one partition of a disk,
  only that one has to be unmounted.
* `dsnap` can unmount them itself: the interface asks before a backup, and
  `dsnap backup --unmount` does it on the command line. They are mounted again
  as soon as the image is written (before it is checked), also when the backup
  fails or is stopped. What a desktop mounted is handed back to it (udisks 2.10
  or newer); else `mount` is called with the options it had. Nothing is forced:
  a drive with files open stops the backup, and what was already unmounted
  comes back. The running system, bind mounts and a drive that holds the
  target folder are never unmounted. A `dsnap` that is killed outright leaves
  them unmounted.
* Btrfs on LVM works, but an image of Btrfs, restored next to the original,
  has the same UUID. Do not mount one while the other is there.
* A snapshot of a mounted **XFS** has an open log, so it is read in full.

## Restoring the system disk

`rettung/build-iso.sh` turns a Debian live ISO into a rescue medium with
`dsnap` and a guided restore script (`sudo rettung`): it lists the images and
the disks with model and serial number, verifies the image and writes only after
a typed confirmation. Alternatively a statically linked `dsnap.exe` restores
from the command prompt of a Windows installation stick. The one-page guide,
in German, is [rettung/README.md](rettung/README.md).

**Proven in virtual machines only** (QEMU, 22./23.12.): Windows Server 2025
backed up its own running system disk, the image was restored onto an empty disk
by both routes, and that disk booted with Secure Boot and a clean `chkdsk`
(`dsnap-test/rettung-test.py`, `rettung-windows-test.py`). After the restore
code was reworked for parts of an image, one of those passes was repeated
(rescue medium onto a larger empty disk); the others predate it. For a disk
image the script also offers a single partition, the table alone and a smaller
disk; these choices of the script were run on Linux disks only. Real hardware,
Windows 10/11, an encrypted system volume and Windows starting after `--fit`
are not proven.

## Rights

Reading or writing a **raw volume** needs Administrator on Windows and
root on Linux. Reading or writing an **image file** needs neither, and
that is the whole of the test suite.

The desktop interface says so in a banner when it cannot reach raw
drives; the command line adds a hint when an operation fails for that
reason.

## Image format

```
+--------------------------------------------------------------+
| 0      fixed header (4 KiB): magic, version, trailer locator  |
| 4096   block data: compressed, then encrypted, chunks         |
|        trailer: metadata JSON + block index                   |
|        fixed 32-byte footer: magic + trailer locator          |
+--------------------------------------------------------------+
```

The trailer locator is stored twice on purpose: the header makes opening an
image one seek, and the footer lets an image with a damaged header still be
read. Each index entry records a block's offset, stored length, kind
(present / zero / free / unchanged) and the **BLAKE3 hash of its
plaintext** — which is what `verify` checks and what differential backups
compare.

Compression is per block: a block that does not shrink is stored verbatim.
Encryption is AES-256-GCM with the key derived by Argon2id from a
per-image random salt; each block's nonce includes its index, and the
index is bound in as associated data, so blocks cannot be reordered.

Split parts are named `image.dsna`, `image.dsna.002`, `image.dsna.003`, …
Every part but the last is exactly the split size.

### Differential backups

A differential image stores only the blocks whose hash differs from the
image it was taken against. That may be differential itself; a restore then
needs the whole chain. Images that lie in one folder find one another, otherwise `--parent`
names the one below. `dsnap merge` turns a chain into one full image. The hashes can
come from the full image itself or from its small `.dsh` sidecar, so a
differential run does not need the full image to be reachable. A *restore*
always does.

---

## Desktop interface

`dsnap-gui` shows every disk as a card: its name on top, below it the partitions
side by side, coloured by what they are for (files blue, starting the computer purple,
recovery teal, Linux orange), how full they are, and what is free. *Read again* takes in disks
that were plugged in later; a restore target then has to be picked anew. It is one
file that needs nothing installed.

* **Back up:** click partitions, or *Whole disk* for all of it, on one disk or
  several. Partitions of one disk go into **one** image together with the
  partition table. If Windows is chosen without the partitions it starts from, the
  interface offers to add them. The folder and the start button stay in view at the
  bottom, with a field for the name of each disk's image; left empty, it is named
  after the disk and the time. A file that is already there is not written over. Options:
  compression, password, parts, files to leave out, differential against an
  earlier image, bad sectors, and a check afterwards (on by default).
* **Restore:** choose an image and see the disk inside it, with what was not
  backed up greyed. Bring back the whole disk with its structure, one partition,
  or the table alone, onto a disk, a partition or a file, fitted to another size if
  you want. Targets that cannot be used say why. The image is checked first, and
  writing starts only after the target's name has been typed; if another disk
  has taken its place in the meantime, nothing is written.
* **Check:** an image on its own, or against the disk it came from.
* **As a drive:** the files of an image in the file manager, see
  [An image as a drive](#an-image-as-a-drive).

A running job can be stopped, and closing the window asks first. The language
follows the system (German or English; `DSNAP_LANG=de|en` forces one). `--demo` shows
invented disks and does nothing.

Schedules, rotation, upload, clone, merging, key files and taking out single files are on the command line only.

> **How far this is proven:** 53 tests cover the choices, the jobs against
> files, clicks on a disk, and the drawing of every page with invented disks.
> Backing up and restoring real or virtual disks *through the interface* has not
> been tried; the engine below it is the one the VHDX runs used.

---

## What this does not do

Stated plainly, because these are things the original tool offers:

* **`.sna` images are only for looking into.** They cannot be restored,
  verified or written, see [Images of Drive Snapshot](#images-of-drive-snapshot-sna).
* **No writing to a mounted image.** On Linux only its files are shown, not the disk; `dsnap export`
  writes a plain raw image, for `mount -o loop,ro`.
* **No restoring the running system volume.** Windows will not let you,
  and neither will `dsnap`. Restore it from the rescue system, see
  [Restoring the system disk](#restoring-the-system-disk).
* **No resizing of file systems.** `--fit` and `--grow` change partitions only.
* **No clone onto a smaller disk** in one step; go through an image and `--fit`.
* Encrypted images and `.dsh` sidecars store unkeyed BLAKE3 hashes of the
  plaintext. That reveals which blocks are identical and allows a guess at
  known content. The block *data* is still encrypted.

---

## Tests

```
cargo test --workspace
```

On a test machine, `DSNAP_VIRTUAL_ONLY=1` makes `dsnap` refuse to write to any
device that is not a virtual disk (a VHD or VHDX on Windows, a loop device on
Linux). It is a safety net for test runs, not a security boundary.

436 tests on Windows, 426 on Linux. Only on Windows (27): thirteen shadow-copy tests,
four about device paths, locked volumes and virtual disks, one that keeps a partition table
off a volume, two about names and compression only Windows knows, six about mounting with WinFsp, and one that has
the Task Scheduler check the task definitions; only on Linux: eight tests of the LVM snapshot logic against
stand-in commands, two telling disk names from partition and device-mapper
names, one reading mount points with blanks, one pinning mounted file systems
on their partitions, one reading drive names as udev notes them, two about mounting
unmounted file systems again, one telling who is behind `sudo` for a mounted image, and one that mounts through
the program. Tests that need WinFsp or FUSE say `NOT TESTED` and pass where it is missing. (The two lists were compared with `cargo test -- --list`
on both sides.) The engine's source and target are an abstraction over "a
thing with bytes at offsets", so the whole test suite runs against ordinary
files — **no test can touch a real disk**, which for a disk imager is a
property worth having on purpose.

Covered: round trips for every codec; sources that are not a whole number
of blocks; split images, including that stale parts from a larger earlier
run are removed and that a byte-sized part limit is refused; encryption,
including that a wrong password is rejected and that plaintext does not
survive into the image; differential backups against both an image and a
sidecar, and the refusal of a mismatched parent; detection of a damaged
block; recovery from a damaged header via the footer; cancellation
leaving no partial image; the NTFS `$Bitmap` reader against a hand-built
NTFS volume, including a fragmented MFT; the shadow-copy vtable and structure
layout and error mapping (the service itself needs Administrator rights and
is left to the VHDX script); the partitions of an image being listed and taken
out one at a time (unaligned starts, logical partitions, 4 KiB sectors, a
differential encrypted split image), the table written on its own, a disk
fitted onto a smaller and a larger one and the refusals leaving the target as
it was (`tests/partition_restore.rs`), and the same through the program
itself (`crates/dsnap-cli/tests/parts.rs`); the backup of a mounted whole disk with a stand-in for the
shadow copy service (which source each byte and each bitmap comes from, the
partition tail, refusals, and that the copies are released); and the
interface's worker-thread layer, including that
"verify after writing" really verifies and that Stop really stops; files taken out of images of real volumes and compared with SHA-256 sums that
do not come from `dsnap` (`tests/extract.rs`: ext2 and ext4 made by `mke2fs`,
FAT made by `mkfs.vfat` and `mcopy`, an exFAT volume and a Windows-formatted
NTFS volume written by the Linux kernel's drivers, with compressed files);
exclusion changing nothing but the clusters of the excluded files
(`tests/exclude.rs`); simulated bad sectors (`tests/bad_sectors.rs`); and the
FAT12/16/32 and exFAT readers against hand-built volumes (16 tests, in
`tests/fat_map.rs`; a further one keeps a BitLocker boot sector from being read
as a partition table). Their geometries are chosen so the obvious mistakes
land in another block: a data area that starts mid-block, packed FAT12
entries, a FAT32 entry with its reserved nibble set, a stale FAT copy when
mirroring is off, exFAT files with no FAT chain, a root directory spread
over two clusters, 4 KiB sectors, and volumes the reader must refuse to
trust. Four deliberate bugs were put into the readers one at a time to see
that the tests catch them.

Validated by hand against real ext4 file systems built with `mkfs.ext4`,
on both Windows and Linux: backed up used-clusters-only, verified,
restored, and checked with `e2fsck -fn`. The 2 GiB case has thirteen
`BLOCK_UNINIT` groups, which is what caught `dsnap` silently dropping
their backup superblocks. An image written on Windows was read and
verified on Linux.

A note on "identical": a used-clusters-only image does not hold free space.
A restore leaves those areas of the target as they are, or fills them with
zeros under `--write-free`; either way they need not match the original.
The file system and every file in it are identical; the rubbish left behind
by deleted files is not, by design. `dsnap compare` therefore compares the
blocks the backup captured and reports the free ones as skipped.

### Backing up a whole disk

A disk carries no file system of its own, only a table saying where the
volumes are. `dsnap` reads that table — MBR, including logical partitions
inside an extended one, or GPT, falling back to the backup header at the
end of the disk when the primary one's CRC does not match — and then asks
**each partition's own file system** which clusters are in use, exactly as
it would for that volume on its own.

The table is trusted only when it adds up. A partition that runs past the
end of the disk, partitions that overlap, or an entry at sector 0 make the
whole disk be read instead of clipping the table. An extended partition whose
chain of logical partitions cannot be followed is read in full. Dynamic
disks (LDM) are read in full, because the boot sector at the start of such a
partition describes only its first volume. 4096-byte sectors are handled: GPT
by finding its header, MBR from the device's own geometry, or for an image
file by which sector size makes the partitions' file systems appear; if that
is not clear, the disk is read in full rather than guessed at. A hybrid MBR
is reported as such, and what only the MBR describes is read too.

What travels with the image:

* the table, the area before the first partition (where a boot loader
  lives), the entry array, and the backup table in the final sectors;
* per partition, only the blocks its file system reports as used;
* the whole of any partition whose file system cannot be read — being slow
  is acceptable, losing data is not.

Space belonging to no partition is not read at all. That is where the
saving comes from: a 223 GiB disk holding 2 GiB of files is 2 GiB of work,
not 223 GiB of reading to discover zeros.

`dsnap list` names the disks as `HD1`, `HD2`, … alongside the volumes, with
the drive letters that live on each, so a whole-disk backup can be found
rather than guessed at. How a disk with mounted volumes is read is described
under [A whole disk while Windows is running](#a-whole-disk-while-windows-is-running). Restoring one locks and dismounts every volume on
the target disk — a disk handle is not a volume handle, so locking the disk
itself would fail — and afterwards asks Windows to re-read the partition
table, without which a restored layout stays invisible until a rescan.

### The last few bytes of a Windows volume

A partition is usually a little larger than the file system on it. NTFS
covers `total_clusters * cluster_size` and keeps its **backup boot sector**
in the tail beyond that. By default the file system driver clips every
handle to its own extent: writes there are refused, and — worse — reads
come back as *zero bytes*, which a naive reader turns into zeros in the
image without noticing.

`dsnap` sends `FSCTL_ALLOW_EXTENDED_DASD_IO` on both the read and the write
handle, which lifts that boundary. Measured on a 512 MiB NTFS volume: the
partition is 535 756 800 bytes, the file system covers 130 799 clusters of
4 096 bytes = 535 752 704, and without the ioctl the final 4 096 bytes are
unreachable in both directions. With it, the image's last sector is the
real backup boot sector (`EB 52 90 "NTFS"`, signature `AA55`).

Should a device refuse the ioctl, `dsnap` does not paper over it:

* a backup warns that the tail reads as zeros and is not in the image, and
  a short read on a device is an error rather than silent zero-fill;
* a restore finishes and warns, naming the bytes it could not write,
  keeping whatever is already there.

### Comparing against a shadow-copy image

`dsnap compare` reads the **live** volume. An image taken through a shadow
copy is a frozen point in time, so comparing the two will routinely report
differences, and none of them mean the image is bad:

* NTFS keeps writing its journal (`$LogFile`), the MFT and the cluster
  bitmap while the machine runs;
* the shadow copy itself occupies space on the volume. Its copy-on-write
  diff area lives in `System Volume Information`, is allocated while the
  snapshot exists, and is freed when it is released. A snapshot image
  therefore contains those clusters as used data, while the live volume has
  them free again afterwards. On a 512 MiB test volume that was 32 MiB —
  measured, not estimated.

Use `compare` the way it is meant: against an image taken with `--no-vss`,
and run it right after the backup. Even then, note that a *mounted* NTFS
volume rewrites its journal while it merely sits there — an idle 512 MiB
test volume showed exactly one differing block a minute later, and it was
the `$LogFile` block. A difference confined to the journal is expected; a
difference in file data is not. Against a shadow-copy image use `verify`
instead, which checks the image against its own per-block hashes and needs
no volume at all.

### What the tests cannot reach

These need rights the test suite deliberately does not take, so no test
covers them. Verified **by hand** instead, on Windows 11 against a
512 MiB NTFS VHDX (see the recipe below):

* reading a raw volume, including the partition tail;
* writing a raw volume — restored, `chkdsk` clean, and all file hashes
  identical to the originals;
* creating a shadow copy and releasing it — `vssadmin list shadows` showed
  none left behind;
* Ctrl+C during a backup — the partial image was removed.

FAT and exFAT were run on Windows-formatted VHDX files (17 December,
`dsnap-test\fat-test.ps1`, log `fat-test-20261217-155605.log`): FAT32 (152,304
clusters), FAT16 (50,874), a small FAT of 3,538 clusters, which by the cluster
count is FAT12 -- Windows and dsnap report only "FAT" -- and exFAT. For
each: the volume backed up while idle and verified, the whole disk backed up
offline (31-43 of 200-600 blocks read, the reader's map in use), files and free
space destroyed, the partition table cleared, restored with `--write-free`,
then layout unchanged, every file hash identical and `chkdsk` exit 0. The
write-free restore matters: without it a block wrongly skipped as free would
keep its old bytes and pass unnoticed. The image of the single-volume backup
was not restored; that run proves that path for backing up and verifying only. Restoring a
single image onto a FAT32 and an exFAT volume first worked on 22 December
(`bitlocker-test.ps1`), after a fix: both refuse the flush after the last
write, so the disk under them is flushed instead.

A whole disk was verified the same way on a USB SSD (GPT, three NTFS
partitions plus MSR): backed up while offline, the files then destroyed and
the free space overwritten, the partition table cleared, and restored.
Partition offsets unchanged, all twelve file hashes identical, `chkdsk`
clean.

The same disk was then imaged **while its three volumes were mounted** and
being written to: one shadow copy per volume, the rest read from the disk. The
image held 61 of the 600 files a background job had written by the end, all
complete; after restoring, layout and all fifteen test files were identical and
`chkdsk` found nothing. The last sector of each partition in the image is the
genuine NTFS backup boot sector, equal to the first one.

Three real defects turned up only in the offline runs, none of which any test could
reach: a volume handle was asked for `metadata()` first, which fails on a
volume and sank every backup; a refused write of the partition tail failed
the whole restore; and the tail read back as zeros, so images lacked the
backup boot sector.

Still unverified:

* **Linux block devices** are proven on loop devices in WSL, not on physical
  disks. `dsnap-test/linux-loop-test.sh` passed in full on 18 December (27
  checks): whole-device ext4 with 512 and 4096 byte sectors, MBR with logical
  partitions (also on 4096 byte sectors), single partition nodes, GPT with
  ext4, swap, XFS and Btrfs (the latter two mounted and written, compared file
  by file), a real md RAID1 member (metadata 1.0) and an LVM physical volume.
* **LVM snapshots** are proven on loop devices in WSL (kernel 6.18):
  `dsnap-test/linux-snapshot-test.sh` passed in full on 22 December. A mounted
  ext4 (by all three kinds of path), XFS, Btrfs and a thin volume were written
  to after the snapshot was taken; each restored copy checked clean and held
  exactly the files from before. A snapshot that ran full, a group without
  free space, Ctrl+C, SIGTERM and SIGHUP left no image and no snapshot; after
  `kill -9` the next run named what was left. A backup of a disk, or of a
  physical volume on a whole device, with mounted volumes on what it takes is
  refused (on 28 December also checked: one partition of a disk with the others
  mounted, with 512 and 4096 byte sectors, LVM and Btrfs across two of them); a
  physical volume on a partition is read with a warning. A restore is refused
  onto a mounted logical volume, a device or partition with something mounted
  from it or on top of it, and a disk holding one.
* **XFS** is read from its free-space trees. It is read in full when the log
  is not clean (not unmounted), with an external log or realtime
  section, or if any checksum or count does not add up. **Btrfs** is read at
  the level of allocated chunks (single device, CRC-32C, `single` or `DUP`);
  anything else is read in full. Both are tested against images made by
  `mkfs.xfs` and `mkfs.btrfs`, and against used ones: a multi-level XFS tree,
  a dirty XFS log and a used Btrfs.
  **F2FS and ReiserFS** are recognised and read **in full**. **RAID members (md), LVM physical volumes and LUKS
  volumes** are always read in full, found before any file-system signature.
* **FAT and exFAT beyond what `fat-test.ps1` covered** (below): volumes
  that are nearly full, 4 KiB sectors, a volume Windows flags dirty, and a
  FAT12/16 volume restored from a single-volume image.
* **Dynamic disks (LDM)** are read in full, but `diskpart` refuses to make one
  on a VHDX, so this has no hardware run; restoring one is untested.
* **Why a volume lock sometimes fails** (seen once in two runs, on a backup and
  on a restore; see above).
* **LVM snapshots beyond loop devices:** real disks, a root volume, another
  distribution, RAID, cached or striped volumes, groups over several physical
  volumes, the thin pool limit and the retry of a busy removal (unit tests
  only), and the GUI on Linux.
* **Parts of the shadow copy code:** a system disk outside a virtual machine,
  and the time a killed run's copy lives on a
  different machine (371, 395 and 436 s were measured here).
* **A whole disk backed up while mounted, beyond the runs above:** a system
  disk on real hardware (in a virtual machine see
  [Restoring the system disk](#restoring-the-system-disk)). 4 KiB sectors have run on VHDX disks only.
* **BitLocker** beyond the VHDX runs above: real disks, BitLocker To Go, TPM
  protectors, a system volume, and a restore onto a single locked volume.
* **A shadow copy of the system volume**, and restoring a system volume.

A safe first real test. Do **not** use a USB stick: Windows reports
removable media as such and VSS refuses it, so the
shadow-copy path would never be exercised. Use a throwaway VHDX instead —
its volume appears as a fixed disk, and it is the only safe way to test
restoring onto a real device. In an **elevated** `diskpart`:

```
create vdisk file=D:\dsnap-test\t.vhdx maximum=512 type=expandable
attach vdisk
create partition primary
format fs=ntfs quick label=DSNAPTEST
assign letter=X
exit
```

Put a few files on `X:`, then, in an elevated terminal:

```powershell
vssadmin list shadows
```

```powershell
dsnap backup X: D:\dsnap-test\X.dsna -T --no-vss
```

```powershell
dsnap compare D:\dsnap-test\X.dsna X:
```

```powershell
dsnap backup X: D:\dsnap-test\X2.dsna -T
```

```powershell
vssadmin list shadows
```

The last command must show no shadow copy left over: `dsnap` releases its
own on exit. Press Ctrl+C during a long backup once as well, and check
that no `.dsna` is left behind.

Only once all of that is clean, test the device restore — this **erases
`X:`**, which is why it belongs on a VHDX and nowhere else:

```powershell
dsnap restore D:\dsnap-test\X.dsna X: --yes-overwrite-device
```

```powershell
chkdsk X:
```

Clean up with `detach vdisk` in `diskpart` and delete the `.vhdx`.

On Linux the same applies to a loop device: `truncate -s 512M t.img`,
`sudo losetup -fP t.img`, `sudo mkfs.ext4 /dev/loopN`, then run against
`/dev/loopN` and `sudo losetup -d /dev/loopN` afterwards.

---

## Releases

Every push to `main` and every pull request builds and tests on Windows, Linux
and NixOS. A merge into `release` does the same and then publishes the version
that `Cargo.toml` names as `v<version>`. Raise that version first: a version
that is already published is refused.

---

## Licence

MIT OR Apache-2.0.
