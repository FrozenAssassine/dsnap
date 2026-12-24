//! An image as a disk, asked over iSCSI the way Windows does it, by a small
//! initiator written for this test. No system driver is involved.
#![cfg(any(windows, target_os = "linux"))]

mod common;
use common::realfs::load;
use common::*;

use dsnap_core::backup::{backup, BackupOptions};
use dsnap_core::fsmap::{parttable, ReadAt};
use dsnap_core::image;
use dsnap_core::mount::iscsi::{Target, USER};
use dsnap_core::partitions::ImageView;
use md5::{Digest, Md5};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

struct Mem(Vec<u8>);

impl ReadAt for Mem {
    fn read_at(&mut self, at: u64, buf: &mut [u8]) -> dsnap_core::Result<()> {
        buf.copy_from_slice(&self.0[at as usize..at as usize + buf.len()]);
        Ok(())
    }
    fn size(&self) -> u64 {
        self.0.len() as u64
    }
}

/// `vol` in a partition that begins at sector 2048.
fn disk_with(vol: &[u8], gpt: bool) -> Vec<u8> {
    let size = vol.len() + (2 << 20);
    if gpt {
        return build_gpt_disk_of(size, &[(2048, vol)]);
    }
    let mut d = vec![0u8; size];
    mbr_entry(&mut d[..512], 0, 0x06, 2048, vol.len() as u64 / 512);
    d[440..444].copy_from_slice(b"SIGN");
    put_u16(&mut d, 510, 0xAA55);
    d[1 << 20..][..vol.len()].copy_from_slice(vol);
    d
}

struct Client {
    s: TcpStream,
    cmd: u32,
    tag: u32,
    piece: usize,
}

type Pdu = ([u8; 48], Vec<u8>);

impl Client {
    fn send(&mut self, mut head: [u8; 48], data: &[u8]) {
        head[5..8].copy_from_slice(&(data.len() as u32).to_be_bytes()[1..]);
        let mut out = head.to_vec();
        out.extend_from_slice(data);
        out.resize(out.len().next_multiple_of(4), 0);
        self.s.write_all(&out).unwrap();
    }

    fn receive(&mut self) -> Option<Pdu> {
        let mut head = [0u8; 48];
        self.s.read_exact(&mut head).ok()?;
        let n = u32::from_be_bytes([0, head[5], head[6], head[7]]) as usize;
        let mut data = vec![0u8; n.next_multiple_of(4)];
        self.s.read_exact(&mut data).ok()?;
        data.truncate(n);
        Some((head, data))
    }

    fn login_step(&mut self, flags: u8, keys: &[(&str, String)]) -> Pdu {
        let mut h = [0u8; 48];
        h[0] = 0x43;
        h[1] = flags;
        h[24..28].copy_from_slice(&self.cmd.to_be_bytes());
        let text: String = keys.iter().map(|(k, v)| format!("{k}={v}\0")).collect();
        self.send(h, text.as_bytes());
        self.receive().unwrap()
    }

