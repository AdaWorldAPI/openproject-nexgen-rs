//! Locale harvest: OpenProject's `en.yml` / `de.yml` → `op-server`'s embedded
//! `data/locale.json`.
//!
//! `op-server` renders its pages from a table of `key → { en, de }`. The keys
//! are OpenProject's own i18n keys (`button_save`,
//! `activerecord.attributes.work_package.assigned_to`), so a string in the port
//! is traceable to the Rails locale that names it. The list of keys the UI
//! uses is committed next to this module (`config/locale_keys.toml`); this
//! module reads the YAML and writes the table. The output is never edited by
//! hand: `tests/locale_harvest.rs` compares the committed file with a fresh
//! harvest whenever the OpenProject source is present.
//!
//! # Sources
//!
//! The core locale files are `config/locales/en.yml` and
//! `config/locales/crowdin/de.yml`. Every module carries its own pair
//! (`modules/<name>/config/locales/en.yml`, `.../crowdin/de.yml`); a key that
//! the core files do not define is looked up in the module files, in module
//! name order. A key defined in the core files always wins.
//!
//! # Rules
//!
//! - A key missing in the English files stops the run ([`HarvestError::MissingEnglish`]).
//! - A key missing in the German files keeps `en` only; it is listed in
//!   [`Harvest::missing_de`] and the lookup falls back to English at run time.
//! - Rails pluralization (`one` / `other` maps) is kept as a map of forms.
//!   [`Entry::Plural`] has no count at harvest time; at run time `t` picks
//!   `other`, and `tn` picks `one` for a count of 1.
//! - A Rails array (`date.abbr_day_names`) is keyed by index: `date.abbr_day_names.1`
//!   is Monday (Rails starts the week on Sunday, index 0).
//! - Rails interpolation (`%{count}`) is left in the text; `op-server`
//!   substitutes it.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// One language's text for a key: a plain string, or Rails plural forms.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Entry {
    /// A single text.
    Text(String),
    /// Plural forms (`one`, `other`, and for some languages `zero`, `few`, …).
    Plural(BTreeMap<String, String>),
}

/// One key's texts. `de` is absent when the German file lacks the key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Translated {
    /// The English text (always present).
    pub en: Entry,
    /// The German text, if the German locale defines the key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub de: Option<Entry>,
}

/// The committed file: `schema` and the sorted `keys` table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocaleFile {
    /// File format version.
    pub schema: u32,
    /// OpenProject key → texts, in key order.
    pub keys: BTreeMap<String, Translated>,
}

/// The result of one harvest run.
#[derive(Debug)]
pub struct Harvest {
    /// The table to write.
    pub file: LocaleFile,
    /// Keys the German files do not define (English only in the table).
    pub missing_de: Vec<String>,
}

/// Why a harvest stopped.
#[derive(Debug)]
pub enum HarvestError {
    /// A file could not be read.
    Io(PathBuf, std::io::Error),
    /// A file is not valid YAML.
    Yaml(PathBuf, serde_yaml::Error),
    /// A locale file has no top-level `en:` / `de:` mapping.
    NoRoot(PathBuf),
    /// The key list could not be read or parsed.
    Config(String),
    /// A requested key is not in any English file.
    MissingEnglish(String),
    /// A key resolves to a mapping that is not a set of plural forms.
    NotText(String),
}

impl fmt::Display for HarvestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(p, e) => write!(f, "cannot read {}: {e}", p.display()),
            Self::Yaml(p, e) => write!(f, "{} is not valid YAML: {e}", p.display()),
            Self::NoRoot(p) => write!(f, "{} has no top-level locale mapping", p.display()),
            Self::Config(m) => write!(f, "locale key list: {m}"),
            Self::MissingEnglish(k) => write!(f, "key `{k}` is not defined in any en.yml"),
            Self::NotText(k) => write!(f, "key `{k}` is a mapping, not a text or plural forms"),
        }
    }
}

impl std::error::Error for HarvestError {}

/// The committed key list (`config/locale_keys.toml`).
#[derive(Debug, Deserialize)]
struct KeyList {
    keys: Vec<String>,
}

/// Parse the key list. Duplicates are an error: a list that repeats a key has
/// drifted from the code that uses it.
pub fn parse_key_list(text: &str) -> Result<Vec<String>, HarvestError> {
    let list: KeyList = toml::from_str(text).map_err(|e| HarvestError::Config(e.to_string()))?;
    let mut seen = std::collections::BTreeSet::new();
    for k in &list.keys {
        if !seen.insert(k.as_str()) {
            return Err(HarvestError::Config(format!("`{k}` is listed twice")));
        }
    }
    Ok(list.keys)
}

