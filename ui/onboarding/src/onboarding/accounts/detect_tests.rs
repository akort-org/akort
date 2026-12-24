use std::path::Path;

use akort_proto::upstream_identity::IdentityStrength;

use super::*;
use akort_ui_session::test_support::TestDir;

const CLAUDE: &str = ".claude/.credentials.json";
const CODEX: &str = ".codex/auth.json";
const UUID: &str = "0f7d6a52-93d1-4c7b-8e55-1b2c3d4e5f60";

fn put(home: &Path, file: &str, body: impl AsRef<[u8]>) {
    let path = home.join(file);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, body).unwrap();
}

fn logins(home: &Path) -> Vec<Provider> {
    let found = detect_logins(Some(home));
    found.logins.iter().map(|login| login.provider).collect()
}

fn keys(home: &Path) -> Vec<String> {
    let found = detect_logins(Some(home));
    let keys = found.logins.iter().flat_map(|login| &login.identities);
    keys.map(|identity| identity.key.clone()).collect()
}

#[test]
fn only_usable_claude_and_codex_logins_become_rows() {
    let dir = TestDir::new();
    let home = dir.path();
    assert_eq!(detect_logins(None), Detection::default());
    std::fs::create_dir_all(home.join(".claude")).unwrap();
    std::fs::create_dir_all(home.join(".codex")).unwrap();
    assert_eq!(detect_logins(Some(home)), Detection::default());

    for bad in [
        r#"{}"#,
        r#"{"hello":"world"}"#,
        r#"{"claudeAiOauth":{}}"#,
        r#"{"claudeAiOauth":{"accessToken":"   "}}"#,
        r#"{"claudeAiOauth":{"accessToken":"a"}} trailing"#,
    ] {
        put(home, CLAUDE, bad);
        assert!(logins(home).is_empty(), "{bad}");
    }
    for bad in [
        r#"{}"#,
        r#"{"tokens":{"access_token":"   "}}"#,
        r#"{"tokens":{"id_token":"only-id"}}"#,
        r#"{"tokens":{"id_token":"id-1","access_token":"at-1"}}"#,
        r#"{"tokens":{"id_token":"i","access_token":"a","refresh_token":"r","access_token":""}}"#,
    ] {
        put(home, CODEX, bad);
        assert!(logins(home).is_empty(), "{bad}");
    }

    put(home, CLAUDE, r#"{"claudeAiOauth":{"accessToken":"a"}}"#);
    put(
        home,
        CODEX,
        r#"{"tokens":{"id_token":"i","access_token":"a","refresh_token":"r"}}"#,
    );
    let found = detect_logins(Some(home));
    assert_eq!(logins(home), [Provider::Claude, Provider::Codex]);
    assert_eq!(
        found.logins[0].folder,
        home.join(".claude").to_string_lossy()
    );
    assert!(found.not_copyable.is_empty());
}

#[test]
fn a_claude_login_is_named_by_the_account_file_next_to_its_folder() {
    let dir = TestDir::new();
    let home = dir.path();
    put(home, CLAUDE, r#"{"claudeAiOauth":{"refreshToken":"r"}}"#);
    let found = detect_logins(Some(home));
    let strength = |found: &Detection| found.logins[0].identities[0].strength;
    assert_eq!(strength(&found), IdentityStrength::Token);

    // Its project history makes this file larger than any login file may be.
    let history = "x".repeat(MAX_AUTH_FILE_BYTES as usize + 1);
    put(
        home,
        ".claude.json",
        format!(r#"{{"history":"{history}","oauthAccount":{{"accountUuid":"{UUID}"}}}}"#),
    );
    assert_eq!(
        strength(&detect_logins(Some(home))),
        IdentityStrength::Account
    );
    let expected = format!("claude-acct:{UUID}");
    assert_eq!(keys(home).first(), Some(&expected));

    // A login that names its own account does not need the file.
    put(home, ".claude.json", "not json");
    put(
        home,
        CLAUDE,
        format!(r#"{{"claudeAiOauth":{{"refreshToken":"r","accountUuid":"{UUID}"}}}}"#),
    );
    assert_eq!(keys(home).first(), Some(&expected));
}

#[test]
fn a_found_login_never_carries_a_secret() {
    let dir = TestDir::new();
    let home = dir.path();
    put(
        home,
        CLAUDE,
        r#"{"claudeAiOauth":{"accessToken":"secret-a","refreshToken":"secret-r"}}"#,
    );
    put(home, CODEX, r#"{"OPENAI_API_KEY":"secret-k"}"#);
    let shown = format!("{:?}", detect_logins(Some(home)));
    assert!(shown.contains("Codex"));
    assert!(!shown.contains("secret"));
}

#[cfg(unix)]
#[test]
fn linked_and_oversized_login_files_are_refused() {
    use std::os::unix::fs::symlink;
    let dir = TestDir::new();
    let home = dir.path();
    let login = r#"{"claudeAiOauth":{"accessToken":"a"}}"#;
    put(home, "elsewhere/.credentials.json", login);
    symlink(home.join("elsewhere"), home.join(".claude")).unwrap();
    assert!(logins(home).is_empty(), "a linked folder");
    std::fs::remove_file(home.join(".claude")).unwrap();

    std::fs::create_dir(home.join(".claude")).unwrap();
    symlink(home.join("elsewhere/.credentials.json"), home.join(CLAUDE)).unwrap();
    assert!(logins(home).is_empty(), "a linked file");
    std::fs::remove_file(home.join(CLAUDE)).unwrap();

    let padding = " ".repeat(MAX_AUTH_FILE_BYTES as usize);
    put(home, CLAUDE, format!("{login}{padding}"));
    assert!(logins(home).is_empty(), "an oversized file");
    put(home, CLAUDE, login);
    assert_eq!(logins(home), [Provider::Claude]);
}

#[test]
fn open_code_and_antigravity_are_only_mentioned() {
    let dir = TestDir::new();
    let home = dir.path();
    let mentioned = || detect_logins(Some(home)).not_copyable;
    put(home, ".config/opencode/auth.json", "{}");
    assert!(mentioned().is_empty());
    put(home, ".config/opencode/auth.json", r#"{"key":"ok"}"#);
    assert_eq!(mentioned(), [Provider::OpenCode]);
    put(
        home,
        ".gemini/antigravity-cli/acp_token.json",
        r#"{"refresh_token":"r"}"#,
    );
    assert_eq!(mentioned(), [Provider::OpenCode, Provider::Antigravity]);
    assert!(logins(home).is_empty());
}

#[test]
fn antigravity_is_found_in_a_t3_profile_but_not_through_a_link() {
    let dir = TestDir::new();
    let home = dir.path();
    let profiles = ".t3/userdata/providers/antigravity";
    let found = || !detect_logins(Some(home)).not_copyable.is_empty();
    std::fs::create_dir_all(home.join(profiles).join("1empty/antigravity-acp")).unwrap();
    let active = format!("{profiles}/2active/antigravity-acp");
    for (file, body) in [
        ("acp_token.json", "{}"),
        ("acp_token.json", r#"{"refresh_token":"   "}"#),
        ("antigravity-oauth-token", r#"{"token":{}}"#),
        (
            "antigravity-oauth-token",
            r#"{"token":{"access_token":"  "}}"#,
        ),
    ] {
        put(home, &format!("{active}/{file}"), body);
        assert!(!found(), "{file} {body}");
        std::fs::remove_file(home.join(&active).join(file)).unwrap();
    }
    for (file, body) in [
        (
            "antigravity-oauth-token",
            r#"{"token":{"access_token":"a"}}"#,
        ),
        ("acp_token.json", r#"{"refresh_token":"r"}"#),
    ] {
        put(home, &format!("{active}/{file}"), body);
        assert!(found(), "{file}");
        std::fs::remove_file(home.join(&active).join(file)).unwrap();
    }
    #[cfg(unix)]
    {
        put(
            home,
            "outside/antigravity-acp/acp_token.json",
            r#"{"refresh_token":"r"}"#,
        );
        let link = home.join(profiles).join("3linked");
        std::os::unix::fs::symlink(home.join("outside"), link).unwrap();
        assert!(!found());
    }
}
