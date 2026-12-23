use std::process::ExitCode;

use uniffi::{GenerateOptions, TargetLanguage, generate};

const USAGE: &str = "usage: uniffi-bindgen generate --library <path> --language <swift|kotlin> \
                     --out-dir <dir> [--config <path>]";

enum Parsed {
    Help,
    Generate(Args),
}

struct Args {
    library: String,
    language: TargetLanguage,
    out_dir: String,
    config: Option<String>,
}

fn is_help(arg: &str) -> bool {
    matches!(arg, "-h" | "--help" | "help")
}

fn parse(mut args: impl Iterator<Item = String>) -> Result<Parsed, String> {
    match args.next().as_deref() {
        Some("generate") => {}
        Some(arg) if is_help(arg) => return Ok(Parsed::Help),
        Some(other) => return Err(format!("unknown command `{other}`")),
        None => return Err("missing command".to_owned()),
    }
    let (mut library, mut language, mut out_dir, mut config) = (None, None, None, None);
    while let Some(flag) = args.next() {
        if is_help(&flag) {
            return Ok(Parsed::Help);
        }
        let value = args
            .next()
            .ok_or_else(|| format!("`{flag}` needs a value"))?;
        let slot = match flag.as_str() {
            "--library" => &mut library,
            "--language" => &mut language,
            "--out-dir" => &mut out_dir,
            "--config" => &mut config,
            other => return Err(format!("unknown flag `{other}`")),
        };
        if slot.replace(value).is_some() {
            return Err(format!("`{flag}` given twice"));
        }
    }
    let language = match language.as_deref() {
        Some("swift") => TargetLanguage::Swift,
        Some("kotlin") => TargetLanguage::Kotlin,
        Some(other) => return Err(format!("unsupported language `{other}`")),
        None => return Err("missing --language".to_owned()),
    };
    Ok(Parsed::Generate(Args {
        library: library.ok_or("missing --library")?,
        language,
        out_dir: out_dir.ok_or("missing --out-dir")?,
        config,
    }))
}

fn main() -> ExitCode {
    let args = match parse(std::env::args().skip(1)) {
        Ok(Parsed::Generate(args)) => args,
        Ok(Parsed::Help) => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Err(error) => {
            eprintln!("{error}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    let options = GenerateOptions {
        languages: vec![args.language],
        source: args.library.into(),
        out_dir: args.out_dir.into(),
        config_override: args.config.map(Into::into),
        format: false,
        crate_filter: Some("akort_mobile_ffi".to_owned()),
        ..GenerateOptions::default()
    };
    match generate(options) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("uniffi-bindgen: {error:#}");
            ExitCode::FAILURE
        }
    }
}
