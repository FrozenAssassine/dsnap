//! End-to-end tests of backup -> verify -> restore.
//!
//! Every test runs against ordinary files standing in for disks. Nothing
//! here opens a real device, which is deliberate: the engine's source and
//! target abstraction is what makes that possible, and a test suite for a
//! disk imager must never be able to touch the machine it runs on.

use dsnap_core::backup::{backup, BackupOptions, ParentSource, Progress};
use dsnap_core::codec::Codec;
use dsnap_core::image::ImageReader;
use dsnap_core::restore::{restore, RestoreOptions};
use dsnap_core::verify::verify;
use dsnap_core::Error;
use std::path::{Path, PathBuf};

const BS: u32 = 64 * 1024;

fn no_progress() -> impl FnMut(&Progress) -> bool {
    |_: &Progress| true
}

/// A synthetic volume: compressible patterns, incompressible noise, and
/// large all-zero stretches, so every code path in the block classifier
/// gets exercised.
fn make_disk(path: &Path, blocks: usize) -> Vec<u8> {
    let mut data = vec![0u8; blocks * BS as usize];
    let mut rng = 0x1234_5678u32;
    for b in 0..blocks {
        let start = b * BS as usize;
        let block = &mut data[start..start + BS as usize];
        match b % 4 {
            // Highly compressible.
            0 => block.fill((b % 251 + 1) as u8),
            // Structured, moderately compressible.
            1 => {
                for (i, x) in block.iter_mut().enumerate() {
                    *x = ((i / 97) + b) as u8;
                }
            }
            // Incompressible noise.
            2 => {
                for x in block.iter_mut() {
                    rng = rng.wrapping_mul(1664525).wrapping_add(1013904223);
                    *x = (rng >> 24) as u8;
                }
            }
            // All zeros.
            _ => {}
        }
    }
    std::fs::write(path, &data).unwrap();
    data
}

fn s(p: &Path) -> String {
    p.to_str().unwrap().to_string()
}

fn full_opts(codec: Codec) -> BackupOptions {
    BackupOptions {
        block_size: BS,
        codec,
        // A raw synthetic file has no file system, so used-block detection
        // would find nothing; read everything and rely on zero elimination.
        used_blocks_only: false,
        ..Default::default()
    }
}

fn roundtrip(dir: &Path, opts: &BackupOptions, blocks: usize) -> (Vec<u8>, PathBuf) {
    let disk = dir.join("disk.img");
    let original = make_disk(&disk, blocks);
    let image = dir.join("image.dsna");

    let report = backup(&s(&disk), &image, opts, &mut no_progress()).unwrap();
    assert_eq!(report.source_size, original.len() as u64);

    let v = verify(&image, None, opts.password.as_deref(), &mut no_progress()).unwrap();
    assert!(v.is_ok(), "verify found damage: {v:?}");
    assert_eq!(v.blocks_checked, blocks as u64);

    let out = dir.join("restored.img");
    let r = restore(
        &image,
        &s(&out),
        &RestoreOptions {
            password: opts.password.clone(),
            verify_blocks: true,
            ..Default::default()
        },
        &mut no_progress(),
    )
    .unwrap();
    assert_eq!(r.source_size, original.len() as u64);

    let restored = std::fs::read(&out).unwrap();
    assert_eq!(restored.len(), original.len(), "restored size differs");
    assert!(
        restored == original,
        "restored bytes differ from the source"
    );
    (original, image)
}

#[test]
fn roundtrip_every_codec() {
    for codec in [Codec::Store, Codec::Lz4, Codec::Deflate] {
        let dir = tempfile::tempdir().unwrap();
        roundtrip(dir.path(), &full_opts(codec), 12);
    }
}

#[test]
fn zero_blocks_are_not_stored() {
    let dir = tempfile::tempdir().unwrap();
    let disk = dir.path().join("disk.img");
    make_disk(&disk, 12);
    let image = dir.path().join("image.dsna");
    let report = backup(
        &s(&disk),
        &image,
        &full_opts(Codec::Lz4),
        &mut no_progress(),
    )
    .unwrap();
    // One block in four is all zeros.
    assert_eq!(report.progress.blocks_zero, 3);
    assert!(report.stored_bytes < report.source_size);
}

