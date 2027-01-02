const SECRET_VARIABLE_PARTS: [&str; 6] =
    ["KEY", "TOKEN", "SECRET", "PASSWORD", "CREDENTIAL", "AUTH"];

const SENSITIVE_FIELD_PARTS: [&str; 12] = [
    "SECRET",
    "TOKEN",
    "PASSWORD",
    "PASSWD",
    "API_KEY",
    "API-KEY",
    "APIKEY",
    "ACCESS_KEY",
    "PRIVATE_KEY",
    "CREDENTIAL",
    "AUTH_KEY",
    "SESSION_ID",
];

const SENSITIVE_FIELD_ENDS: [&str; 6] = ["_KEY", "-KEY", "_PASS", "-PASS", "_AUTH", "-AUTH"];

const SENSITIVE_FIELDS: [&str; 7] = [
    "PASS",
    "PWD",
    "AUTHORIZATION",
    "PROXY-AUTHORIZATION",
    "COOKIE",
    "SET-COOKIE",
    "X-API-KEY",
];

const AUTH_SCHEMES: [&str; 6] = ["bearer", "basic", "digest", "token", "apikey", "api-key"];

/// Whether an environment variable of this name holds a secret.
pub fn is_secret_variable(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    SECRET_VARIABLE_PARTS
        .iter()
        .any(|part| upper.contains(part))
}

/// Whether a field, flag or assignment of this name in free text holds a secret.
pub fn is_sensitive_field(name: &str) -> bool {
    let upper = name.trim_start_matches('-').to_ascii_uppercase();
    SENSITIVE_FIELDS.contains(&upper.as_str())
        || SENSITIVE_FIELD_PARTS
            .iter()
            .any(|part| upper.contains(part))
        || SENSITIVE_FIELD_ENDS.iter().any(|end| upper.ends_with(end))
}

/// Whether `scheme` can stand before the credential in a header value.
pub(crate) fn is_auth_scheme(scheme: &str) -> bool {
    AUTH_SCHEMES
        .iter()
        .any(|known| scheme.eq_ignore_ascii_case(known))
}
