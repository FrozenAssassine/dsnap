//! Linux file systems made by their real mkfs tools, read back through the
//! partition table and file-system readers. See `common/realfs.rs` for the
//! oracle: the restored image must equal the original byte for byte.

mod common;

use common::realfs::*;
use common::*;

// ---------------------------------------------------------------------
// ext2 / ext3 / ext4
// ---------------------------------------------------------------------

#[test]
fn ext4_with_journal_and_extents() {
    check_mapped(&load("ext4-default"), "ext4-default", "ext2/3/4", 45);
}

#[test]
fn ext2_with_1k_blocks() {
    // 1 KiB blocks put the superblock in block 1 and the boot sector in
    // block 0, which no group bitmap covers.
    check_mapped(&load("ext2-1k"), "ext2-1k", "ext2/3/4", 50);
}

#[test]
fn ext3() {
    check_mapped(&load("ext3"), "ext3", "ext2/3/4", 50);
}

#[test]
fn ext4_without_a_journal() {
    check_mapped(&load("ext4-nojournal"), "ext4-nojournal", "ext2/3/4", 45);
}

#[test]
fn ext4_with_uninitialised_groups() {
    // Nine of thirteen groups are BLOCK_UNINIT: their bitmaps were never
    // written, but their backup superblocks and inode tables are real.
    check_mapped(&load("ext4-groups"), "ext4-groups", "ext2/3/4", 25);
}

/// With 4 KiB image blocks the map is as fine as the file system's own
/// blocks, so a run of bits marked a little short, or a group whose metadata
/// is forgotten, can no longer hide inside a larger block that something else
/// happens to mark.
#[test]
fn the_map_is_exact_at_the_smallest_image_block() {
    for (name, max_percent) in [
        ("ext4-default", 40),
        ("ext3", 45),
        ("ext2-1k", 50),
        ("ext4-groups", 20),
        ("ext4-sparse2", 20),
        ("ext4-nojournal", 40),
    ] {
        let img = load(name);
        let c = check_block(&img, name, 4096);
        assert_eq!(c.desc.as_deref(), Some("ext2/3/4"), "{name}");
        assert!(
            c.used * 100 <= c.total * max_percent,
            "{name}: {} of {} blocks",
            c.used,
            c.total
        );
    }
}

/// With `sparse_super2` the superblock backups are in the groups the
/// superblock names (here 1 and 12), not in the 1, 3, 5, 7, 9, 25 ... of
/// `sparse_super`. A group still marked BLOCK_UNINIT must keep its backup
/// wherever that is.
#[test]
fn sparse_super2_backups_are_kept_in_the_groups_named() {
    let img = load("ext4-sparse2");
    let [g1, g2] = [
        u32::from_le_bytes(img[1024 + 0x24C..1024 + 0x250].try_into().unwrap()),
        u32::from_le_bytes(img[1024 + 0x250..1024 + 0x254].try_into().unwrap()),
    ];
    assert_eq!((g1, g2), (1, 12), "the fixture should name groups 1 and 12");
    let c = check_block(&img, "sparse_super2", 4096);
    assert_eq!(c.desc.as_deref(), Some("ext2/3/4"));
}

/// mke2fs only ever puts the backups in group 1 and the last group, which are
/// both initialised, so the real image cannot show the difference. Here the
/// second backup is moved -- copying the primary superblock and descriptor
/// table to the new place, so the image stays consistent -- into a group that
/// is BLOCK_UNINIT. A reader that goes by the old 1, 3, 5, 7 rule leaves it
/// out, and the restore then differs.
#[test]
fn a_sparse_super2_backup_in_an_uninitialised_group_is_kept() {
    let mut img = load("ext4-sparse2");
    let group = 6usize;
    let flags_at = 2048 + group * 64 + 0x12;
    assert_eq!(
        img[flags_at] & 0x02,
        0x02,
        "group {group} of the fixture should be BLOCK_UNINIT"
    );
    img[1024 + 0x250] = group as u8; // s_backup_bgs[1]
    let at = (1 + group * 8192) * 1024;
    let copy: Vec<u8> = img[1024..3072].to_vec(); // superblock + descriptors
    img[at..at + 2048].copy_from_slice(&copy);
    let c = check_block(&img, "moved sparse_super2 backup", 4096);
    assert_eq!(c.desc.as_deref(), Some("ext2/3/4"));
}

