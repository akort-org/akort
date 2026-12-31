use std::path::Path;
use std::sync::Arc;

use akort_daemon_containment::process::ProcfsHost;
use akort_daemon_kernel::test_support::TempDir;

use super::*;

const SECRET: &str = "sk-never-shown";

fn models(binary: &Path, deadline: Duration) -> ClaudeModels {
    let cli = CliLogin {
        harness_key: "claude",
        product: "Claude Code",
        args: &[],
        binary: binary.to_owned(),
        search_path: Some("/usr/bin:/bin".into()),
    };
    ClaudeModels {
        cli,
        deadline,
        os: "linux",
    }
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

async fn discover(models: &ClaudeModels) -> ModelListing {
    let request = DiscoveryRequest {
        host: Arc::new(ProcfsHost),
        accounts: Vec::new(),
    };
    models.discover(&request).await.unwrap()
}

async fn listed(body: &str) -> ModelListing {
    let dir = TempDir::new("claude-models");
    let binary = dir.0.join("claude");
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

fn default_of<'a>(offered: &[&'a str]) -> &'a str {
    let rank = |key: &&&str| akort_accounts::default_model_rank(PREFERRED, key);
    offered.iter().min_by_key(rank).unwrap()
}

#[test]
fn the_newest_opus_is_the_default_and_never_fable() {
    let live = [
        "claude-fable-5-2",
        "claude-haiku-5-5",
        "claude-opus-5-6",
        "claude-sonnet-5-6",
    ];
    assert_eq!(default_of(&live), "claude-opus-5-6");
    let future = ["claude-fable-5-2", "claude-haiku-5-5", "claude-opus-5-7"];
    assert_eq!(default_of(&future), "claude-opus-5-7");
}

#[tokio::test]
async fn the_full_ids_are_listed_once_and_the_default_row_adds_only_a_new_model() {
    let answer = r#"
case "$*" in "-p --input-format stream-json --output-format stream-json --verbose") ;; *) exit 1 ;; esac
read -r request
case "$request" in *'"subtype":"initialize"'*) ;; *) exit 1 ;; esac
echo '{"type":"system"}'
echo '{"type":"control_response","response":{"request_id":"other","response":{"models":[]}}}'
echo '{"type":"control_response","response":{"subtype":"success","request_id":"r1","response":{"models":[
DEFAULT,
{"value":"opus","resolvedModel":"claude-opus-5-5","displayName":"Opus"},
{"value":"next","resolvedModel":"claude-next-1","displayName":"Next"},
{"value":"again","resolvedModel":"claude-next-1","displayName":"Again"}]}}}' | tr -d '\n'
echo"#;
    let with_default = |model: &str| {
        let row = format!(
            r#"{{"value":"default","resolvedModel":"{model}","displayName":"Default (recommended)"}}"#
        );
        answer.replace("DEFAULT", &row)
    };
    let named = [("claude-opus-5-5", "Opus 5.5"), ("claude-next-1", "Next")];
    let repeated = listed(&with_default("claude-next-1")).await;
    assert_eq!(repeated, ModelListing::from_table(&named));

    let unnamed = listed(&with_default("claude-only-default")).await;
    let expected = [
        &named[..],
        &[("claude-only-default", "claude-only-default")],
    ]
    .concat();
    assert_eq!(unnamed, ModelListing::from_table(&expected));
}

