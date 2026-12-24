//! Files out of images. The volumes are real ones, and the sums to compare
//! with come from other programs (`dsnap-test/make-file-fixtures.sh` and
//! `make-ntfs-fixture.py`).

mod common;
use common::realfs::load;
use common::*;

use dsnap_core::backup::{backup, BackupOptions, ParentSource};
use dsnap_core::extract::{ExtractOptions, ExtractReport, FileTree};
use dsnap_core::{image, partitions};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

fn opts() -> BackupOptions {
    BackupOptions {
        block_size: 64 * 1024,
        ..Default::default()
    }
}

/// Back `bytes` up into `name` and return the image's path.
fn imaged(dir: &Path, name: &str, bytes: &[u8], opts: &BackupOptions) -> PathBuf {
    let src = dir.join(format!("{name}.img"));
    std::fs::write(&src, bytes).unwrap();
    let image = dir.join(format!("{name}.dsna"));
    backup(src.to_str().unwrap(), &image, opts, &mut |_| true).unwrap();
    std::fs::remove_file(src).unwrap();
    image
}

fn extract(image: &Path, partition: Option<u32>, path: &str, to: &Path) -> ExtractReport {
    let mut img = image::open_with_parent(image, None, None).unwrap();
    let mut tree = FileTree::open(&mut img, partition).unwrap();
    tree.extract(path, to, &ExtractOptions::default(), &mut |_, _| true)
        .unwrap()
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn sums_of(dir: &Path) -> BTreeMap<String, String> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, String>) {
        for e in std::fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                walk(root, &p, out);
            } else {
                let name = p.strip_prefix(root).unwrap().to_str().unwrap();
                let sum = hex(&Sha256::digest(std::fs::read(&p).unwrap()));
                out.insert(name.replace('\\', "/"), sum);
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(dir, dir, &mut out);
    out
}

fn expected(fixture: &str) -> BTreeMap<String, String> {
    let p = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(format!("{fixture}.sha256"));
    std::fs::read_to_string(p)
        .unwrap()
        .lines()
        .map(|l| (l[66..].to_string(), l[..64].to_string()))
        .collect()
}

/// Everything out of the volume, compared with what the other program says.
fn check(fixture: &str) -> ExtractReport {
    let dir = tempfile::tempdir().unwrap();
    let image = imaged(dir.path(), "v", &load(fixture), &opts());
    let to = dir.path().join("out");
    let report = extract(&image, None, "/", &to);
    assert!(report.is_complete(), "{:?}", report.failed);
    let (got, want) = (sums_of(&to), expected(fixture));
    assert!(want.len() > 30);
    for (name, sum) in &want {
        assert_eq!(got.get(name), Some(sum), "{fixture}: {name}");
    }
    assert_eq!(got.len(), want.len());
    assert_eq!(report.files as usize, want.len());
    report
}

#[test]
fn ext4_with_inline_data_and_holes() {
    let r = check("files-ext4-inline");
    let mut links = r.links.clone();
    links.sort();
    assert_eq!(links[0], ("/longlink".into(), "x".repeat(100)));
    assert_eq!(links[1], ("/shortlink".into(), "dir/sub".into()));
}

#[test]
fn ext2_with_indirect_blocks() {
    check("files-ext2-1k");
}

#[test]
fn fat12_16_and_32() {
    for f in ["files-fat12", "files-fat16", "files-fat32"] {
        check(f);
    }
}

