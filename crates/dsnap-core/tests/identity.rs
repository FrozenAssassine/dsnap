//! A disk is known again by what is written on it.

mod common;

use common::*;
use dsnap_core::backup::{backup, BackupOptions, Progress};
use dsnap_core::identity;
use dsnap_core::image::images_in;

#[test]
fn disks_volumes_and_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let of = |bytes: &[u8]| {
        let p = dir.path().join("x.img");
        std::fs::write(&p, bytes).unwrap();
        identity::of(p.to_str().unwrap()).unwrap()
    };
    let disk = build_gpt_disk();
    let guid = of(&disk).unwrap();
    assert!(guid.starts_with("gpt:") && guid.len() == 4 + 32, "{guid}");

    let mut volume = build_ntfs_volume();
    volume[0x48..0x50].copy_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0xAB]);
    assert_eq!(of(&volume).unwrap(), "ntfs:00000000000000ab");
    volume[0x4F] = 0;
    assert_eq!(of(&volume), None, "a number nobody has given");
    assert_eq!(of(&[0; 100]), None);
    assert_eq!(of(&vec![7; 1 << 20]), None);
}

#[test]
fn an_image_says_whose_it_is() {
    let dir = tempfile::tempdir().unwrap();
    let (src, img) = (dir.path().join("d.img"), dir.path().join("d.dsna"));
    std::fs::write(&src, build_gpt_disk()).unwrap();
    let src = src.to_str().unwrap();
    backup(src, &img, &BackupOptions::default(), &mut |_: &Progress| {
        true
    })
    .unwrap();
    let found = images_in(dir.path());
    assert_eq!(found[0].1.source_identity, identity::of(src).unwrap());
}
