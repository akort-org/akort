//! What an Antigravity login looks like on disk. The CLI reads only `antigravity-oauth-token`.

use std::path::Path;

use akort_daemon_kernel::login_files::{
    CandidateFolder, LoginConflict, LoginFile, LoginFiles, LoginLayout, SideFile, UncopyableTrace,
};
use akort_daemon_kernel::login_shape::{LoginShape, NestedShape};
use akort_proto::upstream_identity::UpstreamIdentity;
use akort_providers::provider::{AuthImport, IdentityExtractor};

use crate::identity::login_keys;

pub(crate) const APP_DATA: &str = "antigravity-acp";
pub(crate) const OAUTH_FILE: &str = "antigravity-oauth-token";
pub(crate) const ACP_FILE: &str = "acp_token.json";
const MAX_LOGIN_BYTES: usize = 1024 * 1024;
const T3_PROFILES: &[&str] = &[".t3", "userdata", "providers", "antigravity"];
const MAX_T3_PROFILES: usize = 64;

const GEMINI_ACP: CandidateFolder = CandidateFolder::Fixed(&[".gemini", APP_DATA]);
const GEMINI_CLI: CandidateFolder = CandidateFolder::Fixed(&[".gemini", "antigravity-cli"]);
const T3_ACP: CandidateFolder = t3_profile(&[APP_DATA]);
const T3_CLI: CandidateFolder = t3_profile(&["antigravity-cli"]);

const fn t3_profile(then: &'static [&'static str]) -> CandidateFolder {
    CandidateFolder::EachChild {
        parent: T3_PROFILES,
        max_children: MAX_T3_PROFILES,
        then,
    }
}

const fn trace(folder: CandidateFolder) -> UncopyableTrace {
    UncopyableTrace {
        folder,
        files: &[OAUTH_FILE, ACP_FILE, "auth.json", "credentials.json"],
        reason: "this computer cannot keep it apart from the login in its keyring",
    }
}

pub(crate) const TRACES: &[UncopyableTrace] = &[
    trace(GEMINI_ACP),
    trace(GEMINI_CLI),
    trace(CandidateFolder::Fixed(&[".gemini", "antigravity"])),
    trace(CandidateFolder::Fixed(&[".antigravity"])),
    trace(CandidateFolder::Fixed(&[".config", "antigravity"])),
    trace(T3_ACP),
    trace(T3_CLI),
];

pub(crate) static LAYOUT: LoginLayout = LoginLayout {
    folder: Some(APP_DATA),
    files: &[
        LoginFile {
            name: OAUTH_FILE,
            max_bytes: MAX_LOGIN_BYTES,
        },
        LoginFile {
            name: ACP_FILE,
            max_bytes: MAX_LOGIN_BYTES,
        },
    ],
};

pub(crate) static CANDIDATES: [CandidateFolder; 4] = [GEMINI_ACP, GEMINI_CLI, T3_ACP, T3_CLI];

const TOKEN_KEYS: &[&str] = &["access_token", "refresh_token"];
const NESTED: Option<NestedShape> = Some(NestedShape {
    key: "token",
    keys: TOKEN_KEYS,
    all: false,
});
const OAUTH_TOKENS: LoginShape = LoginShape {
    keys: &[],
    nested: NESTED,
    missing: "antigravity-oauth-token is not a JSON object with an access or refresh token under `token`",
};
const OAUTH_METHOD: LoginShape = LoginShape {
    keys: &["auth_method"],
    nested: None,
    missing: "antigravity-oauth-token names no `auth_method`, so the Antigravity CLI would refuse it",
};
const ACP_TOKENS: LoginShape = LoginShape {
    keys: TOKEN_KEYS,
    nested: NESTED,
    missing: "acp_token.json is not a JSON object with an access or refresh token",
};

/// Every refusal names the file, whatever is wrong with it.
fn check_shape(shape: &LoginShape, bytes: &[u8]) -> Result<(), &'static str> {
    shape.check(bytes).map_err(|_| shape.missing)
}

fn check_oauth(bytes: &[u8]) -> Result<(), &'static str> {
    check_shape(&OAUTH_TOKENS, bytes)?;
    check_shape(&OAUTH_METHOD, bytes)
}

/// Whether the CLI would find a login in this account home, instead of looking for one elsewhere.
#[cfg(unix)]
pub(crate) fn check_home(home: &Path) -> Result<(), String> {
    use std::io::Read as _;

    use akort_daemon_routing::routing::login_store::{FolderRule, open_dir_below};
    use zeroize::Zeroizing;

    let uid = rustix::process::geteuid().as_raw();
    let absent = || format!("{OAUTH_FILE} is missing");
    let unreadable = |error: std::io::Error| format!("{OAUTH_FILE} cannot be read: {error}");
    let file = open_dir_below(home, &[APP_DATA], uid, FolderRule::OwnedByUser)
        .map_err(|refused| refused.to_string())?
        .ok_or_else(absent)?
        .open_file(Path::new(OAUTH_FILE))
        .map_err(|refused| refused.to_string())?
        .ok_or_else(absent)?;
    // One spare byte shows a file that is too large, and the buffer never has to move.
    let mut bytes = Zeroizing::new(Vec::with_capacity(MAX_LOGIN_BYTES + 1));
    file.take(MAX_LOGIN_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(unreadable)?;
    if bytes.len() > MAX_LOGIN_BYTES {
        return Err(format!("{OAUTH_FILE} exceeds {MAX_LOGIN_BYTES} bytes"));
    }
    check_oauth(&bytes).map_err(str::to_owned)
}

#[cfg(not(unix))]
pub(crate) fn check_home(_home: &Path) -> Result<(), String> {
    Err("a login cannot be verified as private on this platform".into())
}

pub(crate) struct LoginAccount;

impl AuthImport for LoginAccount {
    fn layout(&self) -> &'static LoginLayout {
        &LAYOUT
    }

    fn candidates(&self) -> &'static [CandidateFolder] {
        &CANDIDATES
    }

    fn check(&self, files: &LoginFiles) -> Result<(), &'static str> {
        match (files.get(OAUTH_FILE), files.get(ACP_FILE)) {
            (Some(oauth), acp) => {
                check_oauth(oauth)?;
                acp.map_or(Ok(()), |bytes| check_shape(&ACP_TOKENS, bytes))
            }
            (None, Some(_)) => Err(
                "acp_token.json alone is not enough: the Antigravity CLI reads only antigravity-oauth-token",
            ),
            (None, None) => Err("antigravity-oauth-token is missing"),
        }
    }
}

impl IdentityExtractor for LoginAccount {
    fn side_files(&self) -> &'static [SideFile] {
        &[]
    }

    fn identify(
        &self,
        files: &LoginFiles,
        _side: Option<&[u8]>,
    ) -> Result<Vec<UpstreamIdentity>, LoginConflict> {
        login_keys(files)
    }
}
