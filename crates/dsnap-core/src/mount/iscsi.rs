//! Just enough of an iSCSI target (RFC 7143) to hand one read-only disk to
//! the initiator every Windows has, on this computer only.
//!
//! One session with one connection, no digests, error recovery level 0. Who
//! wants in has to know the secret made up for this mount (CHAP): the port can
//! be reached by every program here, and the image may be an encrypted one.

use super::disk::{derived, Disk};
use super::Report;
use crate::error::{Error, Result};
use crate::format::to_hex;
use crate::image::ImageReader;
use md5::{Digest, Md5};
use rand::RngCore;
use std::collections::HashSet;
use std::io::{ErrorKind, Read, Write};
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// All target names made here begin with this and the port.
pub const NAME_PREFIX: &str = "iqn.2026-12.invalid.dsnap:";
pub const USER: &str = "dsnap";
/// How much we take in one piece. Nothing big ever comes in.
const MAX_IN: usize = 64 * 1024;
const MAX_BURST: u32 = 1 << 20;
/// A stranger who connects and says nothing must not block the way.
const LOGIN_TIME: Duration = Duration::from_secs(5);

/// How many places are reported at most.
const MOST_TOLD: usize = 100;
const LOOK_UP: Duration = Duration::from_millis(200);

struct Shared {
    stop: AtomicBool,
    stream: Mutex<Option<TcpStream>>,
}

/// A disk on offer. Dropping it ends any session.
pub struct Target {
    pub name: String,
    pub port: u16,
    /// Random; 16 characters, the most Windows takes without IPsec.
    pub secret: String,
    pub size: u64,
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl Target {
    pub fn start(mut img: ImageReader, only: Option<u32>, report: Report) -> Result<Target> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        listener.set_nonblocking(true)?;
        let port = listener.local_addr()?.port();
        let random = |n: usize| {
            let mut b = vec![0u8; n];
            rand::rngs::OsRng.fill_bytes(&mut b);
            to_hex(&b)
        };
        let name = format!("{NAME_PREFIX}{port}-{}", random(4));
        let secret = random(8);
        let shared = Arc::new(Shared {
            stop: AtomicBool::new(false),
            stream: Mutex::new(None),
        });
        let (ready, opened) = mpsc::channel();
        let (n, s, sh) = (name.clone(), secret.clone(), shared.clone());
        let thread = std::thread::Builder::new()
            .name("dsnap disk".into())
            .spawn(move || {
                let serial = to_hex(&derived(&img.metadata().image_id, "serial"));
                // If this panics, `ready` is dropped, which says it too.
                let disk = match Disk::new(&mut img, only) {
                    Ok(d) => {
                        let _ = ready.send(Ok(d.size()));
                        d
                    }
                    Err(e) => {
                        let _ = ready.send(Err(e));
                        return;
                    }
                };
                let mut unit = Unit {
                    disk,
                    serial,
                    report,
                    told: HashSet::new(),
                };
                accept(&listener, &mut unit, &n, &s, &sh);
            })?;
        let size = opened
            .recv()
            .unwrap_or_else(|_| Err(Error::other("the image cannot be read")))?;
        Ok(Target {
            name,
            port,
            secret,
            size,
            shared,
            thread: Some(thread),
        })
    }
}

impl Drop for Target {
    fn drop(&mut self) {
        self.stop();
    }
}

