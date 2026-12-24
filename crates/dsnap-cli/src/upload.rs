//! `dsnap upload`: bring a finished image to an FTP or SFTP server.
//!
//! The transfer is left to the programs every current Windows and Linux
//! has: curl for FTP, OpenSSH's sftp for SFTP. The image is made and checked
//! locally first; a server cannot take back a block to patch, and a broken
//! line must not cost the backup.

use anyhow::{bail, Context, Result};
use clap::Args;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Args)]
pub struct UploadArgs {
    /// The image; its further parts and its .dsh go with it.
    image: PathBuf,
    /// A folder on a server: `sftp://user@host/folder`, `ftp://user@host/folder`,
    /// `ftps://...`.
    url: String,
    #[command(flatten)]
    pub how: How,
}

/// How to talk to the server.
#[derive(Args, Clone, Default)]
pub struct How {
    /// FTP: read the server's password from the first line of this file. SFTP
    /// logs in with a key.
    #[arg(long, value_name = "FILE")]
    upload_password_file: Option<PathBuf>,
    /// SFTP: the private key, if not one of the usual ones.
    #[arg(long, value_name = "FILE")]
    upload_key: Option<PathBuf>,
    /// Use at most this many bytes per second (e.g. 5M).
    #[arg(long, value_name = "SIZE", value_parser = |s: &str| crate::util::parse_size(s).map_err(|e| e.to_string()))]
    upload_limit: Option<u64>,
}

