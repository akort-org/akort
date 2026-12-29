// SPDX-License-Identifier: AGPL-3.0-only
//! The known package, script and container runners and their own flags.

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Flag {
    Switch,
    /// Followed by a value under the general rule.
    Value,
    /// Followed by a package, script or module name.
    Name,
    /// Followed by the module that is the runner's operand.
    Operand,
}
use Flag::{Name, Operand, Switch, Value};

pub(super) struct Runner {
    /// Empty when the operand comes without a subcommand.
    pub(super) subcommands: &'static [&'static [&'static str]],
    pub(super) subcommand_optional: bool,
    pub(super) flags: &'static [(&'static str, Flag)],
    pub(super) takes_operand: bool,
}

const NPX_FLAGS: &[(&str, Flag)] = &[
    ("-y", Switch),
    ("--yes", Switch),
    ("-q", Switch),
    ("--quiet", Switch),
    ("-s", Switch),
    ("--silent", Switch),
    ("--bun", Switch),
    ("--no-install", Switch),
    ("--prefer-offline", Switch),
    ("-p", Name),
    ("--package", Name),
    ("-C", Value),
    ("--prefix", Value),
    ("--dir", Value),
    ("--cwd", Value),
];
const UV_FLAGS: &[(&str, Flag)] = &[
    ("-q", Switch),
    ("--quiet", Switch),
    ("--no-cache", Switch),
    ("--isolated", Switch),
    ("--refresh", Switch),
    ("--offline", Switch),
    ("--frozen", Switch),
    ("--no-project", Switch),
    ("--from", Name),
    ("--with", Name),
    ("--spec", Name),
    ("--directory", Value),
    ("--project", Value),
    ("--python", Value),
];
const DENO_FLAGS: &[(&str, Flag)] = &[
    ("-A", Switch),
    ("--allow-all", Switch),
    ("--allow-net", Switch),
    ("--allow-read", Switch),
    ("--allow-write", Switch),
    ("--allow-env", Switch),
    ("--allow-run", Switch),
    ("--allow-sys", Switch),
    ("-q", Switch),
    ("--quiet", Switch),
    ("--no-prompt", Switch),
    ("--no-lock", Switch),
];
const NODE_FLAGS: &[(&str, Flag)] = &[
    ("--no-warnings", Switch),
    ("--no-deprecation", Switch),
    ("--enable-source-maps", Switch),
    ("--experimental-strip-types", Switch),
    ("--experimental-vm-modules", Switch),
    ("-r", Name),
    ("--require", Name),
    ("--import", Name),
    ("--loader", Name),
];
const PYTHON_FLAGS: &[(&str, Flag)] = &[
    ("-u", Switch),
    ("-I", Switch),
    ("-s", Switch),
    ("-E", Switch),
    ("-B", Switch),
    ("-O", Switch),
    ("-m", Operand),
];
const DOCKER_FLAGS: &[(&str, Flag)] = &[
    ("-i", Switch),
    ("-t", Switch),
    ("-it", Switch),
    ("-ti", Switch),
    ("-d", Switch),
    ("--interactive", Switch),
    ("--tty", Switch),
    ("--detach", Switch),
    ("--rm", Switch),
    ("--init", Switch),
    ("--read-only", Switch),
    ("-v", Value),
    ("--volume", Value),
    ("--network", Value),
    ("--net", Value),
    ("--pull", Value),
    ("-w", Value),
    ("--workdir", Value),
    ("--entrypoint", Value),
    ("-u", Value),
    ("--user", Value),
];
const CARGO_FLAGS: &[(&str, Flag)] = &[
    ("-q", Switch),
    ("--quiet", Switch),
    ("-r", Switch),
    ("--release", Switch),
    ("--locked", Switch),
    ("--offline", Switch),
    ("-p", Name),
    ("--package", Name),
    ("--bin", Name),
    ("--example", Name),
    ("--manifest-path", Value),
];

pub(super) fn runner(command: &str) -> Option<Runner> {
    let file = command.rsplit('/').next().unwrap_or(command);
    let name = file
        .strip_suffix(".exe")
        .or_else(|| file.strip_suffix(".cmd"))
        .unwrap_or(file);
    let (subcommands, flags): (&'static [&'static [&'static str]], _) = match name {
        "npx" | "bunx" | "pnpx" => (&[], NPX_FLAGS),
        "npm" => (&[&["exec"], &["x"], &["run"]], NPX_FLAGS),
        "pnpm" | "yarn" => (&[&["exec"], &["dlx"], &["run"]], NPX_FLAGS),
        "bun" => (&[&["x"], &["run"]], NPX_FLAGS),
        "uvx" => (&[], UV_FLAGS),
        "uv" => (&[&["run"], &["tool", "run"]], UV_FLAGS),
        "pipx" => (&[&["run"]], UV_FLAGS),
        "deno" => (&[&["run"]], DENO_FLAGS),
        "node" => (&[], NODE_FLAGS),
        "python" | "python3" => (&[], PYTHON_FLAGS),
        "docker" | "podman" => (&[&["run"], &["exec"], &["container", "run"]], DOCKER_FLAGS),
        "cargo" => (&[&["run"]], CARGO_FLAGS),
        "go" => (&[&["run"]], &[]),
        _ => return None,
    };
    Some(Runner {
        subcommands,
        subcommand_optional: name == "bun",
        flags,
        takes_operand: name != "cargo",
    })
}
