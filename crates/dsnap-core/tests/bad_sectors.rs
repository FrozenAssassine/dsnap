//! A disk with bad sectors, from the backup to the files.

mod common;
use common::realfs::load;
use common::*;

use dsnap_core::backup::{backup_with_host, BackupOptions, BackupReport};
use dsnap_core::extract::{ExtractOptions, FileTree};
use dsnap_core::fsmap::ReadAt;
use dsnap_core::image::ImageReader;
use dsnap_core::livedisk::{DiskHost, Frozen, MountedVolume};
use dsnap_core::verify::verify;
use dsnap_core::{Error, Result};
use std::path::Path;

/// A partition whose sectors `bad` cannot be read.
struct Faulty {
    data: Vec<u8>,
    bad: Vec<u64>,
}

impl ReadAt for Faulty {
    fn read_at(&mut self, at: u64, buf: &mut [u8]) -> Result<()> {
        let end = at + buf.len() as u64;
        if self.bad.iter().any(|s| s * 512 < end && at < (s + 1) * 512) {
            let code = if cfg!(windows) { 23 } else { 5 };
            return Err(Error::from(std::io::Error::from_raw_os_error(code)));
        }
        buf.fill(0);
        let n = buf.len().min(self.data.len() - at as usize);
        buf[..n].copy_from_slice(&self.data[at as usize..at as usize + n]);
        Ok(())
    }
    fn size(&self) -> u64 {
        self.data.len() as u64
    }
}

struct Host(Vec<u8>, Vec<u64>);

impl DiskHost for Host {
    fn mounted_volumes(&mut self, _: &Path) -> Option<Vec<MountedVolume>> {
        Some(vec![MountedVolume {
            name: "X:".into(),
            extent: Some((2048 * 512, self.0.len() as u64)),
        }])
    }
    fn can_freeze(&self) -> bool {
        true
    }
    fn freeze(&mut self, _: &str) -> Result<Frozen> {
        let reader = Faulty {
            data: self.0.clone(),
            bad: self.1.clone(),
        };
        Ok(Frozen::from_reader(reader, "", ()))
    }
}

fn run(dir: &Path, volume: &[u8], bad: &[u64], skip: bool) -> Result<BackupReport> {
    let disk = build_gpt_disk_of(volume.len() + 4096 * SECTOR, &[(2048, volume)]);
    let src = dir.join("disk.img");
    std::fs::write(&src, disk).unwrap();
    backup_with_host(
        src.to_str().unwrap(),
        &dir.join("x.dsna"),
        &BackupOptions {
            block_size: 65536,
            skip_bad_sectors: skip,
            retries: 1,
            ..Default::default()
        },
        &mut |_| true,
        &mut Host(volume.to_vec(), bad.to_vec()),
    )
}

#[test]
fn everything_but_the_bad_sectors_is_saved_and_the_file_is_named() {
    let dir = tempfile::tempdir().unwrap();
    let v = load("files-ext2-1k");
    // Two sectors in the middle of the file `big`.
    // It has a second name.
    let page = b"\x07\0\0\0\xf4\x01\0\0"; // file 7, page 500
    let at = v.windows(8).position(|w| w == page).unwrap() as u64;
    let bad = [at / 512, at / 512 + 1];

    // Refused by default, and nothing is left behind.
    let e = run(dir.path(), &v, &bad, false).unwrap_err().to_string();
    assert!(e.contains("--skip-bad-sectors"), "{e}");
    assert!(!dir.path().join("x.dsna").exists());

    let r = run(dir.path(), &v, &bad, true).unwrap();
    let place = (2048 * 512 + at, 1024);
    assert_eq!(r.unreadable, [place]);
    let log = std::fs::read_to_string(r.bad_sector_log.unwrap()).unwrap();
    assert!(log.contains(&format!("{}", place.0)), "{log}");

    let image = dir.path().join("x.dsna");
    let checked = verify(&image, None, None, &mut |_| true).unwrap();
    assert!(checked.is_ok());
    assert_eq!(checked.lost_at_backup, 1024);

    let mut img = ImageReader::open(&image, None).unwrap();
    let mut tree = FileTree::open(&mut img, None).unwrap();
    let to = dir.path().join("out");
    let r = tree
        .extract("/", &to, &ExtractOptions::default(), &mut |_, _| true)
        .unwrap();
    assert_eq!(r.damaged, ["/big", "/dir/hardlink"]);
    assert!(r.failed.is_empty() && !r.is_complete());
    let got = std::fs::read(to.join("big")).unwrap();
    let mut want: Vec<u8> = (0..1500u32)
        .flat_map(|page| {
            let mut unit = [0x5A; 16];
            unit[..8].copy_from_slice(&[7u32.to_le_bytes(), page.to_le_bytes()].concat());
            unit.repeat(256)
        })
        .collect();
    want.truncate(1500 * 4096 - 123);
    want[500 * 4096..500 * 4096 + 1024].fill(0);
    assert!(got == want);

    // The next image, without errors, takes the old log away.
    let r = run(dir.path(), &v, &[], true).unwrap();
    assert!(r.bad_sector_log.is_none());
    assert!(!dir.path().join("x.dsna.bad-sectors.txt").exists());
}

#[test]
fn an_unreadable_allocation_map_means_reading_everything() {
    let dir = tempfile::tempdir().unwrap();
    let v = load("files-ext2-1k");
    let bitmap = u32::from_le_bytes(v[2048..2052].try_into().unwrap()) as u64;
    let r = run(dir.path(), &v, &[bitmap * 2], true).unwrap();
    assert!(!r.used_blocks_only);
    assert_eq!(r.progress.blocks_unallocated, 0);
    assert_eq!(r.unreadable, [(2048 * 512 + bitmap * 1024, 512)]);
}

/// A directory with a hole in it has lost entries without a trace; that has
/// to be said.
#[test]
fn a_directory_on_a_bad_sector_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    let v = load("files-ext2-1k");
    let name = b"file with a longish name 123";
    let at = v.windows(name.len()).position(|w| w == name).unwrap() as u64;
    run(dir.path(), &v, &[at / 1024 * 2, at / 1024 * 2 + 1], true).unwrap();
    let mut img = ImageReader::open(&dir.path().join("x.dsna"), None).unwrap();
    let mut tree = FileTree::open(&mut img, None).unwrap();
    let to = dir.path().join("out");
    let r = tree
        .extract("/dir/sub", &to, &ExtractOptions::default(), &mut |_, _| {
            true
        })
        .unwrap();
    assert!(r.files < 300);
    assert!(!r.is_complete(), "{r:?}");
}
