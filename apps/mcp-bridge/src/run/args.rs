use std::ffi::OsString;
use std::path::Path;
use std::time::Duration;

use akort_jobs::config::{parse_duration, parse_size};
use akort_jobs::job::Gpu;

pub(super) const USAGE: &str = "\
Usage: akort-run [--mem SIZE] [--gpu[=shared]] [--label TEXT] [--timeout TIME] -- COMMAND [ARGUMENTS]
       akort-run --list

Waits for a place and enough memory, then runs COMMAND with a fixed memory limit.
  --mem SIZE      the most it may use, like 9G or 512M; without it `mem` from ~/.config/akort/jobs.conf
  --gpu[=shared]  it uses the graphics card, alone or beside other shared ones; 5 minutes without --timeout
  --label TEXT    its name in the list
  --timeout TIME  ends it after a time like 90s, 10m or 2h; waiting does not count
  --list          shows all jobs and the settings in use

Exit codes: that of COMMAND, or 128 plus the signal that ended it; 75 not run, try again;
124 over its time; 125 akort-run itself failed. It says so if COMMAND itself gave one of these.
COMMAND sees its variables unchanged, but a missing SHLVL may become 0.
";

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Wanted {
    pub mem: Option<u64>,
    pub gpu: Gpu,
    pub label: Option<String>,
    pub timeout: Option<Duration>,
    pub program: OsString,
    pub args: Vec<OsString>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Asked {
    Help,
    List,
    Run(Wanted),
}

pub(super) fn parse(args: &[OsString]) -> Result<Asked, String> {
    match args {
        [only] if only == "--list" => return Ok(Asked::List),
        [only] if only == "--help" || only == "-h" => return Ok(Asked::Help),
        _ => {}
    }
    let wrong = |what: &str| format!("{what}; akort-run --help explains the use");
    let mut parts = args.splitn(2, |arg| arg == "--");
    let flags = parts.next().unwrap_or_default();
    let Some([program, args @ ..]) = parts.next() else {
        return Err(wrong("there is no `--` with a command after it"));
    };
    let mut wanted = Wanted {
        mem: None,
        gpu: Gpu::None,
        label: None,
        timeout: None,
        program: program.clone(),
        args: args.to_vec(),
    };
    let mut flags = flags.iter();
    while let Some(flag) = flags.next() {
        let text = flag.to_str().unwrap_or_default();
        let (name, value) = text
            .split_once('=')
            .map_or((text, None), |(name, value)| (name, Some(value)));
        match (name, value) {
            ("--gpu", None) => wanted.gpu = Gpu::Alone,
            ("--gpu", Some("shared")) => wanted.gpu = Gpu::Shared,
            ("--mem" | "--label" | "--timeout", value) => {
                let value = value
                    .or_else(|| flags.next()?.to_str())
                    .ok_or_else(|| wrong(&format!("{name} needs a value")))?;
                match name {
                    "--mem" => wanted.mem = Some(parse_size(value)?),
                    "--timeout" => wanted.timeout = Some(parse_duration(value)?),
                    _ if value.contains(char::is_control) => {
                        return Err(wrong("--label has a line break or control character"));
                    }
                    _ => wanted.label = Some(value.to_owned()),
                }
            }
            _ => return Err(wrong(&format!("{flag:?} is unknown"))),
        }
    }
    Ok(Asked::Run(wanted))
}

impl Wanted {
    /// `cargo test`, but no other argument, since one could be a secret.
    pub fn label(&self) -> String {
        if let Some(label) = &self.label {
            return label.clone();
        }
        let program = Path::new(&self.program).file_name().unwrap_or_default();
        if program == "cargo"
            && let Some(what) = self.args.first().and_then(|arg| arg.to_str())
            && what.bytes().all(|byte| byte.is_ascii_lowercase())
        {
            return format!("cargo {what}");
        }
        program.to_string_lossy().replace(char::is_control, "?")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asked(line: &str) -> Result<Asked, String> {
        let args: Vec<OsString> = line.split(' ').map(OsString::from).collect();
        parse(&args)
    }

    #[test]
    fn flags_end_at_the_first_double_dash() {
        let wanted = Wanted {
            mem: Some(2 << 30),
            gpu: Gpu::Shared,
            label: Some("mine".to_owned()),
            timeout: Some(Duration::from_secs(90)),
            program: "cargo".into(),
            args: ["test", "--", "--list"].map(OsString::from).to_vec(),
        };
        let line = "--mem 2G --gpu=shared --label=mine --timeout 90s -- cargo test -- --list";
        assert_eq!(asked(line), Ok(Asked::Run(wanted)));
        assert_eq!(asked("--list"), Ok(Asked::List));
    }

    #[test]
    fn what_it_does_not_understand_it_refuses() {
        for line in [
            "cargo test",
            "--mem 2G --",
            "--mem -- true",
            "--mem 2 -- true",
            "--gpu=both -- true",
            "--gpu shared -- true",
            "--list -- true",
            "--timeout=5 -- true",
        ] {
            assert!(asked(line).is_err(), "{line}");
        }
    }

    #[test]
    fn a_label_shows_no_argument_but_cargos_own_command() {
        for (line, label) in [
            ("-- /usr/bin/cargo test -p x", "cargo test"),
            ("-- cargo +nightly build", "cargo"),
            ("-- curl secret", "curl"),
        ] {
            let Ok(Asked::Run(wanted)) = asked(line) else {
                panic!("{line}");
            };
            assert_eq!(wanted.label(), label);
        }
    }
}
