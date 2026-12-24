//! Reading the NTFS cluster allocation bitmap straight off the volume.
//!
//! Windows can answer this with an ioctl, but only for a volume it has
//! mounted. Parsing `$Bitmap` ourselves covers the cases that matters
//! besides: Linux, and image *files*, which is how this code is tested.
//!
//! The route is: boot sector -> `$MFT` (record 0) -> its data runs ->
//! `$Bitmap` (record 6) -> its data runs -> the bitmap itself.

use super::UsedMap;
use crate::error::{Error, Result};

const ATTR_DATA: u32 = 0x80;
const ATTR_END: u32 = 0xFFFF_FFFF;
const MFT_RECORD_LOGFILE: u64 = 2;
const MFT_RECORD_BITMAP: u64 = 6;

fn u16le(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes(b[at..at + 2].try_into().unwrap())
}
fn u32le(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}
fn u64le(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}

/// Geometry read from the NTFS boot sector.
#[derive(Debug, Clone, Copy)]
pub struct NtfsGeometry {
    pub bytes_per_sector: u32,
    pub cluster_size: u64,
    pub total_clusters: u64,
    /// As the boot sector counts them: without the backup boot sector.
    pub total_sectors: u64,
    pub mft_lcn: u64,
    pub mft_record_size: u64,
}

pub fn read_geometry(src: &mut dyn super::ReadAt) -> Result<NtfsGeometry> {
    let mut boot = vec![0u8; 512];
    src.read_at(0, &mut boot)?;
    if &boot[3..11] != b"NTFS    " {
        return Err(Error::other("not an NTFS volume"));
    }

    let bytes_per_sector = u16le(&boot, 0x0B) as u32;
    let spc_raw = boot[0x0D];
    if bytes_per_sector == 0 || !bytes_per_sector.is_power_of_two() {
        return Err(Error::other("NTFS boot sector has a bogus sector size"));
    }
    // Values above 0x80 are a negative power of two, used for clusters
    // larger than 64 KiB.
    let sectors_per_cluster = if spc_raw > 0x80 {
        match 256 - spc_raw as u32 {
            n @ 0..=16 => 1u64 << n,
            _ => return Err(Error::other("NTFS boot sector has a bogus cluster size")),
        }
    } else if spc_raw == 0 {
        return Err(Error::other("NTFS boot sector has a bogus cluster size"));
    } else {
        spc_raw as u64
    };
    let cluster_size = sectors_per_cluster * bytes_per_sector as u64;

    let total_sectors = u64le(&boot, 0x28);
    let mft_lcn = u64le(&boot, 0x30);

    let raw = boot[0x40] as i8;
    let mft_record_size = if raw < 0 {
        1u64.checked_shl(-(raw as i32) as u32).unwrap_or(0)
    } else {
        raw as u64 * cluster_size
    };
    if mft_record_size == 0 || mft_record_size > 1 << 20 {
        return Err(Error::other("NTFS boot sector has a bogus MFT record size"));
    }

    Ok(NtfsGeometry {
        bytes_per_sector,
        cluster_size,
        total_clusters: total_sectors.saturating_mul(bytes_per_sector as u64) / cluster_size,
        total_sectors,
        mft_lcn,
        mft_record_size,
    })
}

/// Undo the update-sequence fixups NTFS applies to the last two bytes of
/// every sector of a metadata record.
///
/// The stride follows from the array's own length: it is 512 bytes also on
/// disks with larger sectors.
pub(crate) fn apply_fixups(rec: &mut [u8], signature: &[u8; 4]) -> Result<()> {
    if rec.len() < 48 || &rec[0..4] != signature {
        return Err(Error::other("NTFS record has no valid signature"));
    }
    let usa_off = u16le(rec, 0x04) as usize;
    let usa_count = u16le(rec, 0x06) as usize;
    if usa_count == 0 || usa_off + usa_count * 2 > rec.len() {
        return Err(Error::other("MFT record has a bad update sequence array"));
    }
    let usn = [rec[usa_off], rec[usa_off + 1]];
    let stride = match rec.len().checked_div(usa_count - 1) {
        Some(n) if n >= 512 && n * (usa_count - 1) == rec.len() => n,
        _ => 512,
    };
    for i in 1..usa_count {
        let sector_end = i * stride;
        if sector_end < 2 || sector_end > rec.len() {
            break;
        }
        let at = sector_end - 2;
        // The bytes currently at the end of each sector must equal the USN,
        // otherwise the record was torn mid-write.
        if rec[at] != usn[0] || rec[at + 1] != usn[1] {
            return Err(Error::other(
                "MFT record failed its update-sequence check (damaged volume?)",
            ));
        }
        rec[at] = rec[usa_off + i * 2];
        rec[at + 1] = rec[usa_off + i * 2 + 1];
    }
    Ok(())
}

