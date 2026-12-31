use std::collections::BTreeMap;
use std::ffi::OsString;
use std::net::SocketAddr;
use std::path::PathBuf;

use akort_daemon_containment::containment::ContainmentPolicy;
use akort_daemon_harness::adapters::claude::McpBridge;
use akort_daemon_kernel::state::{AccountEndpoint, SecretRef};
use akort_daemon_mesh::coord_tunnel::{CoordConfig, WakePrivacy};
use akort_providers::probe::models_uri;
use akort_providers::provider::ProviderSettings;
use base64::Engine;

#[cfg(feature = "dev-insecure-plaintext")]
pub(super) const USAGE: &str = "usage: akortd --state-dir <dir> [--listen 127.0.0.1:50051] [--listen-tls 0.0.0.0:50443] [--seed-atlas] \
[--environment-id <id>] [--environment-name <name>] [--allow-uncontained-local-workers] \
[--workspace <id>=<dir>]... [--mcp-bridge <cmd> [--mcp-bridge-arg <arg>]...] \
[--adapter-bin <adapter>=<path>]... \
[--route-endpoint <account_key>=<https-url>[;secret=env:NAME|file:/abs]]... \
[--forge-token github=env:NAME|file:/abs]... \
[--cgroup-delegated <dir>] [--egress-trusted <ip:port>]... \
[--coord-url https://<relay>] [--coord-operator-pub <b64url>] [--coord-generic-wake] [--coord-ca <pem>] \
[--mesh-lanes [--mesh-work-root <dir>]] [--update-check-interval-secs <secs>] [--update-preflight [--preflight-update-id <id>]] \
[--tray [--desktop-bin <path>] [--desktop-managed]] [--allow-insecure-plaintext-remote]\n\
The local API is always served over owner-only IPC (<state-dir>/akortd.sock, or \\\\.\\pipe\\akortd-<SID> on Windows); --listen adds TCP.\n\
--route-endpoint overrides the address of an account that already exists; it creates none.";

#[cfg(not(feature = "dev-insecure-plaintext"))]
pub(super) const USAGE: &str = "usage: akortd --state-dir <dir> [--listen 127.0.0.1:50051] [--listen-tls 0.0.0.0:50443] [--seed-atlas] \
[--environment-id <id>] [--environment-name <name>] [--allow-uncontained-local-workers] \
[--workspace <id>=<dir>]... [--mcp-bridge <cmd> [--mcp-bridge-arg <arg>]...] \
[--adapter-bin <adapter>=<path>]... \
[--route-endpoint <account_key>=<https-url>[;secret=env:NAME|file:/abs]]... \
[--forge-token github=env:NAME|file:/abs]... \
[--cgroup-delegated <dir>] [--egress-trusted <ip:port>]... \
[--coord-url https://<relay>] [--coord-operator-pub <b64url>] [--coord-generic-wake] [--coord-ca <pem>] \
[--mesh-lanes [--mesh-work-root <dir>]] [--update-check-interval-secs <secs>] [--update-preflight [--preflight-update-id <id>]] \
[--tray [--desktop-bin <path>] [--desktop-managed]]\n\
The local API is always served over owner-only IPC (<state-dir>/akortd.sock, or \\\\.\\pipe\\akortd-<SID> on Windows); --listen adds TCP.\n\
--route-endpoint overrides the address of an account that already exists; it creates none.";

/// Path-list (`:`-separated on unix) of `<id>=<dir>` entries, merged with `--workspace`.
pub(super) const WORKSPACES_ENV: &str = "AKORT_WORKSPACES";
/// Command Claude sessions run as their stdio MCP server; overridden by `--mcp-bridge`.
pub(super) const MCP_BRIDGE_ENV: &str = "AKORT_MCP_BRIDGE";
/// Mode 2 relay URL; `--coord-url` overrides it.
pub(super) const COORD_URL_ENV: &str = "AKORT_COORD_URL";

