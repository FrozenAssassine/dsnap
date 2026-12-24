//! Images as drives. The first half asks the part both systems share; the
//! second half mounts for real, where the driver is there to do it.
#![cfg(any(windows, target_os = "linux"))]

mod common;
use common::realfs::load;
use common::*;

use dsnap_core::backup::{backup, BackupOptions, ParentSource};
use dsnap_core::extract::file_volumes;
use dsnap_core::files::NodeKind;
use dsnap_core::fsmap::FsKind;
use dsnap_core::image;
use dsnap_core::mount::{mount, Browser, Report, ROOT};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const ALL: [&str; 6] = [
    "files-fat12",
    "files-fat16",
    "files-fat32",
    "files-exfat",
    "files-ext2-1k",
    "files-ext4-inline",
];

fn opts() -> BackupOptions {
    BackupOptions {
        block_size: 64 * 1024,
        ..Default::default()
    }
}

fn imaged(dir: &Path, name: &str, bytes: &[u8], opts: &BackupOptions) -> PathBuf {
    let src = dir.join(format!("{name}.img"));
    std::fs::write(&src, bytes).unwrap();
    let image = dir.join(format!("{name}.dsna"));
    backup(src.to_str().unwrap(), &image, opts, &mut |_| true).unwrap();
    std::fs::remove_file(src).unwrap();
    image
}

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

fn expected(name: &str) -> BTreeMap<String, String> {
    std::fs::read_to_string(fixture(&format!("{name}.sha256")))
        .unwrap()
        .lines()
        .map(|l| (l[66..].to_string(), l[..64].to_string()))
        .collect()
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn quiet() -> Report {
    Box::new(|_, _| {})
}

fn browse(image: &Path, partition: Option<u32>) -> Browser {
    let img = image::open_with_parent(image, None, None).unwrap();
    Browser::open(img, partition, quiet()).unwrap()
}

/// Every file, read in pieces that fit neither clusters nor units.
fn sums(b: &Browser) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let mut todo = vec![(ROOT, String::new())];
    while let Some((dir, path)) = todo.pop() {
        for e in b.list(dir).unwrap() {
            let path = format!("{path}{}", e.name);
            match e.kind {
                NodeKind::Dir => todo.push((e.id, format!("{path}/"))),
                NodeKind::File => {
                    let mut sum = Sha256::new();
                    let mut at = 0;
                    loop {
                        let piece = b.read(e.id, at, 77_777).unwrap();
                        if piece.is_empty() {
                            break;
                        }
                        at += piece.len() as u64;
                        sum.update(&piece);
                    }
                    assert_eq!(at, e.size, "{path}");
                    out.insert(path, hex(&sum.finalize()));
                }
                _ => {}
            }
        }
    }
    out
}

#[test]
fn every_file_comes_out_as_it_went_in() {
    let dir = tempfile::tempdir().unwrap();
    for f in ALL {
        let image = imaged(dir.path(), f, &load(f), &opts());
        assert_eq!(sums(&browse(&image, None)), expected(f), "{f}");
    }
    let b = browse(&fixture("files-ntfs.dsna"), None);
    assert_eq!(sums(&b), expected("files-ntfs"));
}

/// Compressed files, holes and data kept in the file record included.
#[test]
fn any_piece_of_a_file_is_the_same_as_in_the_whole() {
    let dir = tempfile::tempdir().unwrap();
    let ext = imaged(dir.path(), "e", &load("files-ext4-inline"), &opts());
    for image in [fixture("files-ntfs.dsna"), ext] {
        let b = browse(&image, None);
        let mut seed = 1u64;
        let mut next = |n: u64| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            (seed >> 33) % n.max(1)
        };
        let mut todo = vec![ROOT];
        while let Some(dir) = todo.pop() {
            for e in b.list(dir).unwrap() {
                if e.kind == NodeKind::Dir {
                    todo.push(e.id);
                }
                if e.kind != NodeKind::File {
                    continue;
                }
                let whole = b.read(e.id, 0, e.size as usize).unwrap();
                for _ in 0..6 {
                    let at = next(e.size + 10);
                    let len = next(200_000) as usize;
                    let end = whole.len().min(at as usize + len);
                    let want = whole.get(at as usize..end).unwrap_or(&[]);
                    let got = b.read(e.id, at, len).unwrap();
                    assert!(got == want, "{} at {at}, {len} bytes", e.name);
                }
            }
        }
    }
}