    /// The status class and detail if it is turned away.
    fn login(port: u16, name: &str, secret: &str, piece: usize) -> Result<Client, [u8; 2]> {
        let s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        let mut c = Client {
            s,
            cmd: 7,
            tag: 0,
            piece,
        };
        let refused = |p: &Pdu| (p.0[36] != 0).then_some([p.0[36], p.0[37]]);
        let me = (
            "InitiatorName",
            "iqn.1991-05.com.microsoft:test".to_string(),
        );
        let first = [
            me,
            ("SessionType", "Normal".into()),
            ("TargetName", name.into()),
            ("AuthMethod", "CHAP".into()),
        ];
        let r = c.login_step(0x81, &first);
        if let Some(e) = refused(&r) {
            return Err(e);
        }
        assert_eq!(value(&r.1, "AuthMethod").unwrap(), "CHAP");
        assert_eq!(r.0[1] & 0x80, 0, "in without a password");
        let r = c.login_step(0x01, &[("CHAP_A", "5".into())]);
        let id: u8 = value(&r.1, "CHAP_I").unwrap().parse().unwrap();
        let challenge = unhex(&value(&r.1, "CHAP_C").unwrap()[2..]);
        let sum = Md5::new()
            .chain_update([id])
            .chain_update(secret)
            .chain_update(challenge)
            .finalize();
        let hex: String = sum.iter().map(|b| format!("{b:02x}")).collect();
        let proof = [("CHAP_N", USER.into()), ("CHAP_R", format!("0x{hex}"))];
        let r = c.login_step(0x81, &proof);
        if let Some(e) = refused(&r) {
            return Err(e);
        }
        assert_eq!(r.0[1], 0x81);
        let wishes = [
            ("HeaderDigest", "None,CRC32C".to_string()),
            ("MaxRecvDataSegmentLength", piece.to_string()),
            ("MaxBurstLength", "65536".into()),
            ("InitialR2T", "No".into()),
            ("X-odd", "1".into()),
        ];
        let r = c.login_step(0x87, &wishes);
        assert_eq!((r.0[36], r.0[1]), (0, 0x87));
        assert_eq!(value(&r.1, "HeaderDigest").unwrap(), "None");
        assert_eq!(value(&r.1, "InitialR2T").unwrap(), "Yes");
        assert_eq!(value(&r.1, "X-odd").unwrap(), "NotUnderstood");
        Ok(c)
    }

    /// The data, or the sense key and code.
    fn command(&mut self, cdb: &[u8], want: usize) -> Result<Vec<u8>, [u8; 2]> {
        self.tag += 1;
        let mut h = [0u8; 48];
        h[0] = 0x01;
        h[1] = 0x80 | 0x40;
        h[16..20].copy_from_slice(&self.tag.to_be_bytes());
        h[20..24].copy_from_slice(&(want as u32).to_be_bytes());
        h[24..28].copy_from_slice(&self.cmd.to_be_bytes());
        h[32..32 + cdb.len()].copy_from_slice(cdb);
        self.cmd += 1;
        self.send(h, &[]);
        let mut got = Vec::new();
        loop {
            let (h, d) = self.receive().unwrap();
            let be = |i: usize| u32::from_be_bytes(h[i..i + 4].try_into().unwrap());
            assert_eq!(be(16), self.tag);
            assert_eq!(be(28), self.cmd, "expects another command");
            if h[0] == 0x25 {
                assert!(d.len() <= self.piece);
                assert_eq!(be(40) as usize, got.len());
                got.extend(d);
                // The last piece of a burst, and only it, is marked.
                let ends = got.len() % 65536 == 0;
                if ends {
                    assert_eq!(h[1] & 0x80, 0x80);
                }
                continue;
            }
            assert_eq!(h[0], 0x21);
            let missing = if h[1] & 2 != 0 { be(44) as usize } else { 0 };
            assert_eq!(missing, want - got.len());
            return match h[3] {
                0 => Ok(got),
                _ => Err([d[2 + 2], d[2 + 12]]),
            };
        }
    }

    fn read(&mut self, sector: u64, count: u32, size: usize) -> Result<Vec<u8>, [u8; 2]> {
        let mut c = [0u8; 16];
        c[0] = 0x88;
        c[2..10].copy_from_slice(&sector.to_be_bytes());
        c[10..14].copy_from_slice(&count.to_be_bytes());
        self.command(&c, count as usize * size)
    }

    fn capacity(&mut self) -> (u64, usize) {
        let mut c = [0u8; 16];
        c[0] = 0x9E;
        c[1] = 0x10;
        c[13] = 32;
        let d = self.command(&c, 32).unwrap();
        (
            u64::from_be_bytes(d[..8].try_into().unwrap()) + 1,
            u32::from_be_bytes(d[8..12].try_into().unwrap()) as usize,
        )
    }

