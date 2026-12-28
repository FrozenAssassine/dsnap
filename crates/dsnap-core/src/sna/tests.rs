//! These build small images by hand. They pin down how the reader treats a
//! container -- above all that damage is an error and not zeros. That the
//! reader understands what Drive Snapshot writes can only be shown with its
//! images: see `against_images_of_drive_snapshot`.

use super::*;

const TIME: [u8; 16] = [0xea, 7, 12, 0, 1, 0, 28, 0, 14, 0, 17, 0, 48, 0, 0, 0];
const SIZE: u64 = 4 * BLOCK;

fn chunk(tag: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut out = tag.to_vec();
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    let sum = unpack::adler32(unpack::adler32(1, &out), body);
    out.extend_from_slice(&sum.to_le_bytes());
    out.extend_from_slice(body);
    out
}

/// A chunk that says at its end how long it is.
fn closed(tag: &[u8; 4], mut body: Vec<u8>) -> Vec<u8> {
    let len = body.len() as u32;
    body.extend_from_slice(&len.to_le_bytes());
    body.extend_from_slice(b"SNRE");
    chunk(tag, &body)
}

fn volume(blocks: u32) -> Vec<u8> {
    let mut v = vec![0; 200];
    v[0x04..0x08].copy_from_slice(b"HOST");
    v[0x47..0x4f].copy_from_slice(&SIZE.to_le_bytes());
    v[0x4f..0x5f].copy_from_slice(&TIME);
    v[0x5f..0x63].copy_from_slice(&blocks.to_le_bytes());
    v[0x8f..0x91].copy_from_slice(b"Q:");
    v
}

fn header(blocks: u32, more: &[Vec<u8>]) -> Vec<u8> {
    let mut disk = vec![0; 0x18];
    disk[0x14..0x18].copy_from_slice(&512u32.to_le_bytes());
    let mut out = chunk(b"SNTE", b"test");
    out.extend(chunk(b"SDRI", &disk));
    out.extend(chunk(b"SNV0", &volume(blocks)));
    for m in more {
        out.extend_from_slice(m);
    }
    out
}

fn data(tag: &[u8; 4], offset: u64, plain: &[u8], flags: u32) -> Vec<u8> {
    let mut body = offset.to_le_bytes().to_vec();
    body.extend_from_slice(&(plain.len() as u32).to_le_bytes());
    body.extend_from_slice(&(plain.len() as u32).to_le_bytes());
    body.extend_from_slice(&flags.to_le_bytes());
    body.extend_from_slice(plain);
    chunk(tag, &body)
}

fn write_number(out: &mut Vec<u8>, v: i64) {
    let mut m = v.unsigned_abs();
    while m > 0x3f {
        out.push(m as u8 | 0x80);
        m >>= 7;
    }
    out.push(m as u8 | if v < 0 { 0x40 } else { 0 });
}

/// An index over the one range `[0, SIZE)`; `places[i]` is block `i`.
fn index(places: &[u64]) -> Vec<u8> {
    let mut body = vec![0; 0x30];
    body[24..32].copy_from_slice(&SIZE.to_le_bytes());
    body[0x24..0x28].copy_from_slice(&(places.len() as u32).to_le_bytes());
    let sum: u64 = places.iter().sum();
    body[0x28..0x30].copy_from_slice(&sum.to_le_bytes());
    let mut last = 0i64;
    for &p in places {
        if p == 0 {
            body.push(0);
        } else {
            write_number(&mut body, p as i64 - last);
            last = p as i64;
        }
    }
    closed(b"SNO0", body)
}

/// A full image with blocks 2 and 0, stored in that order, and its index.
fn full_image() -> Vec<u8> {
    let mut out = header(2, &[]);
    let second = out.len() as u64;
    out.extend(data(b"SND0", 2 * BLOCK, &[2; BLOCK as usize], 0));
    let first = out.len() as u64;
    out.extend(data(b"SND0", 0, &[1; BLOCK as usize], 0));
    out.extend(index(&[first, 0, second, 0]));
    out.extend(closed(b"END_", vec![0; 16]));
    out
}

fn write(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
    let p = dir.join(name);
    std::fs::write(&p, bytes).unwrap();
    p
}

fn all(sna: &mut Sna) -> Result<Vec<u8>> {
    let mut buf = vec![0xee; SIZE as usize];
    sna.read_at(0, &mut buf)?;
    Ok(buf)
}

fn blocks(values: [u8; 4]) -> Vec<u8> {
    values
        .iter()
        .flat_map(|&v| vec![v; BLOCK as usize])
        .collect()
}

fn refusal(path: &Path) -> String {
    match Sna::open(path, None, None) {
        Ok(mut s) => all(&mut s).expect_err("must not read").to_string(),
        Err(e) => e.to_string(),
    }
}