fn find(b: &Browser, path: &str) -> u64 {
    path.split('/').fold(ROOT, |at, part| {
        b.child(at, part).unwrap().expect("it is there").id
    })
}

#[test]
fn what_was_left_out_of_the_backup_is_an_error_and_is_reported_once() {
    let dir = tempfile::tempdir().unwrap();
    let image = imaged(
        dir.path(),
        "x",
        &load("files-fat16"),
        &BackupOptions {
            exclude: vec!["fragmented file.bin".into()],
            ..opts()
        },
    );
    let said = Arc::new(Mutex::new(Vec::new()));
    let to = said.clone();
    let img = image::open_with_parent(&image, None, None).unwrap();
    let report: Report = Box::new(move |f, why| to.lock().unwrap().push(format!("{f}: {why}")));
    let b = Browser::open(img, None, report).unwrap();
    let id = find(&b, "d/Unterverzeichnis/fragmented file.bin");
    assert!(b.check(id).is_err());
    assert!(b.read(id, 0, 10).is_err());
    let said = said.lock().unwrap();
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(
        said[0].starts_with("/d/Unterverzeichnis/fragmented file.bin: it was left out"),
        "{said:?}"
    );
    // The rest is not affected.
    assert_eq!(
        b.read(find(&b, "d/SHORT.TXT"), 0, 10).unwrap(),
        b"hi".to_vec()
    );
}

/// `big` in the ext fixture, with one sector of it noted as unreadable.
#[test]
fn an_unreadable_place_fails_there_and_only_there() {
    let dir = tempfile::tempdir().unwrap();
    let v = load("files-ext2-1k");
    let tail = b"\x07\0\0\0\xdb\x05\0\0"; // file 7, page 1499
    let at = v.windows(8).position(|w| w == tail).unwrap() as u64;
    let image = imaged(dir.path(), "v", &v, &opts());
    let mut img = image::open_with_parent(&image, None, None).unwrap();
    img.metadata_mut().unreadable = vec![(at, 512)];
    let b = Browser::open(img, None, quiet()).unwrap();
    let id = find(&b, "big");
    let size = b.entry(id).unwrap().size;
    assert!(b.check(id).is_ok());
    assert!(b.read(id, 0, 100_000).is_ok());
    let e = b.read(id, size - 100_000, 100_000).unwrap_err().to_string();
    assert!(e.contains("unreadable at backup time"), "{e}");
}

#[test]
fn a_disk_wants_a_partition_and_a_differential_its_parent() {
    let dir = tempfile::tempdir().unwrap();
    let (fat, ext) = (load("files-fat12"), load("files-ext2-1k"));
    let second = 2048 + (fat.len() / SECTOR) as u64;
    let size = (second as usize + 2048) * SECTOR + ext.len();
    let build = |fat: &[u8]| build_gpt_disk_of(size, &[(2048, fat), (second, &ext)]);
    let locked = BackupOptions {
        password: Some("geheim".into()),
        ..opts()
    };
    let full = imaged(dir.path(), "full", &build(&fat), &locked);
    let open = |i: &Path, parent: Option<&Path>, n| {
        let img = image::open_with_parent(i, parent, Some("geheim")).unwrap();
        Browser::open(img, n, quiet())
    };
    let mut img = image::open_with_parent(&full, None, Some("geheim")).unwrap();
    let found: Vec<_> = file_volumes(&mut img)
        .unwrap()
        .iter()
        .map(|v| (v.partition, v.file_system))
        .collect();
    assert_eq!(
        found,
        [(Some(1), FsKind::Fat.name()), (Some(2), FsKind::Ext.name())]
    );
    let e = open(&full, None, None).err().unwrap().to_string();
    assert!(e.contains("--partition"), "{e}");
    assert_eq!(
        sums(&open(&full, None, Some(2)).unwrap()),
        expected("files-ext2-1k")
    );

    let mut changed = fat.clone();
    let at = changed.windows(3).position(|w| w == b"low").unwrap();
    changed[at] = b'L';
    let diff = imaged(
        dir.path(),
        "diff",
        &build(&changed),
        &BackupOptions {
            parent: Some(ParentSource::Image(full.clone())),
            ..locked
        },
    );
    assert!(open(&diff, None, Some(1)).is_err());
    let b = open(&diff, Some(&full), Some(1)).unwrap();
    assert_eq!(b.read(find(&b, "d/low.txt"), 0, 9).unwrap(), b"Low");
}