/// Features the reader does not understand must mean a full read, not a map
/// built on a wrong idea of what the bitmap bits stand for.
#[test]
fn ext4_with_bigalloc_is_read_in_full() {
    let disk = load("ext4-bigalloc");
    let c = check(&disk, "ext4-bigalloc");
    assert_eq!(c.desc, None, "bigalloc bitmaps count clusters, not blocks");
}

#[test]
fn ext4_with_meta_bg_is_read_in_full() {
    let disk = load("ext4-metabg");
    let c = check(&disk, "ext4-metabg");
    assert_eq!(c.desc, None, "meta_bg scatters the group descriptors");
}

/// Where the jbd2 superblock of an ext image is, found by its magic at a
/// block boundary (the journal inode's first block).
fn journal_superblock_at(img: &[u8], block: usize) -> usize {
    (0..img.len() / block)
        .map(|b| b * block)
        .find(|&at| img[at..at + 4] == [0xC0, 0x3B, 0x39, 0x98] && img[at + 7] == 4)
        .expect("no journal superblock in the image")
}

const EXT_INCOMPAT: usize = 1024 + 0x60;
const INCOMPAT_RECOVER: u8 = 0x04;

/// A journal still holding transactions: the on-disk bitmaps may be behind,
/// so a block that only the journal says is allocated would be skipped.
#[test]
fn a_journal_waiting_to_be_replayed_means_a_full_read() {
    let mut img = load("ext4-default");
    let at = journal_superblock_at(&img, 4096);
    img[EXT_INCOMPAT] |= INCOMPAT_RECOVER; // needs_recovery
    img[at + 0x1F] = 1; // s_start (big-endian) = 1
    let c = check(&img, "dirty journal");
    assert_eq!(c.desc, None);
}

/// A mounted, idle ext4 -- and so a snapshot of one -- has `needs_recovery`
/// set and an empty journal. That must not turn every live Linux backup into
/// a full read.
#[test]
fn needs_recovery_with_an_empty_journal_is_still_mapped() {
    let mut img = load("ext4-default");
    img[EXT_INCOMPAT] |= INCOMPAT_RECOVER;
    check_mapped(&img, "needs_recovery, empty journal", "ext2/3/4", 45);
}

#[test]
fn ext3_with_a_block_mapped_journal_is_checked_too() {
    let mut img = load("ext3");
    let at = journal_superblock_at(&img, 4096);
    img[EXT_INCOMPAT] |= INCOMPAT_RECOVER;
    img[at + 0x1F] = 1;
    assert_eq!(check(&img, "ext3 dirty journal").desc, None);
}

#[test]
fn an_unknown_incompatible_feature_means_a_full_read() {
    let mut img = load("ext4-default");
    img[EXT_INCOMPAT + 3] |= 0x40; // a bit this code has never heard of
    assert_eq!(check(&img, "unknown feature").desc, None);
}

// ---------------------------------------------------------------------
// Inside a partition table
// ---------------------------------------------------------------------

/// The file system sits at 1 MiB + 4 KiB, which is not on an image-block
/// boundary: the neighbouring blocks must both be read.
#[test]
fn ext_inside_a_gpt_disk_at_an_unaligned_start() {
    let vol = load("ext4-default");
    let lba = 2048 + 8;
    let disk = build_gpt_disk_of(vol.len() + 4 * 1024 * 1024, &[(lba, &vol)]);
    let c = check_mapped(
        &disk,
        "ext4 in GPT",
        "GPT disk, 1 partition(s): ext2/3/4",
        50,
    );
    assert!(c.total > 0);
}