impl Target {
    /// Cut the connection and take no other.
    pub fn stop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        if let Ok(s) = self.shared.stream.lock() {
            if let Some(s) = s.as_ref() {
                let _ = s.shutdown(Shutdown::Both);
            }
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn accept(listener: &TcpListener, unit: &mut Unit, name: &str, secret: &str, shared: &Shared) {
    let stopped = || shared.stop.load(Ordering::SeqCst);
    while !stopped() {
        match listener.accept() {
            Ok((stream, _)) => {
                if stream.set_nonblocking(false).is_err() {
                    continue;
                }
                if let Ok(mut s) = shared.stream.lock() {
                    *s = stream.try_clone().ok();
                }
                if stopped() {
                    return;
                }
                let mut c = Connection {
                    stream,
                    stop: &shared.stop,
                    deadline: None,
                    stat_sn: 1,
                    exp_cmd_sn: 0,
                    max_out: 8192,
                    max_burst: 262_144,
                };
                let served = catch_unwind(AssertUnwindSafe(|| {
                    if c.login(name, secret)? {
                        c.serve(unit, name)?;
                    }
                    std::io::Result::Ok(())
                }));
                if served.is_err() {
                    (unit.report)("/", "an internal error; the drive was cut off");
                }
                let _ = c.stream.shutdown(Shutdown::Both);
                if let Ok(mut s) = shared.stream.lock() {
                    *s = None;
                }
            }
            Err(_) => std::thread::sleep(Duration::from_millis(20)),
        }
    }
}

struct Pdu {
    head: [u8; 48],
    data: Vec<u8>,
}

impl Pdu {
    fn op(&self) -> u8 {
        self.head[0] & 0x3F
    }
    fn immediate(&self) -> bool {
        self.head[0] & 0x40 != 0
    }
    fn u32(&self, at: usize) -> u32 {
        u32::from_be_bytes(self.head[at..at + 4].try_into().unwrap())
    }
}

struct Connection<'a> {
    stream: TcpStream,
    stop: &'a AtomicBool,
    /// Only during the login.
    deadline: Option<Instant>,
    stat_sn: u32,
    exp_cmd_sn: u32,
    /// The most the other side takes in one PDU, and in one sequence.
    max_out: u32,
    max_burst: u32,
}

fn broken(what: &str) -> std::io::Error {
    std::io::Error::new(ErrorKind::InvalidData, what)
}

impl Connection<'_> {
    /// Closing a socket does not wake up who waits for it on Windows, so look
    /// up from time to time.
    fn fill(&mut self, buf: &mut [u8]) -> std::io::Result<()> {
        let mut done = 0;
        while done < buf.len() {
            match self.stream.read(&mut buf[done..]) {
                Ok(0) => return Err(ErrorKind::UnexpectedEof.into()),
                Ok(n) => done += n,
                Err(e) => match e.kind() {
                    ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted => {}
                    _ => return Err(e),
                },
            }
            let late = self.deadline.is_some_and(|d| Instant::now() > d);
            if late || self.stop.load(Ordering::SeqCst) {
                return Err(ErrorKind::TimedOut.into());
            }
        }
        Ok(())
    }

    fn receive(&mut self) -> std::io::Result<Pdu> {
        let mut head = [0u8; 48];
        self.fill(&mut head)?;
        let more = head[4] as usize * 4;
        let len = u32::from_be_bytes([0, head[5], head[6], head[7]]) as usize;
        if len > MAX_IN {
            return Err(broken("too much at once"));
        }
        let mut data = vec![0u8; more + len.next_multiple_of(4)];
        self.fill(&mut data)?;
        data.drain(..more);
        data.truncate(len);
        Ok(Pdu { head, data })
    }

    /// `status` is whether this answer uses up a status number.
    fn send(&mut self, mut head: [u8; 48], data: &[u8], status: bool) -> std::io::Result<()> {
        head[5..8].copy_from_slice(&(data.len() as u32).to_be_bytes()[1..]);
        if status {
            head[24..28].copy_from_slice(&self.stat_sn.to_be_bytes());
            self.stat_sn = self.stat_sn.wrapping_add(1);
        }
        head[28..32].copy_from_slice(&self.exp_cmd_sn.to_be_bytes());
        head[32..36].copy_from_slice(&self.exp_cmd_sn.wrapping_add(31).to_be_bytes());
        let mut out = Vec::with_capacity(48 + data.len() + 3);
        out.extend_from_slice(&head);
        out.extend_from_slice(data);
        out.resize(out.len().next_multiple_of(4), 0);
        self.stream.write_all(&out)
    }

