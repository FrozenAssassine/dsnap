//! The interface language. German on a German system, English elsewhere;
//! `DSNAP_LANG=de` or `DSNAP_LANG=en` overrides it. Chosen once, on first use.
//!
//! Texts are written as `tr("German", "English")` next to each other, so
//! both languages are always in sight where the text is used.

use std::sync::atomic::{AtomicU8, Ordering};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lang {
    De,
    En,
}

/// 0 until the language is chosen, then 1 for German and 2 for English.
static CURRENT: AtomicU8 = AtomicU8::new(0);

pub fn set(lang: Lang) {
    CURRENT.store(
        match lang {
            Lang::De => 1,
            Lang::En => 2,
        },
        Ordering::Relaxed,
    );
}

pub fn lang() -> Lang {
    match CURRENT.load(Ordering::Relaxed) {
        1 => Lang::De,
        2 => Lang::En,
        _ => {
            let l = detect();
            set(l);
            l
        }
    }
}

/// The text in the current language.
pub fn tr(de: &'static str, en: &'static str) -> &'static str {
    match lang() {
        Lang::De => de,
        Lang::En => en,
    }
}

fn detect() -> Lang {
    match std::env::var("DSNAP_LANG").ok().as_deref() {
        Some("de") => return Lang::De,
        Some("en") => return Lang::En,
        _ => {}
    }
    if system_is_german() {
        Lang::De
    } else {
        Lang::En
    }
}

#[cfg(windows)]
fn system_is_german() -> bool {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetUserDefaultUILanguage() -> u16;
    }
    // SAFETY: a query without arguments that cannot fail.
    let id = unsafe { GetUserDefaultUILanguage() };
    // The primary language is in the low ten bits; 0x07 is German.
    id & 0x3ff == 0x07
}

#[cfg(not(windows))]
fn system_is_german() -> bool {
    ["LC_ALL", "LC_MESSAGES", "LANG"]
        .iter()
        .filter_map(|k| std::env::var(k).ok())
        .find(|v| !v.is_empty())
        .is_some_and(|v| v.starts_with("de"))
}
