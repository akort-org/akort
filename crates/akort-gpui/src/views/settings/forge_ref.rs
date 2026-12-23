//! Where the GitHub credential lives, as a reference; the secret itself never enters the app.

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForgeCredentialSourceView {
    Env(String),
    File(String),
    Vault,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForgeCredentialStatusView {
    NotProvisioned,
    Provisioned {
        forge: String,
        source: ForgeCredentialSourceView,
    },
    VaultUnavailable,
    VaultError(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForgeCredentialDisplay {
    pub badge: &'static str,
    pub provenance: String,
    pub cli_hint: String,
    pub is_provisioned: bool,
}

fn is_valid_forge_env_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with(|c: char| c.is_ascii_digit())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

fn is_valid_forge_secret_path(path: &str) -> bool {
    path.starts_with('/') && !path.chars().any(char::is_control)
}

pub fn parse_forge_credential_ref(raw: &str) -> Result<ForgeCredentialSourceView, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(
            "Forge credential reference must be env:NAME or file:/absolute/path".to_owned(),
        );
    }
    if let Some(name) = trimmed.strip_prefix("env:") {
        if is_valid_forge_env_name(name) {
            return Ok(ForgeCredentialSourceView::Env(name.to_owned()));
        }
        return Err("Environment reference must use an identifier like env:GH_TOKEN".to_owned());
    }
    if let Some(path) = trimmed.strip_prefix("file:") {
        if is_valid_forge_secret_path(path) {
            return Ok(ForgeCredentialSourceView::File(path.to_owned()));
        }
        return Err(
            "File reference must use an absolute path like file:/run/secrets/gh".to_owned(),
        );
    }
    Err(
        "Forge credential reference must be env:NAME or file:/absolute/path (never a raw token)"
            .to_owned(),
    )
}

pub fn redact_forge_display(status: &ForgeCredentialStatusView) -> ForgeCredentialDisplay {
    match status {
        ForgeCredentialStatusView::NotProvisioned => ForgeCredentialDisplay {
            badge: "Not provisioned",
            provenance: "No forge credential reference configured".to_owned(),
            cli_hint: "Configure env:GH_TOKEN or file:/absolute/path for GitHub PR sync."
                .to_owned(),
            is_provisioned: false,
        },
        ForgeCredentialStatusView::Provisioned { forge, source } => {
            let provenance = match source {
                ForgeCredentialSourceView::Env(name) => format!("env:{name}"),
                ForgeCredentialSourceView::File(path) => format!("file:{path}"),
                ForgeCredentialSourceView::Vault => "Vault".to_owned(),
            };
            ForgeCredentialDisplay {
                badge: "Provisioned",
                provenance,
                cli_hint: format!(
                    "{forge} PR sync uses this reference; the secret value is never displayed."
                ),
                is_provisioned: true,
            }
        }
        ForgeCredentialStatusView::VaultUnavailable => ForgeCredentialDisplay {
            badge: "Vault unavailable",
            provenance: "Host credential vault is unavailable".to_owned(),
            cli_hint: "Start or unlock the host credential vault before provisioning forge sync."
                .to_owned(),
            is_provisioned: false,
        },
        ForgeCredentialStatusView::VaultError(_) => ForgeCredentialDisplay {
            badge: "Vault error",
            provenance: "Credential vault read failed".to_owned(),
            cli_hint: "Forge credential unavailable; reconfigure the source reference or retry."
                .to_owned(),
            is_provisioned: false,
        },
    }
}

pub const FORGE_VAULT_MANAGED_BADGE: &str = "Managed by akortd vault";

fn shell_quote_arg(arg: &str) -> String {
    let is_safe = !arg.is_empty()
        && arg.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'/' | b'_' | b'.' | b'-' | b':' | b'=' | b'+' | b'@' | b','
                )
        });
    if is_safe {
        arg.to_owned()
    } else {
        format!("'{}'", arg.replace('\'', "'\\''"))
    }
}

pub fn format_forge_cli_command(source: &ForgeCredentialSourceView) -> Option<String> {
    match source {
        ForgeCredentialSourceView::Env(name) if is_valid_forge_env_name(name) => Some(format!(
            "akortd --forge-token {}",
            shell_quote_arg(&format!("github=env:{name}"))
        )),
        ForgeCredentialSourceView::File(path) if is_valid_forge_secret_path(path) => Some(format!(
            "akortd --forge-token {}",
            shell_quote_arg(&format!("github=file:{path}"))
        )),
        ForgeCredentialSourceView::Vault => None,
        _ => None,
    }
}

pub fn forge_ref_helper_error(raw: &str) -> Option<String> {
    parse_forge_credential_ref(raw).err()
}

pub fn forge_ref_cli_command(raw: &str) -> Result<String, String> {
    let source = parse_forge_credential_ref(raw)?;
    format_forge_cli_command(&source).ok_or_else(|| {
        "Forge credential reference must be env:NAME or file:/absolute/path (never a raw token)"
            .to_owned()
    })
}