/// Flatten one YAML locale file (below its `en:` / `de:` root) into
/// `dotted.key → Entry`. A mapping whose keys are all plural categories is one
/// [`Entry::Plural`]; any other mapping is descended into.
fn flatten(root: &serde_yaml::Value, prefix: &str, out: &mut BTreeMap<String, Entry>) {
    let Some(map) = root.as_mapping() else {
        return;
    };
    for (k, v) in map {
        let Some(k) = scalar_text(k) else { continue };
        let key = if prefix.is_empty() {
            k
        } else {
            format!("{prefix}.{k}")
        };
        match v {
            serde_yaml::Value::Mapping(inner) => {
                if let Some(forms) = plural_forms(inner) {
                    out.insert(key, Entry::Plural(forms));
                } else {
                    flatten(v, &key, out);
                }
            }
            // Rails arrays (`date.abbr_day_names`) become `key.0`, `key.1`, …
            serde_yaml::Value::Sequence(items) => {
                for (i, item) in items.iter().enumerate() {
                    if let Some(t) = scalar_text(item) {
                        out.insert(format!("{key}.{i}"), Entry::Text(t));
                    }
                }
            }
            other => {
                if let Some(t) = scalar_text(other) {
                    out.insert(key, Entry::Text(t));
                }
            }
        }
    }
}

/// CLDR plural categories Rails uses as keys.
const PLURAL_KEYS: &[&str] = &["zero", "one", "two", "few", "many", "other"];

/// `Some(forms)` when every key of `m` is a plural category and every value a
/// scalar. A mapping that mixes categories with other keys is a namespace.
fn plural_forms(m: &serde_yaml::Mapping) -> Option<BTreeMap<String, String>> {
    if m.is_empty() {
        return None;
    }
    let mut forms = BTreeMap::new();
    for (k, v) in m {
        let k = scalar_text(k)?;
        if !PLURAL_KEYS.contains(&k.as_str()) {
            return None;
        }
        forms.insert(k, scalar_text(v)?);
    }
    // Plural forms always carry `other`; a mapping of only `one` is a namespace.
    forms.contains_key("other").then_some(forms)
}

