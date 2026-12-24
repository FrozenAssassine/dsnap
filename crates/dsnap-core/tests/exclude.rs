//! Leaving files out by name: the ones meant are zeros, and nothing else
//! has changed.

mod common;
use common::realfs::load;
use common::*;

use dsnap_core::backup::{backup, BackupOptions, BackupReport, ParentSource};
use dsnap_core::exclude::{find, Pattern, Ranges};
use dsnap_core::extract::{ExtractOptions, FileTree};
use dsnap_core::files::{NodeKind, Volume};
use dsnap_core::fsmap::ReadAt;
use dsnap_core::image::{self, ImageReader};
use dsnap_core::partitions::ImageView;
use dsnap_core::restore::{restore, RestoreOptions};
use dsnap_core::verify::{compare_with_source, verify};
use std::path::Path;

fn run(dir: &Path, bytes: &[u8], exclude: &[&str], parent: Option<&str>) -> BackupReport {
    let src = dir.join("src.img");
    std::fs::write(&src, bytes).unwrap();
    let opts = BackupOptions {
        block_size: 4096,
        exclude: exclude.iter().map(|s| s.to_string()).collect(),
        parent: parent.map(|p| ParentSource::Image(dir.join(p))),
        ..Default::default()
    };
    let out = dir.join(if parent.is_some() { "d.dsna" } else { "x.dsna" });
    backup(src.to_str().unwrap(), &out, &opts, &mut |_| true).unwrap()
}

fn restored(dir: &Path, before: &[u8]) -> Vec<u8> {
    let out = dir.join("restored.img");
    // Something is there already, as on a disk that was in use.
    std::fs::write(&out, before).unwrap();
    restore(
        &dir.join("x.dsna"),
        out.to_str().unwrap(),
        &RestoreOptions {
            verify_blocks: true,
            ..Default::default()
        },
        &mut |_| true,
    )
    .unwrap();
    std::fs::read(out).unwrap()
}

/// Every volume, one big file left out: after a restore the volume differs
/// from the original in that file's clusters and nowhere else.
#[test]
fn only_the_excluded_file_becomes_zeros() {
    for (fixture, pattern, path) in [
        (
            "files-fat12",
            "frag*.bin",
            "/d/Unterverzeichnis/fragmented file.bin",
        ),
        (
            "files-fat32",
            r"\D\unter*\*",
            "/d/Unterverzeichnis/fragmented file.bin",
        ),
        ("files-exfat", "/frag/f0.bin", "/frag/f0.bin"),
        ("files-ext2-1k", "/holes", "/holes"),
        ("files-ext4-inline", "holes", "/holes"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let v = load(fixture);
        let report = run(dir.path(), &v, &[pattern], None);
        assert_eq!(report.excluded_files, 1, "{fixture}: {:?}", report.warnings);
        assert!(report.excluded_bytes > 100_000, "{fixture}");

        let mut img = ImageReader::open(&dir.path().join("x.dsna"), None).unwrap();
        let ranges = Ranges::new(img.metadata().excluded.clone());
        assert_eq!(ranges.total(), report.excluded_bytes);
        let mut want = v.clone();
        ranges.blank(0, &mut want);
        assert!(want != v);
        // The file's own clusters, as the volume has them, are the ranges.
        let mut tree = FileTree::open(&mut img, None).unwrap();
        let to = dir.path().join("out");
        let r = tree
            .extract("/", &to, &ExtractOptions::default(), &mut |_, _| true)
            .unwrap();
        assert_eq!(r.failed.len(), 1, "{fixture}: {:?}", r.failed);
        assert_eq!(r.failed[0].0, path);
        assert!(r.failed[0].1.contains("--exclude"));

        // Onto zeros, and onto a target full of old data.
        for before in [vec![0u8; v.len()], vec![0xAA; v.len()]] {
            let got = restored(dir.path(), &before);
            for (i, (g, w)) in got.iter().zip(&want).enumerate() {
                if g != w {
                    // Free space keeps what was there; it is not written.
                    assert_eq!(*g, before[i], "{fixture} at {i}");
                    assert!(!ranges.covers(i as u64, 1), "{fixture}: old data at {i}");
                }
            }
        }

        let src = dir.path().join("src.img");
        let c = compare_with_source(
            &dir.path().join("x.dsna"),
            src.to_str().unwrap(),
            None,
            None,
            &mut |_| true,
        )
        .unwrap();
        assert!(c.is_identical(), "{fixture}: {:?}", c.differing_blocks);
        assert!(
            verify(&dir.path().join("x.dsna"), None, None, &mut |_| true)
                .unwrap()
                .is_ok()
        );
    }
}

#[test]
fn on_a_partition_and_in_a_differential() {
    let dir = tempfile::tempdir().unwrap();
    let fat = load("files-fat12");
    let disk = build_gpt_disk_of(fat.len() + 4096 * SECTOR, &[(2048, &fat)]);
    let r = run(dir.path(), &disk, &["frag*", "nothing.sys"], None);
    assert_eq!(r.excluded_files, 1);
    let missing: Vec<&String> = r
        .warnings
        .iter()
        .filter(|w| w.contains("matched no file"))
        .collect();
    assert_eq!(missing.len(), 1);
    assert!(missing[0].contains("nothing.sys"));

    // The excluded file changing is no change.
    let mut img = ImageReader::open(&dir.path().join("x.dsna"), None).unwrap();
    let (at, len) = img.metadata().excluded[0];
    assert!(at >= 2048 * SECTOR as u64);
    let mut changed = disk.clone();
    changed[at as usize..(at + len) as usize].fill(0x77);
    let r = run(dir.path(), &changed, &["frag*"], Some("x.dsna"));
    assert_eq!(r.progress.bytes_stored, 0);
    // Without the pattern it is back.
    let r = run(dir.path(), &changed, &[], Some("x.dsna"));
    assert!(r.progress.bytes_stored > 0);
    let mut d = image::open_with_parent(
        &dir.path().join("d.dsna"),
        Some(&dir.path().join("x.dsna")),
        None,
    )
    .unwrap();
    let mut got = vec![0u8; len as usize];
    ImageView::new(&mut d)
        .unwrap()
        .read_at(at, &mut got)
        .unwrap();
    assert!(got.iter().all(|&b| b == 0x77));
    let mut tree = FileTree::open(&mut img, None).unwrap();
    assert!(tree.lookup("/d/low.txt").is_ok());
}

#[test]
fn a_volume_that_cannot_be_searched_is_backed_up_whole_and_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let mut junk = vec![0u8; 1 << 20];
    junk[5000..9000].fill(3);
    let r = run(dir.path(), &junk, &["x"], None);
    assert!(r.warnings.iter().any(|w| w.contains("had no effect")));
    assert_eq!(restored(dir.path(), &vec![0; junk.len()]), junk);
}