#[test]
fn ext2_with_1k_blocks_inside_a_gpt_disk() {
    let vol = load("ext2-1k");
    let disk = build_gpt_disk_of(vol.len() + 4 * 1024 * 1024, &[(2048 + 5, &vol)]);
    check_mapped(
        &disk,
        "ext2-1k in GPT",
        "GPT disk, 1 partition(s): ext2/3/4",
        60,
    );
}

#[test]
fn an_unsupported_ext_inside_a_disk_is_labelled_as_read_in_full() {
    let vol = load("ext4-bigalloc");
    let disk = build_gpt_disk_of(vol.len() + 4 * 1024 * 1024, &[(2048, &vol)]);
    let c = check(&disk, "bigalloc in GPT");
    assert_eq!(
        c.desc.as_deref(),
        Some("GPT disk, 1 partition(s): ext2/3/4 (read in full)")
    );
    // Every block of that partition is read.
    let first = 2048 * SECTOR as u64 / BS;
    let last = (2048 * SECTOR as u64 + vol.len() as u64) / BS;
    assert!(c.used >= last - first, "{} blocks used", c.used);
}

// ---------------------------------------------------------------------
// Containers that carry a file system's signature without being one
// ---------------------------------------------------------------------

const MD_MAGIC: [u8; 4] = [0xFC, 0x4E, 0x2B, 0xA9];

/// A RAID member whose array holds an ext file system, with md metadata 1.0:
/// the superblock sits near the end of the member. A RAID1 member starts with
/// the plain file system, so the ext reader happily maps it -- and leaves out
/// the md superblock behind it, so the restored member no longer assembles.
fn md10_member(fs: &[u8], extra: usize) -> (Vec<u8>, usize) {
    let mut d = fs.to_vec();
    d.resize(fs.len() + extra, 0);
    // mdadm: (size_in_sectors - 16) rounded down to 8 sectors.
    let sb = ((d.len() / 512 - 16) & !7) * 512;
    d[sb..sb + 4].copy_from_slice(&MD_MAGIC);
    d[sb + 4..sb + 8].copy_from_slice(&1u32.to_le_bytes()); // major version 1
    d[sb + 16..sb + 32].fill(0x7E); // array uuid, set name ...
    (d, sb)
}

#[test]
fn a_raid1_member_with_md_metadata_at_its_end_is_read_in_full() {
    let (member, sb) = md10_member(&load("ext4-default"), 1024 * 1024);
    for block in [4096u64, BS] {
        let c = check_block(&member, "md 1.0 member", block);
        assert_eq!(c.desc, None, "image block {block}");
    }
    assert_eq!(&member[sb..sb + 4], &MD_MAGIC);
}

/// GUIDs as stored on disk (mixed-endian): Linux RAID and Linux LVM.
const GUID_LINUX_RAID: [u8; 16] = [
    0x0F, 0x88, 0x9D, 0xA1, 0xFC, 0x05, 0x3B, 0x4D, 0xA0, 0x06, 0x74, 0x3F, 0x0F, 0x84, 0x91, 0x1E,
];
const GUID_LINUX_LVM: [u8; 16] = [
    0x79, 0xD3, 0xD6, 0xE6, 0x07, 0xF5, 0xC2, 0x44, 0xA2, 0x3C, 0x23, 0x8F, 0x2A, 0x3D, 0xF9, 0x28,
];

/// What the partition table says it is counts even when its first bytes look
/// like an ordinary file system: a RAID1 member starts with one.
#[test]
fn partitions_typed_as_raid_or_lvm_are_read_in_full_by_their_type() {
    let vol = load("ext4-default");
    for (guid, label) in [
        (GUID_LINUX_RAID, "Linux RAID member"),
        (GUID_LINUX_LVM, "LVM physical volume"),
    ] {
        let disk = build_gpt_disk_typed(vol.len() + 4 * 1024 * 1024, &[(2048, &vol, guid)]);
        let c = check_block(&disk, label, 4096);
        assert_eq!(
            c.desc.as_deref(),
            Some(format!("GPT disk, 1 partition(s): {label} (read in full)").as_str())
        );
        assert!(c.used * 100 >= c.total * 90, "{} of {}", c.used, c.total);
    }
}