#[test]
fn stored_blocks_are_read_and_the_rest_is_zero() {
    let dir = tempfile::tempdir().unwrap();
    let p = write(dir.path(), "a.sna", &full_image());
    assert!(is_sna(&p));
    let mut sna = Sna::open(&p, None, None).unwrap();
    assert_eq!(all(&mut sna).unwrap(), blocks([1, 0, 2, 0]));
    assert_eq!(sna.info().size, SIZE);
    assert_eq!(sna.info().source, "Q:");
    assert_eq!(sna.info().computer, "HOST");
    assert_eq!(sna.info().sector_size, Some(512));
    assert!(sna.holds(0, 1) && !sna.holds(BLOCK, 2 * BLOCK) && sna.holds(BLOCK, 2 * BLOCK + 1));
    // Across the edge of a block.
    let mut edge = [9; 4];
    sna.read_at(BLOCK - 2, &mut edge).unwrap();
    assert_eq!(edge, [1, 1, 0, 0]);
}

#[test]
fn without_an_index_the_chunks_are_walked_and_counted() {
    let dir = tempfile::tempdir().unwrap();
    let mut out = header(2, &[]);
    out.extend(data(b"SND0", 2 * BLOCK, &[2; BLOCK as usize], 0));
    let first = data(b"SND0", 0, &[1; BLOCK as usize], 0);
    let mut short = out.clone();
    out.extend(first);
    out.extend(closed(b"END_", vec![0; 16]));
    let p = write(dir.path(), "a.sna", &out);
    let mut sna = Sna::open(&p, None, None).unwrap();
    assert_eq!(all(&mut sna).unwrap(), blocks([1, 0, 2, 0]));
    // One block short of what the header says.
    short.extend(closed(b"END_", vec![0; 16]));
    let p = write(dir.path(), "b.sna", &short);
    assert!(refusal(&p).contains("1 blocks where there should be 2"));
}

#[test]
fn damage_is_an_error_and_never_zeros() {
    let dir = tempfile::tempdir().unwrap();
    let good = full_image();
    let len = good.len();

    // A byte of a block.
    let mut bad = good.clone();
    bad[len / 3] ^= 1;
    assert!(refusal(&write(dir.path(), "a.sna", &bad)).contains("checksum"));

    // Cut off.
    let p = write(dir.path(), "b.sna", &good[..len - 7]);
    assert!(refusal(&p).contains("incomplete"));

    // A kind of block that is not known.
    let mut odd = header(1, &[]);
    odd.extend(data(b"SND0", 0, &[1; 100], 0x40));
    odd.extend(closed(b"END_", vec![0; 16]));
    assert!(refusal(&write(dir.path(), "c.sna", &odd)).contains("flags 0x40"));

    // Encrypted, but nothing says how.
    let mut locked = header(1, &[]);
    locked.extend(data(b"SND0", 0, &[1; 100], 0x10));
    locked.extend(closed(b"END_", vec![0; 16]));
    assert!(refusal(&write(dir.path(), "d.sna", &locked)).contains("without a password"));
}

#[test]
fn what_is_not_known_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let mut unknown = header(0, &[chunk(b"SNZ9", b"?")]);
    unknown.extend(closed(b"END_", vec![0; 16]));
    assert!(refusal(&write(dir.path(), "a.sna", &unknown)).contains("SNZ9"));

    let mut public = header(0, &[chunk(b"SNCR", b"key")]);
    public.extend(closed(b"END_", vec![0; 16]));
    assert!(refusal(&write(dir.path(), "b.sna", &public)).contains("public key"));

    let part = write(dir.path(), "c.sn1", &chunk(b"SNCO", &volume(0)));
    assert!(refusal(&part).contains("open the .sna"));

    let mut secret = header(0, &[chunk(b"SNC2", &[0; crypt::RECORD_LEN])]);
    secret.extend(closed(b"END_", vec![0; 16]));
    let p = write(dir.path(), "d.sna", &secret);
    assert!(matches!(
        Sna::open(&p, None, None),
        Err(Error::PasswordRequired)
    ));
}

#[test]
fn a_split_image_needs_all_its_parts() {
    let dir = tempfile::tempdir().unwrap();
    let mut one = header(2, &[]);
    let first = one.len() as u64;
    one.extend(data(b"SND0", 0, &[1; BLOCK as usize], 0));
    one.extend(closed(b"NEXT", vec![0; 16]));
    let mut two = chunk(b"SNCO", &volume(2));
    let second = 1u64 << 56 | two.len() as u64;
    two.extend(data(b"SND0", 2 * BLOCK, &[2; BLOCK as usize], 0));
    two.extend(index(&[first, 0, second, 0]));
    two.extend(closed(b"END_", vec![0; 16]));

    let p = write(dir.path(), "s.sna", &one);
    assert!(matches!(
        Sna::open(&p, None, None),
        Err(Error::MissingPart(_))
    ));
    write(dir.path(), "s.sn1", &two);
    let mut sna = Sna::open(&p, None, None).unwrap();
    assert_eq!(all(&mut sna).unwrap(), blocks([1, 0, 2, 0]));
    assert_eq!(sna.info().parts.len(), 2);

    // A part of another image.
    let mut other = two.clone();
    let mut theirs = volume(2);
    theirs[0x4f] ^= 1;
    other.splice(..chunk(b"SNCO", &volume(2)).len(), chunk(b"SNCO", &theirs));
    write(dir.path(), "s.sn1", &other);
    assert!(refusal(&p).contains("not a part of this image"));
}

