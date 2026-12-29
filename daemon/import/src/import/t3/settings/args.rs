// SPDX-License-Identifier: AGPL-3.0-only
//! Arguments of a stdio server: each one must have a form that cannot be a credential.

use super::plain::{plain, plain_url, short_number};
use super::runners::Flag::{Name, Operand, Switch, Value};
use super::runners::runner;
use crate::import::source::is_sensitive_key_name;

const WORDS: [&str; 24] = [
    "run",
    "exec",
    "start",
    "serve",
    "server",
    "mcp",
    "stdio",
    "http",
    "sse",
    "streamable-http",
    "dlx",
    "x",
    "tool",
    "dev",
    "gateway",
    "host",
    "bridge",
    "none",
    "always",
    "missing",
    "never",
    "true",
    "false",
    "localhost",
];
const TAG_WORDS: [&str; 22] = [
    "latest", "next", "stable", "main", "master", "edge", "nightly", "canary", "dev", "alpha",
    "beta", "rc", "pre", "preview", "slim", "alpine", "bookworm", "bullseye", "noble", "jammy",
    "lts", "start",
];
const DASHED_WORDS: [&str; 9] = [
    "-stdio",
    "-http",
    "-sse",
    "-transport",
    "-port",
    "-host",
    "-config",
    "-debug",
    "-verbose",
];
const SENSITIVE_PARTS: [&str; 11] = [
    "key", "auth", "pass", "bearer", "secret", "token", "cred", "jwt", "cookie", "header", "dsn",
];
const SENSITIVE_WORDS: [&str; 8] = ["pat", "pw", "pwd", "pin", "sas", "otp", "env", "e"];
const MAX_VERSION_DIGITS: usize = 12;

pub(super) fn plain_command(command: &str) -> bool {
    command.starts_with(|c: char| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '~'))
        && command
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'/' | b'~'))
        && plain(command)
}

pub(super) fn plain_args(command: &str, args: &[&str]) -> bool {
    let Some(rest) = after_operand(command, args) else {
        return false;
    };
    rest.iter().all(|arg| {
        if arg.starts_with('-') {
            *arg == "--" || split_flag(arg).is_some_and(|(_, value)| value.is_none_or(plain_value))
        } else {
            plain_value(arg)
        }
    })
}

