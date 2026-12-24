//! Sizes, times and durations, in the current language.

use crate::i18n::{lang, Lang};

fn decimal(v: f64, digits: usize) -> String {
    let s = format!("{v:.digits$}");
    match lang() {
        Lang::De => s.replace('.', ","),
        Lang::En => s,
    }
}

/// `512 B`, `1,5 GiB`, `930 GiB`. Binary units, as Windows shows them.
pub fn bytes(n: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i + 1 < UNITS.len() {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{n} B")
    } else if v >= 100.0 {
        format!("{} {}", v.round() as u64, UNITS[i])
    } else {
        let s = decimal(v, 1);
        let s = s.trim_end_matches(",0").trim_end_matches(".0");
        format!("{s} {}", UNITS[i])
    }
}

/// `1,5 GiB` with the word for an estimate in front of it.
pub fn about(n: u64) -> String {
    let word = match lang() {
        Lang::De => "etwa",
        Lang::En => "about",
    };
    format!("{word} {}", bytes(n))
}

/// A local date and time of a unix timestamp.
pub fn time(unix: u64) -> String {
    use time::OffsetDateTime;
    let Ok(t) = OffsetDateTime::from_unix_timestamp(unix as i64) else {
        return "-".into();
    };
    let t = t.to_offset(time::UtcOffset::current_local_offset().unwrap_or(time::UtcOffset::UTC));
    match lang() {
        Lang::De => format!(
            "{:02}.{:02}.{:04} {:02}:{:02}",
            t.day(),
            t.month() as u8,
            t.year(),
            t.hour(),
            t.minute()
        ),
        Lang::En => format!(
            "{:04}-{:02}-{:02} {:02}:{:02}",
            t.year(),
            t.month() as u8,
            t.day(),
            t.hour(),
            t.minute()
        ),
    }
}

/// `45 s`, `3 min 10 s`, `2 h 5 min`.
pub fn duration(secs: u64) -> String {
    let (h, m, s) = (secs / 3600, (secs / 60) % 60, secs % 60);
    let de = matches!(lang(), Lang::De);
    if h > 0 {
        if de {
            format!("{h} Std. {m} Min.")
        } else {
            format!("{h} h {m} min")
        }
    } else if m > 0 {
        if de {
            format!("{m} Min. {s} s")
        } else {
            format!("{m} min {s} s")
        }
    } else {
        format!("{s} s")
    }
}