#[test]
fn a_differential_image_lays_its_pages_over_the_full_one() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "full.sna", &full_image());
    let mut basis = vec![0; 1048];
    basis[0x104..0x10c].copy_from_slice(b"full.sna");
    basis[0x208..0x218].copy_from_slice(&TIME);
    let mut out = header(3, &[chunk(b"SNI0", &basis)]);
    out.extend(chunk(b"SNN0", &1u32.to_le_bytes()));
    let zero = out.len() as u64;
    // Of block 0 only the second page; block 1 is new.
    out.extend(data(b"SNH0", 0, &[7; BLOCK as usize], 0b10 << 16));
    let one = out.len() as u64;
    out.extend(data(b"SNH0", BLOCK, &[8; BLOCK as usize], 0xffff << 16));
    out.extend(chunk(b"SNN0", &0u32.to_le_bytes()));
    out.extend(index(&[zero, one, 0, 0]));
    out.extend(closed(b"END_", vec![0; 16]));
    let p = write(dir.path(), "diff.sna", &out);

    let mut sna = Sna::open(&p, None, None).unwrap();
    let mut want = blocks([1, 8, 2, 0]);
    want[PAGE..2 * PAGE].fill(7);
    assert_eq!(all(&mut sna).unwrap(), want);
    assert!(sna.info().full.is_some() && sna.holds(2 * BLOCK, 3 * BLOCK));

    // Renamed, it is still found; gone, it is asked for.
    std::fs::rename(dir.path().join("full.sna"), dir.path().join("x.sna")).unwrap();
    let mut sna = Sna::open(&p, None, None).unwrap();
    assert_eq!(all(&mut sna).unwrap(), want);
    std::fs::remove_file(dir.path().join("x.sna")).unwrap();
    assert!(refusal(&p).contains("--parent"));
    // A differential image is not its own full image.
    assert!(Sna::open(&p, Some(&p), None).is_err());
}

/// The check that counts: every cluster the file system of the raw volume
/// uses reads the same from the image made of it, and the index gives the
/// same blocks as walking the whole image.
///
/// `DSNAP_SNA_COMPARE` names a list of lines
/// `image;raw disk;byte the volume starts at;bytes of it[;password]`, paths
/// relative to the list.
#[test]
#[ignore = "needs images made by Drive Snapshot"]
fn against_images_of_drive_snapshot() {
    let list = PathBuf::from(std::env::var_os("DSNAP_SNA_COMPARE").expect("DSNAP_SNA_COMPARE"));
    let dir = list.parent().unwrap();
    for line in std::fs::read_to_string(&list).unwrap().lines() {
        let f: Vec<&str> = line.split(';').collect();
        if f.len() < 4 {
            continue;
        }
        let image = dir.join(f[0]);
        let (start, len): (u64, u64) = (f[2].parse().unwrap(), f[3].parse().unwrap());
        let password = f.get(4).copied();
        let mut sna = Sna::open(&image, None, password).unwrap();
        let mut raw = crate::source::Source::open(dir.join(f[1]).to_str().unwrap()).unwrap();
        let used = fsmap::used_map(&mut raw, PAGE as u64)
            .unwrap()
            .expect("a known file system")
            .0;
        // NTFS keeps a copy of its boot sector behind the file system, which
        // Drive Snapshot does not store.
        let mut boot = [0; 512];
        raw.read_at(start, &mut boot).unwrap();
        let end = if &boot[3..11] == b"NTFS    " {
            (le64(&boot, 40) * 512).min(len)
        } else {
            len
        };
        let (mut same, mut bad) = (0, Vec::new());
        let (mut ours, mut theirs) = ([0; PAGE], [0; PAGE]);
        for at in (0..end).step_by(PAGE) {
            if !used.is_used((start + at) / PAGE as u64) {
                continue;
            }
            let n = (end - at).min(PAGE as u64) as usize;
            sna.read_at(at, &mut ours[..n]).unwrap();
            raw.read_at(start + at, &mut theirs[..n]).unwrap();
            if ours[..n] == theirs[..n] {
                same += 1;
            } else {
                bad.push(at);
            }
        }
        println!(
            "{}: {same} pages the same, {} different, {} blocks, size {}",
            f[0],
            bad.len(),
            sna.info().stored_blocks,
            sna.info().size
        );
        assert!(
            bad.is_empty(),
            "{}: differs at {:?}",
            f[0],
            &bad[..bad.len().min(8)]
        );
        assert!(same > 0);

        let mut first = Part::open(&image).unwrap();
        let head = Head::read(&mut first).unwrap();
        let mut files = parts(first, &head).unwrap();
        let indexed = read_index(&mut files).unwrap();
        assert_eq!(
            indexed,
            scan(&mut files, head.data_at).unwrap().0,
            "{}",
            f[0]
        );
    }
}
