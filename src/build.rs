fn main() {
    build_catalogue();
    // Emit the application ID, set by Meson through the environment.
    // Falls back to the release ID when building with plain `cargo build`.
    let app_id = std::env::var("APP_ID").unwrap_or_else(|_| "io.github.cschalle.NegativeVibes".to_owned());
    println!("cargo:rustc-env=APP_ID={app_id}");

    let pkgdatadir = std::env::var("PKGDATADIR").unwrap_or_else(|_| {
        // For plain cargo builds, look in the source tree's data/ directory.
        let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
        format!("{manifest_dir}/../data")
    });
    println!("cargo:rustc-env=PKGDATADIR={pkgdatadir}");

    println!("cargo:rerun-if-env-changed=APP_ID");
    println!("cargo:rerun-if-env-changed=PKGDATADIR");
}

use std::collections::BTreeMap;
use std::fmt::Write as _;

// Only singular UI strings are used. Support the quoted continuation lines
// emitted by gettext editors and reject malformed translations at build time.
fn messages(locale: &str) -> BTreeMap<String, String> {
    let path = format!("../po/{locale}.po");
    println!("cargo:rerun-if-changed={path}");
    let po = std::fs::read_to_string(&path).unwrap();
    let mut result = BTreeMap::new();
    for block in po.split("\n\n") {
        let (mut original, mut translation) = (String::new(), String::new());
        let mut target = &mut original;
        for line in block.lines() {
            if line.starts_with('#') || line.is_empty() {
                continue;
            }
            let quoted = if let Some(q) = line.strip_prefix("msgid ") {
                target = &mut original;
                q
            } else if let Some(q) = line.strip_prefix("msgstr ") {
                target = &mut translation;
                q
            } else {
                line
            };
            target.push_str(&serde_json::from_str::<String>(quoted).unwrap_or_else(|_| panic!("Invalid PO line in {path}: {line}")));
        }
        if !original.is_empty() && !translation.is_empty() && !block.lines().any(|s| s.starts_with("#,") && s.contains("fuzzy")) {
            assert!(result.insert(original, translation).is_none(), "Duplicate msgid in {path}");
        }
    }
    result
}

fn build_catalogue() {
    let es = messages("es");
    let ca = messages("ca");
    let mut source = String::from("fn lookup(language:Language, key:&str)->&str { match (language, key) {\n");
    for (lang, catalogue) in [("Spanish", &es), ("Catalan", &ca)] {
        for (key, value) in catalogue {
            writeln!(source, "(Language::{lang}, {key:?}) => {value:?},").unwrap();
        }
    }
    source.push_str("_ => key, } }\n");
    // Literal patterns let rustc check format arguments in every language,
    // including numeric precision and named arguments, without a runtime parser.
    source.push_str("macro_rules! tr_format {\n");
    let keys = es.keys().chain(ca.keys()).filter(|k| k.contains('{')).collect::<std::collections::BTreeSet<_>>();
    for key in keys {
        let spanish = es.get(key).unwrap_or(key);
        let catalan = ca.get(key).unwrap_or(key);
        writeln!(
            source,
            r#"({key:?}, $($args:tt)*) => {{{{
            match $crate::i18n::language() {{
                $crate::i18n::Language::Spanish => format!({spanish:?}, $($args)*),
                $crate::i18n::Language::Catalan => format!({catalan:?}, $($args)*),
                $crate::i18n::Language::English => format!({key:?}, $($args)*),
            }}
        }}}};"#
        )
        .unwrap();
    }
    source.push_str("}\n");
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    std::fs::write(out.join("catalogue.rs"), source).unwrap();
}