/// One extent of a non-resident attribute.
#[derive(Debug, Clone, Copy)]
pub struct Run {
    /// `None` for a sparse run, which reads as zeros.
    pub lcn: Option<i64>,
    pub clusters: u64,
}

/// Decode an NTFS data-run list.
pub(crate) fn parse_runlist(b: &[u8]) -> Result<Vec<Run>> {
    let mut runs = Vec::new();
    let mut i = 0usize;
    let mut prev_lcn: i64 = 0;
    while i < b.len() {
        let header = b[i];
        if header == 0 {
            break;
        }
        let len_bytes = (header & 0x0f) as usize;
        let off_bytes = (header >> 4) as usize;
        i += 1;
        if !(1..=8).contains(&len_bytes) || off_bytes > 8 || i + len_bytes + off_bytes > b.len() {
            return Err(Error::other("truncated NTFS data run"));
        }

        let mut clusters: u64 = 0;
        for k in 0..len_bytes {
            clusters |= (b[i + k] as u64) << (8 * k);
        }
        i += len_bytes;

        let lcn = if off_bytes == 0 {
            None // sparse
        } else {
            // The offset is a signed delta from the previous run's LCN.
            let mut v: i64 = 0;
            for k in 0..off_bytes {
                v |= (b[i + k] as i64) << (8 * k);
            }
            let unused = 64 - 8 * off_bytes as u32;
            v = v << unused >> unused; // extend the sign
            prev_lcn = prev_lcn.wrapping_add(v);
            Some(prev_lcn)
        };
        i += off_bytes;

        if clusters == 0 {
            return Err(Error::other("NTFS data run of zero length"));
        }
        runs.push(Run { lcn, clusters });
    }
    Ok(runs)
}

/// A non-resident attribute's extents plus its logical size.
#[derive(Debug, Clone)]
pub struct AttrData {
    pub runs: Vec<Run>,
    pub real_size: u64,
    pub resident: Option<Vec<u8>>,
}

/// Find an attribute by type within a fixed-up MFT record.
///
/// Only unnamed attributes are considered, which is what `$DATA` of `$MFT`
/// and `$Bitmap` are.
fn find_attribute(rec: &[u8], attr_type: u32) -> Result<AttrData> {
    let used = u32le(rec, 0x18) as usize;
    let limit = used.min(rec.len());
    let mut at = u16le(rec, 0x14) as usize;

    while at + 8 <= limit {
        let a_type = u32le(rec, at);
        if a_type == ATTR_END {
            break;
        }
        let a_len = u32le(rec, at + 4) as usize;
        if a_len < 16 || at + a_len > limit {
            return Err(Error::other("MFT attribute length is out of range"));
        }
        let non_resident = rec[at + 8] != 0;
        let name_len = rec[at + 9];

        if a_type == attr_type && name_len == 0 {
            if non_resident {
                let run_off = u16le(rec, at + 0x20) as usize;
                let real_size = u64le(rec, at + 0x30);
                if at + run_off > limit {
                    return Err(Error::other("MFT run list offset is out of range"));
                }
                let runs = parse_runlist(&rec[at + run_off..at + a_len])?;
                return Ok(AttrData {
                    runs,
                    real_size,
                    resident: None,
                });
            } else {
                let val_len = u32le(rec, at + 0x10) as usize;
                let val_off = u16le(rec, at + 0x14) as usize;
                if at + val_off + val_len > limit {
                    return Err(Error::other("resident attribute is out of range"));
                }
                let v = rec[at + val_off..at + val_off + val_len].to_vec();
                return Ok(AttrData {
                    runs: Vec::new(),
                    real_size: val_len as u64,
                    resident: Some(v),
                });
            }
        }
        at += a_len;
    }
    Err(Error::other(format!(
        "MFT record has no unnamed attribute of type {attr_type:#x}"
    )))
}

