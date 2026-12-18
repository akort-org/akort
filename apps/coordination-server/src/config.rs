use std::fmt;

use crate::wire::PrivacyMode;

pub const DEFAULT_BIND: &str = "0.0.0.0:8080";
pub const DEFAULT_RENDEZVOUS_MAX: usize = 4_000;
pub const APNS_PRODUCTION_URL: &str = "https://api.push.apple.com";
pub const APNS_SANDBOX_URL: &str = "https://api.sandbox.push.apple.com";
pub const FCM_DEFAULT_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
pub const FCM_DEFAULT_BASE_URL: &str = "https://fcm.googleapis.com";
const REDACTED: &str = "<redacted>";
const MISSING: &str = "<missing>";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PushSinkKind {
    Memory,
    Apns,
    Fcm,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum ApnsPushType {
    #[default]
    Alert,
    Background,
}

impl ApnsPushType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Alert => "alert",
            Self::Background => "background",
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct ApnsConfig {
    pub key_id: String,
    pub team_id: String,
    pub topic: String,
    pub private_key_pem: String,
    pub base_url: String,
    pub push_type: ApnsPushType,
}

impl fmt::Debug for ApnsConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ApnsConfig")
            .field("key_id", &self.key_id)
            .field("team_id", &self.team_id)
            .field("topic", &self.topic)
            .field("private_key_pem", &REDACTED)
            .field("base_url", &self.base_url)
            .field("push_type", &self.push_type)
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct FcmConfig {
    pub project_id: String,
    pub client_email: String,
    pub private_key_pem: String,
    pub token_url: String,
    pub base_url: String,
}

impl fmt::Debug for FcmConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FcmConfig")
            .field("project_id", &self.project_id)
            .field("client_email", &self.client_email)
            .field("private_key_pem", &REDACTED)
            .field("token_url", &self.token_url)
            .field("base_url", &self.base_url)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub bind: String,
    /// `None` disables every admin route (404).
    pub admin_token: Option<String>,
    pub portal_origins: Vec<String>,
    pub trust_proxy: bool,
    pub push_sink: PushSinkKind,
    pub rendezvous_max: usize,
    pub wake_policy: PrivacyMode,
    pub apns: Option<ApnsConfig>,
    pub fcm: Option<FcmConfig>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            bind: DEFAULT_BIND.to_owned(),
            admin_token: None,
            portal_origins: Vec::new(),
            trust_proxy: false,
            push_sink: PushSinkKind::Memory,
            rendezvous_max: DEFAULT_RENDEZVOUS_MAX,
            wake_policy: PrivacyMode::Typed,
            apns: None,
            fcm: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigError {
    pub var: &'static str,
    pub value: String,
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid {}: {:?}", self.var, self.value)
    }
}

impl std::error::Error for ConfigError {}

impl Config {
    pub fn from_env() -> Result<Self, ConfigError> {
        Self::from_lookup(|name| std::env::var(name).ok())
    }

    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<Self, ConfigError> {
        let get = |name: &str| {
            lookup(name)
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
        };
        let invalid = |var: &'static str, value: String| ConfigError { var, value };
        let mut config = Self::default();
        if let Some(bind) = get("COORD_BIND") {
            config.bind = bind;
        }
        config.admin_token = get("COORD_ADMIN_TOKEN");
        if let Some(origins) = get("COORD_PORTAL_ORIGINS") {
            config.portal_origins = origins
                .split(',')
                .map(|o| o.trim().trim_end_matches('/').to_owned())
                .filter(|o| !o.is_empty())
                .collect();
            if let Some(bad) = config
                .portal_origins
                .iter()
                .find(|o| !(o.starts_with("https://") || o.starts_with("http://")))
            {
                return Err(invalid("COORD_PORTAL_ORIGINS", bad.clone()));
            }
        }
        if let Some(v) = get("COORD_TRUST_PROXY") {
            config.trust_proxy = match v.as_str() {
                "1" | "true" => true,
                "0" | "false" => false,
                _ => return Err(invalid("COORD_TRUST_PROXY", v)),
            };
        }
        if let Some(v) = get("COORD_PUSH_SINK") {
            config.push_sink = match v.as_str() {
                "memory" => PushSinkKind::Memory,
                "apns" => PushSinkKind::Apns,
                "fcm" => PushSinkKind::Fcm,
                _ => return Err(invalid("COORD_PUSH_SINK", v)),
            };
        }
        if let Some(v) = get("COORD_RENDEZVOUS_MAX") {
            config.rendezvous_max = v
                .parse()
                .ok()
                .filter(|n| *n > 0)
                .ok_or_else(|| invalid("COORD_RENDEZVOUS_MAX", v))?;
        }
        if let Some(v) = get("COORD_WAKE_POLICY") {
            config.wake_policy = match v.as_str() {
                "typed" => PrivacyMode::Typed,
                "generic" => PrivacyMode::Generic,
                _ => return Err(invalid("COORD_WAKE_POLICY", v)),
            };
        }
        config.apns = apns_from(&get)?;
        config.fcm = fcm_from(&get)?;
        Ok(config)
    }
}