#[test]
fn one_file_and_one_directory_by_path() {
    let dir = tempfile::tempdir().unwrap();
    let image = imaged(dir.path(), "v", &load("files-fat16"), &opts());
    let to = dir.path().join("a");
    // As a Windows user would write it, and with the wrong case.
    let r = extract(
        &image,
        None,
        r"X:\D\unterverzeichnis\Fragmented File.bin",
        &to,
    );
    assert_eq!((r.files, r.dirs), (1, 0));
    assert_eq!(
        sums_of(&to)["fragmented file.bin"],
        expected("files-fat16")["d/Unterverzeichnis/fragmented file.bin"]
    );
    let to = dir.path().join("b");
    let r = extract(&image, None, "/many", &to);
    assert_eq!((r.files, r.dirs), (30, 1));
    assert!(to.join("many/mm2").is_file());

    let mut img = image::open_with_parent(&image, None, None).unwrap();
    let mut tree = FileTree::open(&mut img, None).unwrap();
    let e = tree.lookup("/d/nothing").unwrap_err().to_string();
    assert!(e.contains("/d/nothing is not on this volume"), "{e}");
    // ext tells upper and lower case apart.
    let image = imaged(dir.path(), "e", &load("files-ext2-1k"), &opts());
    let mut img = image::open_with_parent(&image, None, None).unwrap();
    let mut tree = FileTree::open(&mut img, None).unwrap();
    assert!(tree.lookup("/dir/sub").is_ok());
    assert!(tree.lookup("/DIR/sub").is_err());
}

#[test]
fn a_partition_of_a_disk_and_a_differential() {
    let dir = tempfile::tempdir().unwrap();
    let fat = load("files-fat12");
    let ext = load("files-ext2-1k");
    let second = 2048 + (fat.len() / SECTOR) as u64;
    let build = |fat: &[u8]| {
        let size = (second as usize + 2048) * SECTOR + ext.len();
        build_gpt_disk_of(size, &[(2048, fat), (second, &ext)])
    };
    let full = imaged(dir.path(), "full", &build(&fat), &opts());

    let r = extract(&full, Some(1), "/", &dir.path().join("p1"));
    assert_eq!(r.files as usize, expected("files-fat12").len());
    assert_eq!(sums_of(&dir.path().join("p1")), expected("files-fat12"));
    extract(&full, Some(2), "/", &dir.path().join("p2"));
    assert_eq!(sums_of(&dir.path().join("p2")), expected("files-ext2-1k"));

    let mut img = image::open_with_parent(&full, None, None).unwrap();
    let e = FileTree::open(&mut img, None).err().unwrap().to_string();
    assert!(e.contains("--partition") && e.contains("1, 2"), "{e}");
    let mut img = image::open_with_parent(&full, None, None).unwrap();
    assert!(FileTree::open(&mut img, Some(3)).is_err());

    // Change one byte of a file; everything else comes from the parent.
    let mut changed = fat.clone();
    let at = changed.windows(3).position(|w| w == b"low").unwrap();
    changed[at] = b'L';
    let diff = imaged(
        dir.path(),
        "diff",
        &build(&changed),
        &BackupOptions {
            parent: Some(ParentSource::Image(full.clone())),
            ..opts()
        },
    );
    let mut img = image::open_with_parent(&diff, None, None).unwrap();
    assert!(
        FileTree::open(&mut img, Some(1)).is_err(),
        "no parent given"
    );
    let mut img = image::open_with_parent(&diff, Some(&full), None).unwrap();
    let mut tree = FileTree::open(&mut img, Some(1)).unwrap();
    let to = dir.path().join("d");
    tree.extract("/d", &to, &ExtractOptions::default(), &mut |_, _| true)
        .unwrap();
    assert_eq!(std::fs::read(to.join("d/low.txt")).unwrap(), b"Low");
    assert_eq!(std::fs::read(to.join("d/SHORT.TXT")).unwrap(), b"hi");
}

#[test]
fn existing_files_stay_unless_told_otherwise() {
    let dir = tempfile::tempdir().unwrap();
    let image = imaged(dir.path(), "v", &load("files-fat12"), &opts());
    let to = dir.path().join("out");
    std::fs::create_dir_all(to.join("d")).unwrap();
    std::fs::write(to.join("d/low.txt"), b"mine").unwrap();
    let r = extract(&image, None, "/d", &to);
    assert_eq!(r.failed.len(), 1, "{:?}", r.failed);
    assert_eq!(r.failed[0].0, "/d/low.txt");
    assert!(!r.is_complete());
    assert_eq!(std::fs::read(to.join("d/low.txt")).unwrap(), b"mine");
    assert_eq!(std::fs::read(to.join("d/SHORT.TXT")).unwrap(), b"hi");

    let mut img = image::open_with_parent(&image, None, None).unwrap();
    let mut tree = FileTree::open(&mut img, None).unwrap();
    let r = tree
        .extract(
            "/d",
            &to,
            &ExtractOptions { overwrite: true },
            &mut |_, _| true,
        )
        .unwrap();
    assert!(r.is_complete());
    assert_eq!(std::fs::read(to.join("d/low.txt")).unwrap(), b"low");
}