/// Read `len` bytes at logical offset `offset` from a run-backed attribute.
fn read_runs(
    src: &mut dyn super::ReadAt,
    runs: &[Run],
    cluster_size: u64,
    offset: u64,
    len: u64,
) -> Result<Vec<u8>> {
    let mut out = vec![0u8; len as usize];
    let mut vcn_base: u64 = 0; // byte offset of the current run
    let mut done: u64 = 0;

    for run in runs {
        let run_bytes = run.clusters * cluster_size;
        let run_start = vcn_base;
        let run_end = vcn_base + run_bytes;
        vcn_base = run_end;

        if offset + len <= run_start || offset + done >= run_end {
            continue;
        }
        let want_from = (offset + done).max(run_start);
        let want_to = (offset + len).min(run_end);
        if want_to <= want_from {
            continue;
        }
        let n = want_to - want_from;
        let dst_at = (want_from - offset) as usize;

        match run.lcn {
            // Sparse: already zeros in `out`.
            None => {}
            Some(lcn) => {
                if lcn < 0 {
                    return Err(Error::other("negative LCN in NTFS run list"));
                }
                let phys = lcn as u64 * cluster_size + (want_from - run_start);
                src.read_at(phys, &mut out[dst_at..dst_at + n as usize])?;
            }
        }
        done = want_to - offset;
        if done >= len {
            break;
        }
    }
    Ok(out)
}

/// Read one MFT record, following the `$MFT` run list so a fragmented MFT
/// still works.
fn read_mft_record(
    src: &mut dyn super::ReadAt,
    geo: &NtfsGeometry,
    mft_runs: &[Run],
    record_no: u64,
) -> Result<Vec<u8>> {
    let off = record_no * geo.mft_record_size;
    let mut rec = read_runs(src, mft_runs, geo.cluster_size, off, geo.mft_record_size)?;
    apply_fixups(&mut rec, b"FILE")?;
    Ok(rec)
}

/// Build a used-block map from the NTFS `$Bitmap` file.
pub fn used_map(src: &mut dyn super::ReadAt, block_size: u64) -> Result<Option<UsedMap>> {
    let geo = match read_geometry(src) {
        Ok(g) => g,
        Err(_) => return Ok(None),
    };

    // Record 0 is $MFT. Its first extent always begins at mft_lcn, which is
    // enough to read the record that describes the rest of the MFT.
    let bootstrap = vec![Run {
        lcn: Some(geo.mft_lcn as i64),
        clusters: geo.mft_record_size.div_ceil(geo.cluster_size).max(1),
    }];
    let rec0 = match read_mft_record(src, &geo, &bootstrap, 0) {
        Ok(r) => r,
        Err(_) => return Ok(None),
    };
    let mft_data = match find_attribute(&rec0, ATTR_DATA) {
        Ok(a) => a,
        Err(_) => return Ok(None),
    };
    if mft_data.runs.is_empty() {
        return Ok(None);
    }

    let rec6 = match read_mft_record(src, &geo, &mft_data.runs, MFT_RECORD_BITMAP) {
        Ok(r) => r,
        Err(_) => return Ok(None),
    };
    let bitmap_attr = match find_attribute(&rec6, ATTR_DATA) {
        Ok(a) => a,
        Err(_) => return Ok(None),
    };

    let needed_bytes = geo.total_clusters.div_ceil(8);
    // All of the bitmap or nothing: what is missing would read as free. Part
    // of its extents are elsewhere when it is so fragmented that its record
    // could not hold them all.
    let there = bitmap_attr
        .runs
        .iter()
        .take_while(|r| r.lcn.is_some())
        .fold(0u64, |n, r| n.saturating_add(r.clusters))
        .saturating_mul(geo.cluster_size);
    let bits = match bitmap_attr.resident {
        _ if needed_bytes == 0 || bitmap_attr.real_size < needed_bytes => return Ok(None),
        Some(res) => res,
        None if there < needed_bytes => return Ok(None),
        None => read_runs(src, &bitmap_attr.runs, geo.cluster_size, 0, needed_bytes)?,
    };

    let mut map = super::from_cluster_bitmap(
        &bits,
        geo.total_clusters,
        geo.cluster_size,
        block_size,
        src.size(),
    );
    // The backup boot sector sits behind the last sector the volume counts.
    // That is usually the end of the partition, and so in the last block
    // anyway, but not when the partition is larger than the file system.
    let sector = geo.bytes_per_sector as u64;
    let backup = geo.total_sectors.saturating_mul(sector);
    if backup.saturating_add(sector) <= src.size() {
        map.set_range_used(backup, sector, block_size);
    }
    Ok(Some(map))
}