    fn whole(&mut self) -> Vec<u8> {
        let (n, size) = self.capacity();
        let mut out = Vec::new();
        let step = (3 << 20) / size as u64;
        while (out.len() / size) < n as usize {
            let at = (out.len() / size) as u64;
            out.extend(self.read(at, step.min(n - at) as u32, size).unwrap());
        }
        out
    }
}

fn value(text: &[u8], key: &str) -> Option<String> {
    text.split(|&b| b == 0).find_map(|t| {
        let (k, v) = std::str::from_utf8(t).ok()?.split_once('=')?;
        (k == key).then(|| v.to_string())
    })
}

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

type Told = Arc<Mutex<Vec<String>>>;

fn offer(image: &Path) -> (Target, Told) {
    let told = Told::default();
    let t = told.clone();
    let img = image::open_with_parent(image, None, None).unwrap();
    let report = Box::new(move |p: &str, w: &str| t.lock().unwrap().push(format!("{p}: {w}")));
    (Target::start(img, None, report).unwrap(), told)
}

fn enter(t: &Target) -> Client {
    Client::login(t.port, &t.name, &t.secret, 8192).unwrap()
}

fn imaged(dir: &Path, name: &str, bytes: &[u8], opts: &BackupOptions) -> PathBuf {
    let src = dir.join(format!("{name}.img"));
    std::fs::write(&src, bytes).unwrap();
    let image = dir.join(format!("{name}.dsna"));
    backup(src.to_str().unwrap(), &image, opts, &mut |_| true).unwrap();
    image
}

fn opts() -> BackupOptions {
    BackupOptions {
        block_size: 64 * 1024,
        ..Default::default()
    }
}

