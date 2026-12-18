//! Command-line parsing; browsers append their own positional arguments, which are ignored.

use std::path::PathBuf;

pub const USAGE: &str = "usage: akort-browser-host [--endpoint unix:///path/akortd.sock|npipe://akortd-<SID>] [--state-dir <path>] [--bridge-token-file <path>] [--version]";

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Args {
    pub endpoint: Option<String>,
    pub state_dir: Option<PathBuf>,
    pub bridge_token_file: Option<PathBuf>,
    pub version: bool,
}

/// Chrome passes the caller origin (and `--parent-window=<hwnd>` on Windows); Firefox passes the manifest path and extension id.
pub fn parse_args(args: impl IntoIterator<Item = String>) -> Result<Args, String> {
    let mut parsed = Args::default();
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        if !arg.starts_with("--") {
            continue;
        }
        let (flag, inline) = match arg.split_once('=') {
            Some((flag, value)) => (flag.to_owned(), Some(value.to_owned())),
            None => (arg.clone(), None),
        };
        let mut value = |name: &str| {
            inline
                .clone()
                .or_else(|| args.next())
                .filter(|value| !value.is_empty())
                .ok_or_else(|| format!("{name} needs a value\n{USAGE}"))
        };
        match flag.as_str() {
            "--endpoint" => parsed.endpoint = Some(value("--endpoint")?),
            "--state-dir" => parsed.state_dir = Some(value("--state-dir")?.into()),
            "--bridge-token-file" => {
                parsed.bridge_token_file = Some(value("--bridge-token-file")?.into());
            }
            "--version" if inline.is_none() => parsed.version = true,
            "--parent-window" => {}
            _ => return Err(format!("unknown flag {arg}\n{USAGE}")),
        }
    }
    Ok(parsed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Args, String> {
        parse_args(args.iter().map(|arg| (*arg).to_owned()))
    }

    #[test]
    fn ignores_browser_positional_arguments() {
        assert_eq!(
            parse(&[
                "chrome-extension://abcdefghijklmnop/",
                "--parent-window=1234"
            ])
            .unwrap(),
            Args::default()
        );
        assert_eq!(
            parse(&[
                "/home/u/.mozilla/native-messaging-hosts/dev.akort.browser_host.json",
                "browser-extension@akort.dev"
            ])
            .unwrap(),
            Args::default()
        );
    }

    #[test]
    fn reads_flags_in_both_forms() {
        let args = parse(&[
            "--endpoint",
            "unix:///s/akortd.sock",
            "--state-dir=/s",
            "--bridge-token-file",
            "/s/bridge.token",
            "chrome-extension://x/",
            "--version",
        ])
        .unwrap();
        assert_eq!(args.endpoint.as_deref(), Some("unix:///s/akortd.sock"));
        assert_eq!(args.state_dir, Some(PathBuf::from("/s")));
        assert_eq!(
            args.bridge_token_file,
            Some(PathBuf::from("/s/bridge.token"))
        );
        assert!(args.version);
    }

    #[test]
    fn rejects_unknown_flags_and_missing_values() {
        assert!(parse(&["--token-file", "/x"]).is_err());
        assert!(parse(&["--endpoint"]).is_err());
        assert!(parse(&["--state-dir="]).is_err());
    }
}