pub(super) struct Args {
    pub(super) listen: Option<SocketAddr>,
    pub(super) listen_tls: Option<SocketAddr>,
    pub(super) state_dir: PathBuf,
    pub(super) seed_atlas: bool,
    pub(super) environment_id: Option<String>,
    pub(super) environment_name: Option<String>,
    pub(super) allow_uncontained_local_workers: bool,
    pub(super) workspaces: Vec<(String, PathBuf)>,
    pub(super) mcp_bridge: Option<McpBridge>,
    pub(super) shim_binary: Option<PathBuf>,
    pub(super) adapter_bins: Vec<(String, PathBuf)>,
    /// The daemon's own `PATH`, where a provider's CLI is looked up.
    pub(super) search_path: Option<OsString>,
    /// Where the login scan looks; `main` fills it in.
    pub(super) user_home: Option<PathBuf>,
    pub(super) route_endpoints: BTreeMap<String, AccountEndpoint>,
    pub(super) forge_tokens: BTreeMap<String, SecretRef>,
    pub(super) cgroup_delegated: Option<PathBuf>,
    pub(super) egress_trusted: Vec<SocketAddr>,
    /// Contained git and lanes (origin dispatch and peer); needs exclusive cgroup v2 delegation.
    pub(super) mesh_lanes: bool,
    pub(super) mesh_work_root: Option<PathBuf>,
    pub(super) coord: Coord,
    /// Run only the write-free candidate preflight of `--state-dir` and exit.
    pub(super) update_preflight: bool,
    /// The supervisor's update this preflight belongs to; fenced against its live update lock.
    pub(super) preflight_update_id: Option<String>,
    /// Seconds between background update checks; zero disables them.
    pub(super) update_check_interval_secs: u64,
    /// Show the tray icon.
    pub(super) tray: bool,
    /// The desktop the icon opens.
    pub(super) desktop_bin: Option<PathBuf>,
    /// A desktop started this akortd, so closing the last window may end it.
    pub(super) desktop_managed: bool,
    #[cfg(feature = "dev-insecure-plaintext")]
    pub(super) allow_insecure_plaintext_remote: bool,
}

const DEFAULT_UPDATE_CHECK_INTERVAL_SECS: u64 = 21_600;

/// Parses a secret source (`env:NAME` or `file:/abs`); errors never echo the value.
fn parse_secret_ref(spec: &str, flag: &str) -> Result<SecretRef, String> {
    match spec.split_once(':') {
        Some(("env", name)) if is_env_name(name) => Ok(SecretRef::Env(name.to_owned())),
        Some(("file", path)) if akort_proto::is_valid_secret_path(path) => {
            Ok(SecretRef::File(path.to_owned()))
        }
        _ => Err(format!(
            "{flag}: the secret must be env:NAME or file:/abs/path (value not shown)"
        )),
    }
}

fn is_env_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes
        .next()
        .is_some_and(|byte| byte.is_ascii_alphabetic() || byte == b'_')
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

/// Parses one `--forge-token`; errors never echo the value, which may be a pasted token.
pub(super) fn forge_token_entry(raw: &str) -> Result<(String, SecretRef), String> {
    let (forge, spec) = raw.split_once('=').ok_or_else(|| {
        "--forge-token: expected github=env:NAME|file:/abs (value not shown)".to_owned()
    })?;
    if forge != "github" {
        return Err(
            "--forge-token supports only `github=env:NAME|file:/abs` (value not shown)".into(),
        );
    }
    Ok((forge.to_owned(), parse_secret_ref(spec, "--forge-token")?))
}

/// Parses one `--route-endpoint`; errors never echo the value, which may carry a pasted credential.
pub(super) fn route_endpoint_entry(raw: &str) -> Result<(String, AccountEndpoint), String> {
    let bad = |why: &str| format!("--route-endpoint: {why} (value not shown)");
    let (account, rest) = raw
        .split_once('=')
        .ok_or_else(|| bad("expected <account_key>=<https-url>[;secret=env:NAME|file:/abs]"))?;
    // The check every added account passes, so a flag can name any of them.
    akort_daemon_routing::routing::accounts::single_component("account_id", account)
        .map_err(|_| bad("the account key must be an account id, without / or \\"))?;
    let (url, secret) = match rest.split_once(';') {
        Some((url, secret)) => (url, Some(secret)),
        None => (rest, None),
    };
    if models_uri(url).is_none() {
        return Err(bad(
            "the url must be an https URL, or http on a loopback host, without credentials, query or fragment",
        ));
    }
    let secret = secret
        .map(|secret| match secret.strip_prefix("secret=") {
            Some(source) => parse_secret_ref(source, "--route-endpoint"),
            None => Err(bad("the only option is ;secret=env:NAME|file:/abs")),
        })
        .transpose()?;
    Ok((
        account.to_owned(),
        AccountEndpoint {
            url: url.to_owned(),
            secret,
        },
    ))
}

