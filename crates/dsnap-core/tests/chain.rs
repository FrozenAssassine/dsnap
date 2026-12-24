//! Differentials that build on differentials, and merging them.

use dsnap_core::backup::{backup, BackupOptions, ParentSource};
use dsnap_core::codec::Codec;
use dsnap_core::image::{self, ImageReader};
use dsnap_core::merge::{merge, MergeOptions};
use dsnap_core::restore::{restore, RestoreOptions};
use dsnap_core::verify::verify;
use dsnap_core::Error;
use std::path::{Path, PathBuf};

const BS: usize = 4096;

/// Full, first and second differential of a disk that changes in between.
/// `states[n]` is the disk as image `n` saw it.
struct Chain {
    dir: tempfile::TempDir,
    images: Vec<PathBuf>,
    states: Vec<Vec<u8>>,
}

fn build(password: Option<&str>, by_hashes: bool) -> Chain {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("disk.img");
    // The last block is short.
    let mut data: Vec<u8> = (0..20 * BS + 512).map(|i| (i / 7) as u8 | 1).collect();
    data[3 * BS..5 * BS].fill(0);
    let mut c = Chain {
        dir,
        images: Vec::new(),
        states: Vec::new(),
    };
    for step in 0..3u8 {
        match step {
            1 => {
                data[BS..2 * BS].fill(0x11); // changed once
                data[7 * BS..8 * BS].fill(0x12); // and again later
                data[3 * BS..4 * BS].fill(0x13); // zeros become data
                data[9 * BS..10 * BS].fill(0); // data becomes zeros
            }
            2 => {
                data[7 * BS..8 * BS].fill(0x22);
                data[3 * BS..4 * BS].fill(0); // and zeros again
                data[20 * BS..].fill(0x23);
            }
            _ => {}
        }
        std::fs::write(&src, &data).unwrap();
        let image = c.dir.path().join(format!("{step}.dsna"));
        let parent = c.images.last().map(|p: &PathBuf| {
            if by_hashes {
                ParentSource::Hashes(PathBuf::from(format!("{}.dsh", p.display())))
            } else {
                ParentSource::Image(p.clone())
            }
        });
        let opts = BackupOptions {
            block_size: BS as u32,
            password: password.map(String::from),
            parent,
            ..Default::default()
        };
        backup(src.to_str().unwrap(), &image, &opts, &mut |_| true).unwrap();
        c.images.push(image);
        c.states.push(data.clone());
    }
    c
}

fn restored(image: &Path, parent: Option<&Path>, password: Option<&str>) -> Result<Vec<u8>, Error> {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out.img");
    let opts = RestoreOptions {
        parent: parent.map(Path::to_path_buf),
        password: password.map(String::from),
        verify_blocks: true,
        ..Default::default()
    };
    restore(image, out.to_str().unwrap(), &opts, &mut |_| true)?;
    Ok(std::fs::read(out).unwrap())
}

#[test]
fn every_link_restores_the_disk_as_it_saw_it() {
    for by_hashes in [false, true] {
        let c = build(None, by_hashes);
        let [full, one, two] = &c.images[..] else {
            unreachable!()
        };
        assert_eq!(restored(full, None, None).unwrap(), c.states[0]);
        assert_eq!(restored(one, Some(full), None).unwrap(), c.states[1]);
        // Only the direct parent is named; the full image is found beside it.
        assert_eq!(restored(two, Some(one), None).unwrap(), c.states[2]);
        // Naming the wrong one is noticed.
        assert!(matches!(
            restored(two, Some(full), None),
            Err(Error::ParentMismatch { .. })
        ));
        // Programs that only know full parents must refuse the last link.
        let version = |p: &Path| std::fs::read(p).unwrap()[8];
        assert_eq!([version(full), version(one), version(two)], [1, 1, 2]);
    }
}

#[test]
fn a_chain_with_a_missing_link_is_refused_and_verified_as_far_as_it_goes() {
    let c = build(None, false);
    let [full, one, two] = &c.images[..] else {
        unreachable!()
    };
    let away = tempfile::tempdir().unwrap();
    std::fs::rename(full, away.path().join("0.dsna")).unwrap();
    assert!(matches!(
        restored(two, Some(one), None),
        Err(Error::ParentMissing { .. })
    ));
    let v = verify(two, Some(one), None, &mut |_| true).unwrap();
    assert!(v.is_ok());
    // 21 blocks; two were zeros and one became zeros, and three changed
    // ones are in the two images at hand (1, 7, 20).
    assert_eq!(v.blocks_needing_parent, 21 - 3 - 3);
    // Beside the image itself will do as well.
    std::fs::rename(
        away.path().join("0.dsna"),
        c.dir.path().join("renamed.dsna"),
    )
    .unwrap();
    std::fs::rename(one, away.path().join("one.dsna")).unwrap();
    assert_eq!(
        restored(two, Some(&away.path().join("one.dsna")), None).unwrap(),
        c.states[2]
    );
}