#[test]
fn only_who_knows_the_secret_gets_in() {
    let dir = tempfile::tempdir().unwrap();
    let (t, _) = offer(&imaged(dir.path(), "v", &load("files-fat16"), &opts()));
    let wrong = Client::login(t.port, &t.name, "0000000000000000", 8192);
    assert_eq!(wrong.err(), Some([2, 1]));
    let other = Client::login(t.port, "iqn.2026-12.invalid.dsnap:x", &t.secret, 8192);
    assert_eq!(other.err(), Some([2, 3]));

    // Straight to the end of the login, without a word about who it is.
    let s = TcpStream::connect(("127.0.0.1", t.port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    let mut c = Client {
        s,
        cmd: 0,
        tag: 0,
        piece: 8192,
    };
    for flags in [0x87, 0x83] {
        let keys = [("TargetName", t.name.clone())];
        let r = c.login_step(flags, &keys).0;
        assert!(r[36] == 2 || r[1] & 0x80 == 0, "{flags:x}: {r:x?}");
        c.s = TcpStream::connect(("127.0.0.1", t.port)).unwrap();
    }
    // Somebody who says nothing does not keep the owner out.
    let _silent = TcpStream::connect(("127.0.0.1", t.port)).unwrap();
    drop(c);
    enter(&t).capacity();
}

#[test]
fn a_volume_gets_a_table_around_it_and_nothing_can_be_written() {
    let dir = tempfile::tempdir().unwrap();
    let bytes = load("files-fat16");
    let (t, _) = offer(&imaged(dir.path(), "v", &bytes, &opts()));
    let mut c = enter(&t);
    let disk = c.whole();
    assert_eq!(disk.len() as u64, t.size);
    let table = parttable::read(&mut Mem(disk.clone())).unwrap().unwrap();
    let [p] = table.partitions[..] else {
        panic!("{table:?}")
    };
    assert_eq!((p.start, p.len), (1 << 20, bytes.len() as u64));
    // What was free in the volume is zeros in the image.
    let mut img = image::open_with_parent(&dir.path().join("v.dsna"), None, None).unwrap();
    let mut inside = vec![0u8; bytes.len()];
    ImageView::new(&mut img)
        .unwrap()
        .read_at(0, &mut inside)
        .unwrap();
    assert!(disk[1 << 20..][..bytes.len()] == inside[..]);

    let mut write = [0u8; 10];
    write[0] = 0x2A;
    write[8] = 1;
    assert_eq!(c.command(&write, 0), Err([7, 0x27]));
    let mode = c.command(&[0x1A, 0, 0x3F, 0, 192, 0], 192).unwrap();
    assert_eq!(mode[2] & 0x80, 0x80, "says it is protected");
    let (n, size) = c.capacity();
    assert_eq!(c.read(n, 1, size), Err([5, 0x21]));
    assert_eq!(c.read(u64::MAX, 2, size), Err([5, 0x21]));
    // Less room than there would be data for, as Windows asks first.
    assert_eq!(c.command(&[0x12, 0, 0, 0, 36, 0], 5).unwrap().len(), 5);
    assert_eq!(
        c.command(&[0x12, 1, 0x83, 0, 255, 0], 255).unwrap()[1],
        0x83
    );
    assert_eq!(c.command(&[0xF1], 0), Err([5, 0x20]));
}

/// Windows leaves a disk offline whose identity is there already, and the
/// disk an image came from usually is.
#[test]
fn a_disk_gets_another_identity_always_the_same_one() {
    let dir = tempfile::tempdir().unwrap();
    let vol = load("files-fat12");
    for gpt in [false, true] {
        let src = disk_with(&vol, gpt);
        let name = if gpt { "gpt" } else { "mbr" };
        let image = imaged(dir.path(), name, &src, &opts());
        let (t, _) = offer(&image);
        let disk = enter(&t).whole();
        let parts = |d: &[u8]| {
            let t = parttable::read(&mut Mem(d.to_vec())).unwrap();
            t.unwrap().partitions
        };
        let old = parts(&src);
        let new = parts(&disk);
        assert_eq!(old, new, "the same partitions in the same places");
        let id = |d: &[u8]| {
            if gpt {
                d[512 + 56..512 + 72].to_vec()
            } else {
                d[440..444].to_vec()
            }
        };
        assert_ne!(id(&src), id(&disk));
        drop(t);
        let (t, _) = offer(&image);
        assert!(disk == enter(&t).whole());
        if gpt {
            // The copy at the end alone is enough to find it all again.
            let mut torn = disk;
            torn[512..1024].fill(0);
            assert_eq!(parts(&torn), old);
        }
    }
}

#[test]
fn what_the_image_lacks_is_a_read_error() {
    let dir = tempfile::tempdir().unwrap();
    let options = BackupOptions {
        exclude: vec!["fragmented file.bin".into()],
        ..opts()
    };
    let image = imaged(dir.path(), "v", &load("files-fat16"), &options);
    let img = image::open_with_parent(&image, None, None).unwrap();
    let (at, len) = img.metadata().excluded[0];
    let (t, told) = offer(&image);
    let mut c = enter(&t);
    let sector = ((1 << 20) + at) / 512;
    assert_eq!(c.read(sector, 8, 512), Err([3, 0x11]));
    assert_eq!(c.read(sector + 1, 1, 512), Err([3, 0x11]));
    assert!(c.read(sector - 1, 1, 512).is_ok());
    assert!(c.read(sector + len / 512, 1, 512).is_ok());
    let told = told.lock().unwrap();
    assert!(told.len() == 1 && told[0].contains("left out"), "{told:?}");
}

#[test]
fn it_ends_when_dropped_and_lets_a_second_one_in_after_a_break() {
    let dir = tempfile::tempdir().unwrap();
    let (t, _) = offer(&imaged(dir.path(), "v", &load("files-fat12"), &opts()));
    drop(enter(&t));
    let mut c = enter(&t);
    c.capacity();
    let port = t.port;
    drop(t);
    assert!(c.receive().is_none());
    assert!(TcpStream::connect(("127.0.0.1", port)).is_err());
}