/// Checks the runner's own arguments and returns the rest; an unknown flag ends the runner's part.
fn after_operand<'a>(command: &str, args: &'a [&'a str]) -> Option<&'a [&'a str]> {
    let Some(runner) = runner(command) else {
        return Some(args);
    };
    let mut words: Vec<&str> = Vec::new();
    let mut ready = runner.subcommands.is_empty();
    let mut at = 0;
    while let Some(&arg) = args.get(at) {
        if arg == "--" {
            if !(ready && runner.takes_operand) {
                break;
            }
            at += 1;
            if let Some(operand) = args.get(at) {
                if !plain_operand(operand) {
                    return None;
                }
                at += 1;
            }
            break;
        } else if arg.starts_with('-') {
            let (name, joined) = split_value(arg);
            let Some((_, kind)) = runner.flags.iter().find(|(flag, _)| *flag == name) else {
                break;
            };
            at += 1;
            if *kind == Switch {
                if !joined.is_none_or(plain_value) {
                    return None;
                }
                continue;
            }
            let value = match joined {
                Some(value) => value,
                None => {
                    at += 1;
                    args.get(at - 1)?
                }
            };
            let accepted = match kind {
                Value => plain_value(value),
                Switch | Name | Operand => plain_operand(value),
            };
            if !accepted {
                return None;
            }
            if *kind == Operand {
                break;
            }
        } else if !ready {
            words.push(arg);
            if runner.subcommands.contains(&words.as_slice()) {
                ready = true;
            } else if !runner.subcommands.iter().any(|sub| sub.starts_with(&words)) {
                if runner.subcommand_optional && plain_operand(arg) {
                    at += 1;
                }
                break;
            }
            at += 1;
        } else {
            if runner.takes_operand {
                if !plain_operand(arg) {
                    return None;
                }
                at += 1;
            }
            break;
        }
    }
    Some(&args[at..])
}

fn split_value(arg: &str) -> (&str, Option<&str>) {
    match arg.split_once('=') {
        Some((name, value)) => (name, Some(value)),
        None => (arg, None),
    }
}

/// Name and joined value of a flag that is known not to announce or contain a credential.
fn split_flag(arg: &str) -> Option<(&str, Option<&str>)> {
    let (name, value) = split_value(arg);
    let long = name.strip_prefix("--");
    let body = long.or_else(|| name.strip_prefix('-'))?;
    let shaped = body.starts_with(|c: char| c.is_ascii_alphabetic())
        && if long.is_some() {
            body.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        } else {
            // `-phunter2` joins a value to a short flag.
            DASHED_WORDS.contains(&name)
                || (body.len() <= 3 && body.bytes().all(|b| b.is_ascii_alphabetic()))
        };
    let lower = body.to_ascii_lowercase();
    let sensitive = is_sensitive_key_name(name)
        || name == "-H"
        || SENSITIVE_PARTS.iter().any(|part| lower.contains(part))
        || lower
            .split(['-', '_'])
            .any(|word| SENSITIVE_WORDS.contains(&word));
    (shaped && !sensitive && plain(name)).then_some((name, value))
}

fn plain_value(value: &str) -> bool {
    WORDS.contains(&value)
        || short_number(value)
        || matches!(value, "." | ".." | "~")
        || (value.contains("://") && plain_url(value))
        || (value.contains('/') && (plain_volume(value) || plain_reference(value)))
}

fn plain_operand(operand: &str) -> bool {
    if operand.contains("://") {
        return plain_url(operand);
    }
    let name = operand
        .strip_prefix("npm:")
        .or_else(|| operand.strip_prefix("jsr:"))
        .unwrap_or(operand);
    plain_reference(name) && plain(operand)
}

/// `/host/dir:/container/dir`, with an optional mode.
fn plain_volume(value: &str) -> bool {
    let mut parts = value.split(':');
    let is_path = |part: &str| {
        part.starts_with(['/', '.', '~']) && part.contains('/') && plain_reference(part)
    };
    let (Some(host), Some(container)) = (parts.next(), parts.next()) else {
        return false;
    };
    is_path(host)
        && is_path(container)
        && parts.next().is_none_or(|mode| matches!(mode, "ro" | "rw"))
        && parts.next().is_none()
        && plain(value)
}

/// A path, package or image, with an optional version; `user:password` and `user@host` have none.
fn plain_reference(text: &str) -> bool {
    let after_scope = usize::from(text.starts_with('@'));
    let last_segment = text.rfind('/').map_or(0, |slash| slash + 1);
    let (name, version) = if let Some(at) = text[after_scope..].rfind('@') {
        let at = at + after_scope;
        (&text[..at], Some(&text[at + 1..]))
    } else if let Some(at) = text[last_segment..].find(':') {
        let at = at + last_segment;
        (&text[..at], Some(&text[at + 1..]))
    } else {
        (text, None)
    };
    let (first, path) = name.split_once('/').unwrap_or((name, ""));
    let host = match first.split_once(':') {
        Some((host, port)) if short_number(port) => host,
        Some(_) => return false,
        None => first,
    };
    let host = host.strip_prefix('@').unwrap_or(host);
    let simple = |part: &str| {
        part.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b'/'))
    };
    !name.is_empty()
        && !name.starts_with('-')
        && (after_scope == 0 || (!host.is_empty() && !path.is_empty()))
        && simple(host)
        && simple(path)
        && version.is_none_or(plain_version)
        && plain(text)
}