const APNS_VARS: [&str; 8] = [
    "COORD_APNS_KEY_ID",
    "COORD_APNS_TEAM_ID",
    "COORD_APNS_TOPIC",
    "COORD_APNS_PRIVATE_KEY_PEM",
    "COORD_APNS_PRIVATE_KEY_PATH",
    "COORD_APNS_SANDBOX",
    "COORD_APNS_BASE_URL",
    "COORD_APNS_PUSH_TYPE",
];

const FCM_VARS: [&str; 8] = [
    "COORD_FCM_PROJECT_ID",
    "COORD_FCM_CLIENT_EMAIL",
    "COORD_FCM_PRIVATE_KEY_PEM",
    "COORD_FCM_PRIVATE_KEY_PATH",
    "COORD_FCM_SERVICE_ACCOUNT_JSON",
    "COORD_FCM_SERVICE_ACCOUNT_PATH",
    "COORD_FCM_TOKEN_URL",
    "COORD_FCM_BASE_URL",
];

fn missing(var: &'static str) -> ConfigError {
    ConfigError {
        var,
        value: MISSING.to_owned(),
    }
}

fn require(var: &'static str, value: Option<String>) -> Result<String, ConfigError> {
    value.ok_or_else(|| missing(var))
}

/// Env-supplied PEM often arrives with literal `\n` escapes instead of newlines.
fn unescape_pem(value: &str) -> String {
    value.replace("\\n", "\n")
}

/// Never echoes file contents into the error: they may be key material.
fn read_secret_file(var: &'static str, path: String) -> Result<String, ConfigError> {
    match std::fs::read_to_string(&path) {
        Ok(contents) => Ok(contents),
        Err(_) => Err(ConfigError { var, value: path }),
    }
}

fn private_key(
    get: &impl Fn(&str) -> Option<String>,
    pem_var: &'static str,
    path_var: &'static str,
) -> Result<Option<String>, ConfigError> {
    if let Some(pem) = get(pem_var) {
        return Ok(Some(unescape_pem(&pem)));
    }
    get(path_var)
        .map(|path| read_secret_file(path_var, path))
        .transpose()
}

fn base_url(var: &'static str, value: String) -> Result<String, ConfigError> {
    if value.starts_with("https://") || value.starts_with("http://") {
        Ok(value.trim_end_matches('/').to_owned())
    } else {
        Err(ConfigError { var, value })
    }
}