#[test]
fn a_raid_member_inside_a_disk_is_found_by_its_content_too() {
    let (member, _) = md10_member(&load("ext4-default"), 1024 * 1024);
    let disk = build_gpt_disk_of(member.len() + 4 * 1024 * 1024, &[(2048, &member)]);
    let c = check_block(&disk, "md member in GPT", 4096);
    assert_eq!(
        c.desc.as_deref(),
        Some("GPT disk, 1 partition(s): Linux RAID member (read in full)")
    );
}

// ---------------------------------------------------------------------
// Swap
// ---------------------------------------------------------------------

/// What `mkswap` makes. Only the header page is kept; the rest is stale
/// memory, which is why the restore is compared on the head alone.
fn swap_head_equal(orig: &[u8], restored: &[u8], keep: usize) {
    assert!(orig[..keep] == restored[..keep], "the swap header was lost");
}

#[test]
fn swap_is_kept_as_its_header_only() {
    for (name, page) in [("swap-4k", 4096usize), ("swap-64k", 65536)] {
        let img = load(name);
        let dir = tempfile::tempdir().unwrap();
        let (map, desc) = map_of_block(&img, dir.path(), 4096).expect("swap must be mapped");
        assert_eq!(desc, "Linux swap", "{name}");
        // the head, plus the last block that always travels
        assert!(
            map.used_count() <= 64 * 1024 / 4096 + 1,
            "{name}: {}",
            map.used_count()
        );
        let restored = round_trip(&img, dir.path(), 4096);
        assert_eq!(restored.len(), img.len());
        swap_head_equal(&img, &restored, (64 * 1024usize).max(page));
        assert!(
            restored[128 * 1024..].iter().all(|&b| b == 0),
            "{name}: paged-out data should not be carried along"
        );
    }
}

/// A machine that hibernated has its memory in the swap area.
#[test]
fn hibernated_swap_is_read_in_full() {
    let mut img = load("swap-4k");
    img[4096 - 10..4096 - 1].copy_from_slice(b"S1SUSPEND");
    let c = check(&img, "hibernated swap");
    assert_eq!(c.desc, None);
}

#[test]
fn swap_inside_a_gpt_disk() {
    let vol = load("swap-4k");
    let disk = build_gpt_disk_of(vol.len() + 4 * 1024 * 1024, &[(2048 + 3, &vol)]);
    let dir = tempfile::tempdir().unwrap();
    let (map, desc) = map_of_block(&disk, dir.path(), 4096).unwrap();
    assert_eq!(desc, "GPT disk, 1 partition(s): Linux swap");
    // The first MiB (partition table and the gap before the partition) is kept
    // as disk metadata; the swap itself adds only its head.
    let kept = map.used_count() * 4096;
    assert!(kept <= (1 << 20) + 128 * 1024, "{kept} bytes read");
}

// ---------------------------------------------------------------------
// Signatures of file systems whose readers come later
// ---------------------------------------------------------------------

fn named(img: &[u8], name: &str) {
    let dir = tempfile::tempdir().unwrap();
    let p = write(dir.path(), "x.img", img);
    let mut src = dsnap_core::source::Source::open_path(&p).unwrap();
    let kind = dsnap_core::fsmap::detect(&mut src).unwrap();
    assert_eq!(kind.name(), name);
}