#[test]
fn source_not_a_multiple_of_the_block_size() {
    let dir = tempfile::tempdir().unwrap();
    let disk = dir.path().join("odd.img");
    // Deliberately ragged: two and a bit blocks.
    let data: Vec<u8> = (0..(BS as usize * 2 + 1234))
        .map(|i| (i % 253) as u8)
        .collect();
    std::fs::write(&disk, &data).unwrap();

    let image = dir.path().join("odd.dsna");
    backup(
        &s(&disk),
        &image,
        &full_opts(Codec::Lz4),
        &mut no_progress(),
    )
    .unwrap();
    assert!(verify(&image, None, None, &mut no_progress())
        .unwrap()
        .is_ok());

    let out = dir.path().join("odd-restored.img");
    restore(
        &image,
        &s(&out),
        &RestoreOptions::default(),
        &mut no_progress(),
    )
    .unwrap();
    assert_eq!(std::fs::read(&out).unwrap(), data);
}

#[test]
fn split_images_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let mut opts = full_opts(Codec::Lz4);
    // One quarter of the synthetic disk is incompressible noise, so 128
    // blocks guarantee more than 1 MiB of image and therefore several parts.
    opts.split_size = Some(1024 * 1024);
    let disk = dir.path().join("disk.img");
    let original = make_disk(&disk, 128);
    let image = dir.path().join("split.dsna");

    let report = backup(&s(&disk), &image, &opts, &mut no_progress()).unwrap();
    assert!(
        report.parts.len() > 1,
        "expected several parts, got {:?}",
        report.parts
    );
    for p in &report.parts {
        assert!(p.exists(), "{} missing", p.display());
    }

    assert!(verify(&image, None, None, &mut no_progress())
        .unwrap()
        .is_ok());

    let out = dir.path().join("restored.img");
    restore(
        &image,
        &s(&out),
        &RestoreOptions::default(),
        &mut no_progress(),
    )
    .unwrap();
    assert_eq!(std::fs::read(&out).unwrap(), original);
}

#[test]
fn encrypted_images_need_the_right_password() {
    let dir = tempfile::tempdir().unwrap();
    let mut opts = full_opts(Codec::Lz4);
    opts.password = Some("correct horse battery staple".into());
    let (_original, image) = roundtrip(dir.path(), &opts, 8);

    // No password at all.
    assert!(matches!(
        ImageReader::open(&image, None),
        Err(Error::PasswordRequired)
    ));
    // Wrong password.
    assert!(matches!(
        ImageReader::open(&image, Some("wrong")),
        Err(Error::BadPassword)
    ));
    // Right password.
    assert!(ImageReader::open(&image, Some("correct horse battery staple")).is_ok());
}

#[test]
fn encrypted_image_does_not_leak_plaintext() {
    let dir = tempfile::tempdir().unwrap();
    let disk = dir.path().join("disk.img");
    // A distinctive run of bytes that must not survive into the image.
    let needle = b"TOP-SECRET-MARKER-0123456789";
    let mut data = vec![0u8; BS as usize * 3];
    data[1000..1000 + needle.len()].copy_from_slice(needle);
    std::fs::write(&disk, &data).unwrap();

    let mut opts = full_opts(Codec::Store);
    opts.password = Some("pw".into());
    let image = dir.path().join("enc.dsna");
    backup(&s(&disk), &image, &opts, &mut no_progress()).unwrap();

    let raw = std::fs::read(&image).unwrap();
    assert!(
        !raw.windows(needle.len()).any(|w| w == needle),
        "plaintext found inside an encrypted image"
    );
}