/// A cluster the allocation map calls free is not in the image. A file that
/// uses it all the same -- a damaged volume -- must fail, not come out with
/// zeros in it.
#[test]
fn a_file_in_space_called_free_is_not_made_up() {
    let dir = tempfile::tempdir().unwrap();
    let mut v = load("files-ext2-1k");
    // The last block of `big` lies far from everything else; clear the whole
    // block bitmap of its group.
    let tail = b"\x07\0\0\0\xdb\x05\0\0"; // file 7, page 1499
    let at = v.windows(8).position(|w| w == tail).unwrap();
    let group = (at / 1024 - 1) / 8192;
    let desc = 2 * 1024 + group * 32;
    let bitmap = u32::from_le_bytes(v[desc..desc + 4].try_into().unwrap()) as usize;
    let bit = at / 1024 - 1 - group * 8192;
    // 64 KiB around it, so that a whole block of the image counts as free.
    let first = (at / 65536 * 64).max(1) - 1 - group * 8192;
    assert!((first..first + 64).contains(&bit));
    for b in first..first + 64 {
        v[bitmap * 1024 + b / 8] &= !(1 << (b % 8));
    }
    let image = imaged(dir.path(), "v", &v, &opts());
    let to = dir.path().join("out");
    let r = extract(&image, None, "/", &to);
    let failed: Vec<&str> = r.failed.iter().map(|f| f.0.as_str()).collect();
    // The directory `dir` lies there too, and must not pass for empty.
    assert_eq!(failed, ["/big", "/dir"], "{:?}", r.failed);
    assert!(r.failed[0].1.contains("not in the image"));
    assert!(r.failed[1].1.contains("does not hold it"));
    assert!(!to.join("big").exists());
    assert!(to.join("inline50").exists());
}

#[test]
fn damaged_volumes_give_errors_not_panics() {
    for f in ["files-fat12", "files-ext2-1k", "files-ext4-inline"] {
        let good = load(f);
        let mut x = 7u32;
        for _ in 0..25 {
            let mut v = good.clone();
            let used = v.iter().rposition(|&b| b != 0).unwrap();
            let span = used.min(400_000);
            for _ in 0..60 {
                x = x.wrapping_mul(1664525).wrapping_add(1013904223);
                // Mostly the metadata at the front; never the boot fields.
                let at = 1536 + (x as usize >> 4) % (span - 1536);
                v[at] = v[at].wrapping_add((x >> 24) as u8 | 1);
            }
            let mut src = Bytes(&v);
            let Ok(mut vol) = dsnap_core::files::Volume::open(&mut src) else {
                continue;
            };
            let mut todo = vec![vol.root()];
            let mut steps = 0;
            while let Some(d) = todo.pop() {
                steps += 1;
                if steps > 200 {
                    break;
                }
                for n in vol.list(&mut src, &d).unwrap_or_default() {
                    if n.kind == dsnap_core::files::NodeKind::Dir {
                        todo.push(n);
                    } else if let Ok(data) = vol.data(&mut src, &n) {
                        if data.size < 50 << 20 {
                            let _ = data.read(&mut src, &mut |_, _| Ok(()));
                        }
                    }
                }
            }
        }
    }
}

struct Bytes<'a>(&'a [u8]);

impl dsnap_core::fsmap::ReadAt for Bytes<'_> {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> dsnap_core::Result<()> {
        buf.fill(0);
        let from = (offset as usize).min(self.0.len());
        let n = buf.len().min(self.0.len() - from);
        buf[..n].copy_from_slice(&self.0[from..from + n]);
        Ok(())
    }
    fn size(&self) -> u64 {
        self.0.len() as u64
    }
}

/// Written by the Linux kernel's driver: a directory of 700 files with every
/// third deleted, files grown in turns, and one whose end was never written.
#[test]
fn exfat() {
    check("files-exfat");
}

fn ntfs_fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/files-ntfs.dsna")
}