/// A YAML scalar as the text Rails would render. `null` and collections are not texts.
fn scalar_text(v: &serde_yaml::Value) -> Option<String> {
    match v {
        serde_yaml::Value::String(s) => Some(s.clone()),
        serde_yaml::Value::Bool(b) => Some(b.to_string()),
        serde_yaml::Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// Load and flatten the core file then every module file, first definition wins.
fn load_language(
    src: &Path,
    lang: &str,
    core: &str,
    module_leaf: &str,
) -> Result<BTreeMap<String, Entry>, HarvestError> {
    let mut files = vec![src.join(core)];
    let modules = src.join("modules");
    if let Ok(rd) = std::fs::read_dir(&modules) {
        let mut names: Vec<PathBuf> = rd.filter_map(Result::ok).map(|e| e.path()).collect();
        names.sort();
        for m in names {
            let f = m.join(module_leaf);
            if f.is_file() {
                files.push(f);
            }
        }
    }
    let mut table = BTreeMap::new();
    for (i, f) in files.iter().enumerate() {
        let text = match std::fs::read_to_string(f) {
            Ok(t) => t,
            // The core file must exist; a module without this language need not.
            Err(e) if i > 0 && e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(HarvestError::Io(f.clone(), e)),
        };
        let doc: serde_yaml::Value =
            serde_yaml::from_str(&text).map_err(|e| HarvestError::Yaml(f.clone(), e))?;
        let root = doc
            .get(lang)
            .ok_or_else(|| HarvestError::NoRoot(f.clone()))?;
        let mut flat = BTreeMap::new();
        flatten(root, "", &mut flat);
        for (k, v) in flat {
            table.entry(k).or_insert(v);
        }
    }
    Ok(table)
}

/// Harvest `keys` from the OpenProject checkout at `src`.
pub fn harvest(src: &Path, keys: &[String]) -> Result<Harvest, HarvestError> {
    let en = load_language(src, "en", "config/locales/en.yml", "config/locales/en.yml")?;
    let de = load_language(
        src,
        "de",
        "config/locales/crowdin/de.yml",
        "config/locales/crowdin/de.yml",
    )?;
    let mut out = BTreeMap::new();
    let mut missing_de = Vec::new();
    for key in keys {
        let en_entry = match en.get(key) {
            Some(e) => e.clone(),
            None => {
                // A key that names a namespace is a different mistake from a typo.
                let prefix = format!("{key}.");
                return Err(if en.keys().any(|k| k.starts_with(&prefix)) {
                    HarvestError::NotText(key.clone())
                } else {
                    HarvestError::MissingEnglish(key.clone())
                });
            }
        };
        let de_entry = de.get(key).cloned();
        if de_entry.is_none() {
            missing_de.push(key.clone());
        }
        out.insert(
            key.clone(),
            Translated {
                en: en_entry,
                de: de_entry,
            },
        );
    }
    Ok(Harvest {
        file: LocaleFile {
            schema: 1,
            keys: out,
        },
        missing_de,
    })
}

/// The bytes written to `data/locale.json`: pretty JSON, keys sorted, one
/// trailing newline.
pub fn render(file: &LocaleFile) -> String {
    let mut s = serde_json::to_string_pretty(file).expect("a string-keyed table serializes");
    s.push('\n');
    s
}

/// The committed key list, relative to this crate.
pub fn default_key_list_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("config/locale_keys.toml")
}

/// The committed locale file, relative to this crate.
pub fn default_output_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../op-server/data/locale.json")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("op-locale-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn write(root: &Path, rel: &str, text: &str) {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    fn fixture(name: &str) -> PathBuf {
        let d = scratch(name);
        write(
            &d,
            "config/locales/en.yml",
            "en:\n  button_save: Save\n  button_cancel: Cancel\n  nest:\n    deep: Deep\n  \
             items:\n    one: \"%{count} item\"\n    other: \"%{count} items\"\n  only_en: Only\n  \
             days: [Sun, Mon]\n",
        );
        write(
            &d,
            "config/locales/crowdin/de.yml",
            "de:\n  button_save: Speichern\n  nest:\n    deep: Tief\n  \
             items:\n    one: \"%{count} Eintrag\"\n    other: \"%{count} Einträge\"\n  days: [So, Mo]\n",
        );
        write(
            &d,
            "modules/costs/config/locales/en.yml",
            "en:\n  label_cost: Cost\n  button_save: Module save\n",
        );
        write(
            &d,
            "modules/costs/config/locales/crowdin/de.yml",
            "de:\n  label_cost: Kosten\n",
        );
        d
    }

    fn keys(ks: &[&str]) -> Vec<String> {
        ks.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn nested_plural_and_module_keys_are_resolved() {
        let d = fixture("resolve");
        let h = harvest(&d, &keys(&["nest.deep", "items", "label_cost"])).unwrap();
        assert_eq!(
            h.file.keys["nest.deep"].de,
            Some(Entry::Text("Tief".into()))
        );
        let Entry::Plural(en) = &h.file.keys["items"].en else {
            panic!("plural")
        };
        assert_eq!(en["one"], "%{count} item");
        assert_eq!(en["other"], "%{count} items");
        assert_eq!(
            h.file.keys["label_cost"].de,
            Some(Entry::Text("Kosten".into())),
            "a key only a module defines is found in the module files"
        );
    }

    #[test]
    fn an_array_is_keyed_by_index() {
        let d = fixture("array");
        let h = harvest(&d, &keys(&["days.1"])).unwrap();
        assert_eq!(h.file.keys["days.1"].en, Entry::Text("Mon".into()));
        assert_eq!(h.file.keys["days.1"].de, Some(Entry::Text("Mo".into())));
    }

    #[test]
    fn the_core_file_wins_over_a_module() {
        let d = fixture("core-wins");
        let h = harvest(&d, &keys(&["button_save"])).unwrap();
        assert_eq!(h.file.keys["button_save"].en, Entry::Text("Save".into()));
    }

    #[test]
    fn a_key_missing_in_english_stops_the_run() {
        let d = fixture("missing-en");
        let e = harvest(&d, &keys(&["button_save", "no_such_key"])).unwrap_err();
        assert!(matches!(e, HarvestError::MissingEnglish(k) if k == "no_such_key"));
    }

    #[test]
    fn a_namespace_is_not_a_text() {
        let d = fixture("namespace");
        let e = harvest(&d, &keys(&["nest"])).unwrap_err();
        assert!(matches!(e, HarvestError::NotText(k) if k == "nest"));
    }

    #[test]
    fn a_key_missing_in_german_keeps_english_and_is_reported() {
        let d = fixture("missing-de");
        let h = harvest(&d, &keys(&["button_cancel", "only_en", "button_save"])).unwrap();
        assert_eq!(h.missing_de, ["button_cancel", "only_en"]);
        assert_eq!(h.file.keys["button_cancel"].de, None);
        let json = render(&h.file);
        assert!(
            !json.contains("\"de\": null"),
            "a missing German text is omitted, not null: {json}"
        );
    }

    #[test]
    fn the_output_is_sorted_and_deterministic() {
        let d = fixture("sorted");
        let a = render(
            &harvest(&d, &keys(&["nest.deep", "button_save", "items"]))
                .unwrap()
                .file,
        );
        let b = render(
            &harvest(&d, &keys(&["items", "nest.deep", "button_save"]))
                .unwrap()
                .file,
        );
        assert_eq!(a, b, "the order of the key list does not matter");
        let at = |k: &str| a.find(&format!("\"{k}\"")).unwrap();
        assert!(at("button_save") < at("items") && at("items") < at("nest.deep"));
        assert!(a.ends_with("}\n"));
    }

    #[test]
    fn a_duplicate_in_the_key_list_is_refused() {
        let e = parse_key_list("keys = [\"a\", \"b\", \"a\"]").unwrap_err();
        assert!(matches!(e, HarvestError::Config(m) if m.contains("`a` is listed twice")));
        assert_eq!(parse_key_list("keys = [\"a\", \"b\"]").unwrap(), ["a", "b"]);
    }
}