/// Does the log hold changes that are not in the file system yet?
///
/// So it is after a crash: clusters that were given to a file just before
/// may still be free in `$Bitmap`. A volume that is mounted looks the same.
/// `false` where the log cannot be understood; Windows then starts a new one.
pub fn needs_replay(src: &mut dyn super::ReadAt) -> Result<bool> {
    let geo = read_geometry(src)?;
    let first = Run {
        lcn: Some(geo.mft_lcn as i64),
        clusters: geo.mft_record_size.div_ceil(geo.cluster_size).max(1),
    };
    let mft = find_attribute(&read_mft_record(src, &geo, &[first], 0)?, ATTR_DATA)?;
    let rec = read_mft_record(src, &geo, &mft.runs, MFT_RECORD_LOGFILE)?;
    let log = find_attribute(&rec, ATTR_DATA)?;
    // There are two restart pages, written in turn. The newer one counts.
    let mut newest: Option<(u64, bool)> = None;
    let mut at = 0;
    for _ in 0..2 {
        if log.real_size < at + 4096 {
            break;
        }
        let page = read_runs(src, &log.runs, geo.cluster_size, at, 4096)?;
        let area = u16le(&page, 0x18) as usize;
        if &page[..4] == b"RSTR" && area + 0x10 <= 510 {
            let in_use = u16le(&page, area + 0x0C) != 0xFFFF;
            let clean = u16le(&page, area + 0x0E) & 2 != 0;
            let lsn = u64le(&page, area);
            if newest.map_or(true, |(n, _)| lsn > n) {
                newest = Some((lsn, in_use && !clean));
            }
            at = (u32le(&page, 0x10) as u64).clamp(4096, 65536);
        } else {
            at = 4096;
        }
    }
    Ok(newest.is_some_and(|(_, dirty)| dirty))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runlist_simple() {
        // 0x21 0x05 0x10 0x00 -> 1 length byte, 2 offset bytes: 5 clusters at LCN 0x10
        let runs = parse_runlist(&[0x21, 0x05, 0x10, 0x00, 0x00]).unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].clusters, 5);
        assert_eq!(runs[0].lcn, Some(0x10));
    }

    #[test]
    fn runlist_negative_delta() {
        // Second run steps backwards by 0x10 clusters.
        let runs = parse_runlist(&[0x11, 0x04, 0x20, 0x11, 0x04, 0xF0, 0x00]).unwrap();
        assert_eq!(runs.len(), 2);
        assert_eq!(runs[0].lcn, Some(0x20));
        assert_eq!(runs[1].lcn, Some(0x20 - 0x10));
    }

    #[test]
    fn runlist_sparse() {
        // off_bytes == 0 means a sparse run.
        let runs = parse_runlist(&[0x01, 0x07, 0x00]).unwrap();
        assert_eq!(runs.len(), 1);
        assert!(runs[0].lcn.is_none());
        assert_eq!(runs[0].clusters, 7);
    }

    #[test]
    fn fixups_are_applied_and_checked() {
        let mut rec = vec![0u8; 1024];
        rec[0..4].copy_from_slice(b"FILE");
        // USA at offset 48, 3 entries: the USN plus one per sector.
        rec[0x04..0x06].copy_from_slice(&48u16.to_le_bytes());
        rec[0x06..0x08].copy_from_slice(&3u16.to_le_bytes());
        rec[0x18..0x1C].copy_from_slice(&1024u32.to_le_bytes());
        rec[48] = 0xAA;
        rec[49] = 0xBB;
        rec[50] = 0x11; // real bytes for sector 0
        rec[51] = 0x22;
        rec[52] = 0x33; // real bytes for sector 1
        rec[53] = 0x44;
        // Each sector currently ends with the USN.
        rec[510] = 0xAA;
        rec[511] = 0xBB;
        rec[1022] = 0xAA;
        rec[1023] = 0xBB;

        apply_fixups(&mut rec, b"FILE").unwrap();
        assert_eq!((rec[510], rec[511]), (0x11, 0x22));
        assert_eq!((rec[1022], rec[1023]), (0x33, 0x44));

        // A torn record is rejected.
        let mut torn = rec.clone();
        torn[510] = 0x00;
        assert!(apply_fixups(&mut torn, b"FILE").is_err());
    }
}