/// Formatted by Windows, written by the Linux kernel's driver: compressed
/// files, a file with so many extents that it needs an attribute list, a
/// directory of several blocks, a hard link and a symbolic link. The image
/// was written by this program; the sums were not.
#[test]
fn ntfs() {
    let dir = tempfile::tempdir().unwrap();
    let to = dir.path().join("out");
    let r = extract(&ntfs_fixture(), None, "/", &to);
    assert!(r.is_complete(), "{:?}", r.failed);
    assert_eq!(sums_of(&to), expected("files-ntfs"));
    assert_eq!(r.files, 480);
    assert_eq!(r.links, [("/symlink".into(), r"docs\one-page.bin".into())]);
}

#[test]
fn damaged_ntfs_gives_errors_not_panics() {
    use dsnap_core::files::{NodeKind, Volume};
    use dsnap_core::fsmap::ReadAt;
    /// Flips bytes on the way.
    struct Noise<'a>(partitions::ImageView<'a>, u64);
    impl ReadAt for Noise<'_> {
        fn read_at(&mut self, at: u64, buf: &mut [u8]) -> dsnap_core::Result<()> {
            self.0.read_at(at, buf)?;
            for (i, b) in buf.iter_mut().enumerate() {
                let h = (at + i as u64 + self.1).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 40;
                // Leave the boot sector, and the places the fixups guard.
                if at + i as u64 > 8192 && h % 400 == 0 && (i % 512) < 510 {
                    *b ^= (h >> 9) as u8 | 1;
                }
            }
            Ok(())
        }
        fn size(&self) -> u64 {
            self.0.size()
        }
    }
    let mut img = image::open_with_parent(&ntfs_fixture(), None, None).unwrap();
    let mut listed = 0;
    for seed in 0..60 {
        let mut src = Noise(partitions::ImageView::new(&mut img).unwrap(), seed);
        let Ok(mut vol) = Volume::open(&mut src) else {
            continue;
        };
        let mut todo = vec![vol.root()];
        for _ in 0..30 {
            let Some(d) = todo.pop() else { break };
            for n in vol.list(&mut src, &d).unwrap_or_default() {
                listed += 1;
                let _ = vol.stat(&mut src, &n);
                if n.kind == NodeKind::Dir {
                    todo.push(n);
                } else if let Ok(data) = vol.data(&mut src, &n) {
                    if data.size < 1 << 20 {
                        let _ = data.read(&mut src, &mut |_, _| Ok(()));
                    }
                }
            }
        }
    }
    assert!(listed > 0, "nothing got past the first checks");
}

/// exFAT notes how much of a file was ever written; what lies behind that
/// on the disk is somebody else's old data and must not come out.
#[test]
fn exfat_old_data_behind_the_written_part_stays_hidden() {
    let dir = tempfile::tempdir().unwrap();
    let mut v = load("files-exfat");
    let start: Vec<u8> = b"valid".repeat(1000);
    let at = v.windows(5000).position(|w| w == start).unwrap();
    assert!(v[at + 5000..at + 100_000].iter().all(|&b| b == 0));
    // The driver rounds the written part up to a sector.
    v[at + 5120..at + 100_000].fill(0xAA);
    let image = imaged(dir.path(), "v", &v, &opts());
    let to = dir.path().join("out");
    extract(&image, None, "/prealloc.bin", &to);
    assert_eq!(
        sums_of(&to)["prealloc.bin"],
        expected("files-exfat")["prealloc.bin"]
    );
}

/// A long name left over from a deleted file does not belong to the short
/// name that happens to follow it.
#[test]
fn fat_long_names_need_the_right_checksum() {
    let dir = tempfile::tempdir().unwrap();
    let mut v = load("files-fat12");
    let short = v.windows(11).position(|w| w == b"FRAGME~1BIN").unwrap();
    v[short..short + 11].copy_from_slice(b"OTHER   BIN");
    let image = imaged(dir.path(), "v", &v, &opts());
    let to = dir.path().join("out");
    extract(&image, None, "/d/Unterverzeichnis", &to);
    assert!(to.join("Unterverzeichnis/OTHER.BIN").is_file());
}
