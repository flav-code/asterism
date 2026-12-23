//! The language is the whole process's. The test that switches it has a binary of its own, so that no other test
//! reads a text while it does.
use asterism_core::i18n::{count, decimal, names, pick, set};

#[test]
fn helpers() {
    assert_eq!(pick(["de-DE", "fr-CA"]), "fr");
    assert_eq!(pick(["en_US.UTF-8"]), "en");
    assert_eq!(pick(Vec::<&str>::new()), "en");
    let d = chrono::NaiveDate::from_ymd_opt(2026, 11, 8).unwrap();
    set("fr");
    assert_eq!(decimal(1.5, 1), "1,5");
    assert_eq!(d.format(&names(&d, "%a %-d %b")).to_string(), "dim. 8 nov.");
    assert_eq!(count("shell.stats.sessions", 0), "session");
    set("en");
    assert_eq!(decimal(1.5, 1), "1.5");
    assert_eq!(d.format(&names(&d, "%a %-d %b")).to_string(), "Sun 8 Nov");
    assert_eq!(count("shell.stats.sessions", 0), "sessions");
    assert_eq!(count("shell.stats.sessions", 1), "session");
}