#[tokio::test]
async fn garbage_and_refusals_fall_back_to_the_table_without_quoting_them() {
    let garbage = format!("read -r _; echo '{SECRET}'; echo '{{\"id\":'; echo '[1]'");
    assert_table(&listed(&garbage).await, "ended without an answer");
    let answer = |response: &str| {
        format!(
            r#"read -r _; echo '{{"type":"control_response","response":{{"request_id":"r1",{response}}}}}'"#
        )
    };
    let refused = answer(&format!(r#""subtype":"error","error":"{SECRET}""#));
    assert_table(&listed(&refused).await, "refused to list its models");
    let shapeless = answer(r#""subtype":"success","response":{}"#);
    assert_table(&listed(&shapeless).await, "without a model list");
    let empty = answer(r#""subtype":"success","response":{"models":[]}"#);
    assert_table(&listed(&empty).await, "listed no models");
}

#[tokio::test]
async fn a_hanging_command_falls_back_to_the_table_and_leaves_no_home() {
    let dir = TempDir::new("claude-models-hang");
    let binary = dir.0.join("claude");
    write_script(
        &binary,
        r#"printf '%s' "$CLAUDE_CONFIG_DIR" >"${0%/*}/home"; exec sleep 600"#,
    );
    let listing = discover(&models(&binary, Duration::from_secs(2))).await;
    assert_table(&listing, "did not answer within 2s");
    let home = std::fs::read_to_string(dir.0.join("home")).unwrap();
    assert!(Path::new(&home).is_absolute() && !Path::new(&home).exists());
}

#[tokio::test]
async fn macos_gets_the_table_without_starting_claude() {
    assert_eq!(listing_refusal("linux"), None);
    assert_eq!(listing_refusal("windows"), None);
    let dir = TempDir::new("claude-models-macos");
    let binary = dir.0.join("claude");
    write_script(&binary, r#": >"${0%/*}/started""#);
    let mut models = models(&binary, DEADLINE);
    let started = dir.0.join("started");
    models.os = "macos";
    assert_table(&discover(&models).await, "login Keychain");
    assert!(!started.exists());
    models.os = "linux";
    assert_table(&discover(&models).await, "ended without an answer");
    assert!(started.exists());
}

#[tokio::test]
async fn a_row_without_a_full_id_degrades_the_listing() {
    let listing = listed(
        r#"read -r _; echo '{"type":"control_response","response":{"request_id":"r1","response":{"models":[{"value":"opus","resolvedModel":"claude-opus-5-5"},{"value":"alias","displayName":"No full id"}]}}}'"#,
    )
    .await;
    assert_eq!(listing.models.len(), 1);
    assert_eq!(listing.degraded, ["1 listed models have no usable id"]);
}

#[tokio::test]
async fn a_missing_command_is_named_in_the_degraded_listing() {
    let listing = discover(&models(Path::new("no-such-claude"), DEADLINE)).await;
    assert_table(&listing, "No executable \"no-such-claude\"");
    assert_table(&listing, "Install Claude Code");
}

#[test]
fn a_live_row_offers_the_known_levels_the_command_advertises() {
    let recorded = include_str!("fixtures/permission/initialize.jsonl")
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find(|line| line["dir"] == "out")
        .unwrap();
    let mut answer = recorded["frame"].clone();
    answer["response"]["request_id"] = REQUEST_ID.into();
    let read = |answer: &Value| match read_answer(answer.to_string().as_bytes()) {
        Step::Done(rows) => rows,
        _ => panic!("no model list"),
    };
    let rows = read(&answer);
    assert!(!rows.is_empty());
    for row in &rows {
        assert_eq!(row.efforts, EFFORT_LEVELS, "{}", row.model_key);
    }
    let listing = live_or_table("claude", TABLE, Ok(rows));
    assert_eq!(listing.models[0].efforts, EFFORT_LEVELS);

    answer["response"]["response"]["models"] = json!([
        {"value": "a", "resolvedModel": "claude-a-1", "supportsEffort": true, "supportedEffortLevels": ["low", "future"]},
        {"value": "b", "resolvedModel": "claude-b-1", "supportsEffort": false, "supportedEffortLevels": ["low"]},
        {"value": "c", "resolvedModel": "claude-c-1"},
    ]);
    let offered: Vec<_> = read(&answer).into_iter().map(|row| row.efforts).collect();
    assert_eq!(offered, [vec!["low".to_owned()], Vec::new(), Vec::new()]);
}

#[test]
fn the_built_in_table_advertises_no_effort() {
    let listing = live_or_table("claude", TABLE, Err(ProbeError::Refused("asleep")));
    assert!(listing.models.iter().all(|model| model.efforts.is_empty()));
}
