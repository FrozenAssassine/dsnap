//! Argument parsing helpers and human-readable output.

use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};

/// Parse a size with an optional binary suffix: `1450M`, `2G`, `65536`.
pub fn parse_size(s: &str) -> Result<u64> {
    let t = s.trim();
    if t.is_empty() {
        bail!("empty size");
    }
    let (digits, mult) = match t.chars().last().unwrap().to_ascii_uppercase() {
        'K' => (&t[..t.len() - 1], 1024u64),
        'M' => (&t[..t.len() - 1], 1024 * 1024),
        'G' => (&t[..t.len() - 1], 1024 * 1024 * 1024),
        'T' => (&t[..t.len() - 1], 1024u64.pow(4)),
        'B' => (&t[..t.len() - 1], 1),
        _ => (t, 1),
    };
    let n: u64 = digits
        .trim()
        .parse()
        .with_context(|| format!("{s:?} is not a size"))?;
    n.checked_mul(mult)
        .with_context(|| format!("{s:?} is too large"))
}

/// Parse the `-L` / `--split` argument.
///
/// A bare number means **MiB**, as in the original tool, where `-L1450`
/// meant 1450 MB. `0` means no limit. A suffix is honoured, so `2G` and
/// `1450M` work too. Anything smaller than 1 MiB is refused: it is
/// essentially always a unit mix-up, and would create a vast number of
/// files before failing.
pub fn parse_split_size(s: &str) -> Result<Option<u64>> {
    let t = s.trim();
    if t.is_empty() {
        bail!("empty part size");
    }
    let bare = t.chars().all(|c| c.is_ascii_digit());
    let n = if bare {
        t.parse::<u64>()
            .with_context(|| format!("{s:?} is not a part size"))?
            .checked_mul(1024 * 1024)
            .with_context(|| format!("{s:?} is too large"))?
    } else {
        parse_size(t)?
    };
    if n == 0 {
        return Ok(None);
    }
    if n < 1024 * 1024 {
        bail!(
            "a part size of {n} bytes is too small. A bare number means MiB, \
             so write -L1450 for 1450 MiB, or -L0 for no limit."
        );
    }
    Ok(Some(n))
}

pub fn human_bytes(n: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i + 1 < UNITS.len() {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", UNITS[i])
    }
}

pub fn human_time(unix: u64) -> String {
    use time::OffsetDateTime;
    let Ok(t) = OffsetDateTime::from_unix_timestamp(unix as i64) else {
        return "unknown".into();
    };
    let t = t.to_offset(time::UtcOffset::current_local_offset().unwrap_or(time::UtcOffset::UTC));
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        t.year(),
        t.month() as u8,
        t.day(),
        t.hour(),
        t.minute(),
        t.second()
    )
}

/// Where a password comes from. Reading one from the command line is
/// supported for scripts but leaks it to anything that can list processes,
/// so the other forms are preferred.
#[derive(Debug, Clone, Default)]
pub struct PasswordArgs {
    pub password: Option<String>,
    pub password_file: Option<PathBuf>,
    pub password_stdin: bool,
    pub ask_password: bool,
    pub key_file: Option<PathBuf>,
}

/// The secret a key file and a password make together. Either alone opens
/// nothing.
fn with_key(key: &[u8], password: Option<String>) -> String {
    let mut h = blake3::Hasher::new_derive_key("dsnap key file 1");
    h.update(key);
    format!("{}{}", h.finalize().to_hex(), password.unwrap_or_default())
}

/// `dsnap keygen`: a file of random bytes, never over an existing one.
pub fn write_key(path: &Path) -> Result<()> {
    let mut key = [0u8; 64];
    rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut key);
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    let mut f = o
        .open(path)
        .with_context(|| format!("creating {}", path.display()))?;
    std::io::Write::write_all(&mut f, &key)?;
    f.sync_all()?;
    Ok(())
}