impl How {
    /// The files this needs to read.
    pub fn files(&self) -> impl Iterator<Item = &PathBuf> {
        [&self.upload_password_file, &self.upload_key]
            .into_iter()
            .flatten()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Server {
    scheme: String,
    user: Option<String>,
    host: String,
    port: Option<u16>,
    /// Without a slash at either end.
    folder: String,
}

fn parse_url(url: &str) -> Result<Server> {
    let (scheme, rest) = url
        .split_once("://")
        .with_context(|| format!("{url:?} is not an address; write sftp://user@host/folder"))?;
    let scheme = scheme.to_lowercase();
    if !["sftp", "ftp", "ftps"].contains(&scheme.as_str()) {
        bail!("{scheme}:// is not supported; use sftp://, ftps:// or ftp://");
    }
    let (at, folder) = rest.split_once('/').unwrap_or((rest, ""));
    let (user, host) = match at.rsplit_once('@') {
        Some((u, h)) => (Some(u.to_string()), h),
        None => (None, at),
    };
    if user.as_ref().is_some_and(|u| u.contains(':')) {
        bail!("a password in the address can be read by others; use --upload-password-file");
    }
    let (host, port) = match host.rsplit_once(':') {
        Some((h, p)) if !p.contains(']') => (
            h,
            Some(p.parse().with_context(|| format!("{p:?} is not a port"))?),
        ),
        _ => (host, None),
    };
    let sane = |s: &str| {
        !s.is_empty()
            && !s.starts_with('-')
            && !s
                .chars()
                .any(|c| c.is_control() || c.is_whitespace() || c == '"')
    };
    if !sane(host) || user.as_ref().is_some_and(|u| !sane(u)) {
        bail!("{url:?} names no server");
    }
    if folder.chars().any(|c| c.is_control() || c == '"') {
        bail!("{folder:?} cannot be the folder");
    }
    Ok(Server {
        scheme,
        user,
        host: host.to_string(),
        port,
        folder: folder.trim_matches('/').to_string(),
    })
}

/// The files of an image in the order they are sent. The first part goes
/// last: until it is there nothing on the server looks like an image.
fn files_of(image: &Path) -> Result<Vec<PathBuf>> {
    if !image.is_file() {
        bail!("there is no image {}", image.display());
    }
    let mut files: Vec<PathBuf> = (2..=dsnap_core::split::MAX_PARTS)
        .map(|n| dsnap_core::split::part_path(image, n))
        .take_while(|p| p.exists())
        .collect();
    let beside = dsnap_core::hashfile::sidecar_path(image);
    if beside.exists() {
        files.push(beside);
    }
    files.push(image.to_path_buf());
    Ok(files)
}

pub fn main(quiet: bool, a: &UploadArgs) -> Result<()> {
    upload(quiet, &a.image, &a.url, &a.how)
}

/// Fails unless every file is on the server with its full size.
pub fn upload(quiet: bool, image: &Path, url: &str, how: &How) -> Result<()> {
    let server = parse_url(url)?;
    if server.scheme == "ftp" && !quiet {
        eprintln!("note: FTP sends password and image unprotected; ftps:// or sftp:// do not");
    }
    for file in files_of(image)? {
        let name = file
            .file_name()
            .and_then(|n| n.to_str())
            .context("the image has a name a server cannot take")?
            .to_string();
        let size = file.metadata()?.len();
        if !quiet {
            eprintln!("Uploading {name} ({})", crate::util::human_bytes(size));
        }
        let mut last = None;
        // What was there before, once the server has said so.
        let mut before = None;
        for attempt in 0..4u32 {
            if attempt > 0 {
                std::thread::sleep(std::time::Duration::from_secs(3 * u64::from(attempt)));
            }
            last = send(&server, &file, &name, size, how, &mut before).err();
            if last.is_none() || crate::interrupted() {
                break;
            }
        }
        if let Some(e) = last {
            return Err(e.context(format!("uploading {name}; the local image is complete")));
        }
    }
    if !quiet {
        eprintln!("Uploaded to {url}");
    }
    Ok(())
}

/// One attempt at one file.
fn send(
    s: &Server,
    file: &Path,
    name: &str,
    size: u64,
    how: &How,
    before: &mut Option<Option<u64>>,
) -> Result<()> {
    let size_there = || match s.scheme.as_str() {
        "sftp" => sftp(s, how, &sftp_look(s, name)).map(|o| size_listed(&o)),
        _ => curl_size(s, name, how),
    };
    let there = size_there()?;
    // Go on only with what an earlier attempt of this run has left: it has
    // another size than the file found at first. To append to an old image of
    // the same name would give one that looks whole and is not.
    let resume = matches!((&before, there), (Some(b), Some(n)) if *b != there && n <= size);
    before.get_or_insert(there);
    if s.scheme == "sftp" {
        sftp(s, how, &sftp_put(s, file, name, resume))?;
    } else {
        curl_put(s, file, name, how, resume)?;
    }
    match size_there()? {
        Some(n) if n == size => Ok(()),
        n => bail!(
            "the server has {} of {size} bytes",
            n.map_or("none".into(), |n| n.to_string())
        ),
    }
}

fn percent(s: &str, keep_slash: bool) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            b'/' if keep_slash => "/".into(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

fn password(how: &How) -> Result<Option<String>> {
    let Some(f) = &how.upload_password_file else {
        return Ok(None);
    };
    let s = std::fs::read_to_string(f)
        .with_context(|| format!("cannot read the password file {}", f.display()))?;
    Ok(Some(s.lines().next().unwrap_or("").to_string()))
}

/// Run a program with `input` on its standard input; its output if it worked.
/// `none_if` lists the exit codes that say there is no such file.
fn talk(mut c: Command, input: &str, none_if: &[i32]) -> Result<Option<String>> {
    let what = c.get_program().to_string_lossy().into_owned();
    let mut child = c
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("{what} is needed for this and could not be started"))?;
    if let Some(mut to) = child.stdin.take() {
        // A program that ended already says why itself.
        let _ = to.write_all(input.as_bytes());
    }
    let out = child.wait_with_output()?;
    if out.status.code().is_some_and(|c| none_if.contains(&c)) {
        return Ok(None);
    }
    if !out.status.success() {
        bail!("{what}: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(Some(String::from_utf8_lossy(&out.stdout).into_owned()))
}

/// curl, the address of the file, and the configuration for its standard
/// input: name and password go there, where no list of processes shows them.
fn curl(s: &Server, name: &str, how: &How) -> Result<(Command, String, String)> {
    let port = s.port.map_or(String::new(), |p| format!(":{p}"));
    let folder = percent(&s.folder, true);
    let slash = if folder.is_empty() { "" } else { "/" };
    let url = format!(
        "{}://{}{port}/{folder}{slash}{}",
        s.scheme,
        s.host,
        percent(name, false)
    );
    let escape = |t: &str| t.replace('\\', "\\\\").replace('"', "\\\"");
    let config = match (&s.user, password(how)?) {
        (Some(u), p) => format!(
            "user = \"{}:{}\"\n",
            escape(u),
            escape(&p.unwrap_or_default())
        ),
        (None, _) => String::new(),
    };
    let mut c = Command::new("curl");
    // -q first: no surprises from a .curlrc.
    c.args(["-q", "--config", "-", "--globoff", "--silent"]);
    c.args(["--show-error", "--fail", "--connect-timeout", "30"]);
    c.args(["--speed-limit", "1", "--speed-time", "120"]);
    Ok((c, url, config))
}

fn curl_put(s: &Server, file: &Path, name: &str, how: &How, resume: bool) -> Result<()> {
    let (mut c, url, config) = curl(s, name, how)?;
    c.arg("--ftp-create-dirs").arg("--upload-file").arg(file);
    if resume {
        c.args(["--continue-at", "-"]);
    }
    if let Some(n) = how.upload_limit {
        c.arg("--limit-rate").arg(n.to_string());
    }
    c.arg(&url);
    talk(c, &config, &[]).map(|_| ())
}

fn curl_size(s: &Server, name: &str, how: &How) -> Result<Option<u64>> {
    let (mut c, url, config) = curl(s, name, how)?;
    c.arg("--head").arg(&url);
    // No such folder, or no such file, in three wordings.
    let Some(head) = talk(c, &config, &[9, 19, 78])? else {
        return Ok(None);
    };
    Ok(head.lines().find_map(|l| {
        let (k, v) = l.split_once(':')?;
        k.eq_ignore_ascii_case("content-length")
            .then(|| v.trim().parse().ok())?
    }))
}

fn sftp_quoted(t: &str) -> String {
    format!("\"{}\"", t.replace('\\', "\\\\").replace('"', "\\\""))
}

fn sftp_place(s: &Server, name: &str) -> String {
    let slash = if s.folder.is_empty() { "" } else { "/" };
    sftp_quoted(&format!("/{}{slash}{name}", s.folder))
}

/// What sftp is told to do to see whether the file is there. With the leading
/// `-` it is no error if not.
fn sftp_look(s: &Server, name: &str) -> String {
    format!("-ls -ln {}\n", sftp_place(s, name))
}

/// What sftp is told to do to send the file.
fn sftp_put(s: &Server, file: &Path, name: &str, resume: bool) -> String {
    let mut out = String::new();
    let mut so_far = String::new();
    for part in s.folder.split('/').filter(|p| !p.is_empty()) {
        so_far = format!("{so_far}/{part}");
        out.push_str(&format!("-mkdir {}\n", sftp_quoted(&so_far)));
    }
    let here = file.to_string_lossy();
    let here = if cfg!(windows) {
        here.replace('\\', "/")
    } else {
        here.into_owned()
    };
    let put = if resume { "reput" } else { "put" };
    out.push_str(&format!(
        "{put} {} {}\n",
        sftp_quoted(&here),
        sftp_place(s, name)
    ));
    out
}

/// The size in the answer to `ls -ln`.
fn size_listed(out: &str) -> Option<u64> {
    out.lines()
        .filter(|l| l.starts_with('-'))
        .filter_map(|l| l.split_whitespace().nth(4)?.parse().ok())
        .next_back()
}

fn sftp(s: &Server, how: &How, script: &str) -> Result<String> {
    let mut c = Command::new("sftp");
    // Never ask anything: there may be nobody to answer.
    c.args(["-b", "-", "-o", "BatchMode=yes", "-o", "ConnectTimeout=30"]);
    c.args(["-o", "ServerAliveInterval=30"]);
    if let Some(k) = &how.upload_key {
        c.arg("-i").arg(k);
    }
    if let Some(n) = how.upload_limit {
        c.arg("-l").arg((n * 8 / 1000).max(1).to_string());
    }
    if let Some(p) = s.port {
        c.arg("-P").arg(p.to_string());
    }
    let user = s.user.as_ref().map_or(String::new(), |u| format!("{u}@"));
    c.arg("--").arg(format!("{user}{}", s.host));
    match talk(c, script, &[]) {
        Ok(out) => Ok(out.unwrap_or_default()),
        // Nobody is asked whether to trust a new server.
        Err(e) if e.to_string().contains("Host key verification failed") => Err(e.context(
            "this server is not known yet; connect to it once by hand with ssh and confirm its \
             key. For a scheduled backup its key belongs into the system's own ssh_known_hosts",
        )),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::io::{BufRead, BufReader, Read};
    use std::net::{TcpListener, TcpStream};
    use std::sync::{Arc, Mutex};

    #[test]
    fn addresses() {
        let s = parse_url("sftp://me@nas.local:2222/a/b c/").unwrap();
        assert_eq!(
            (
                s.user.as_deref(),
                s.host.as_str(),
                s.port,
                s.folder.as_str()
            ),
            (Some("me"), "nas.local", Some(2222), "a/b c")
        );
        assert_eq!(parse_url("FTP://h").unwrap().folder, "");
        assert_eq!(parse_url("ftp://[::1]:21/x").unwrap().host, "[::1]");
        for bad in [
            "nas/x",
            "http://h/x",
            "sftp://",
            "sftp://-oProxyCommand=x/y",
            "sftp://-x@h/y",
            "ftp://me:secret@h/x",
            "ftp://h:x/y",
            "ftp://h/a\nb",
        ] {
            assert!(parse_url(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_script_for_sftp() {
        let s = parse_url("sftp://h/a/b").unwrap();
        let t = sftp_put(&s, Path::new("/x/i \"1\".dsna"), "i.dsna", false);
        assert_eq!(
            t,
            "-mkdir \"/a\"\n-mkdir \"/a/b\"\nput \"/x/i \\\"1\\\".dsna\" \"/a/b/i.dsna\"\n"
        );
        assert_eq!(sftp_look(&s, "i"), "-ls -ln \"/a/b/i\"\n");
        let root = parse_url("sftp://h").unwrap();
        assert_eq!(sftp_look(&root, "i"), "-ls -ln \"/i\"\n");
        let listed =
            "sftp> ls -ln \"/a\"\n-rw-r--r--    1 1000     1000      1234567 Dec 23 12:00 /a/i\n";
        assert_eq!(size_listed(listed), Some(1234567));
        assert_eq!(size_listed("sftp> \n"), None);
    }

    type Files = Arc<Mutex<HashMap<String, Vec<u8>>>>;

    /// As much of an FTP server as curl needs. The first upload breaks off
    /// after `cut` bytes.
    fn ftp_server(files: Files, cut: usize) -> u16 {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let cut = Arc::new(Mutex::new(Some(cut)));
        std::thread::spawn(move || {
            for c in l.incoming().flatten() {
                let (files, cut) = (files.clone(), cut.clone());
                std::thread::spawn(move || session(c, files, cut));
            }
        });
        port
    }

    fn session(c: TcpStream, files: Files, cut: Arc<Mutex<Option<usize>>>) -> Option<()> {
        let mut say = c.try_clone().ok()?;
        let mut lines = BufReader::new(c).lines();
        let mut data: Option<TcpListener> = None;
        let mut dir = String::new();
        let mut user = String::new();
        write!(say, "220 hi\r\n").ok()?;
        while let Some(Ok(line)) = lines.next() {
            let (cmd, arg) = line.split_once(' ').unwrap_or((&line, ""));
            let path = format!("{dir}/{arg}");
            let answer = match cmd.to_uppercase().as_str() {
                "USER" => {
                    user = arg.into();
                    "331 password".into()
                }
                "PASS" if user == "me" && arg == "p\"w\\d" => "230 in".into(),
                "PASS" => "530 no".into(),
                "PWD" => "257 \"/\"".into(),
                "CWD" if arg == "/" => {
                    dir.clear();
                    "250 ok".into()
                }
                "CWD" => {
                    dir = format!("{dir}/{arg}");
                    "250 ok".into()
                }
                "TYPE" | "REST" => "200 ok".into(),
                "EPSV" => {
                    let l = TcpListener::bind("127.0.0.1:0").ok()?;
                    let p = l.local_addr().ok()?.port();
                    data = Some(l);
                    format!("229 ok (|||{p}|)")
                }
                "SIZE" => match files.lock().unwrap().get(&path) {
                    Some(f) => format!("213 {}", f.len()),
                    None => "550 none".into(),
                },
                op @ ("STOR" | "APPE") => {
                    write!(say, "150 go\r\n").ok()?;
                    let (d, _) = data.take()?.accept().ok()?;
                    let mut got = Vec::new();
                    let stop = cut.lock().unwrap().take();
                    d.take(stop.unwrap_or(usize::MAX) as u64)
                        .read_to_end(&mut got)
                        .ok();
                    let mut files = files.lock().unwrap();
                    let f = files.entry(path).or_default();
                    if op == "STOR" {
                        f.clear();
                    }
                    f.extend(got);
                    match stop {
                        Some(_) => "426 broken off".into(),
                        None => "226 done".to_string(),
                    }
                }
                "QUIT" => {
                    write!(say, "221 bye\r\n").ok()?;
                    return None;
                }
                _ => "502 what".into(),
            };
            write!(say, "{answer}\r\n").ok()?;
        }
        None
    }

    #[test]
    fn an_image_arrives_whole_after_a_break() {
        if Command::new("curl").arg("--version").output().is_err() {
            eprintln!("no curl here, nothing was tested");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let image = dir.path().join("my image.dsna");
        let bytes: Vec<u8> = (0..3_000_000u32).map(|i| (i * 7 / 3) as u8).collect();
        std::fs::write(&image, &bytes[..2_000_000]).unwrap();
        std::fs::write(dir.path().join("my image.dsna.002"), &bytes[2_000_000..]).unwrap();
        std::fs::write(dir.path().join("my image.dsna.dsh"), b"hashes").unwrap();
        let pw = dir.path().join("pw");
        std::fs::write(&pw, "p\"w\\d\n").unwrap();
        let files = Files::default();
        // An older, shorter image of the same name must not be added to.
        files
            .lock()
            .unwrap()
            .insert("/back/up/my image.dsna".into(), vec![9; 500_000]);
        let port = ftp_server(files.clone(), 100_000);
        let how = How {
            upload_password_file: Some(pw.clone()),
            ..Default::default()
        };
        let url = format!("ftp://me@127.0.0.1:{port}/back/up");
        upload(true, &image, &url, &how).unwrap();
        let there = files.lock().unwrap();
        let get = |n: &str| there.get(&format!("/back/up/{n}")).cloned();
        assert!(get("my image.dsna").unwrap() == bytes[..2_000_000]);
        assert!(get("my image.dsna.002").unwrap() == bytes[2_000_000..]);
        assert_eq!(get("my image.dsna.dsh").unwrap(), b"hashes");
        drop(there);
        assert!(upload(true, &dir.path().join("none"), &url, &how).is_err());
    }
}
