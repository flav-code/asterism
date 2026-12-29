//! Translations: one JSON file per language in `locales/` at the repo root, `en.json` being the reference. Each crate
//! that shows text calls `rust_i18n::i18n!` on that folder and writes `t!` with a key. The window picks the language; the
//! CLI never does, so it stays in English.
use rust_i18n::t;

/// A language there is a file for.
#[derive(Clone, Copy)]
pub struct Language {
    pub code: &'static str,
    /// Its name in itself.
    pub name: &'static str,
}

/// The languages there is a file for.
pub const LANGUAGES: [Language; 2] = [Language { code: "en", name: "English" }, Language { code: "fr", name: "Français" }];

/// The first of these system languages ("fr-CA", "en_US", "fr"…) there is a file for; English if none.
pub fn pick<'a>(wanted: impl IntoIterator<Item = &'a str>) -> &'static str {
    wanted
        .into_iter()
        .find_map(|w| {
            let base = w.split(['-', '_', '.']).next().unwrap_or("").to_ascii_lowercase();
            LANGUAGES.iter().find(|l| l.code == base).map(|l| l.code)
        })
        .unwrap_or("en")
}

/// Switches every text to `lang`, a code of `LANGUAGES`.
pub fn set(lang: &str) {
    rust_i18n::set_locale(lang);
}

/// The code of the language in use.
#[must_use]
pub fn current() -> String {
    rust_i18n::locale().to_string()
}

/// The name of a language in itself ("Français"), or the code when there is no file for it.
#[must_use]
pub fn name(code: &str) -> &str {
    LANGUAGES.iter().find(|l| l.code == code).map_or(code, |l| l.name)
}

/// `key.one` or `key.other` for `n`, with `%{n}` filled in. French says 0 and 1 in the singular, English only 1.
#[must_use]
pub fn count(key: &str, n: u64) -> String {
    let one = if current() == "fr" { n < 2 } else { n == 1 };
    t!(format!("{key}.{}", if one { "one" } else { "other" }), n = n).into_owned()
}

/// `x` with `places` decimals and this language's decimal mark ("1.5" in English, "1,5" in French).
#[must_use]
pub fn decimal(x: f64, places: usize) -> String {
    let s = format!("{x:.places$}");
    let mark = t!("number.decimal");
    if mark == "." { s } else { s.replace('.', &mark) }
}