#[test]
fn other_linux_file_systems_are_recognised_by_their_signature() {
    let mk = |at: usize, sig: &[u8]| {
        let mut d = vec![0u8; 1 << 20];
        d[at..at + sig.len()].copy_from_slice(sig);
        d
    };
    named(&mk(0, b"XFSB"), "XFS");
    named(&mk(0x10040, b"_BHRfS_M"), "Btrfs");
    named(&mk(1024, &[0x10, 0x20, 0xF5, 0xF2]), "F2FS");
    named(&mk(0x10034, b"ReIsEr2Fs"), "ReiserFS");
    named(&mk(0x10034, b"ReIsErFs"), "ReiserFS");
    named(&vec![0u8; 1 << 20], "unknown");
}

/// Recognised is not the same as understood: until a reader exists, such a
/// partition must be read in full and restore byte for byte.
#[test]
fn a_file_system_without_a_reader_is_read_in_full() {
    let mut d = vec![0u8; 8 << 20];
    d[0..4].copy_from_slice(b"XFSB");
    for (i, b) in d.iter_mut().enumerate().skip(4096) {
        *b = (i / 4096) as u8 | 1;
    }
    let disk = build_gpt_disk_of(d.len() + (4 << 20), &[(2048, &d)]);
    let c = check_block(&disk, "XFS signature", 4096);
    assert_eq!(
        c.desc.as_deref(),
        Some("GPT disk, 1 partition(s): XFS (read in full)")
    );
}

// ---------------------------------------------------------------------
// XFS
// ---------------------------------------------------------------------

#[test]
fn xfs_v5_is_mapped_from_its_free_space_trees() {
    // 320 MiB, of which 64 MiB is the log and about 8 MiB data.
    check_mapped(&load("xfs-v5"), "xfs-v5", "XFS", 40);
}

#[test]
fn xfs_v4_is_mapped_from_its_free_space_trees() {
    check_mapped(&load("xfs-v4"), "xfs-v4", "XFS", 40);
}

#[test]
fn the_xfs_map_is_exact_at_the_smallest_image_block() {
    for name in ["xfs-v5", "xfs-v4"] {
        let c = check_block(&load(name), name, 4096);
        assert_eq!(c.desc.as_deref(), Some("XFS"), "{name}");
        // 18 319 of 81 920 blocks are in use on the v5 fixture.
        assert!(
            c.used * 100 <= c.total * 25,
            "{name}: {} of {}",
            c.used,
            c.total
        );
    }
}

// -- damage: every check of the XFS reader must make it fall back to a full read --

const XFS_BS: usize = 4096;
const XFS_AG_BLOCKS: usize = 20480;

fn be32_at(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(b[at..at + 4].try_into().unwrap())
}
fn put_be32(b: &mut [u8], at: usize, v: u32) {
    b[at..at + 4].copy_from_slice(&v.to_be_bytes());
}
/// Byte offset of the AGF of group `ag` on the fixtures (sector size 512).
fn agf_at(ag: usize) -> usize {
    ag * XFS_AG_BLOCKS * XFS_BS + 512
}
/// Re-seal the v5 superblock after a deliberate change to it.
fn fix_sb_crc(img: &mut [u8]) {
    let c = dsnap_core::fsmap::crc32c::crc32c_with_hole(&img[..512], 0xE0);
    img[0xE0..0xE4].copy_from_slice(&c.to_le_bytes());
}
fn full_read(img: &[u8], what: &str) {
    let c = check_block(img, what, 65536);
    assert_eq!(c.desc, None, "{what}: should have been read in full");
}

#[test]
fn xfs_a_damaged_ag_header_means_a_full_read() {
    let mut img = load("xfs-v5");
    img[agf_at(2) + 0x70] ^= 0x55; // unused bytes, so only the checksum notices
    full_read(&img, "AGF checksum");
}

#[test]
fn xfs_a_damaged_tree_block_means_a_full_read() {
    let mut img = load("xfs-v5");
    let root = be32_at(&img, agf_at(0) + 0x10) as usize; // bnoroot
    img[root * XFS_BS + XFS_BS - 1] ^= 0xFF; // padding at the end of the block
    full_read(&img, "bnobt block checksum");
}

