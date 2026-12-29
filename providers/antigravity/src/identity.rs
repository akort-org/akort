//! Which Google account an Antigravity login belongs to.

use std::borrow::Cow;

use akort_accounts::upstream_identity::{JwtClaims, LoginKeys, UpstreamIdentity, jwt_claims};
use akort_daemon_kernel::login_files::{LoginConflict, LoginFiles};
use serde::Deserialize;
use serde::de::IgnoredAny;

const PROVIDER: &str = "antigravity";

/// A value of another JSON type counts as missing instead of hiding every other field.
#[derive(Deserialize)]
#[serde(untagged)]
enum Lenient<T> {
    Value(T),
    Other(IgnoredAny),
}

impl<T> Default for Lenient<T> {
    fn default() -> Self {
        Self::Other(IgnoredAny)
    }
}

impl<T> Lenient<T> {
    fn get(&self) -> Option<&T> {
        match self {
            Self::Value(value) => Some(value),
            Self::Other(_) => None,
        }
    }
}

#[derive(Deserialize)]
struct Text<'a>(#[serde(borrow)] Cow<'a, str>);

type Field<'a> = Lenient<Text<'a>>;

fn text<'f>(field: &'f Field<'_>) -> Option<&'f str> {
    let trimmed = field.get()?.0.trim();
    (!trimmed.is_empty()).then_some(trimmed)
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Tokens<'a> {
    #[serde(borrow)]
    id_token_email: Field<'a>,
    #[serde(borrow)]
    id_token: Field<'a>,
    #[serde(borrow)]
    refresh_token: Field<'a>,
    #[serde(borrow)]
    access_token: Field<'a>,
}

/// The fields stand at the top level or under `token`.
#[derive(Default, Deserialize)]
#[serde(default)]
struct Login<'a> {
    #[serde(borrow)]
    token: Lenient<Tokens<'a>>,
    #[serde(borrow, flatten)]
    top: Tokens<'a>,
}

impl Login<'_> {
    fn tokens(&self) -> impl Iterator<Item = &Tokens<'_>> {
        [Some(&self.top), self.token.get()].into_iter().flatten()
    }

    fn claims(&self) -> JwtClaims {
        self.tokens()
            .find_map(|tokens| {
                text(&tokens.id_token)
                    .and_then(jwt_claims)
                    .filter(|claims| claims.email.is_some() || claims.sub.is_some())
            })
            .unwrap_or_default()
    }
}

/// Every key of the login, strongest first; a file that is no such JSON object only leaves fewer keys.
pub(crate) fn login_keys(files: &LoginFiles) -> Result<Vec<UpstreamIdentity>, LoginConflict> {
    let logins: Vec<Login<'_>> = files
        .iter()
        .filter_map(|(_, bytes)| serde_json::from_slice(bytes).ok())
        .collect();
    let (mut emails, mut subs) = (LoginKeys::new(PROVIDER), LoginKeys::new(PROVIDER));
    for login in &logins {
        let claims = login.claims();
        let email = login
            .tokens()
            .find_map(|tokens| text(&tokens.id_token_email));
        emails.add("email", email.or(claims.email.as_deref()));
        subs.add("sub", claims.sub.as_deref());
    }
    let mut keys = emails.into_vec();
    if keys.len() > 1 {
        return Err(LoginConflict("the login files name two email addresses"));
    }
    let subs = subs.into_vec();
    if subs.len() > 1 {
        return Err(LoginConflict("the login files name two Google accounts"));
    }
    keys.extend(subs);
    let mut secrets = LoginKeys::new(PROVIDER);
    let tokens = || logins.iter().flat_map(Login::tokens);
    tokens().for_each(|tokens| secrets.add("token", text(&tokens.refresh_token)));
    tokens().for_each(|tokens| secrets.add("token", text(&tokens.access_token)));
    keys.extend(secrets.into_vec());
    Ok(keys)
}

#[cfg(test)]
#[path = "identity_tests.rs"]
mod tests;