    /// `false` if whoever it was may not come in.
    fn login(&mut self, name: &str, secret: &str) -> std::io::Result<bool> {
        self.stream.set_read_timeout(Some(LOOK_UP))?;
        self.deadline = Some(Instant::now() + LOGIN_TIME);
        self.stream.set_nodelay(true)?;
        let mut challenge: Option<(u8, [u8; 16])> = None;
        let mut trusted = false;
        let mut named = false;
        let mut text = Vec::new();
        // Far more rounds than anybody needs.
        for round in 0..20 {
            let p = self.receive()?;
            if p.op() != 0x03 {
                return Err(broken("not a login"));
            }
            if round == 0 {
                self.exp_cmd_sn = p.u32(24);
            }
            let (goes_on, more) = (p.head[1] & 0x80 != 0, p.head[1] & 0x40 != 0);
            let (stage, next) = (p.head[1] >> 2 & 3, p.head[1] & 3);
            let mut head = [0u8; 48];
            head[0] = 0x23;
            head[8..16].copy_from_slice(&p.head[8..16]);
            head[16..20].copy_from_slice(&p.head[16..20]);
            text.extend_from_slice(&p.data);
            if text.len() > MAX_IN {
                return Err(broken("too much at once"));
            }
            if more {
                head[1] = stage << 2;
                self.send(head, &[], true)?;
                continue;
            }
            let keys = pairs(&std::mem::take(&mut text));
            let get = |k: &str| keys.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
            let refuse = |c: &mut Self, mut head: [u8; 48], why: u8| {
                head[1] = stage << 2;
                head[36] = 0x02;
                head[37] = why;
                c.send(head, &[], true).map(|_| false)
            };
            if get("SessionType").is_some_and(|t| t != "Normal") {
                return refuse(self, head, 0x09);
            }
            match get("TargetName") {
                Some(t) if t == name => named = true,
                Some(_) => return refuse(self, head, 0x03),
                None if !named => return refuse(self, head, 0x07),
                None => {}
            }
            let mut answer = String::new();
            let mut say = |k: &str, v: &str| {
                answer.push_str(&format!("{k}={v}\0"));
            };
            let mut done = goes_on;
            match stage {
                0 => {
                    if let Some(r) = get("CHAP_R") {
                        let Some((id, c)) = challenge.take() else {
                            return refuse(self, head, 0x01);
                        };
                        let want = Md5::new()
                            .chain_update([id])
                            .chain_update(secret)
                            .chain_update(c)
                            .finalize();
                        let right = get("CHAP_N") == Some(USER)
                            && binary(r).is_some_and(|r| same(&r, &want));
                        if !right {
                            return refuse(self, head, 0x01);
                        }
                        trusted = true;
                    } else if let Some(a) = get("CHAP_A") {
                        if !a.split(',').any(|a| a == "5") {
                            return refuse(self, head, 0x01);
                        }
                        let mut c = [0u8; 16];
                        rand::rngs::OsRng.fill_bytes(&mut c);
                        let id = rand::rngs::OsRng.next_u32() as u8;
                        challenge = Some((id, c));
                        say("CHAP_A", "5");
                        say("CHAP_I", &id.to_string());
                        say("CHAP_C", &format!("0x{}", to_hex(&c)));
                        done = false;
                    } else if let Some(m) = get("AuthMethod") {
                        if !m.split(',').any(|m| m == "CHAP") {
                            return refuse(self, head, 0x01);
                        }
                        say("AuthMethod", "CHAP");
                        say("TargetPortalGroupTag", "1");
                        done = false;
                    } else {
                        done &= trusted;
                    }
                }
                1 if trusted => {
                    for (k, v) in &keys {
                        self.negotiate(k, v, &mut say);
                    }
                }
                _ => return refuse(self, head, 0x01),
            }
            head[1] = stage << 2;
            if done {
                head[1] |= 0x80 | next;
            }
            let over = done && next == 3;
            if over && !trusted {
                return refuse(self, head, 0x01);
            }
            if over {
                head[14..16].copy_from_slice(&1u16.to_be_bytes());
            }
            self.send(head, answer.as_bytes(), true)?;
            if over {
                self.deadline = None;
                return Ok(true);
            }
        }
        Err(broken("the login does not end"))
    }

