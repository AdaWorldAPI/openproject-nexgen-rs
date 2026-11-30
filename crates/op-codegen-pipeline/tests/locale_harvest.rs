//! The committed `op-server/data/locale.json` is the harvest of OpenProject's
//! `en.yml` / `de.yml` for the keys in `config/locale_keys.toml`, nothing else.
//!
//! The source-backed test needs `OPENPROJECT_SRC` (a checkout of OpenProject).
//! Without it that test prints UNVERIFIED and passes, unless
//! `REQUIRE_SOURCES=1`, which makes a missing source a failure. The other tests
//! need no source.

use std::path::PathBuf;

use op_codegen_pipeline::locale_harvest::{
    default_key_list_path, default_output_path, harvest, parse_key_list, render, LocaleFile,
};

fn committed_text() -> String {
    std::fs::read_to_string(default_output_path()).expect("crates/op-server/data/locale.json")
}

fn key_list() -> Vec<String> {
    let text = std::fs::read_to_string(default_key_list_path()).expect("config/locale_keys.toml");
    parse_key_list(&text).expect("the key list parses")
}

fn source() -> Option<PathBuf> {
    match std::env::var("OPENPROJECT_SRC") {
        Ok(s) if !s.is_empty() => Some(PathBuf::from(s)),
        _ => {
            assert!(
                std::env::var("REQUIRE_SOURCES").as_deref() != Ok("1"),
                "REQUIRE_SOURCES=1 but OPENPROJECT_SRC is not set"
            );
            eprintln!(
                "UNVERIFIED: OPENPROJECT_SRC unset; locale.json not compared with a fresh harvest"
            );
            None
        }
    }
}

/// The file is what a harvest would write today: edit the key list or the
/// OpenProject source, re-run `harvest_locale`, commit the result.
#[test]
fn the_committed_locale_file_equals_a_fresh_harvest() {
    let Some(src) = source() else { return };
    let fresh = harvest(&src, &key_list()).expect("harvest");
    assert_eq!(
        committed_text(),
        render(&fresh.file),
        "data/locale.json is stale: run `OPENPROJECT_SRC=... cargo run -p op-codegen-pipeline --bin harvest_locale`"
    );
    // The harvest reads real German text, not an empty table.
    assert!(fresh.file.keys.len() > 50, "{} keys", fresh.file.keys.len());
}

/// No source needed: the file and the key list name the same keys, so a key
/// added to one and not the other is caught without OpenProject checked out.
#[test]
fn the_locale_file_holds_exactly_the_listed_keys() {
    let file: LocaleFile = serde_json::from_str(&committed_text()).expect("locale.json is JSON");
    let mut listed = key_list();
    listed.sort();
    let held: Vec<String> = file.keys.keys().cloned().collect();
    assert_eq!(held, listed);
}

/// The file is in the form `render` writes (sorted keys, one trailing newline),
/// so a hand edit shows up as a diff against the tool's own output.
#[test]
fn the_committed_locale_file_is_in_the_tools_own_form() {
    let text = committed_text();
    let file: LocaleFile = serde_json::from_str(&text).expect("locale.json is JSON");
    assert_eq!(render(&file), text);
}