/// Whether this machine can mount. If not, the test says so and passes.
fn can_mount() -> bool {
    #[cfg(windows)]
    let ok = dsnap_core::mount::available().is_ok();
    #[cfg(not(windows))]
    let ok = Path::new("/dev/fuse").exists()
        && ["/usr/bin/fusermount3", "/bin/fusermount3"]
            .iter()
            .any(|p| Path::new(p).exists());
    if !ok {
        eprintln!("NOT TESTED: this machine has no driver to mount with");
    }
    ok
}

fn place(dir: &Path) -> Option<PathBuf> {
    // On Windows a free letter is taken.
    if cfg!(windows) {
        return None;
    }
    let p = dir.join("mnt");
    std::fs::create_dir_all(&p).unwrap();
    Some(p)
}

fn sums_of(root: &Path) -> BTreeMap<String, String> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, String>) {
        for e in std::fs::read_dir(dir).unwrap() {
            let e = e.unwrap();
            let p = e.path();
            if e.file_type().unwrap().is_dir() {
                walk(root, &p, out);
            } else if e.file_type().unwrap().is_file() {
                let name = p.strip_prefix(root).unwrap().to_str().unwrap();
                if ["symlink", "longlink", "shortlink"].contains(&name) {
                    continue; // Windows sees a file that will not open.
                }
                let data = std::fs::read(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()));
                let sum = hex(&Sha256::digest(data));
                out.insert(name.replace('\\', "/"), sum);
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

#[test]
fn mounted_files_are_what_they_were() {
    if !can_mount() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let mut images = vec![(fixture("files-ntfs.dsna"), "files-ntfs")];
    for f in ALL {
        // Names differing only in case are told apart on Linux alone.
        images.push((imaged(dir.path(), f, &load(f), &opts()), f));
    }
    for (image, name) in images {
        let img = image::open_with_parent(&image, None, None).unwrap();
        let m = mount(img, None, place(dir.path()).as_deref(), quiet()).unwrap();
        let root = root_of(m.point());
        assert!(m.is_alive());
        assert_eq!(sums_of(&root), expected(name), "{name}");
        drop(m);
        let left = std::fs::read_dir(&root).map(|d| d.count()).unwrap_or(0);
        assert_eq!(left, 0, "{name}: still there");
    }
}

fn root_of(point: &Path) -> PathBuf {
    if cfg!(windows) {
        PathBuf::from(format!("{}\\", point.display()))
    } else {
        point.to_path_buf()
    }
}

#[test]
fn a_mounted_image_cannot_be_written_to_and_goes_away_with_files_open() {
    if !can_mount() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let img = image::open_with_parent(&fixture("files-ntfs.dsna"), None, None).unwrap();
    let m = mount(img, None, place(dir.path()).as_deref(), quiet()).unwrap();
    let root = root_of(m.point());
    let big = root.join("docs/deep/er/and/deeper/big.bin");
    assert!(std::fs::write(root.join("new.txt"), b"x").is_err());
    assert!(std::fs::OpenOptions::new().write(true).open(&big).is_err());
    assert!(std::fs::remove_file(&big).is_err());
    assert!(std::fs::rename(&big, root.join("x")).is_err());
    assert!(std::fs::create_dir(root.join("newdir")).is_err());
    assert!(std::fs::metadata(root.join("nothing here")).is_err());

    let whole = std::fs::read(&big).unwrap();
    assert_eq!(whole.len(), 3_000_001);
    let mut f = std::fs::File::open(&big).unwrap();
    f.seek(SeekFrom::Start(1_234_567)).unwrap();
    let mut piece = vec![0; 4321];
    f.read_exact(&mut piece).unwrap();
    assert!(piece == whole[1_234_567..1_234_567 + 4321]);
    #[cfg(target_os = "linux")]
    assert_eq!(
        std::fs::read(root.join("symlink")).unwrap(),
        std::fs::read(root.join("docs/one-page.bin")).unwrap()
    );
    // A link is never followed out of the image.
    #[cfg(windows)]
    assert!(std::fs::read(root.join("symlink")).is_err());
    drop(m);
    assert!(std::fs::metadata(&big).is_err());
    drop(f);
}