fn apns_from(get: &impl Fn(&str) -> Option<String>) -> Result<Option<ApnsConfig>, ConfigError> {
    if APNS_VARS.iter().all(|var| get(var).is_none()) {
        return Ok(None);
    }
    let sandbox = match get("COORD_APNS_SANDBOX").as_deref() {
        None | Some("0" | "false") => false,
        Some("1" | "true") => true,
        Some(other) => return Err(invalid_value("COORD_APNS_SANDBOX", other)),
    };
    let push_type = match get("COORD_APNS_PUSH_TYPE").as_deref() {
        None | Some("alert") => ApnsPushType::Alert,
        Some("background") => ApnsPushType::Background,
        Some(other) => return Err(invalid_value("COORD_APNS_PUSH_TYPE", other)),
    };
    let base = match get("COORD_APNS_BASE_URL") {
        Some(url) => base_url("COORD_APNS_BASE_URL", url)?,
        None if sandbox => APNS_SANDBOX_URL.to_owned(),
        None => APNS_PRODUCTION_URL.to_owned(),
    };
    let private_key_pem = private_key(
        get,
        "COORD_APNS_PRIVATE_KEY_PEM",
        "COORD_APNS_PRIVATE_KEY_PATH",
    )?;
    Ok(Some(ApnsConfig {
        key_id: require("COORD_APNS_KEY_ID", get("COORD_APNS_KEY_ID"))?,
        team_id: require("COORD_APNS_TEAM_ID", get("COORD_APNS_TEAM_ID"))?,
        topic: require("COORD_APNS_TOPIC", get("COORD_APNS_TOPIC"))?,
        private_key_pem: require("COORD_APNS_PRIVATE_KEY_PEM", private_key_pem)?,
        base_url: base,
        push_type,
    }))
}

fn invalid_value(var: &'static str, value: &str) -> ConfigError {
    ConfigError {
        var,
        value: value.to_owned(),
    }
}

/// The subset of a Google service-account key file the FCM sink uses.
#[derive(Default, serde::Deserialize)]
struct ServiceAccount {
    project_id: Option<String>,
    client_email: Option<String>,
    private_key: Option<String>,
    token_uri: Option<String>,
}

fn service_account(get: &impl Fn(&str) -> Option<String>) -> Result<ServiceAccount, ConfigError> {
    let (var, json) = if let Some(json) = get("COORD_FCM_SERVICE_ACCOUNT_JSON") {
        ("COORD_FCM_SERVICE_ACCOUNT_JSON", json)
    } else if let Some(path) = get("COORD_FCM_SERVICE_ACCOUNT_PATH") {
        let var = "COORD_FCM_SERVICE_ACCOUNT_PATH";
        (var, read_secret_file(var, path)?)
    } else {
        return Ok(ServiceAccount::default());
    };
    serde_json::from_str(&json).map_err(|_| ConfigError {
        var,
        value: REDACTED.to_owned(),
    })
}