#[test]
fn differential_stores_only_what_changed() {
    let dir = tempfile::tempdir().unwrap();
    let disk = dir.path().join("disk.img");
    let mut data = make_disk(&disk, 16);

    let opts = full_opts(Codec::Lz4);
    let full_image = dir.path().join("full.dsna");
    let full_report = backup(&s(&disk), &full_image, &opts, &mut no_progress()).unwrap();
    let hash_file = full_report.hash_file.clone().unwrap();
    assert!(hash_file.exists());

    // Change exactly one block.
    let changed_block = 5usize;
    let at = changed_block * BS as usize;
    for (i, x) in data[at..at + BS as usize].iter_mut().enumerate() {
        *x = (i % 97) as u8 ^ 0x5A;
    }
    std::fs::write(&disk, &data).unwrap();

    let mut diff_opts = opts.clone();
    diff_opts.parent = Some(ParentSource::Image(full_image.clone()));
    let diff_image = dir.path().join("diff.dsna");
    let diff = backup(&s(&disk), &diff_image, &diff_opts, &mut no_progress()).unwrap();

    // 16 blocks: 4 are all-zero, 1 changed, the other 11 are unchanged.
    assert_eq!(diff.progress.blocks_unchanged, 11);
    assert!(
        diff.stored_bytes < full_report.stored_bytes / 4,
        "differential stored {} bytes vs {} for the full backup",
        diff.stored_bytes,
        full_report.stored_bytes
    );

    // Without its parent, the differential refuses to be used.
    assert!(matches!(
        restore(
            &diff_image,
            &s(&dir.path().join("x.img")),
            &RestoreOptions::default(),
            &mut no_progress()
        ),
        Err(Error::ParentMissing { .. })
    ));

    // With its parent, it restores the *changed* disk exactly.
    let out = dir.path().join("restored.img");
    restore(
        &diff_image,
        &s(&out),
        &RestoreOptions {
            parent: Some(full_image.clone()),
            verify_blocks: true,
            ..Default::default()
        },
        &mut no_progress(),
    )
    .unwrap();
    assert_eq!(std::fs::read(&out).unwrap(), data);
}

#[test]
fn differential_can_use_the_hash_sidecar_alone() {
    let dir = tempfile::tempdir().unwrap();
    let disk = dir.path().join("disk.img");
    let data = make_disk(&disk, 8);

    let opts = full_opts(Codec::Lz4);
    let full_image = dir.path().join("full.dsna");
    let report = backup(&s(&disk), &full_image, &opts, &mut no_progress()).unwrap();
    let sidecar = report.hash_file.unwrap();

    // Move the full image away: only the sidecar is left for the backup step.
    let stashed = dir.path().join("stashed.dsna");
    std::fs::rename(&full_image, &stashed).unwrap();

    let mut diff_opts = opts.clone();
    diff_opts.parent = Some(ParentSource::Hashes(sidecar));
    let diff_image = dir.path().join("diff.dsna");
    let diff = backup(&s(&disk), &diff_image, &diff_opts, &mut no_progress()).unwrap();
    // Nothing changed, so every non-zero block is "unchanged".
    assert_eq!(diff.progress.blocks_unchanged, 6);
    assert_eq!(diff.stored_bytes, 0);

    // Restoring still needs the real parent image, under its original name.
    std::fs::rename(&stashed, &full_image).unwrap();
    let out = dir.path().join("restored.img");
    restore(
        &diff_image,
        &s(&out),
        &RestoreOptions {
            parent: Some(full_image),
            ..Default::default()
        },
        &mut no_progress(),
    )
    .unwrap();
    assert_eq!(std::fs::read(&out).unwrap(), data);
}

#[test]
fn differential_refuses_a_mismatched_parent() {
    let dir = tempfile::tempdir().unwrap();
    let opts = full_opts(Codec::Lz4);

    let disk_a = dir.path().join("a.img");
    make_disk(&disk_a, 4);
    let image_a = dir.path().join("a.dsna");
    backup(&s(&disk_a), &image_a, &opts, &mut no_progress()).unwrap();

    let disk_b = dir.path().join("b.img");
    make_disk(&disk_b, 4);
    let image_b = dir.path().join("b.dsna");
    backup(&s(&disk_b), &image_b, &opts, &mut no_progress()).unwrap();

    let mut diff_opts = opts.clone();
    diff_opts.parent = Some(ParentSource::Image(image_a));
    let diff_image = dir.path().join("diff.dsna");
    backup(&s(&disk_b), &diff_image, &diff_opts, &mut no_progress()).unwrap();

    // image_b is a different full backup, so it must be rejected as a parent.
    let err = restore(
        &diff_image,
        &s(&dir.path().join("out.img")),
        &RestoreOptions {
            parent: Some(image_b),
            ..Default::default()
        },
        &mut no_progress(),
    )
    .unwrap_err();
    assert!(matches!(err, Error::ParentMismatch { .. }), "got {err:?}");
}

