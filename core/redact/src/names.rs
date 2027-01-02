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

/// Types, literals and rights that code and prose write right after the colon of a secret's name.
const ORDINARY_WORDS: &str = "string str char varchar bytes byte int integer number float bool boolean object array list vec option optional any \
    unknown void null nil none undefined true false required nullable read write create update delete reset generate latest";

/// Whether `rest`, written right after the colon of `key`, starts with code, a number or the name of a right.
pub(crate) fn is_ordinary_value(key: &str, rest: &str) -> bool {
    let rest = rest.trim_start_matches(['&', '*']);
    let word_end = |is_word: fn(char) -> bool| rest.find(|c| !is_word(c)).unwrap_or(rest.len());
    let (word, after) = rest.split_at(word_end(|c| c.is_alphanumeric() || c == '_'));
    let ends_here = after.is_empty() || after.starts_with(char::is_whitespace);

    // A service of AWS, whose rights have names such as `secretsmanager:GetSecretValue`.
    key.eq_ignore_ascii_case("secretsmanager")
        || (ORDINARY_WORDS.split(' ').any(|known| word.eq_ignore_ascii_case(known))
            && !after.starts_with(['!', '@', '#', '$', '%', '^', '~', '+', '-', '/', '\\', ':']))
        // `"password:%s"`
        || ["%s", "%d", "%v", "%q"].iter().any(|mark| {
            rest.strip_prefix(mark).is_some_and(|after| after.is_empty() || after.starts_with('\\'))
        })
        // `tokens:1234`, and the last part of an id such as `thread:rotate-key:2`; no password is that short.
        || (ends_here
            && word.bytes().all(|b| b.is_ascii_digit())
            && (matches!(word.len(), 1 | 2)
                || (!word.is_empty() && key.to_ascii_lowercase().ends_with("tokens"))))
}

/// Whether `scheme` can stand before the credential in a header value.
pub(crate) fn is_auth_scheme(scheme: &str) -> bool {
    AUTH_SCHEMES
        .iter()
        .any(|known| scheme.eq_ignore_ascii_case(known))
}