fn fcm_from(get: &impl Fn(&str) -> Option<String>) -> Result<Option<FcmConfig>, ConfigError> {
    if FCM_VARS.iter().all(|var| get(var).is_none()) {
        return Ok(None);
    }
    let account = service_account(get)?;
    let non_empty = |v: Option<String>| v.map(|v| v.trim().to_owned()).filter(|v| !v.is_empty());
    let private_key_pem = private_key(
        get,
        "COORD_FCM_PRIVATE_KEY_PEM",
        "COORD_FCM_PRIVATE_KEY_PATH",
    )?
    .or_else(|| non_empty(account.private_key).map(|pem| unescape_pem(&pem)));
    let token_url = match get("COORD_FCM_TOKEN_URL") {
        Some(url) => base_url("COORD_FCM_TOKEN_URL", url)?,
        None => match non_empty(account.token_uri) {
            Some(url) => base_url("COORD_FCM_SERVICE_ACCOUNT_JSON", url)?,
            None => FCM_DEFAULT_TOKEN_URL.to_owned(),
        },
    };
    let base = match get("COORD_FCM_BASE_URL") {
        Some(url) => base_url("COORD_FCM_BASE_URL", url)?,
        None => FCM_DEFAULT_BASE_URL.to_owned(),
    };
    Ok(Some(FcmConfig {
        project_id: require(
            "COORD_FCM_PROJECT_ID",
            get("COORD_FCM_PROJECT_ID").or_else(|| non_empty(account.project_id)),
        )?,
        client_email: require(
            "COORD_FCM_CLIENT_EMAIL",
            get("COORD_FCM_CLIENT_EMAIL").or_else(|| non_empty(account.client_email)),
        )?,
        private_key_pem: require("COORD_FCM_PRIVATE_KEY_PEM", private_key_pem)?,
        token_url,
        base_url: base,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn parse(pairs: &[(&str, &str)]) -> Result<Config, ConfigError> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        Config::from_lookup(|k| map.get(k).cloned())
    }

    /// The README's worst-case memory budget fits the 512Mi limit only at this default.
    #[test]
    fn default_rendezvous_max_fits_the_memory_budget() {
        assert_eq!(DEFAULT_RENDEZVOUS_MAX, 4_000);
        assert_eq!(parse(&[]).expect("defaults").rendezvous_max, 4_000);
    }

    #[test]
    fn defaults_when_unset() {
        assert_eq!(parse(&[]).unwrap(), Config::default());
    }

    #[test]
    fn parses_every_variable() {
        let config = parse(&[
            ("COORD_BIND", "127.0.0.1:9000"),
            ("COORD_ADMIN_TOKEN", "secret"),
            (
                "COORD_PORTAL_ORIGINS",
                "https://a.example, https://b.example/",
            ),
            ("COORD_TRUST_PROXY", "1"),
            ("COORD_PUSH_SINK", "fcm"),
            ("COORD_RENDEZVOUS_MAX", "5"),
            ("COORD_WAKE_POLICY", "generic"),
        ])
        .unwrap();
        assert_eq!(config.bind, "127.0.0.1:9000");
        assert_eq!(config.admin_token.as_deref(), Some("secret"));
        assert_eq!(
            config.portal_origins,
            vec!["https://a.example", "https://b.example"]
        );
        assert!(config.trust_proxy);
        assert_eq!(config.push_sink, PushSinkKind::Fcm);
        assert_eq!(config.rendezvous_max, 5);
        assert_eq!(config.wake_policy, PrivacyMode::Generic);
    }

    #[test]
    fn rejects_bad_values() {
        assert_eq!(
            parse(&[("COORD_PUSH_SINK", "smtp")]).unwrap_err().var,
            "COORD_PUSH_SINK"
        );
        assert!(parse(&[("COORD_RENDEZVOUS_MAX", "0")]).is_err());
        assert!(parse(&[("COORD_WAKE_POLICY", "loud")]).is_err());
        assert!(parse(&[("COORD_PORTAL_ORIGINS", "*")]).is_err());
    }

    /// Built at runtime so no private-key armor appears in source.
    fn pem_text() -> String {
        let block = pem::Pem::new("PRIVATE KEY", b"MATERIAL".to_vec());
        pem::encode_config(
            &block,
            pem::EncodeConfig::new().set_line_ending(pem::LineEnding::LF),
        )
    }

    fn escaped_pem() -> &'static str {
        String::leak(pem_text().trim_end().replace('\n', "\\n"))
    }

    fn pem_static() -> &'static str {
        String::leak(pem_text())
    }

    fn apns_vars() -> Vec<(&'static str, &'static str)> {
        vec![
            ("COORD_APNS_KEY_ID", "KEY123"),
            ("COORD_APNS_TEAM_ID", "TEAM456"),
            ("COORD_APNS_TOPIC", "dev.akort.app"),
            ("COORD_APNS_PRIVATE_KEY_PEM", escaped_pem()),
        ]
    }

    fn fcm_vars() -> Vec<(&'static str, &'static str)> {
        vec![
            ("COORD_FCM_PROJECT_ID", "akort-test"),
            (
                "COORD_FCM_CLIENT_EMAIL",
                "push@akort-test.iam.gserviceaccount.com",
            ),
            ("COORD_FCM_PRIVATE_KEY_PEM", pem_static()),
        ]
    }

    fn with(
        mut base: Vec<(&'static str, &'static str)>,
        extra: &[(&'static str, &'static str)],
    ) -> Vec<(&'static str, &'static str)> {
        base.extend_from_slice(extra);
        base
    }

    #[test]
    fn push_providers_are_unconfigured_without_their_variables() {
        let config = parse(&[("COORD_PUSH_SINK", "apns")]).unwrap();
        assert_eq!(config.apns, None);
        assert_eq!(config.fcm, None);
    }

    #[test]
    fn parses_apns_with_production_default_and_unescaped_pem() {
        let apns = parse(&apns_vars()).unwrap().apns.expect("apns configured");
        assert_eq!(apns.key_id, "KEY123");
        assert_eq!(apns.team_id, "TEAM456");
        assert_eq!(apns.topic, "dev.akort.app");
        assert_eq!(apns.private_key_pem, pem_text().trim_end());
        assert_eq!(apns.base_url, APNS_PRODUCTION_URL);
        assert_eq!(apns.push_type, ApnsPushType::Alert);
    }

    #[test]
    fn apns_sandbox_toggle_push_type_and_base_url_override() {
        for (sandbox, url) in [
            ("1", APNS_SANDBOX_URL),
            ("true", APNS_SANDBOX_URL),
            ("0", APNS_PRODUCTION_URL),
            ("false", APNS_PRODUCTION_URL),
        ] {
            let apns = parse(&with(apns_vars(), &[("COORD_APNS_SANDBOX", sandbox)]))
                .unwrap()
                .apns
                .unwrap();
            assert_eq!(apns.base_url, url, "sandbox={sandbox}");
        }
        let apns = parse(&with(
            apns_vars(),
            &[
                ("COORD_APNS_SANDBOX", "1"),
                ("COORD_APNS_BASE_URL", "http://127.0.0.1:9/"),
                ("COORD_APNS_PUSH_TYPE", "background"),
            ],
        ))
        .unwrap()
        .apns
        .unwrap();
        assert_eq!(apns.base_url, "http://127.0.0.1:9");
        assert_eq!(apns.push_type, ApnsPushType::Background);
        assert_eq!(apns.push_type.as_str(), "background");
        assert_eq!(ApnsPushType::Alert.as_str(), "alert");
    }

    #[test]
    fn apns_private_key_can_come_from_a_file() {
        let path = std::env::temp_dir().join(format!("coord-apns-{}.p8", std::process::id()));
        std::fs::write(&path, pem_text()).unwrap();
        let mut vars = apns_vars();
        vars.retain(|(k, _)| *k != "COORD_APNS_PRIVATE_KEY_PEM");
        let path_str = path.to_str().unwrap().to_owned();
        let map: HashMap<String, String> = vars
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .chain([("COORD_APNS_PRIVATE_KEY_PATH".to_owned(), path_str)])
            .collect();
        let config = Config::from_lookup(|k| map.get(k).cloned());
        std::fs::remove_file(&path).unwrap();
        assert_eq!(config.unwrap().apns.unwrap().private_key_pem, pem_text());
    }

    #[test]
    fn partial_or_invalid_apns_config_is_rejected() {
        for drop in [
            "COORD_APNS_KEY_ID",
            "COORD_APNS_TEAM_ID",
            "COORD_APNS_TOPIC",
            "COORD_APNS_PRIVATE_KEY_PEM",
        ] {
            let vars: Vec<_> = apns_vars()
                .into_iter()
                .filter(|(k, _)| *k != drop)
                .collect();
            let err = parse(&vars).unwrap_err();
            assert_eq!(err.var, drop);
            assert_eq!(err.value, MISSING);
        }
        assert_eq!(
            parse(&[("COORD_APNS_SANDBOX", "1")]).unwrap_err().var,
            "COORD_APNS_KEY_ID"
        );
        for (var, value) in [
            ("COORD_APNS_BASE_URL", "ftp://apple"),
            ("COORD_APNS_SANDBOX", "maybe"),
            ("COORD_APNS_PUSH_TYPE", "voip"),
        ] {
            assert_eq!(
                parse(&with(apns_vars(), &[(var, value)])).unwrap_err().var,
                var
            );
        }
        assert_eq!(
            parse(&with(
                apns_vars(),
                &[("COORD_APNS_PRIVATE_KEY_PATH", "/nonexistent/key.p8")]
            ))
            .map(|c| c.apns.is_some()),
            Ok(true),
            "an inline PEM wins over the path"
        );
    }

    #[test]
    fn parses_fcm_from_variables_with_defaults() {
        let fcm = parse(&fcm_vars()).unwrap().fcm.expect("fcm configured");
        assert_eq!(fcm.project_id, "akort-test");
        assert_eq!(fcm.client_email, "push@akort-test.iam.gserviceaccount.com");
        assert_eq!(fcm.private_key_pem, pem_text().trim_end());
        assert_eq!(fcm.token_url, FCM_DEFAULT_TOKEN_URL);
        assert_eq!(fcm.base_url, FCM_DEFAULT_BASE_URL);

        let fcm = parse(&with(
            fcm_vars(),
            &[
                ("COORD_FCM_TOKEN_URL", "http://127.0.0.1:1/token"),
                ("COORD_FCM_BASE_URL", "http://127.0.0.1:2/"),
            ],
        ))
        .unwrap()
        .fcm
        .unwrap();
        assert_eq!(fcm.token_url, "http://127.0.0.1:1/token");
        assert_eq!(fcm.base_url, "http://127.0.0.1:2");
    }

    #[test]
    fn parses_fcm_from_a_service_account_json() {
        let json = serde_json::json!({
            "type": "service_account",
            "project_id": "sa-project",
            "client_email": "sa@sa-project.iam.gserviceaccount.com",
            "private_key": pem_text(),
            "token_uri": "http://127.0.0.1:3/token",
        })
        .to_string();
        let fcm = parse(&[("COORD_FCM_SERVICE_ACCOUNT_JSON", json.as_str())])
            .unwrap()
            .fcm
            .unwrap();
        assert_eq!(fcm.project_id, "sa-project");
        assert_eq!(fcm.client_email, "sa@sa-project.iam.gserviceaccount.com");
        assert_eq!(fcm.private_key_pem, pem_text().trim_end());
        assert_eq!(fcm.token_url, "http://127.0.0.1:3/token");

        let overridden = parse(&[
            ("COORD_FCM_SERVICE_ACCOUNT_JSON", json.as_str()),
            ("COORD_FCM_PROJECT_ID", "explicit"),
            ("COORD_FCM_TOKEN_URL", "https://oauth.example/token"),
        ])
        .unwrap()
        .fcm
        .unwrap();
        assert_eq!(overridden.project_id, "explicit");
        assert_eq!(overridden.token_url, "https://oauth.example/token");
    }

    #[test]
    fn partial_or_invalid_fcm_config_is_rejected_without_echoing_secrets() {
        for drop in [
            "COORD_FCM_PROJECT_ID",
            "COORD_FCM_CLIENT_EMAIL",
            "COORD_FCM_PRIVATE_KEY_PEM",
        ] {
            let vars: Vec<_> = fcm_vars().into_iter().filter(|(k, _)| *k != drop).collect();
            assert_eq!(parse(&vars).unwrap_err().var, drop);
        }
        let bad_json = format!("{{\"private_key\": \"{}\"", "MATERIAL");
        let err = parse(&[("COORD_FCM_SERVICE_ACCOUNT_JSON", bad_json.as_str())]).unwrap_err();
        assert_eq!(err.var, "COORD_FCM_SERVICE_ACCOUNT_JSON");
        assert!(!err.to_string().contains("MATERIAL"));
        assert_eq!(
            parse(&with(
                fcm_vars(),
                &[("COORD_FCM_BASE_URL", "fcm.googleapis.com")]
            ))
            .unwrap_err()
            .var,
            "COORD_FCM_BASE_URL"
        );
    }

    #[test]
    fn debug_output_redacts_private_keys() {
        let config = parse(&with(apns_vars(), &fcm_vars())).unwrap();
        for rendered in [
            format!("{config:?}"),
            format!("{:?}", config.apns.as_ref().unwrap()),
            format!("{:#?}", config.fcm.as_ref().unwrap()),
        ] {
            assert!(!rendered.contains("TUFURVJJQUw"), "{rendered}");
            assert!(!rendered.contains("-----"), "{rendered}");
            assert!(rendered.contains(REDACTED), "{rendered}");
        }
    }
}