#[test]
fn a_merged_image_stands_alone_and_keeps_its_children() {
    for (password, codec) in [(None, None), (Some("secret"), Some(Codec::Deflate))] {
        let c = build(password, false);
        let [full, one, two] = &c.images[..] else {
            unreachable!()
        };
        let before: Vec<Vec<u8>> = c.images.iter().map(|p| std::fs::read(p).unwrap()).collect();
        let options = |parent: &Path| MergeOptions {
            parent: Some(parent.to_path_buf()),
            password: password.map(String::from),
            codec,
            write_hash_file: true,
            ..Default::default()
        };
        let out = c.dir.path().join("merged.dsna");
        let r = merge(two, &out, &options(one), &mut |_| true).unwrap();
        assert_eq!(r.inputs, [two.clone(), one.clone(), full.clone()]);
        assert_eq!(restored(&out, None, password).unwrap(), c.states[2]);
        // Protected as they were, with a key of its own.
        let key = |p: &Path| {
            let m = ImageReader::open(p, password).unwrap().metadata().clone();
            m.encryption.map(|e| (e.salt, e.nonce_prefix))
        };
        assert_eq!(key(&out).is_some(), password.is_some());
        assert!(password.is_none() || key(&out) != key(two));

        // The middle of the chain replaced by its merged form: the last link
        // still finds what it was taken against.
        let middle = c.dir.path().join("middle.dsna");
        merge(one, &middle, &options(full), &mut |_| true).unwrap();
        assert_eq!(restored(two, Some(&middle), password).unwrap(), c.states[2]);

        // Nothing it was made of has changed, and none can be written over.
        for (p, b) in c.images.iter().zip(&before) {
            assert!(std::fs::read(p).unwrap() == *b);
            assert!(merge(two, p, &options(one), &mut |_| true).is_err());
            assert!(std::fs::read(p).unwrap() == *b);
        }
        assert!(merge(full, &out, &options(one), &mut |_| true).is_err());
    }
}

/// Damage in an old image must not end up in a new one that looks sound.
#[test]
fn merging_a_damaged_image_leaves_nothing_behind() {
    let c = build(None, false);
    let mut b = std::fs::read(&c.images[0]).unwrap();
    b[4096 + 10] ^= 0xFF;
    std::fs::write(&c.images[0], b).unwrap();
    let out = c.dir.path().join("merged.dsna");
    let opts = MergeOptions {
        parent: Some(c.images[1].clone()),
        ..Default::default()
    };
    assert!(merge(&c.images[2], &out, &opts, &mut |_| true).is_err());
    assert!(!out.exists());
}

#[test]
fn a_backup_never_writes_over_what_it_reads() {
    let c = build(None, false);
    let src = c.dir.path().join("disk.img");
    let full = std::fs::read(&c.images[0]).unwrap();
    let opts = BackupOptions {
        block_size: BS as u32,
        parent: Some(ParentSource::Image(c.images[0].clone())),
        ..Default::default()
    };
    let e = backup(src.to_str().unwrap(), &c.images[0], &opts, &mut |_| true);
    assert!(e.unwrap_err().to_string().contains("previous backup"));
    assert!(std::fs::read(&c.images[0]).unwrap() == full);
    // Nor over what the previous backup builds on itself.
    for parent in [
        ParentSource::Image(c.images[2].clone()),
        ParentSource::Hashes(PathBuf::from(format!("{}.dsh", c.images[2].display()))),
    ] {
        let opts = BackupOptions {
            block_size: BS as u32,
            parent: Some(parent),
            ..Default::default()
        };
        for below in &c.images {
            let e = backup(src.to_str().unwrap(), below, &opts, &mut |_| true);
            assert!(e.is_err(), "{}", below.display());
        }
    }
    assert!(std::fs::read(&c.images[0]).unwrap() == full);
    let plain = BackupOptions::default();
    let e = backup(src.to_str().unwrap(), &src, &plain, &mut |_| true);
    assert!(e.unwrap_err().to_string().contains("source"));
    assert_eq!(std::fs::read(&src).unwrap(), c.states[2]);
}

#[test]
fn images_are_found_by_what_they_are_not_by_name() {
    let c = build(Some("pw"), false);
    let found = image::images_in(c.dir.path());
    assert_eq!(found.len(), 3);
    let id = found[1].1.image_id.clone();
    std::fs::write(c.dir.path().join("0junk.dsna"), b"DSNAPIMG nothing").unwrap();
    let p = image::find_image(&id, &[&c.images[0]]).unwrap();
    assert_eq!(p.file_name().unwrap(), "1.dsna");
    assert_eq!(image::find_parent(&c.images[2]), Some(p));
    assert!(image::find_image("none", &[&c.images[0]]).is_none());
}

/// What an older image had to leave out is still told apart from real zeros.
#[test]
fn merging_keeps_what_was_left_out() {
    let c = build(None, false);
    // An excluded range cannot come out of a plain file without a file
    // system, so put it into the metadata of the full image's reader by hand.
    let mut img = ImageReader::open(&c.images[0], None).unwrap();
    assert!(img.metadata().excluded.is_empty());
    drop(img);
    let lost = [(BS as u64, 2 * BS as u64), (12 * BS as u64 + 5, 100)];
    img = ImageReader::open(&c.images[1], None).unwrap();
    img.attach_parent({
        let mut p = ImageReader::open(&c.images[0], None).unwrap();
        p.metadata_mut().unreadable = lost.to_vec();
        p
    })
    .unwrap();
    // Block 1 was read again by the differential; block 2 and 12 were not.
    let (unreadable, _) = dsnap_core::merge::lost_in_chain(&img, BS as u64);
    assert_eq!(unreadable, [(2 * BS as u64, BS as u64), lost[1]]);
}