    fn negotiate(&mut self, key: &str, value: &str, say: &mut dyn FnMut(&str, &str)) {
        let n = value.parse::<u32>().ok();
        match key {
            "InitiatorName" | "InitiatorAlias" | "TargetName" | "SessionType" => {}
            "HeaderDigest" | "DataDigest" => say(key, "None"),
            "MaxRecvDataSegmentLength" => {
                self.max_out = n.unwrap_or(8192).clamp(512, 1 << 20) & !3;
                say(key, &MAX_IN.to_string());
            }
            "MaxBurstLength" => {
                self.max_burst = n.unwrap_or(262_144).clamp(512, MAX_BURST) & !3;
                say(key, &self.max_burst.to_string());
            }
            "FirstBurstLength" => say(key, &n.unwrap_or(65_536).min(65_536).to_string()),
            "MaxConnections" | "MaxOutstandingR2T" => say(key, "1"),
            "DefaultTime2Wait" => say(key, &n.unwrap_or(2).to_string()),
            "DefaultTime2Retain" | "ErrorRecoveryLevel" => say(key, "0"),
            "InitialR2T" | "DataPDUInOrder" | "DataSequenceInOrder" => say(key, "Yes"),
            // Nothing is ever written, so no data has to come along.
            "ImmediateData" | "OFMarker" | "IFMarker" => say(key, "No"),
            _ => say(key, "NotUnderstood"),
        }
    }

    fn serve(&mut self, unit: &mut Unit, name: &str) -> std::io::Result<()> {
        loop {
            let p = self.receive()?;
            // A data PDU has no command number.
            if !p.immediate() && !matches!(p.op(), 0x05 | 0x10) {
                self.exp_cmd_sn = p.u32(24).wrapping_add(1);
            }
            let mut head = [0u8; 48];
            head[1] = 0x80;
            head[16..20].copy_from_slice(&p.head[16..20]);
            match p.op() {
                0x00 => {
                    if p.u32(16) != u32::MAX {
                        head[0] = 0x20;
                        head[20..24].fill(0xFF);
                        let n = p.data.len().min(self.max_out as usize);
                        self.send(head, &p.data[..n], true)?;
                    }
                }
                0x01 => self.command(&p, unit)?,
                // Commands are carried out one after the other, so there is
                // never one left to abort.
                0x02 => {
                    head[0] = 0x22;
                    self.send(head, &[], true)?;
                }
                0x04 => {
                    head[0] = 0x24;
                    head[20..24].fill(0xFF);
                    let known = pairs(&p.data).iter().any(|(k, _)| k == "SendTargets");
                    let text = if known {
                        format!("TargetName={name}\0")
                    } else {
                        String::new()
                    };
                    self.send(head, text.as_bytes(), true)?;
                }
                0x05 => {}
                0x06 => {
                    head[0] = 0x26;
                    return self.send(head, &[], true);
                }
                _ => {
                    head[0] = 0x3F;
                    head[2] = 0x05;
                    head[16..20].fill(0xFF);
                    self.send(head, &p.head, true)?;
                }
            }
        }
    }

    fn command(&mut self, p: &Pdu, unit: &mut Unit) -> std::io::Result<()> {
        let cdb: [u8; 16] = p.head[32..48].try_into().unwrap();
        let wants = if p.head[1] & 0x40 != 0 { p.u32(20) } else { 0 };
        let lun = &p.head[8..16];
        let mut head = [0u8; 48];
        head[16..20].copy_from_slice(&p.head[16..20]);
        let mut sent = 0u32;
        let mut number = 0u32;
        // Hand data on as it is read; `last` ends the command as well.
        let sense = {
            let mut give = |c: &mut Self, data: &[u8], last: bool| -> std::io::Result<()> {
                let data = &data[..data.len().min((wants - sent) as usize)];
                let mut at = 0;
                while at < data.len() {
                    let room = c.max_burst - sent % c.max_burst;
                    let n = (data.len() - at).min(c.max_out.min(room) as usize);
                    let mut h = head;
                    h[0] = 0x25;
                    h[20..24].fill(0xFF);
                    h[36..40].copy_from_slice(&number.to_be_bytes());
                    h[40..44].copy_from_slice(&sent.to_be_bytes());
                    at += n;
                    sent += n as u32;
                    number += 1;
                    let ends = last && at == data.len();
                    if ends || sent % c.max_burst == 0 {
                        h[1] |= 0x80;
                    }
                    c.send(h, &data[at - n..at], false)?;
                }
                Ok(())
            };
            match unit.answer(&cdb, lun) {
                Answer::Data(d) => {
                    give(self, &d, true)?;
                    None
                }
                Answer::Read(mut at, len) => {
                    let mut left = len.min(wants as u64);
                    let mut buf = vec![0u8; MAX_BURST as usize];
                    let mut wrong = None;
                    while left > 0 {
                        let n = left.min(MAX_BURST as u64) as usize;
                        if let Err(sense) = unit.read(at, &mut buf[..n]) {
                            wrong = Some(sense);
                            break;
                        }
                        left -= n as u64;
                        at += n as u64;
                        give(self, &buf[..n], left == 0)?;
                    }
                    wrong
                }
                Answer::Sense(s) => Some(s),
            }
        };
        head[0] = 0x21;
        head[1] = 0x80;
        // Said for reads and for writes that were turned down alike.
        let left = p.u32(20) - sent;
        if left > 0 {
            head[1] |= 0x02;
            head[44..48].copy_from_slice(&left.to_be_bytes());
        }
        head[36..40].copy_from_slice(&number.to_be_bytes());
        match sense {
            None => self.send(head, &[], true),
            Some([key, code, qualifier]) => {
                head[3] = 0x02;
                let mut d = vec![0u8; 20];
                d[1] = 18;
                d[2..].copy_from_slice(&sense_data(key, code, qualifier));
                self.send(head, &d, true)
            }
        }
    }
}