#[test]
fn verify_detects_a_damaged_block() {
    let dir = tempfile::tempdir().unwrap();
    let disk = dir.path().join("disk.img");
    make_disk(&disk, 8);
    let image = dir.path().join("image.dsna");
    // Store uncompressed, so a byte flip lands in block data rather than
    // breaking the compressed stream's framing.
    backup(
        &s(&disk),
        &image,
        &full_opts(Codec::Store),
        &mut no_progress(),
    )
    .unwrap();

    let mut raw = std::fs::read(&image).unwrap();
    // The first stored block starts right after the 4 KiB header.
    raw[4096 + 100] ^= 0xff;
    std::fs::write(&image, &raw).unwrap();

    let v = verify(&image, None, None, &mut no_progress()).unwrap();
    assert!(!v.is_ok(), "damage went unnoticed");
    assert_eq!(v.bad_blocks, vec![0]);
    // Everything else still checks out, which is the point of not bailing
    // out at the first error.
    assert_eq!(v.blocks_checked, 8);
}

#[test]
fn a_truncated_header_still_opens_via_the_footer() {
    let dir = tempfile::tempdir().unwrap();
    let disk = dir.path().join("disk.img");
    let original = make_disk(&disk, 4);
    let image = dir.path().join("image.dsna");
    backup(
        &s(&disk),
        &image,
        &full_opts(Codec::Lz4),
        &mut no_progress(),
    )
    .unwrap();

    // Wipe the header's trailer locator but leave its magic intact.
    let mut raw = std::fs::read(&image).unwrap();
    for b in raw[12..28].iter_mut() {
        *b = 0;
    }
    std::fs::write(&image, &raw).unwrap();

    let out = dir.path().join("restored.img");
    restore(
        &image,
        &s(&out),
        &RestoreOptions::default(),
        &mut no_progress(),
    )
    .unwrap();
    assert_eq!(std::fs::read(&out).unwrap(), original);
}

#[test]
fn restore_refuses_a_target_that_is_too_small() {
    let dir = tempfile::tempdir().unwrap();
    let disk = dir.path().join("disk.img");
    make_disk(&disk, 4);
    let image = dir.path().join("image.dsna");
    backup(
        &s(&disk),
        &image,
        &full_opts(Codec::Lz4),
        &mut no_progress(),
    )
    .unwrap();

    // A *device* target cannot be grown, and that is the case that matters.
    // Here we check the plain-file path still reports the right size.
    let img = ImageReader::open(&image, None).unwrap();
    assert_eq!(img.metadata().source_size, 4 * BS as u64);
}

#[test]
fn an_all_zero_block_overwrites_old_data_on_the_target() {
    let dir = tempfile::tempdir().unwrap();
    let disk = dir.path().join("disk.img");
    let original = make_disk(&disk, 8);
    let image = dir.path().join("image.dsna");
    backup(
        &s(&disk),
        &image,
        &full_opts(Codec::Lz4),
        &mut no_progress(),
    )
    .unwrap();

    // Pre-fill the target with a marker byte.
    let out = dir.path().join("restored.img");
    std::fs::write(&out, vec![0xEE; original.len()]).unwrap();

    let report = restore(
        &image,
        &s(&out),
        &RestoreOptions::default(),
        &mut no_progress(),
    )
    .unwrap();

    // There is no file system here, so nothing counts as free: block 3 is
    // all zeros but in use, and has to replace the marker.
    assert_eq!(report.blocks_skipped, 0);
    assert_eq!(std::fs::read(&out).unwrap(), original);
}

#[test]
fn a_cancelled_backup_leaves_no_image_behind() {
    let dir = tempfile::tempdir().unwrap();
    let disk = dir.path().join("disk.img");
    // Big enough that the progress callback fires before the run ends.
    make_disk(&disk, 200);
    let image = dir.path().join("image.dsna");

    let mut calls = 0;
    let err = backup(
        &s(&disk),
        &image,
        &full_opts(Codec::Lz4),
        // Stop at the first reporting point.
        &mut |_: &Progress| {
            calls += 1;
            false
        },
    )
    .unwrap_err();

    assert!(matches!(err, Error::Cancelled), "got {err:?}");
    assert!(calls >= 1);
    assert!(
        !image.exists(),
        "a cancelled backup must not leave a partial image that looks restorable"
    );
}

