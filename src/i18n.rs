//! The UI catalogue is built into both Cargo and Flatpak binaries. A missing
//! translation falls back to the original English string.
use std::sync::OnceLock;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Language {
    English,
    Spanish,
    Catalan,
}

static LANGUAGE: OnceLock<Language> = OnceLock::new();

pub fn resolve(locale: &str) -> Option<Language> {
    match locale.split(['_', '-', '.', '@']).next()?.to_ascii_lowercase().as_str() {
        "es" => Some(Language::Spanish),
        "ca" => Some(Language::Catalan),
        "en" | "c" | "posix" => Some(Language::English),
        _ => None,
    }
}

pub fn language() -> Language {
    *LANGUAGE
        .get_or_init(|| resolve(&crate::prefs::Prefs::load().language).or_else(|| glib::language_names().iter().find_map(|s| resolve(s.as_str()))).unwrap_or(Language::English))
}

pub fn tr(key: &str) -> &str {
    lookup(language(), key)
}

include!(concat!(env!("OUT_DIR"), "/catalogue.rs"));

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn regional_variants_and_manual_language_selection() {
        assert_eq!(resolve("ca_ES.UTF-8@valencia"), Some(Language::Catalan));
        assert_eq!(resolve("es-MX"), Some(Language::Spanish));
        assert_eq!(resolve("C"), Some(Language::English));
        assert_eq!(resolve("system"), None);
        assert_eq!(lookup(Language::Catalan, "New Roll…"), "Rodet nou…");
        assert_eq!(lookup(Language::Spanish, "New Roll…"), "Nuevo carrete…");
        assert_eq!(lookup(Language::English, "New Roll…"), "New Roll…");
    }
}
