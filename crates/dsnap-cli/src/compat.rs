//! `dsnap original ...`: the command line of Drive Snapshot, as far as it
//! can be said in dsnap's own words. Nothing is guessed: a switch without a
//! counterpart is an error, and one without effect is named.

use anyhow::{bail, Result};

/// Turn the arguments of `snapshot.exe` into ours, with remarks for the user.
pub fn translate(args: &[String]) -> Result<(Vec<String>, Vec<String>)> {
    let mut places: Vec<&str> = Vec::new();
    let mut switches: Vec<String> = Vec::new();
    let mut notes: Vec<String> = Vec::new();
    let mut test = false;
    let mut view = false;
    let mut create_dir = false;
    let mut log = None;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        if !arg.starts_with('-') {
            places.push(arg);
            continue;
        }
        let lower = arg.to_lowercase();
        // The value of `--name:value`, in its own spelling.
        let value = |prefix: &str| lower.starts_with(prefix).then(|| &arg[prefix.len()..]);
        if let Some(v) = value("--exclude:") {
            if v.starts_with('@') {
                bail!("{arg}: lists of patterns in a file are not supported");
            }
            for p in v.split(',') {
                let p = p.trim().trim_matches('"').trim();
                if !p.is_empty() {
                    // `\Temp\*` means the same as `\Temp` there.
                    let p = p.strip_suffix(r"\*").unwrap_or(p);
                    let p = p
                        .strip_prefix(r"\*.")
                        .map_or(p.to_string(), |e| format!("*.{e}"));
                    switches.extend(["--exclude".to_string(), p]);
                }
            }
        } else if let Some(v) = value("--logfile:") {
            log = Some(v.to_string());
        } else if let Some(v) = value("-pw=") {
            if !v.is_empty() {
                switches.push(format!("--password={v}"));
                notes.push(
                    "a password on the command line can be read by other programs; \
                     --password-file is safer"
                        .into(),
                );
            }
        } else if lower == "--novss" {
            switches.push("--no-vss".into());
        } else if lower == "--forcevss" {
            switches.push("--require-vss".into());
        } else if lower == "--usevss" || lower == "--allwriters" {
            // What dsnap does anyway.
        } else if lower == "--createdir" {
            create_dir = true;
        } else if lower == "-t" {
            test = true;
        } else if ["-v", "-vm", "-vq"].contains(&lower.as_str()) {
            view = true;
        } else if lower == "-w" {
            // dsnap never waits for a key.
        } else if ["-g", "-go", "-gm", "-gx"].contains(&lower.as_str()) {
            notes.push(format!(
                "{arg}: there is no window; dsnap-gui is the graphical one"
            ));
        } else if let Some(v) = value("-l").filter(|v| v.bytes().all(|b| b.is_ascii_digit())) {
            switches.push(format!("-L{v}"));
        } else if lower.starts_with("-h") && !lower.starts_with("--") {
            let v = match &arg[2..] {
                "" => it.next().map(String::as_str).unwrap_or(""),
                v => v,
            };
            if v.to_lowercase().ends_with(".hsh") {
                bail!(
                    "{v}: hash files of Drive Snapshot cannot be read. Make a full image with \
                     dsnap; the .dsh beside it takes its place"
                );
            }
            switches.extend(["--diff-hashes".to_string(), v.to_string()]);
        } else {
            bail!("{arg} has no counterpart in dsnap");
        }
    }

    let is_image = |s: &str| {
        let s = s.to_lowercase();
        s.ends_with(".sna") || s.ends_with(".dsna")
    };
    let old = |s: &str| -> Result<()> {
        if s.to_lowercase().ends_with(".sna") {
            bail!(
                "{s}: dsnap can only mount and browse images of Drive Snapshot \
                 (dsnap mount, ls, extract, info)"
            );
        }
        Ok(())
    };
    if view {
        if test || create_dir {
            bail!("-T and --CreateDir have no meaning when an image is mounted");
        }
        return mount(&places, switches, notes, log);
    }
    let mut out = match places[..] {
        [source, image] if !is_image(source) => {
            if source.contains('+') {
                bail!("{source}: one image holds one volume or one disk; run it once for each");
            }
            // All partitions of a disk are the disk.
            let disk = source.strip_suffix(":*");
            if disk.is_some() {
                notes.push("the whole disk goes into one image, not one per partition".into());
            }
            let image = match image.to_lowercase().ends_with(".sna") {
                true => {
                    notes.push("the image gets the extension .dsna; it has another format".into());
                    format!("{}.dsna", &image[..image.len() - 4])
                }
                false => image.to_string(),
            };
            let mut v = vec!["backup".to_string(), disk.unwrap_or(source).into(), image];
            v.extend(switches);
            if test {
                v.push("--verify-after".into());
            }
            if create_dir {
                v.push("--create-dir".into());
            }
            v
        }
        [image] if test => {
            old(image)?;
            let mut v = vec!["verify".to_string(), image.into()];
            v.extend(switches);
            v
        }
        [image, target] => {
            old(image)?;
            bail!(
                "this would overwrite {target}. A restore is not taken from an old command \
                 line; write: dsnap restore {image} {target} --yes-overwrite-device"
            );
        }
        _ => bail!("expected a drive and an image, as in: C: X:\\$disk-$date.sna"),
    };
    out.insert(0, "--quiet".into());
    if let Some(l) = log {
        out.splice(0..0, ["--log".to_string(), l]);
    }
    Ok((out, notes))
}