/// `latest`, `1.2.3`, `^2`, `v1.0-beta.2`, `3.12-slim-bookworm`.
fn plain_version(version: &str) -> bool {
    let number = version.strip_prefix(['^', '~', 'v']).unwrap_or(version);
    let digits = number.bytes().filter(u8::is_ascii_digit).count();
    digits <= MAX_VERSION_DIGITS
        && number.split(['.', '-']).all(|part| {
            let word = part.trim_end_matches(|c: char| c.is_ascii_digit());
            !part.is_empty() && (word.is_empty() || TAG_WORDS.contains(&word))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn accepts(line: &str) -> bool {
        let mut words = line.split(' ');
        let command = words.next().unwrap();
        plain_command(command) && plain_args(command, &words.collect::<Vec<_>>())
    }

    #[test]
    fn ordinary_servers_are_accepted() {
        for line in [
            "npx -y @scope/server",
            "npx -y @playwright/mcp@latest",
            "npx -y gh-mcp@1.2.3 --stdio",
            "npx -y --package=@acme/tools acme-mcp",
            "npx -y mcp-remote https://mcp.example.com/sse",
            "npx -y @modelcontextprotocol/server-filesystem /home/me/Documents",
            "uvx mcp-server-x",
            "uvx --from mcp-tools mcp-server-x --port 8080",
            "uv --directory /srv/tool run server.py",
            "uv tool run mcp-server-x",
            "node ./server.js",
            "/usr/bin/node server.js --transport stdio",
            "python3 -m my_server",
            "python3 -E server.py",
            "deno run --allow-env npm:@acme/mcp",
            "npm exec -- @scope/server --port 3000",
            "python -u server.py",
            "docker run -i --rm org/image",
            "docker run -i --rm --pull=always -v /srv/data:/data:ro ghcr.io/org/image:1.2-alpine",
            "bun run mcp:start",
            "bun server.ts",
            "deno run -A npm:@acme/mcp",
            "go run github.com/acme/mcp@latest",
            "cargo run --release --bin mcp-server",
            "/opt/acme/bin/mcp-server serve --verbose --port 3000",
            "mcp-server",
        ] {
            assert!(accepts(line), "{line}");
        }
    }

    #[test]
    fn anything_that_could_be_a_credential_refuses_the_server() {
        for line in [
            "mcp-server hunter2",
            "mcp-server --name hunter2",
            "mcp-server --name=hunter2",
            "mcp-server -phunter2",
            "mcp-server -p hunter2",
            "npx -y pkg hunter2",
            "npx --unknown hunter2 pkg",
            "npx -y pkg@hunter2",
            "npx @hunter2",
            "npx -y pkg -- hunter2",
            "npx -y -- --yes hunter2",
            "npx -- -p hunter2 pkg",
            "python3 -- -m hunter2",
            "deno run --allow-env=HUNTER x.ts",
            "mcp-server --allow-env",
            "docker run --name hunter2 org/image",
            "docker run -e TOKEN org/image",
            "docker run -e TOKEN=a/b org/image",
            "docker run org/image:hunter2",
            "docker exec hunter2x box hunter2",
            "cargo run hunter2",
            "cargo run -- hunter2",
            "uv tool hunter2",
            "bun run start hunter2",
            "python -c hunter2",
            "python -m server hunter2",
            "env npx -y pkg",
            "sh -c npx",
            "mcp-server .hunter2",
            "mcp-server ~hunter2",
            "mcp-server admin:hunter2/db",
            "mcp-server admin:hunter2@db/x",
            "mcp-server postgres://admin:pw@db/x",
            "mcp-server KEY=a/b",
            "mcp-server --key a/b",
            "mcp-server --apiKey=a/b",
            "mcp-server --accessKey a/b",
            "mcp-server --auth a/b",
            "mcp-server --pat a/b",
            "mcp-server --token",
            "mcp-server -H a/b",
            "mcp-server --header a/b",
            "mcp-server --headers=a/b",
            "mcp-server acme/sk-abcdefgh",
            "mcp-server --dir=acme/sk-abcdefgh",
            "npx acme/sk-abcdefgh",
            "npx sk-abcdefgh",
            "mcp-server 123456",
            "mcp-server /a%2Fb",
            "mcp-server /a\\x62",
            "mcp-server /a?b",
            "mcp-server ${TOKEN}",
            "mcp-server /ａ",
            "mcp-server ---",
            "-x server",
            "TOKEN=x server",
        ] {
            assert!(!accepts(line), "{line}");
        }
        assert!(!accepts("mcp-server "), "an empty argument");
        assert!(!plain_args("npx", &["-p"]), "a missing value");
        assert!(!plain_args("x", &["--a b"]));
        assert!(!plain_command("npx -y"));
    }
}
