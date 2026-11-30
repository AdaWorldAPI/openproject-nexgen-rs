//! `harvest_locale` — writes `crates/op-server/data/locale.json` from
//! OpenProject's `en.yml` / `de.yml`.
//!
//! ```sh
//! OPENPROJECT_SRC=/path/to/openproject \
//!     cargo run -p op-codegen-pipeline --bin harvest_locale
//! ```
//!
//! The key list is `config/locale_keys.toml` in this crate. A key missing in
//! the English files stops the run (exit 1); keys missing in the German files
//! are listed on stderr and keep English only. The output file is replaced via
//! a temporary file and a rename. Never edit it by hand.

use std::path::PathBuf;
use std::process::ExitCode;

use op_codegen_pipeline::locale_harvest::{
    default_key_list_path, default_output_path, harvest, parse_key_list, render,
};

fn main() -> ExitCode {
    let Ok(src) = std::env::var("OPENPROJECT_SRC") else {
        eprintln!("OPENPROJECT_SRC is not set: nothing to harvest");
        return ExitCode::from(2);
    };
    let list_path = default_key_list_path();
    let out_path: PathBuf = default_output_path();
    let keys = match std::fs::read_to_string(&list_path)
        .map_err(|e| e.to_string())
        .and_then(|t| parse_key_list(&t).map_err(|e| e.to_string()))
    {
        Ok(k) => k,
        Err(e) => {
            eprintln!("{}: {e}", list_path.display());
            return ExitCode::FAILURE;
        }
    };
    let h = match harvest(&PathBuf::from(src), &keys) {
        Ok(h) => h,
        Err(e) => {
            eprintln!("harvest stopped: {e}");
            return ExitCode::FAILURE;
        }
    };
    let text = render(&h.file);
    let tmp = out_path.with_extension("json.tmp");
    if let Some(dir) = out_path.parent() {
        if let Err(e) = std::fs::create_dir_all(dir) {
            eprintln!("cannot create {}: {e}", dir.display());
            return ExitCode::FAILURE;
        }
    }
    if let Err(e) = std::fs::write(&tmp, &text).and_then(|()| std::fs::rename(&tmp, &out_path)) {
        eprintln!("cannot write {}: {e}", out_path.display());
        return ExitCode::FAILURE;
    }
    println!("{}: {} keys", out_path.display(), h.file.keys.len());
    if h.missing_de.is_empty() {
        println!("every key has a German text");
    } else {
        eprintln!(
            "{} key(s) have no German text (English only):",
            h.missing_de.len()
        );
        for k in &h.missing_de {
            eprintln!("  {k}");
        }
    }
    ExitCode::SUCCESS
}