/// `image drive: -V`: show the image as a drive. The one thing dsnap does with
/// an image of Drive Snapshot.
fn mount(
    places: &[&str],
    switches: Vec<String>,
    mut notes: Vec<String>,
    log: Option<String>,
) -> Result<(Vec<String>, Vec<String>)> {
    let (image, point) = match *places {
        [image] => (image, None),
        [image, point] => (image, Some(point)),
        _ => bail!("expected an image and a drive, as in: X:\\C-Drive.sna Z: -V"),
    };
    if let Some(s) = switches.iter().find(|s| !s.starts_with("--password=")) {
        bail!("{s} has no meaning when an image is mounted");
    }
    notes.push("the drive stays until this program is ended with Ctrl+C".into());
    let mut out = vec!["mount".to_string(), image.into()];
    out.extend(point.map(String::from));
    out.extend(switches);
    if let Some(l) = log {
        out.splice(0..0, ["--log".to_string(), l]);
    }
    Ok((out, notes))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(line: &str) -> Result<String> {
        let args: Vec<String> = line.split(' ').map(String::from).collect();
        translate(&args).map(|r| r.0.join(" "))
    }

    /// The examples of the original's own documentation.
    #[test]
    fn what_can_be_said_is_said() {
        for (from, to) in [
            (
                r"C: X:\C-Drive.sna -L1450 -T -W",
                r"--quiet backup C: X:\C-Drive.dsna -L1450 --verify-after",
            ),
            (
                r"HD1:* \\Server\Backups\$disk-Drive.sna -L0 --UseVSS",
                r"--quiet backup HD1 \\Server\Backups\$disk-Drive.dsna -L0",
            ),
            (
                r"C: X:\c.sna --exclude:\Temp\*,\Windows\Memory.dmp,\*.MP3 --NoVSS",
                r"--quiet backup C: X:\c.dsna --exclude \Temp --exclude \Windows\Memory.dmp --exclude *.MP3 --no-vss",
            ),
            (
                r"C: X:\c.sna -PW=Se --LogFile:C:\L.TXT --CreateDir",
                r"--log C:\L.TXT --quiet backup C: X:\c.dsna --password=Se --create-dir",
            ),
            (r"C: X:\c.sna -PW=", r"--quiet backup C: X:\c.dsna"),
            (
                r"C: X:\d.sna -hX:\full.dsna.dsh",
                r"--quiet backup C: X:\d.dsna --diff-hashes X:\full.dsna.dsh",
            ),
            (r"x:\image.dsna -T", r"--quiet verify x:\image.dsna"),
            (r"X:\C-Drive.sna Z: -V", r"mount X:\C-Drive.sna Z:"),
            (
                r"X:\C-Drive.sna Z: -VM -PW=Se",
                r"mount X:\C-Drive.sna Z: --password=Se",
            ),
            (r"X:\C-Drive.sna -VQ", r"mount X:\C-Drive.sna"),
        ] {
            assert_eq!(t(from).unwrap(), to);
        }
    }

    #[test]
    fn the_rest_is_refused_and_not_guessed() {
        for bad in [
            r"X:\D-Drive.dsna D:",
            r"X:\D-Drive.sna D:",
            r"X:\C-Drive.sna Z: -V -T",
            r"X:\C-Drive.sna Z: -V --CreateDir",
            r"X:\C-Drive.sna Z: -V -L0",
            r"a.sna b.sna Z: -V",
            r"C:+D: \\Server\$disk.sna",
            r"C: X:\d.sna -hC.hsh",
            r"C: X:\d.sna -R",
            r"C: X:\d.sna --FastDiff:\*.vhd",
            r"C:",
        ] {
            assert!(t(bad).is_err(), "{bad}");
        }
    }
}
