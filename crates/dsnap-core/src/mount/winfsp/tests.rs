//! The callbacks, called the way the driver calls them, but without it.

use super::*;
use std::mem::size_of;

#[test]
fn the_structures_have_the_sizes_the_header_asserts() {
    assert_eq!(size_of::<VolumeParams>(), 504);
    assert_eq!(std::mem::offset_of!(VolumeParams, more_valid), 456);
    assert_eq!(size_of::<VolInfo>(), 88);
    assert_eq!(size_of::<FileInfo>(), 72);
    assert_eq!(size_of::<DirInfo>(), 104);
    assert_eq!(size_of::<Interface>(), 64 * size_of::<usize>());
}

fn fixture() -> Box<Shared> {
    let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/files-ntfs.dsna");
    let img = crate::image::open_with_parent(&p, None, None).unwrap();
    let b = Browser::open(img, None, Box::new(|_, _| {})).unwrap();
    shared(b, "a label that is much longer than thirty-two characters").unwrap()
}

fn fs_of(s: &Shared) -> FileSystem {
    FileSystem {
        version: 0,
        user_context: (s as *const Shared).cast_mut().cast(),
    }
}

fn opened(fs: Fs, path: &str, options: u32) -> std::result::Result<(Ctx, FileInfo), Status> {
    let mut ctx = null_mut();
    let mut info = FileInfo::default();
    let mut name = wide(path);
    match unsafe { open(fs, name.as_mut_ptr(), options, 0, &mut ctx, &mut info) } {
        SUCCESS => Ok((ctx, info)),
        s => Err(s),
    }
}

/// All names of a directory, taken in calls with a buffer of `len` bytes.
fn names(fs: Fs, dir: Ctx, len: usize) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    loop {
        let mut buf = vec![0xEEu8; len];
        let mut done = 0u32;
        let mut marker = out.last().map(wide);
        let m = marker.as_mut().map_or(null_mut(), |m| m.as_mut_ptr());
        let s = unsafe {
            read_directory(
                fs,
                dir,
                null_mut(),
                m,
                buf.as_mut_ptr(),
                len as u32,
                &mut done,
            )
        };
        assert_eq!(s, SUCCESS);
        let mut at = 0usize;
        while at < done as usize {
            let size = u16::from_le_bytes([buf[at], buf[at + 1]]) as usize;
            if size == 0 {
                return out;
            }
            let units: Vec<u16> = buf[at + 104..at + size]
                .chunks(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .collect();
            out.push(String::from_utf16(&units).unwrap());
            at += size.next_multiple_of(8);
        }
        assert!(done > 0, "the buffer is too small for one entry");
    }
}

#[test]
fn directories_are_complete_whatever_the_buffer() {
    let s = fixture();
    let mut f = fs_of(&s);
    let fs: Fs = &mut f;
    let (root, info) = opened(fs, "\\", 0).unwrap();
    assert_eq!(info.attributes, ATTR_DIRECTORY);
    let all = names(fs, root, 65536);
    assert!(all.contains(&"docs".to_string()) && !all.contains(&".".to_string()));
    assert_eq!(names(fs, root, 700), all);
    let (docs, _) = opened(fs, "\\DOCS", FILE_DIRECTORY_FILE).unwrap();
    let inside = names(fs, docs, 4096);
    assert_eq!(inside[..2], [".", ".."]);
    assert_eq!(names(fs, docs, 400), inside);
}

#[test]
fn files_are_opened_read_and_refused() {
    let s = fixture();
    let mut f = fs_of(&s);
    let fs: Fs = &mut f;
    let big = "\\docs\\deep\\er\\and\\deeper\\big.bin";
    let (ctx, info) = opened(fs, big, FILE_NON_DIRECTORY_FILE).unwrap();
    assert_eq!((info.size, info.attributes), (3_000_001, ATTR_READONLY));
    let mut buf = vec![0u8; 100];
    let mut done = 0;
    let mut at = |offset| unsafe { read(fs, ctx, buf.as_mut_ptr(), offset, 100, &mut done) };
    assert_eq!(at(3_000_001), END_OF_FILE);
    assert_eq!(at(2_999_999), SUCCESS);
    assert_eq!(done, 2);

    assert_eq!(opened(fs, "\\no\\such", 0).unwrap_err(), NOT_FOUND);
    assert_eq!(
        opened(fs, big, FILE_DIRECTORY_FILE).unwrap_err(),
        NOT_A_DIRECTORY
    );
    assert_eq!(
        opened(fs, "\\docs", FILE_NON_DIRECTORY_FILE).unwrap_err(),
        IS_A_DIRECTORY
    );
    assert_eq!(opened(fs, "\\symlink", 0).unwrap_err(), LINK_NOT_RESOLVED);
    let mut v = VolInfo {
        total: 0,
        free: 1,
        label_bytes: 0,
        label: [0; 32],
    };
    assert_eq!(unsafe { get_volume_info(fs, &mut v) }, SUCCESS);
    assert_eq!((v.free, v.label_bytes), (0, 64));
}

#[test]
fn the_security_descriptor_goes_out_whole_or_not_at_all() {
    let s = fixture();
    let mut f = fs_of(&s);
    let fs: Fs = &mut f;
    let mut size = 1usize;
    let mut one = [0u8; 1];
    let r = unsafe { get_security(fs, null_mut(), one.as_mut_ptr().cast(), &mut size) };
    assert_eq!((r, one[0]), (BUFFER_OVERFLOW, 0));
    let mut buf = vec![0u8; size];
    let mut name = wide("\\docs");
    let mut attributes = 0;
    let r = unsafe {
        get_security_by_name(
            fs,
            name.as_mut_ptr(),
            &mut attributes,
            buf.as_mut_ptr().cast(),
            &mut size,
        )
    };
    assert_eq!((r, attributes), (SUCCESS, ATTR_DIRECTORY));
    assert!(buf == s.security);
}

#[test]
fn where_to_mount() {
    assert_eq!(wanted_point(None, false).unwrap(), None);
    // Elevated, a letter has to go through the mount manager to be seen.
    let p = wanted_point(None, true).unwrap().unwrap();
    assert!(p.starts_with("\\\\.\\") && p.ends_with(':'), "{p}");
    let system = std::env::var("SystemDrive").unwrap();
    assert!(wanted_point(Some(&system), false).is_err());
    let dir = std::env::temp_dir();
    assert!(wanted_point(dir.to_str(), false).is_err());
    let new = dir.join("dsnap does not exist");
    assert_eq!(
        wanted_point(new.to_str(), true).unwrap().as_deref(),
        new.to_str()
    );
}
