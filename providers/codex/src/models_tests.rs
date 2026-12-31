use std::path::Path;
use std::sync::Arc;

use akort_daemon_containment::process::ProcfsHost;
use akort_daemon_kernel::test_support::TempDir;

use super::*;

const SECRET: &str = "sk-never-shown";

fn models(binary: &Path, deadline: Duration) -> CodexModels {
    let cli = CliLogin {
        harness_key: "codex",
        product: "Codex",
        args: &[],
        binary: binary.to_owned(),
        search_path: Some("/usr/bin:/bin".into()),
    };
    CodexModels { cli, deadline }
}

/// Written by a shell: a file open for writing here could leak into a concurrent fork and fail with `ETXTBSY`.
fn write_script(path: &Path, body: &str) {
    let written = std::process::Command::new("/bin/sh")
        .args(["-c", r#"printf '%s' "$2" >"$1" && chmod 700 "$1""#, "sh"])
        .arg(path)
        .arg(format!("#!/bin/sh\n{body}\n"))
        .status();
    assert!(written.unwrap().success());
}

async fn discover(models: &CodexModels) -> ModelListing {
    let request = DiscoveryRequest {
        host: Arc::new(ProcfsHost),
        accounts: Vec::new(),
    };
    models.discover(&request).await.unwrap()
}

async fn listed(body: &str) -> ModelListing {
    let dir = TempDir::new("codex-models");
    let binary = dir.0.join("codex");
    write_script(&binary, body);
    discover(&models(&binary, DEADLINE)).await
}

fn assert_table(listing: &ModelListing, reason: &str) {
    assert_eq!(listing.models, ModelListing::from_table(TABLE).models);
    let [problem] = listing.degraded.as_slice() else {
        panic!("{:?}", listing.degraded);
    };
    assert!(problem.contains(reason), "{problem}");
    assert!(!problem.contains(SECRET), "{problem}");
}

#[test]
fn every_preferred_model_is_in_the_table() {
    for key in PREFERRED {
        assert!(TABLE.iter().any(|(listed, _)| listed == key), "{key}");
    }
}

#[test]
fn the_scarce_model_is_listed_but_never_preferred() {
    assert!(TABLE.iter().any(|(key, _)| *key == "gpt-6.3-astra"));
    assert!(!PREFERRED.contains(&"gpt-6.3-astra"));
}

#[test]
fn a_newer_flagship_is_the_default_before_older_small_and_scarce_models() {
    let default_of = |offered: &[&'static str]| {
        let rank = |key: &&&str| akort_accounts::default_model_rank(PREFERRED, key);
        *offered.iter().min_by_key(rank).unwrap()
    };
    let future = ["gpt-6-luna", "gpt-6-sol", "gpt-6.3-astra", "gpt-6.4-sol"];
    assert_eq!(default_of(&future), "gpt-6.4-sol");
    assert_eq!(
        default_of(&["gpt-6-luna", "gpt-6.4-mini", "gpt-7"]),
        "gpt-7"
    );
}

#[tokio::test]
async fn every_page_is_read_and_hidden_rows_are_skipped() {
    let listing = listed(
        r#"expect() { read -r line; case "$line" in *"$1"*) ;; *) exit 1 ;; esac; }
[ "$*" = 'app-server -c cli_auth_credentials_store="file" -c mcp_oauth_credentials_store="file"' ] || exit 1
expect '"method":"initialize"'
echo '{"id":1,"result":{"userAgent":"codex/1"}}'
expect '"method":"initialized"'
expect '"method":"model/list"'
echo '{"method":"remoteControl/status/changed","params":{}}'
echo '{"id":2,"method":"currentTime/read","params":{}}'
echo '{"id":2,"result":{"data":[{"model":"gpt-6.2-sol","displayName":"Sol","supportedReasoningEfforts":[{"reasoningEffort":"xhigh","description":"x"},{"reasoningEffort":"low","description":"l"}]},{"model":"gpt-secret","displayName":"S","hidden":true}],"nextCursor":"page-2"}}'
expect '"cursor":"page-2"'
echo '{"id":3,"result":{"data":[{"model":"gpt-7","displayName":"GPT-7","hidden":false},{"model":"gpt-6.2-sol","displayName":"Again"}],"nextCursor":null}}'"#,
    )
    .await;
    let expected = [("gpt-6.2-sol", "GPT-6.2-Sol"), ("gpt-7", "GPT-7")];
    let mut expected = ModelListing::from_table(&expected);
    expected.models[0].efforts = vec!["xhigh".into(), "low".into()];
    assert_eq!(listing, expected, "the provider's own order is kept");
}

#[tokio::test]
async fn an_endless_list_falls_back_to_the_table() {
    let listing = listed(
        r#"read -r _; echo '{"id":1,"result":{}}'; read -r _
id=2
while read -r _; do
  printf '{"id":%s,"result":{"data":[{"model":"gpt-7"}],"nextCursor":"more"}}\n' $id
  id=$((id + 1))
done"#,
    )
    .await;
    assert_table(&listing, "too many pages");
}

#[tokio::test]
async fn garbage_and_refusals_fall_back_to_the_table_without_quoting_them() {
    let garbage = format!("read -r _; echo '{SECRET}'; echo '{{\"id\":'; echo '[1]'");
    assert_table(&listed(&garbage).await, "ended without an answer");
    let answer = |list: &str| {
        format!(
            r#"read -r _; echo '{{"id":1,"result":{{}}}}'; read -r _; read -r _; echo '{{"id":2,{list}}}'"#
        )
    };
    let refused = answer(&format!(r#""error":{{"message":"{SECRET}"}}"#));
    assert_table(&listed(&refused).await, "refused to list its models");
    let shapeless = answer(r#""result":{}"#);
    assert_table(&listed(&shapeless).await, "without a model list");
    let hidden = answer(r#""result":{"data":[{"model":"gpt-x","hidden":true}]}"#);
    assert_table(&listed(&hidden).await, "listed no models");
}

#[tokio::test]
async fn a_hanging_command_falls_back_to_the_table_and_leaves_no_home() {
    let dir = TempDir::new("codex-models-hang");
    let binary = dir.0.join("codex");
    write_script(
        &binary,
        r#"printf '%s' "$CODEX_HOME" >"${0%/*}/home"; exec sleep 600"#,
    );
    let listing = discover(&models(&binary, Duration::from_secs(2))).await;
    assert_table(&listing, "did not answer within 2s");
    let home = std::fs::read_to_string(dir.0.join("home")).unwrap();
    assert!(Path::new(&home).is_absolute() && !Path::new(&home).exists());
}

#[tokio::test]
async fn a_missing_command_is_named_in_the_degraded_listing() {
    let listing = discover(&models(Path::new("no-such-codex"), DEADLINE)).await;
    assert_table(&listing, "No executable \"no-such-codex\"");
    assert_table(&listing, "Install Codex");
}