fn add_route_endpoint(
    routes: &mut BTreeMap<String, AccountEndpoint>,
    raw: &str,
) -> Result<(), String> {
    let (account, endpoint) = route_endpoint_entry(raw)?;
    match routes.insert(account.clone(), endpoint) {
        Some(_) => {
            let shown = akort_daemon_routing::routing::accounts::endpoint::shown_flag_id(&account);
            Err(format!("--route-endpoint: {shown} is given twice"))
        }
        None => Ok(()),
    }
}

/// Resolves a relative `--state-dir` once against the cwd, lexically, so symlinks and Win32-trimmed names stay visible to the verifier.
fn absolute_state_dir(raw: &str) -> Result<PathBuf, String> {
    if raw.trim().is_empty() {
        return Err(format!("--state-dir must name a directory\n{USAGE}"));
    }
    #[cfg(windows)]
    validate_windows_state_dir_arg(raw)?;
    let state_dir = PathBuf::from(raw);
    if state_dir.is_absolute() {
        return Ok(state_dir);
    }
    let cwd = std::env::current_dir()
        .map_err(|error| format!("--state-dir {}: {error}", state_dir.display()))?;
    Ok(cwd.join(state_dir))
}

/// Refuses every `--state-dir` spelling Win32 could resolve against hidden state (drive cwd, current root, device namespace).
#[cfg(any(windows, test))]
pub(super) fn validate_windows_state_dir_arg(raw: &str) -> Result<(), String> {
    let refuse = |why: &str| Err(format!("--state-dir {raw:?}: {why}\n{USAGE}"));
    if raw.trim().is_empty() {
        return refuse("must name a directory");
    }
    let is_sep = |byte: u8| byte == b'\\' || byte == b'/';
    let bytes = raw.as_bytes();
    if raw.starts_with(r"\??\") || (bytes.len() >= 2 && is_sep(bytes[0]) && is_sep(bytes[1])) {
        return refuse("extended-length, device and UNC paths are not supported");
    }
    if is_sep(bytes[0]) {
        return refuse("a root-relative path depends on the current drive; give a drive letter");
    }
    let rest = if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        if bytes.len() == 2 || !is_sep(bytes[2]) {
            return refuse("a drive-relative path depends on that drive's cwd; use C:\\dir");
        }
        &raw[3..]
    } else {
        raw
    };
    for component in rest.split(['\\', '/']).filter(|c| !c.is_empty()) {
        if let Some(why) = windows_component_refusal(component) {
            return Err(format!(
                "--state-dir {raw:?}: component {component:?} {why}\n{USAGE}"
            ));
        }
    }
    Ok(())
}

/// The CLI copy of `ipc::validate_windows_state_dir_component`'s rules, which still re-checks at open.
#[cfg(any(windows, test))]
fn windows_component_refusal(component: &str) -> Option<&'static str> {
    if component == "." || component == ".." {
        return Some("must be a named directory");
    }
    if component.ends_with([' ', '.']) {
        return Some("must not end with a space or dot, which Win32 trims");
    }
    if component
        .chars()
        .any(|c| c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*'))
    {
        return Some("must not contain control characters or any of <>:\"|?*");
    }
    let stem = component
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    let device = matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|port| {
            let mut chars = port.chars();
            chars
                .next()
                .is_some_and(|c| c.is_ascii_digit() || matches!(c, '¹' | '²' | '³'))
                && chars.next().is_none()
        });
    device.then_some("names a reserved DOS device")
}

/// What the providers are built from; one missing its required settings refuses launches and says why.
pub(super) fn provider_settings(args: &Args) -> ProviderSettings {
    ProviderSettings {
        state_dir: Some(args.state_dir.clone()),
        mcp_bridge: args.mcp_bridge.clone(),
        bridge_path: args.mcp_bridge.as_ref().and_then(|bridge| {
            let path = PathBuf::from(&bridge.command);
            (path.components().count() > 1)
                .then(|| std::path::absolute(path).ok())
                .flatten()
        }),
        shim_binary: args.shim_binary.clone(),
        containment: ContainmentPolicy::new()
            .with_allow_uncontained_local_workers(args.allow_uncontained_local_workers),
        egress_proxy: true,
        binaries: args.adapter_bins.iter().cloned().collect(),
        user_home: args.user_home.clone(),
        search_path: args.search_path.clone(),
    }
}