fn sense_data(key: u8, code: u8, qualifier: u8) -> [u8; 18] {
    let mut s = [0u8; 18];
    s[0] = 0x70;
    s[2] = key;
    s[7] = 10;
    s[12] = code;
    s[13] = qualifier;
    s
}

fn pairs(text: &[u8]) -> Vec<(String, String)> {
    text.split(|&b| b == 0)
        .filter_map(|t| {
            let t = String::from_utf8_lossy(t);
            t.split_once('=').map(|(k, v)| (k.into(), v.into()))
        })
        .collect()
}

fn binary(s: &str) -> Option<Vec<u8>> {
    let h = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X"))?;
    if !h.is_ascii() || h.len() % 2 != 0 {
        return None;
    }
    (0..h.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&h[i..i + 2], 16).ok())
        .collect()
}

/// Without telling by the time it takes how much was right.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0, |x, (a, b)| x | (a ^ b)) == 0
}

/// Sense key, additional code, qualifier.
type Sense = [u8; 3];
const ILLEGAL_COMMAND: Sense = [5, 0x20, 0];
const OUT_OF_RANGE: Sense = [5, 0x21, 0];
const ILLEGAL_FIELD: Sense = [5, 0x24, 0];
const NO_SUCH_UNIT: Sense = [5, 0x25, 0];
const WRITE_PROTECTED: Sense = [7, 0x27, 0];
const UNREADABLE: Sense = [3, 0x11, 0];

enum Answer {
    Data(Vec<u8>),
    Read(u64, u64),
    Sense(Sense),
}

/// The disk as a SCSI logical unit.
struct Unit<'a> {
    disk: Disk<'a>,
    serial: String,
    report: Report,
    told: HashSet<u64>,
}