impl PasswordArgs {
    /// Resolve to the actual secret, prompting only if asked to.
    pub fn resolve(&self, confirm: bool) -> Result<Option<String>> {
        let password = self.password(confirm)?;
        let Some(f) = &self.key_file else {
            return Ok(password);
        };
        let key = std::fs::read(f)
            .with_context(|| format!("cannot read the key file {}", f.display()))?;
        // An empty file, or one of a few bytes, is a mistake and no key.
        if key.len() < 16 {
            bail!("{} is too short for a key file", f.display());
        }
        Ok(Some(with_key(&key, password)))
    }

    fn password(&self, confirm: bool) -> Result<Option<String>> {
        if let Some(p) = &self.password {
            return Ok(Some(p.clone()));
        }
        if let Some(f) = &self.password_file {
            let s = std::fs::read_to_string(f)
                .with_context(|| format!("cannot read the password file {}", f.display()))?;
            return Ok(Some(s.trim_end_matches(['\r', '\n']).to_string()));
        }
        if self.password_stdin {
            let mut s = String::new();
            std::io::Read::read_to_string(&mut std::io::stdin(), &mut s)
                .context("cannot read the password from standard input")?;
            return Ok(Some(s.trim_end_matches(['\r', '\n']).to_string()));
        }
        if self.ask_password {
            let pw = rpassword::prompt_password("Password: ")
                .context("cannot read the password from the terminal")?;
            if confirm {
                let again = rpassword::prompt_password("Password again: ")
                    .context("cannot read the password from the terminal")?;
                if pw != again {
                    bail!("the two passwords do not match");
                }
            }
            if pw.is_empty() {
                bail!("an empty password is not allowed; leave the option off instead");
            }
            return Ok(Some(pw));
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_file_and_a_password_belong_together() {
        let dir = tempfile::tempdir().unwrap();
        let key = dir.path().join("k");
        write_key(&key).unwrap();
        assert!(write_key(&key).is_err(), "it would be lost");
        let secret = |key: Option<&Path>, pw: Option<&str>| {
            PasswordArgs {
                password: pw.map(String::from),
                key_file: key.map(Path::to_path_buf),
                ..Default::default()
            }
            .resolve(false)
        };
        let all = [
            secret(None, None).unwrap(),
            secret(None, Some("x")).unwrap(),
            secret(Some(&key), None).unwrap(),
            secret(Some(&key), Some("x")).unwrap(),
        ];
        for (i, a) in all.iter().enumerate() {
            assert!(!all[..i].contains(a));
        }
        assert_eq!(all[3], secret(Some(&key), Some("x")).unwrap());
        std::fs::write(&key, b"short").unwrap();
        assert!(secret(Some(&key), None).is_err());
    }

    #[test]
    fn sizes() {
        assert_eq!(parse_size("1024").unwrap(), 1024);
        assert_eq!(parse_size("1K").unwrap(), 1024);
        assert_eq!(parse_size("1450M").unwrap(), 1450 * 1024 * 1024);
        assert_eq!(parse_size("2G").unwrap(), 2 * 1024 * 1024 * 1024);
        assert_eq!(parse_size(" 4096B ").unwrap(), 4096);
        assert!(parse_size("").is_err());
        assert!(parse_size("abc").is_err());
    }

    #[test]
    fn split_sizes_follow_the_original_convention() {
        // A bare number is MiB, exactly as -L1450 meant in the original.
        assert_eq!(parse_split_size("1450").unwrap(), Some(1450 * 1024 * 1024));
        assert_eq!(
            parse_split_size("2G").unwrap(),
            Some(2 * 1024 * 1024 * 1024)
        );
        assert_eq!(parse_split_size("4M").unwrap(), Some(4 * 1024 * 1024));
        // -L0 means no limit, which is what the forum scripts use.
        assert_eq!(parse_split_size("0").unwrap(), None);
        assert_eq!(parse_split_size("0M").unwrap(), None);
        // A byte-sized part would make millions of files; refuse it.
        assert!(parse_split_size("1450B").is_err());
        assert!(parse_split_size("64K").is_err());
        assert!(parse_split_size("").is_err());
    }

    #[test]
    fn bytes_are_readable() {
        assert_eq!(human_bytes(512), "512 B");
        assert_eq!(human_bytes(2048), "2.0 KiB");
        assert_eq!(human_bytes(3 * 1024 * 1024 * 1024), "3.0 GiB");
    }
}