#[test]
fn xfs_a_damaged_superblock_means_a_full_read() {
    let mut img = load("xfs-v5");
    img[0x90] ^= 0x01; // sb_fdblocks: not checked by anything but the checksum
    full_read(&img, "superblock checksum");
}

#[test]
fn xfs_features_that_are_not_understood_mean_a_full_read() {
    for (what, at, bit) in [
        ("needsrepair", 0xDB, 0x10u8), // incompat 0x10
        ("an unknown incompat feature", 0xDB, 0x80),
        ("meta_uuid, which is not handled", 0xDB, 0x04),
        ("an unknown read-only feature", 0xD7, 0x80),
        ("log incompat features in use", 0xDF, 0x01),
    ] {
        let mut img = load("xfs-v5");
        img[at] |= bit;
        fix_sb_crc(&mut img);
        full_read(&img, what);
    }
}

#[test]
fn xfs_free_space_that_does_not_add_up_means_a_full_read() {
    // v4 has no checksums, so these are the structural checks on their own.
    let mut img = load("xfs-v4");
    let at = agf_at(1) + 0x34; // agf_freeblks
    let v = be32_at(&img, at);
    put_be32(&mut img, at, v + 1);
    full_read(&img, "freeblks off by one");

    let mut img = load("xfs-v4");
    let cnt_root = be32_at(&img, agf_at(0) + 0x14) as usize;
    let rec = cnt_root * XFS_BS + 16; // v4 header, first record: start, count
    let count = be32_at(&img, rec + 4);
    put_be32(&mut img, rec + 4, count + 1);
    full_read(&img, "size tree disagrees with the position tree");

    let mut img = load("xfs-v4");
    let bno_root = be32_at(&img, agf_at(0) + 0x10) as usize;
    put_be32(&mut img, bno_root * XFS_BS + 16, 0); // first free extent starts at 0
    full_read(&img, "a free extent over the AG header");
}

#[test]
fn xfs_headers_that_cannot_be_used_mean_a_full_read() {
    for (what, patch) in [
        ("sb_inprogress", (0x7Eusize, 1u8)),
        ("a realtime section", (0x17, 1)), // sb_rblocks, low byte
    ] {
        let mut img = load("xfs-v4");
        img[patch.0] = patch.1;
        full_read(&img, what);
    }
    let mut img = load("xfs-v4");
    img[0x30..0x38].fill(0); // logstart = 0: an external log
    full_read(&img, "an external log");
}

/// Offset of the internal log in the v5/v4 fixtures: AG 2, block 7.
const XFS_LOG_AT: usize = (2 * XFS_AG_BLOCKS + 7) * XFS_BS;

#[test]
fn xfs_a_log_whose_newest_record_is_not_an_unmount_means_a_full_read() {
    // The unmount record at the start of the log, turned into an ordinary one.
    let mut img = load("xfs-v5");
    assert_eq!(
        img[XFS_LOG_AT + 512 + 9] & 0x20,
        0x20,
        "the fixture's log should start with an unmount record"
    );
    img[XFS_LOG_AT + 512 + 9] = 0;
    full_read(&img, "log with an open transaction at block 0");
}

/// A newer record further in. A reader that only looks at the first record of
/// the log would still see the unmount record there and call the log clean.
#[test]
fn xfs_a_newer_record_deeper_in_the_log_is_found() {
    let mut img = load("xfs-v5");
    let bb = 2usize; // basic block 2
    let at = XFS_LOG_AT + bb * 512;
    put_be32(&mut img, at, 0xFEED_BABE);
    put_be32(&mut img, at + 4, 1); // cycle 1
    put_be32(&mut img, at + 8, 2);
    put_be32(&mut img, at + 12, 0x200);
    img[at + 16..at + 24].copy_from_slice(&((1u64 << 32) | bb as u64).to_be_bytes());
    img[at + 24..at + 32].copy_from_slice(&(1u64 << 32).to_be_bytes());
    // its body: one ordinary transaction operation
    put_be32(&mut img, at + 512 + 4, 8);
    img[at + 512 + 8] = 0x69; // XFS_TRANSACTION
    img[at + 512 + 9] = 0;
    full_read(&img, "newer record at block 2");
}