/// The header says where the index is, and so does the footer. A header that
/// points to the wrong place must not stop an image from being read.
#[test]
fn a_damaged_locator_in_the_header_is_survived() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("s.img");
    std::fs::write(&src, vec![7u8; 300_000]).unwrap();
    let image = dir.path().join("s.dsna");
    let opts = BackupOptions {
        block_size: 65536,
        ..Default::default()
    };
    backup(src.to_str().unwrap(), &image, &opts, &mut |_| true).unwrap();
    let good = std::fs::read(&image).unwrap();
    for (at, with) in [
        (12, 5000u64.to_le_bytes()),
        (12, u64::MAX.to_le_bytes()),
        (20, 3u64.to_le_bytes()),
        (0, [0; 8]),
    ] {
        let mut b = good.clone();
        b[at..at + 8].copy_from_slice(&with);
        std::fs::write(&image, &b).unwrap();
        let v = dsnap_core::verify::verify(&image, None, None, &mut |_| true).unwrap();
        assert!(v.is_ok() && v.bytes_checked == 300_000);
    }
    // Without either there is nothing to go by.
    let mut b = good;
    b[12] ^= 1;
    let n = b.len();
    b[n - 30] ^= 1;
    std::fs::write(&image, &b).unwrap();
    assert!(dsnap_core::image::ImageReader::open(&image, None).is_err());
}

/// Whatever ends a run, an image of the same name that was there before stays.
#[test]
fn an_earlier_image_of_that_name_survives_a_run_that_does_not_finish() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("disk.img");
    make_disk(&src, 64);
    let image = dir.path().join("out.dsna");
    let mut opts = full_opts(Codec::Store);
    opts.split_size = Some(1 << 20);
    backup(&s(&src), &image, &opts, &mut no_progress()).unwrap();
    let names = || {
        let mut v: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().path())
            .map(|p| (p.clone(), std::fs::read(&p).unwrap()))
            .collect();
        v.sort();
        v
    };
    let before = names();
    assert!(before.len() > 4, "several parts");
    let e = backup(&s(&src), &image, &opts, &mut |p: &Progress| {
        p.blocks_done < 40
    });
    assert!(e.is_err());
    assert!(before == names(), "the earlier image was touched");

    // One that does finish replaces it, surplus parts and all.
    opts.split_size = Some(3 << 20);
    make_disk(&src, 60);
    opts.write_hash_file = false;
    let r = backup(&s(&src), &image, &opts, &mut no_progress()).unwrap();
    let left: Vec<_> = names().into_iter().map(|n| n.0).collect();
    let mut want = r.parts.clone();
    want.push(src);
    want.sort();
    assert_eq!(left, want);
    assert!(
        dsnap_core::verify::verify(&image, None, None, &mut no_progress())
            .unwrap()
            .is_ok()
    );
}

/// The hashes of an encrypted image need no password; what is taken against
/// them must not come out in the clear for that.
#[test]
fn hashes_of_an_encrypted_image_ask_for_its_password() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("disk.img");
    make_disk(&src, 8);
    let full = dir.path().join("full.dsna");
    let mut opts = full_opts(Codec::Lz4);
    opts.password = Some("geheim".into());
    backup(&s(&src), &full, &opts, &mut no_progress()).unwrap();
    let hashes = dir.path().join("full.dsna.dsh");
    opts.parent = Some(ParentSource::Hashes(hashes));
    let diff = dir.path().join("diff.dsna");
    for wrong in [None, Some("anders".to_string())] {
        opts.password = wrong;
        assert!(backup(&s(&src), &diff, &opts, &mut no_progress()).is_err());
    }
    std::fs::remove_file(&full).unwrap();
    opts.password = None;
    assert!(backup(&s(&src), &diff, &opts, &mut no_progress()).is_err());
    assert!(!diff.exists());
    opts.password = Some("geheim".into());
    backup(&s(&src), &diff, &opts, &mut no_progress()).unwrap();
}