fn workspace_entry(raw: &str, source: &str) -> Result<(String, PathBuf), String> {
    match raw.split_once('=') {
        Some((id, dir)) if !id.trim().is_empty() && !dir.is_empty() => {
            Ok((id.to_owned(), PathBuf::from(dir)))
        }
        _ => Err(format!("{source}: expected <id>=<dir>, got {raw:?}")),
    }
}

/// Mode 2 settings; without `url` Mode 2 is off and nothing leaves the host.
#[derive(Debug, Default)]
pub(super) struct Coord {
    url: Option<String>,
    operator_pub: Option<[u8; 32]>,
    generic_wake: bool,
    ca: Option<PathBuf>,
}

impl Coord {
    pub(super) fn config(&self) -> Result<CoordConfig, String> {
        let tls = match &self.url {
            Some(_) => Some(coord_tls(self.ca.as_deref())?),
            None => None,
        };
        Ok(CoordConfig {
            enabled: self.url.is_some(),
            coordination_url: self.url.clone().unwrap_or_default(),
            operator_pub: self.operator_pub,
            wake_privacy: match self.generic_wake {
                true => WakePrivacy::Generic,
                false => WakePrivacy::Typed,
            },
            tls,
        })
    }
}

/// Web PKI roots by default; `--coord-ca` replaces them for a relay behind a private CA.
fn coord_tls(ca: Option<&std::path::Path>) -> Result<std::sync::Arc<rustls::ClientConfig>, String> {
    use rustls::pki_types::CertificateDer;
    use rustls::pki_types::pem::PemObject;
    let mut roots = rustls::RootCertStore::empty();
    match ca {
        None => roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned()),
        Some(path) => {
            for cert in CertificateDer::pem_file_iter(path)
                .map_err(|e| format!("--coord-ca {}: {e}", path.display()))?
            {
                let cert = cert.map_err(|e| format!("--coord-ca {}: {e}", path.display()))?;
                roots
                    .add(cert)
                    .map_err(|e| format!("--coord-ca {}: {e}", path.display()))?;
            }
            if roots.is_empty() {
                return Err(format!("--coord-ca {}: no certificates", path.display()));
            }
        }
    }
    let config = rustls::ClientConfig::builder_with_provider(akort_mesh::tls::crypto_provider())
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("coordination TLS: {e}"))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(std::sync::Arc::new(config))
}