#[test]
fn xfs_random_bytes_that_look_like_a_record_header_are_not_one() {
    // The magic alone, without an LSN that names its own position, is data.
    let mut img = load("xfs-v5");
    let at = XFS_LOG_AT + 40 * 512;
    put_be32(&mut img, at, 0xFEED_BABE);
    put_be32(&mut img, at + 4, 9);
    img[at + 16..at + 24].copy_from_slice(&((9u64 << 32) | 7).to_be_bytes()); // wrong block
    check_mapped(&img, "noise in the log", "XFS", 40);
}

/// A leaf holds 8-byte records, so far more of them fit than the 12-byte
/// key and pointer pairs of an interior node: 505 on v5, 510 on v4. A split
/// tree has leaves between half and completely full, so a reader that applies
/// the node limit to leaves gives up on exactly the fragmented file systems.
///
/// Built by rewriting group 1 of the v4 image (no checksums): 400 one-block
/// free extents, every other block of its large free run.
#[test]
fn xfs_a_leaf_with_more_records_than_a_node_could_hold_is_read() {
    let mut img = load("xfs-v4");
    let agf = agf_at(1);
    let block = |agbno: usize| (XFS_AG_BLOCKS + agbno) * XFS_BS;
    let bno = block(be32_at(&img, agf + 0x10) as usize);
    let cnt = block(be32_at(&img, agf + 0x14) as usize);
    assert_eq!(
        be32_at(&img, agf + 0x1C),
        1,
        "group 1 should have a single leaf"
    );
    // the longest existing free extent
    let n = u16::from_be_bytes(img[bno + 6..bno + 8].try_into().unwrap()) as usize;
    let (start, count) = (0..n)
        .map(|i| {
            (
                be32_at(&img, bno + 16 + i * 8),
                be32_at(&img, bno + 20 + i * 8),
            )
        })
        .max_by_key(|&(_, c)| c)
        .unwrap();
    const RECORDS: u32 = 400;
    assert!(
        count > 2 * RECORDS,
        "free run of {count} blocks is too small"
    );
    for leaf in [bno, cnt] {
        img[leaf + 6..leaf + 8].copy_from_slice(&(RECORDS as u16).to_be_bytes());
        for i in 0..RECORDS {
            let at = leaf + 16 + i as usize * 8;
            put_be32(&mut img, at, start + 2 * i);
            put_be32(&mut img, at + 4, 1);
        }
    }
    put_be32(&mut img, agf + 0x34, RECORDS);
    let c = check_block(&img, "400 records in one leaf", 4096);
    assert_eq!(c.desc.as_deref(), Some("XFS"));
}

// The following use images that only root could make, by mounting and using
// the file system (dsnap-test/make-linux-fixtures-root.sh).

#[test]
fn xfs_a_free_space_tree_with_more_than_one_level_is_walked() {
    let img = load("xfs-fragmented");
    assert!(
        (0..4).any(|ag| be32_at(&img, agf_at(ag) + 0x1C) >= 2),
        "the fixture should have a multi-level bnobt"
    );
    for block in [4096, BS] {
        check_used("xfs-fragmented", "XFS", block, 75);
    }
}

#[test]
fn xfs_a_log_left_by_umount_is_clean() {
    for block in [4096, BS] {
        check_used("xfs-used", "XFS", block, 45);
    }
}

#[test]
fn xfs_a_log_with_transactions_to_replay_means_a_full_read() {
    let img = load("xfs-dirty");
    full_read(&img, "xfs-dirty");
}

#[test]
fn ext4_a_journal_with_transactions_to_replay_means_a_full_read() {
    let img = load("ext4-dirty");
    full_read(&img, "ext4-dirty");
}

