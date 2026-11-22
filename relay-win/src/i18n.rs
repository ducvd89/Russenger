use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Language {
    Vietnamese,
    English,
}

static ENGLISH: AtomicBool = AtomicBool::new(false);
pub const ENV: &str = "RUSSENGER_LANGUAGE";

impl Language {
    pub fn from_code(code: &str) -> Self {
        if code == "en" { Self::English } else { Self::Vietnamese }
    }

    pub fn code(self) -> &'static str {
        match self {
            Self::Vietnamese => "vi",
            Self::English => "en",
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Vietnamese => "Tiếng Việt",
            Self::English => "English",
        }
    }
}

pub fn current() -> Language {
    if ENGLISH.load(Ordering::Relaxed) { Language::English } else { Language::Vietnamese }
}

pub fn set(language: Language) {
    ENGLISH.store(language == Language::English, Ordering::Relaxed);
}

pub fn text<T>(vi: T, en: T) -> T {
    match current() {
        Language::Vietnamese => vi,
        Language::English => en,
    }
}

macro_rules! tr {
    ($vi:literal, $en:literal) => {
        crate::i18n::text($vi, $en)
    };
    ($vi:literal, $en:literal; $($arg:expr),* $(,)?) => {
        match crate::i18n::current() {
            crate::i18n::Language::Vietnamese => format!($vi $(, $arg)*),
            crate::i18n::Language::English => format!($en $(, $arg)*),
        }
    };
}

pub(crate) use tr;