/// The chrono `pattern` with its day and month names (`%a`, `%b`) written in this language for `d`, since chrono
/// only knows English ones: `d.format(&i18n::names(&d, "%a %-d %b"))`.
pub fn names(d: &impl chrono::Datelike, pattern: &str) -> String {
    let pick = |list: &str, i: usize| list.split(' ').nth(i).unwrap_or("").to_string();
    pattern
        .replace("%a", &pick(&t!("date.days_from_sunday"), d.weekday().num_days_from_sunday() as usize))
        .replace("%b", &pick(&t!("date.months"), d.month0() as usize))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::Path;

    fn root() -> &'static Path {
        Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().parent().unwrap()
    }

    /// Every key of a language file, flattened ("map.empty"), with its text.
    fn keys(lang: &str) -> BTreeMap<String, String> {
        fn walk(prefix: &str, v: &Value, out: &mut BTreeMap<String, String>) {
            match v {
                Value::Object(o) => {
                    o.iter().for_each(|(k, v)| walk(&if prefix.is_empty() { k.clone() } else { format!("{prefix}.{k}") }, v, out))
                }
                Value::String(s) => drop(out.insert(prefix.to_string(), s.clone())),
                other => panic!("{prefix} must be text, not {other}"),
            }
        }
        // Like rust-i18n: every file under locales/ named `<lang>.json` or `<anything>.<lang>.json`.
        let mut out = BTreeMap::new();
        let mut dirs = vec![root().join("locales")];
        while let Some(dir) = dirs.pop() {
            for p in std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.path()) {
                let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("");
                if p.is_dir() {
                    dirs.push(p);
                } else if p.extension().is_some_and(|x| x == "json") && stem.rsplit('.').next() == Some(lang) {
                    walk("", &serde_json::from_slice(&std::fs::read(&p).unwrap()).unwrap(), &mut out);
                }
            }
        }
        out
    }

    fn placeholders(s: &str) -> BTreeSet<&str> {
        s.match_indices("%{").filter_map(|(i, _)| s[i..].find('}').map(|j| &s[i + 2..i + j])).collect()
    }

    #[test]
    fn every_language_has_every_key_with_the_same_placeholders() {
        let en = keys("en");
        let others = LANGUAGES.iter().map(|l| l.code).filter(|code| *code != "en");
        for lang in others {
            let other = keys(lang);
            let missing: Vec<_> = en.keys().filter(|k| !other.contains_key(*k)).collect();
            let extra: Vec<_> = other.keys().filter(|k| !en.contains_key(*k)).collect();
            assert!(missing.is_empty() && extra.is_empty(), "{lang}.json: missing {missing:?}, not in en.json {extra:?}");
            for (k, text) in &en {
                assert_eq!(placeholders(text), placeholders(&other[k]), "{lang}.json: {k} has other %{{…}} than en.json");
            }
        }
        for Language { code: lang, .. } in LANGUAGES {
            let k = keys(lang);
            assert_eq!(k["date.days_from_sunday"].split(' ').count(), 7, "{lang}.json: 7 days");
            assert_eq!(k["date.months"].split(' ').count(), 12, "{lang}.json: 12 months");
        }
    }

    /// The keys `src` passes to a call, each as written between its quotes. `call` is the call's text up to the opening
    /// quote (`t!(` plus the quote). A call is not the end of a longer name: `format!` and `discount` are not calls,
    /// `rust_i18n::t!` is.
    fn keys_called<'a>(src: &'a str, call: &str) -> Vec<&'a str> {
        src.match_indices(call)
            .filter(|(i, _)| !src[..*i].chars().next_back().is_some_and(|c| c.is_alphanumeric() || c == '_'))
            .map(|(i, _)| {
                let rest = &src[i + call.len()..];
                &rest[..rest.find('"').unwrap()]
            })
            .collect()
    }

    /// The keys `src` names with `t!` or `count` that `en` lacks. A `count` key needs both its `.one` and its `.other`.
    fn missing_keys(src: &str, en: &BTreeMap<String, String>) -> Vec<String> {
        let mut missing = Vec::new();
        for (call, plural) in [("t!(\"", false), ("count(\"", true)] {
            for key in keys_called(src, call) {
                let found = if plural {
                    en.contains_key(&format!("{key}.one")) && en.contains_key(&format!("{key}.other"))
                } else {
                    en.contains_key(key)
                };
                if !found && !key.contains('{') {
                    missing.push(key.to_string());
                }
            }
        }
        missing
    }

    #[test]
    fn keys_called_finds_only_the_calls() {
        let src =
            "t!(\"a.b\"); rust_i18n::t!(\"a.c\"); (t!(\"a.d\")); format!(\"plain text\"); discount(\"a.e\", 1); i18n::count(\"a.f\", n);";
        assert_eq!(keys_called(src, "t!(\""), vec!["a.b", "a.c", "a.d"]);
        assert_eq!(keys_called(src, "count(\""), vec!["a.f"]);
    }

    #[test]
    fn missing_keys_reports_a_key_that_en_lacks() {
        let en = BTreeMap::from([
            ("a.b".to_string(), "x".to_string()),
            ("c.one".to_string(), "1".to_string()),
            ("c.other".to_string(), "2".to_string()),
        ]);
        let src = "t!(\"a.b\"); t!(\"no.such\"); count(\"c\", 2); count(\"d\", 1); format!(\"plain text\");";
        assert_eq!(missing_keys(src, &en), vec!["no.such", "d"]);
    }

    /// Each key the code names with `t!` or `count` exists, so no raw key ever shows in the window.
    #[test]
    fn every_key_in_the_code_exists() {
        let en = keys("en");
        let mut missing = Vec::new();
        let mut files = vec![root().join("crates")];
        while let Some(p) = files.pop() {
            if p.is_dir() {
                files.extend(std::fs::read_dir(&p).unwrap().flatten().map(|e| e.path()));
                continue;
            }
            if p.extension().is_none_or(|x| x != "rs") {
                continue;
            }
            let src = std::fs::read_to_string(&p).unwrap();
            for key in missing_keys(&src, &en) {
                missing.push(format!("{}: {key}", p.strip_prefix(root()).unwrap().display()));
            }
        }
        assert!(missing.is_empty(), "not in en.json: {missing:#?}");
    }
}