// ---------------------------------------------------------------------
// Btrfs
// ---------------------------------------------------------------------

#[test]
fn btrfs_is_mapped_from_its_chunk_tree() {
    for name in ["btrfs-dup", "btrfs-single"] {
        let c = check_mapped(&load(name), name, "Btrfs", 70);
        assert!(c.used > 0);
    }
}

#[test]
fn the_btrfs_map_is_exact_at_the_smallest_image_block() {
    for name in ["btrfs-dup", "btrfs-single"] {
        let c = check_block(&load(name), name, 4096);
        assert_eq!(c.desc.as_deref(), Some("Btrfs"), "{name}");
    }
}

const BTRFS_SB: usize = 0x1_0000;

/// Re-seal the superblock after a deliberate change.
fn fix_btrfs_sb(img: &mut [u8]) {
    let c = dsnap_core::fsmap::crc32c::crc32c(&img[BTRFS_SB + 32..BTRFS_SB + 4096]);
    img[BTRFS_SB..BTRFS_SB + 4].copy_from_slice(&c.to_le_bytes());
}

#[test]
fn btrfs_a_damaged_superblock_means_a_full_read() {
    let mut img = load("btrfs-single");
    img[BTRFS_SB + 0x12B] ^= 1; // the label: only the checksum notices
    full_read(&img, "btrfs superblock checksum");
}

#[test]
fn btrfs_things_that_are_not_understood_mean_a_full_read() {
    for (what, at, value) in [
        ("an unknown incompat feature", 0xBCusize, 0x41u8 | 0x80), // adds RAID56
        ("two devices", 0x88, 2),
        ("another checksum type", 0xC4, 1),
        ("a changing fsid flag", 0x3C, 1),
    ] {
        let mut img = load("btrfs-single");
        img[BTRFS_SB + at] = value;
        fix_btrfs_sb(&mut img);
        full_read(&img, what);
    }
}

#[test]
fn btrfs_an_allocation_that_does_not_add_up_means_a_full_read() {
    let mut img = load("btrfs-single");
    let at = BTRFS_SB + 0xD9; // dev_item.bytes_used
    let v = u64::from_le_bytes(img[at..at + 8].try_into().unwrap());
    img[at..at + 8].copy_from_slice(&(v + 4096).to_le_bytes());
    fix_btrfs_sb(&mut img);
    full_read(&img, "bytes_used off by one page");
}

/// The chunk tree root block, found through the superblock's own system chunk.
fn btrfs_chunk_root_offset(img: &[u8]) -> usize {
    let u64_at = |a: usize| u64::from_le_bytes(img[a..a + 8].try_into().unwrap()) as usize;
    let root = u64_at(BTRFS_SB + 0x58);
    let array = BTRFS_SB + 0x32B;
    // key (17 bytes: objectid, type, offset = logical start) then the chunk
    // item; its first stripe's offset is at 17 + 48 + 8.
    let logical = u64_at(array + 9);
    let physical = u64_at(array + 17 + 48 + 8);
    physical + (root - logical)
}

#[test]
fn btrfs_a_damaged_tree_block_means_a_full_read() {
    let mut img = load("btrfs-single");
    let at = btrfs_chunk_root_offset(&img);
    img[at + 16_000] ^= 0xFF; // unused space inside the 16 KiB node
    full_read(&img, "chunk tree block checksum");
}

#[test]
fn btrfs_a_multi_device_member_is_read_in_full() {
    full_read(
        &load("btrfs-multi"),
        "one member of a two-device file system",
    );
}

/// Mounted, written, files deleted, unmounted: stale tree blocks of mkfs and
/// deleted data sit outside every chunk and need not come back.
#[test]
fn btrfs_a_used_file_system_is_mapped() {
    for block in [4096, BS] {
        check_used("btrfs-used", "Btrfs", block, 60);
    }
}
