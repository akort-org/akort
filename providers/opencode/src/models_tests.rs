use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use akort_daemon_containment::process::ProcfsHost;
use akort_daemon_kernel::provider_catalog::AccountModels;
use akort_providers::provider::{
    DiscoveryAccount, DiscoveryError, DiscoveryRequest, ModelCatalog, ModelListing,
};
use serde_json::{Value, json};

use crate::models::{OpenCodeModels, parse};

const FAKE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/src/fixtures/fake-opencode-models.py"
);
const TYPED: &str = "a model typed as provider/model still works";
const BOUND: Duration = Duration::from_secs(30);

struct Home(PathBuf);

impl Home {
    fn new(answers: &Value) -> Self {
        let home = std::env::temp_dir().join(format!("akort-ocm-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir(&home).expect("home");
        std::fs::write(home.join("answers.json"), answers.to_string()).expect("answers");
        Self(home)
    }

    fn started(&self) -> Value {
        let bytes = std::fs::read(self.0.join("started.json")).expect("the fake started");
        serde_json::from_slice(&bytes).expect("its record")
    }

    /// Runs `limit` out once the fake was asked `times` times, instead of waiting for it.
    async fn run_out(&self, times: u64, limit: Duration) {
        let asked = || std::fs::metadata(self.0.join("asked")).map_or(0, |file| file.len());
        while asked() < times {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::pause();
        tokio::time::advance(limit).await;
        tokio::time::resume();
    }

    /// The server and its helper are gone, or only wait for init to reap them.
    async fn assert_nothing_runs(&self) {
        let pids = self.started()["pids"].clone();
        let pids: Vec<u64> = serde_json::from_value(pids).expect("pids");
        assert_eq!(pids.len(), 2);
        for pid in pids {
            let running = || {
                let state = std::process::Command::new("ps")
                    .args(["-o", "stat=", "-p", &pid.to_string()])
                    .output()
                    .expect("ps");
                let state = String::from_utf8_lossy(&state.stdout).trim().to_owned();
                !state.is_empty() && !state.starts_with('Z')
            };
            let mut tries = 0;
            while running() {
                tries += 1;
                assert!(tries < 100, "pid {pid} outlived the listing");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn row(provider: &str, id: &str, name: &str, enabled: bool) -> Value {
    json!({ "id": id, "providerID": provider, "name": name, "status": "active", "enabled": enabled })
}

fn request(homes: &[(&str, Option<&Path>)]) -> DiscoveryRequest {
    let account = |(key, home): &(&str, Option<&Path>)| DiscoveryAccount {
        account_key: (*key).into(),
        endpoint: None,
        home: home.map(Path::to_path_buf),
    };
    DiscoveryRequest {
        host: Arc::new(ProcfsHost),
        accounts: homes.iter().map(account).collect(),
    }
}

async fn discover(
    binary: &str,
    timeout: Duration,
    homes: &[(&str, Option<&Path>)],
) -> Result<ModelListing, DiscoveryError> {
    let models = OpenCodeModels::new(binary.into()).with_timeout(timeout);
    let request = request(homes);
    tokio::time::timeout(BOUND, models.discover(&request))
        .await
        .expect("discovery is bounded")
}

fn exactly(keys: &[&str]) -> AccountModels {
    AccountModels::Exactly(keys.iter().map(|key| (*key).to_owned()).collect())
}

fn failed(problem: &str) -> Result<ModelListing, DiscoveryError> {
    Err(DiscoveryError(format!("{problem}; {TYPED}")))
}

#[tokio::test]
async fn an_empty_first_answer_is_asked_again_and_nothing_is_left_running() {
    let listed = json!({ "data": [
        row("anthropic", "claude-sonnet-5-5", "Sonnet 5.5", true),
        row("openrouter", "z/glm", "GLM", true),
        row("openai", "off", "Off", false),
    ] });
    let home = Home::new(&json!([[500, {}], [200, { "data": [] }], [200, listed]]));
    let found = discover(FAKE, Duration::from_secs(15), &[("a", Some(&home.0))]).await;
    let keys = ["anthropic/claude-sonnet-5-5", "openrouter/z/glm"];
    let table = ModelListing::from_table(&[(keys[0], "Sonnet 5.5"), (keys[1], "GLM")]);
    let accounts = Some([("a".into(), exactly(&keys))].into());
    let expected = ModelListing { accounts, ..table };
    assert_eq!(found, Ok(expected));
    home.assert_nothing_runs().await;

    let started = home.started();
    let args = started["args"].as_array().expect("args");
    assert_eq!(args[..4], ["serve", "--hostname", "127.0.0.1", "--port"]);
    let real = std::fs::canonicalize(&home.0).expect("home");
    assert_eq!(started["cwd"], json!(real));
    assert_eq!(started["env"]["HOME"], json!(home.0));
    let data = home.0.join(".xdg/data");
    assert_eq!(started["env"]["XDG_DATA_HOME"], json!(data));
    assert!(started["env"].get("CARGO_MANIFEST_DIR").is_none());
}

#[tokio::test]
async fn every_failure_kills_the_server_and_says_a_typed_model_works() {
    let limit = Duration::from_secs(15);
    // The last column is after how many requests the limit runs out; a second one proves the first answer was read.
    for (answers, problem, expires_after) in [
        (json!([[401, {}]]), "OpenCode answered HTTP 401", None),
        (
            json!([[200, {}]]),
            "OpenCode did not answer with a model list",
            None,
        ),
        (
            json!([[200, { "data": [] }]]),
            "OpenCode lists no enabled models within 15s",
            Some(2),
        ),
        (
            json!([[500, {}]]),
            "OpenCode kept answering with a server error within 15s",
            Some(2),
        ),
        (json!("hang"), "OpenCode did not answer within 15s", Some(1)),
        (
            json!("exit"),
            "OpenCode exited before it listed its models",
            None,
        ),
    ] {
        let home = Home::new(&answers);
        let accounts = [("a", Some(home.0.as_path()))];
        let expire = async {
            if let Some(times) = expires_after {
                let expired = tokio::time::timeout(BOUND, home.run_out(times, limit)).await;
                expired.expect("the fake was asked");
            }
        };
        let (found, ()) = tokio::join!(discover(FAKE, limit, &accounts), expire);
        assert_eq!(found, failed(&format!("account a: {problem}")));
        home.assert_nothing_runs().await;
    }
}

#[tokio::test]
async fn dropping_the_listing_kills_the_server() {
    let home = Home::new(&json!("hang"));
    let models = OpenCodeModels::new(FAKE.into());
    let request = request(&[("a", Some(&home.0))]);
    let started = async {
        while std::fs::read(home.0.join("started.json")).map_or(0, |bytes| bytes.len()) == 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::select! {
        found = models.discover(&request) => panic!("{found:?}"),
        started = tokio::time::timeout(BOUND, started) => started.expect("the fake starts"),
    }
    home.assert_nothing_runs().await;
}

#[tokio::test]
async fn accounts_are_merged_and_a_broken_one_only_degrades() {
    let list = |ids: &[&str]| {
        let rows: Vec<Value> = ids.iter().map(|id| row("p", id, id, true)).collect();
        json!([[200, { "data": rows }]])
    };
    let (first, second) = (Home::new(&list(&["x", "y"])), Home::new(&list(&["y", "z"])));
    let down = Home::new(&json!([[403, {}]]));
    let homes = [
        ("a", Some(first.0.as_path())),
        ("b", Some(down.0.as_path())),
        ("c", Some(second.0.as_path())),
        ("d", None),
    ];
    let found = discover(FAKE, Duration::from_secs(15), &homes).await;
    let mut expected = ModelListing::from_table(&[("p/x", "x"), ("p/y", "y"), ("p/z", "z")]);
    expected.degraded = vec![
        "account b: OpenCode answered HTTP 403".into(),
        "account d: it has no home to list models from".into(),
    ];
    let said = [
        ("a".into(), exactly(&["p/x", "p/y"])),
        ("b".into(), AccountModels::Failed),
        ("c".into(), exactly(&["p/y", "p/z"])),
        ("d".into(), AccountModels::Unknown),
    ];
    expected.accounts = Some(said.into());
    assert_eq!(found, Ok(expected));
}

#[tokio::test]
async fn no_home_or_no_binary_is_an_error() {
    let short = Duration::from_secs(3);
    let none = failed("no OpenCode account has a home to list models from");
    assert_eq!(discover(FAKE, short, &[("a", None)]).await, none);
    let home = Home::new(&json!([]));
    let missing = discover("/nonexistent/opencode", short, &[("a", Some(&home.0))]).await;
    let error = missing.expect_err("no binary").0;
    assert!(
        error.starts_with("account a: OpenCode could not start: "),
        "{error}"
    );
    assert!(error.ends_with(TYPED), "{error}");
}

#[test]
fn rows_without_a_usable_id_degrade() {
    let rows = [
        row("p", "ok", "Fine", true),
        row("a/b", "x", "X", true),
        row("p", "", "X", true),
        row("p", "a\nb", "X", true),
        json!({ "id": "no-provider" }),
    ];
    let served = parse(&json!({ "data": rows }))
        .expect("a list")
        .expect("one model");
    assert_eq!(served.models.len(), 1);
    assert_eq!(served.models[0].model_key, "p/ok");
    assert_eq!(served.models[0].label, "Fine");
    let problem = "4 models have no usable id and 0 beyond 2048 were left out";
    assert_eq!(served.problem.as_deref(), Some(problem));
    assert_eq!(
        parse(&json!({ "data": [row("p", "x", "X", false)] })),
        Ok(None)
    );
    assert!(parse(&json!({ "data": [{}] })).is_err());
}

#[derive(Clone, Default)]
struct Log(Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for Log {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("log").write(bytes)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The only test that may reach this warning: a first use on another thread could switch it off for good.
#[test]
fn names_replaced_by_the_id_are_warned_about_once() {
    let log = Log::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let rows = [
        row("p", "x", "", true),
        row("p", "y", "\u{7}", true),
        row("p", "z", "Z", true),
    ];
    tracing::subscriber::with_default(subscriber, || {
        tracing::callsite::rebuild_interest_cache();
        let served = parse(&json!({ "data": rows }))
            .expect("a list")
            .expect("models");
        let labels: Vec<&str> = served
            .models
            .iter()
            .map(|model| model.label.as_str())
            .collect();
        assert_eq!(labels, ["p/x", "p/y", "Z"]);
    });
    let logged = String::from_utf8(log.0.lock().expect("log").clone()).expect("text");
    assert_eq!(logged.lines().count(), 1, "{logged}");
    assert!(logged.contains("provider=\"opencode\" count=2"), "{logged}");
}

#[test]
fn preferred_models_put_newest_sonnet_first() {
    let models = OpenCodeModels::new(PathBuf::from("opencode"));
    assert_eq!(
        models.preferred(),
        [
            "anthropic/claude-sonnet-5-6",
            "anthropic/claude-sonnet-5-5",
            "openai/gpt-6.2-sol",
            "opencode/big-pickle",
        ]
    );
}