impl Unit<'_> {
    fn read(&mut self, at: u64, buf: &mut [u8]) -> std::result::Result<(), Sense> {
        match self.disk.read(at, buf) {
            Ok(()) => Ok(()),
            Err(e) => {
                // Windows asks again and again, piece by piece.
                if self.told.len() < MOST_TOLD && self.told.insert(e.at) {
                    (self.report)(&self.disk.place(e.at), &e.why);
                }
                Err(UNREADABLE)
            }
        }
    }

    fn answer(&mut self, c: &[u8; 16], lun: &[u8]) -> Answer {
        let be16 = |i: usize| u16::from_be_bytes([c[i], c[i + 1]]) as u64;
        let be32 = |i: usize| u32::from_be_bytes(c[i..i + 4].try_into().unwrap()) as u64;
        let be64 = |i: usize| u64::from_be_bytes(c[i..i + 8].try_into().unwrap());
        let cut = |mut d: Vec<u8>, n: u64| {
            d.truncate(n as usize);
            Answer::Data(d)
        };
        let ours = lun.iter().all(|&b| b == 0);
        if !ours && !matches!(c[0], 0x12 | 0xA0 | 0x03) {
            return Answer::Sense(NO_SUCH_UNIT);
        }
        let ss = self.disk.sector() as u64;
        let blocks = self.disk.size() / ss;
        let read = |at: u64, n: u64| match at.checked_add(n) {
            Some(end) if end <= blocks => Answer::Read(at * ss, n * ss),
            _ => Answer::Sense(OUT_OF_RANGE),
        };
        match c[0] {
            // Ready; spin up, lock the door, flush, verify: nothing to do.
            0x00 | 0x1B | 0x1E | 0x35 | 0x91 | 0x2F | 0x8F => Answer::Data(Vec::new()),
            0x03 => cut(sense_data(0, 0, 0).to_vec(), c[4] as u64),
            0x12 => match self.inquiry(c[1] & 1 != 0, c[2], ours) {
                Some(d) => cut(d, be16(3)),
                None => Answer::Sense(ILLEGAL_FIELD),
            },
            0x1A | 0x5A => {
                let long = c[0] == 0x5A;
                let page = c[2] & 0x3F;
                if !matches!(page, 0x3F | 0x08 | 0x1C | 0x0A) {
                    return Answer::Sense(ILLEGAL_FIELD);
                }
                let mut pages = Vec::new();
                if matches!(page, 0x3F | 0x08) {
                    // Caching: none for writing.
                    pages.extend([0x08, 18]);
                    pages.extend([0u8; 18]);
                }
                const PROTECTED: u8 = 0x80;
                let mut d = if long {
                    let n = (pages.len() as u16 + 6).to_be_bytes();
                    vec![n[0], n[1], 0, PROTECTED, 0, 0, 0, 0]
                } else {
                    vec![pages.len() as u8 + 3, 0, PROTECTED, 0]
                };
                d.extend(pages);
                cut(d, if long { be16(7) } else { c[4] as u64 })
            }
            0x25 => {
                let mut d = u32::try_from(blocks - 1)
                    .unwrap_or(u32::MAX)
                    .to_be_bytes()
                    .to_vec();
                d.extend((ss as u32).to_be_bytes());
                Answer::Data(d)
            }
            0x9E if c[1] & 0x1F == 0x10 => {
                let mut d = (blocks - 1).to_be_bytes().to_vec();
                d.extend((ss as u32).to_be_bytes());
                d.resize(32, 0);
                cut(d, be32(10))
            }
            0xA0 => {
                let mut d = vec![0u8; 16];
                d[3] = 8;
                cut(d, be32(6))
            }
            0x08 => {
                let n = if c[4] == 0 { 256 } else { c[4] as u64 };
                read(be32(0) & 0x1F_FFFF, n)
            }
            0x28 => read(be32(2), be16(7)),
            0xA8 => read(be32(2), be32(6)),
            0x88 => read(be64(2), be32(10)),
            // Write, write and verify, write same, unmap, format.
            0x04 | 0x0A | 0x2A | 0xAA | 0x8A | 0x2E | 0xAE | 0x8E | 0x41 | 0x93 | 0x42 => {
                Answer::Sense(WRITE_PROTECTED)
            }
            _ => Answer::Sense(ILLEGAL_COMMAND),
        }
    }

    fn inquiry(&self, vital: bool, page: u8, ours: bool) -> Option<Vec<u8>> {
        let kind = if ours { 0 } else { 0x7F };
        if !vital {
            let mut d = vec![kind, 0, 5, 0x02, 31, 0, 0, 0x02];
            d.extend_from_slice(b"dsnap   Image           1.0 ");
            return (page == 0).then_some(d);
        }
        let body = match page {
            0x00 => vec![0x00, 0x80, 0x83],
            0x80 => self.serial.clone().into_bytes(),
            0x83 => {
                // A locally assigned NAA name and the serial number.
                let mut n = vec![0x01, 0x03, 0, 8];
                n.extend(
                    (0..8).map(|i| u8::from_str_radix(&self.serial[i * 2..i * 2 + 2], 16).unwrap()),
                );
                n[4] = n[4] & 0x0F | 0x30;
                n.extend([0x02, 0x01, 0, 8 + self.serial.len() as u8]);
                n.extend_from_slice(b"dsnap   ");
                n.extend_from_slice(self.serial.as_bytes());
                n
            }
            _ => return None,
        };
        let mut d = vec![kind, page, 0, body.len() as u8];
        d.extend(body);
        Some(d)
    }
}