struct Blanked<'a>(ImageView<'a>, Ranges);

impl ReadAt for Blanked<'_> {
    fn read_at(&mut self, at: u64, buf: &mut [u8]) -> dsnap_core::Result<()> {
        self.0.read_at(at, buf)?;
        self.1.blank(at, buf);
        Ok(())
    }
    fn size(&self) -> u64 {
        self.0.size()
    }
}

/// On NTFS, where one file can hide in many places: everything left out but
/// three files, and those still read as before. The directories do too.
#[test]
fn ntfs_keeps_all_but_the_excluded() {
    let image = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/files-ntfs.dsna");
    let mut img = ImageReader::open(&image, None).unwrap();
    let texts: Vec<String> = ["*.log", r"\frag\f?.bin", "many", "tiny.bin", "$MFT", "$*"]
        .map(String::from)
        .to_vec();
    let patterns: Vec<Pattern> = texts
        .iter()
        .map(|t| Pattern::parse(t, "F:").unwrap())
        .collect();
    let mut view = ImageView::new(&mut img).unwrap();
    let found = find(&mut view, &texts, &patterns, &Default::default()).unwrap();
    // 466 of 700 in `many`, two in `frag`, one log. `tiny.bin` has another
    // name that is not matched, and the file system's own files are safe.
    // Those in `many` are so small that they lie in the MFT.
    assert_eq!(found.files, 2 + 1, "{:?}", found.warnings);
    let said = found.warnings.join("\n");
    assert!(said.contains("466 matching file(s) are so small"), "{said}");
    assert!(
        said.contains("tiny.bin is in the image all the same"),
        "{said}"
    );
    assert!(said.contains("$MFT matched no file"), "{said}");
    // 2 * 600 pages, and the compressed log takes less than its 929838.
    let total = found.ranges.total();
    assert!(
        (1200 * 4096 + 100_000..1200 * 4096 + 929_838).contains(&total),
        "{total}"
    );

    let mut names = 0;
    let mut contents: Vec<Vec<u8>> = Vec::new();
    for ranges in [Ranges::default(), found.ranges.clone()] {
        let mut src = Blanked(ImageView::new(&mut img).unwrap(), ranges);
        let mut vol = Volume::open(&mut src).unwrap();
        let mut all = Vec::new();
        let mut todo = vec![vol.root()];
        while let Some(d) = todo.pop() {
            for n in vol.list(&mut src, &d).unwrap() {
                names += 1;
                let left_out = n.name.starts_with("a rather")
                    || n.name.ends_with(".log")
                    || n.name == "f0.bin"
                    || n.name == "f2.bin";
                match n.kind {
                    NodeKind::Dir if !n.internal => todo.push(n),
                    NodeKind::File if !n.internal && !left_out => {
                        let n = vol.stat(&mut src, &n).unwrap();
                        if n.kind == NodeKind::File {
                            all.extend(
                                vol.data(&mut src, &n)
                                    .unwrap()
                                    .to_vec(&mut src, 1 << 26)
                                    .unwrap(),
                            );
                        }
                    }
                    _ => {}
                }
            }
        }
        contents.push(all);
    }
    assert!(contents[0].len() > 9 << 20 && names > 960);
    assert!(contents[0] == contents[1]);
}