pub(super) fn parse(
    mut argv: impl Iterator<Item = String>,
    env: impl Fn(&str) -> Option<OsString>,
) -> Result<Args, String> {
    let mut listen: Option<SocketAddr> = None;
    let mut listen_tls: Option<SocketAddr> = None;
    let mut state_dir = None;
    let mut seed_atlas = false;
    let mut environment_id = None;
    let mut environment_name = None;
    let mut allow_uncontained_local_workers = false;
    let mut workspaces = Vec::new();
    let mut bridge_command = env(MCP_BRIDGE_ENV)
        .map(|raw| {
            raw.into_string()
                .map_err(|raw| format!("{MCP_BRIDGE_ENV}: {raw:?} is not UTF-8"))
        })
        .transpose()?
        .filter(|command| !command.is_empty());
    #[cfg(unix)]
    let shim_binary = env(akort_shim::ENV_SHIM_BIN).map(PathBuf::from);
    #[cfg(not(unix))]
    let shim_binary = None;
    let mut bridge_args = Vec::new();
    let mut adapter_bins = Vec::new();
    let mut route_endpoints = BTreeMap::new();
    let mut forge_tokens = BTreeMap::new();
    let mut cgroup_delegated = None;
    let mut egress_trusted = Vec::new();
    for entry in env(WORKSPACES_ENV).iter().flat_map(std::env::split_paths) {
        let raw = entry
            .to_str()
            .ok_or_else(|| format!("{WORKSPACES_ENV}: entry {entry:?} is not UTF-8"))?;
        if !raw.is_empty() {
            workspaces.push(workspace_entry(raw, WORKSPACES_ENV)?);
        }
    }
    let mut mesh_lanes = false;
    let mut mesh_work_root = None;
    let mut update_preflight = false;
    let mut preflight_update_id = None;
    let mut update_check_interval_secs = DEFAULT_UPDATE_CHECK_INTERVAL_SECS;
    let mut tray = false;
    let mut desktop_bin = None;
    let mut desktop_managed = false;
    let mut coord = Coord {
        url: env(COORD_URL_ENV)
            .map(|raw| {
                raw.into_string()
                    .map_err(|raw| format!("{COORD_URL_ENV}: {raw:?} is not UTF-8"))
            })
            .transpose()?
            .filter(|url| !url.trim().is_empty()),
        ..Coord::default()
    };
    #[cfg(feature = "dev-insecure-plaintext")]
    let mut allow_insecure_plaintext_remote = false;
    while let Some(arg) = argv.next() {
        let mut value = |name: &str| argv.next().ok_or_else(|| format!("{name} needs a value"));
        match arg.as_str() {
            "--listen" => {
                listen = Some(
                    value("--listen")?
                        .parse()
                        .map_err(|e| format!("--listen: {e}"))?,
                );
            }
            "--listen-tls" => {
                listen_tls = Some(
                    value("--listen-tls")?
                        .parse()
                        .map_err(|e| format!("--listen-tls: {e}"))?,
                );
            }
            "--state-dir" => state_dir = Some(value("--state-dir")?),
            "--update-preflight" => update_preflight = true,
            akort_daemon_updater::updater::activate::PREFLIGHT_UPDATE_ID_ARG => {
                let id = value(akort_daemon_updater::updater::activate::PREFLIGHT_UPDATE_ID_ARG)?;
                if id.trim().is_empty() {
                    return Err("--preflight-update-id needs a non-empty update id".to_owned());
                }
                preflight_update_id = Some(id);
            }
            "--update-check-interval-secs" => {
                update_check_interval_secs = value("--update-check-interval-secs")?
                    .parse()
                    .map_err(|e| format!("--update-check-interval-secs: {e}"))?;
            }
            "--tray" => tray = true,
            "--desktop-bin" => {
                let path = PathBuf::from(value("--desktop-bin")?);
                if !path.is_absolute() {
                    return Err("--desktop-bin needs an absolute path".to_owned());
                }
                desktop_bin = Some(path);
            }
            "--desktop-managed" => desktop_managed = true,
            "--seed-atlas" => seed_atlas = true,
            "--mesh-lanes" => mesh_lanes = true,
            "--mesh-work-root" => mesh_work_root = Some(PathBuf::from(value("--mesh-work-root")?)),
            "--allow-uncontained-local-workers" => allow_uncontained_local_workers = true,
            #[cfg(feature = "dev-insecure-plaintext")]
            "--allow-insecure-plaintext-remote" => allow_insecure_plaintext_remote = true,
            #[cfg(not(feature = "dev-insecure-plaintext"))]
            "--allow-insecure-plaintext-remote" => {
                return Err(
                    "--allow-insecure-plaintext-remote is disabled in release builds (requires feature dev-insecure-plaintext)"
                        .to_owned(),
                );
            }
            "--environment-id" => environment_id = Some(value("--environment-id")?),
            "--environment-name" => environment_name = Some(value("--environment-name")?),
            "--workspace" => {
                workspaces.push(workspace_entry(&value("--workspace")?, "--workspace")?)
            }
            "--mcp-bridge" => bridge_command = Some(value("--mcp-bridge")?),
            "--mcp-bridge-arg" => bridge_args.push(value("--mcp-bridge-arg")?),
            "--adapter-bin" => {
                adapter_bins.push(workspace_entry(&value("--adapter-bin")?, "--adapter-bin")?)
            }
            "--route-endpoint" => {
                add_route_endpoint(&mut route_endpoints, &value("--route-endpoint")?)?;
            }
            other if other.starts_with("--route-endpoint") => {
                let raw = other.strip_prefix("--route-endpoint=").ok_or(
                    "--route-endpoint: expected a space or = after the flag (value not shown)",
                )?;
                add_route_endpoint(&mut route_endpoints, raw)?;
            }
            "--forge-token" => {
                let (forge, secret) = forge_token_entry(&value("--forge-token")?)?;
                if forge_tokens.insert(forge.clone(), secret).is_some() {
                    return Err(format!("--forge-token: duplicate entry for {forge}"));
                }
            }
            other if other.starts_with("--forge-token=") => {
                let raw = &other["--forge-token=".len()..];
                let (forge, secret) = forge_token_entry(raw)?;
                if forge_tokens.insert(forge.clone(), secret).is_some() {
                    return Err(format!("--forge-token: duplicate entry for {forge}"));
                }
            }
            "--cgroup-delegated" => {
                let dir = PathBuf::from(value("--cgroup-delegated")?);
                if !dir.is_absolute() {
                    return Err("--cgroup-delegated needs an absolute directory".to_owned());
                }
                cgroup_delegated = Some(dir);
            }
            "--egress-trusted" => {
                let addr: SocketAddr = value("--egress-trusted")?
                    .parse()
                    .ok()
                    .filter(|addr: &SocketAddr| {
                        addr.port() != 0 && !addr.ip().to_canonical().is_unspecified()
                    })
                    .ok_or("--egress-trusted needs a specific ip:port")?;
                egress_trusted.push(addr);
            }
            "--coord-url" => coord.url = Some(value("--coord-url")?),
            "--coord-operator-pub" => {
                let raw = value("--coord-operator-pub")?;
                let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
                    .decode(raw.trim_end_matches('='))
                    .map_err(|e| format!("--coord-operator-pub: {e}"))?;
                coord.operator_pub = Some(bytes.try_into().map_err(|_| {
                    "--coord-operator-pub: expected a 32-byte Ed25519 key".to_owned()
                })?);
            }
            "--coord-generic-wake" => coord.generic_wake = true,
            "--coord-ca" => coord.ca = Some(PathBuf::from(value("--coord-ca")?)),
            "-h" | "--help" => return Err(USAGE.to_owned()),
            other => return Err(format!("unknown argument {other:?}\n{USAGE}")),
        }
    }
    if let Some(url) = &coord.url {
        akort_daemon_mesh::coord_tunnel::tunnel_url(url)
            .map_err(|e| format!("--coord-url: {e}"))?;
    } else if coord.operator_pub.is_some() || coord.generic_wake || coord.ca.is_some() {
        return Err(
            "--coord-operator-pub, --coord-generic-wake and --coord-ca need --coord-url".into(),
        );
    }
    if preflight_update_id.is_some() && !update_preflight {
        return Err("--preflight-update-id needs --update-preflight".to_owned());
    }
    if !tray && (desktop_bin.is_some() || desktop_managed) {
        return Err("--desktop-bin and --desktop-managed need --tray".to_owned());
    }
    let mcp_bridge = match (bridge_command, bridge_args.is_empty()) {
        (Some(command), _) => Some(McpBridge {
            command,
            args: bridge_args,
        }),
        (None, true) => None,
        (None, false) => return Err("--mcp-bridge-arg needs --mcp-bridge".to_owned()),
    };
    Ok(Args {
        listen,
        listen_tls,
        state_dir: absolute_state_dir(
            &state_dir.ok_or_else(|| format!("--state-dir is required\n{USAGE}"))?,
        )?,
        seed_atlas,
        environment_id,
        environment_name,
        allow_uncontained_local_workers,
        workspaces,
        mcp_bridge,
        shim_binary,
        adapter_bins,
        search_path: env("PATH"),
        user_home: None,
        route_endpoints,
        forge_tokens,
        cgroup_delegated,
        egress_trusted,
        mesh_lanes,
        mesh_work_root,
        coord,
        update_preflight,
        preflight_update_id,
        update_check_interval_secs,
        tray,
        desktop_bin,
        desktop_managed,
        #[cfg(feature = "dev-insecure-plaintext")]
        allow_insecure_plaintext_remote,
    })
}

/// The providers' view of the user's home; an empty or relative one would be taken below the daemon's working folder.
pub(super) fn absolute_user_home(home: Option<PathBuf>) -> Option<PathBuf> {
    let home = home?;
    if home.is_absolute() {
        return Some(home);
    }
    tracing::warn!(
        code = "user_home_ignored",
        empty = home.as_os_str().is_empty(),
        "HOME is not an absolute path; providers run as if it were not set"
    );
    None
}
