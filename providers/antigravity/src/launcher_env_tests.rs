//! What an agent gets of akortd's environment.

use akort_providers::pool::RuntimeAdapter;

use crate::test_support::{World, key};

const KEYS: [&str; 5] = [
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "ANTHROPIC_API_KEY",
    "OPENAI_API_KEY",
    "AKORT_MADE_UP",
];
const PLANTED: &str = "planted-by-the-test";

/// Runs itself again with variables of akortd's, since a test may not change its own.
#[tokio::test]
async fn an_agent_gets_akortds_environment_without_its_keys() {
    if !std::env::var("PLAIN").is_ok_and(|value| value == PLANTED) {
        let name = "launcher::env_tests::an_agent_gets_akortds_environment_without_its_keys";
        let again = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--nocapture"])
            .envs(KEYS.map(|key| (key, PLANTED)))
            .envs([("PLAIN", PLANTED), ("HOME", "/planted-by-the-test")])
            .kill_on_drop(true)
            .output()
            .await
            .unwrap();
        let said = String::from_utf8_lossy(&again.stdout);
        let wrong = String::from_utf8_lossy(&again.stderr);
        assert!(again.status.success(), "{said}{wrong}");
        assert!(said.contains("1 passed"), "{said}{wrong}");
        return;
    }
    let world = World::new();
    // Only what this test planted is written down, never the variables of the machine.
    let planted = format!(r#"env | grep -e {PLANTED} -e '^HOME=' > "$0.env""#);
    let runtime = world.unisolated(world.agent_that(false, &planted));
    // Only a runtime that already knows its agent starts a host for one agent, with that agent's variables.
    runtime.prepare(&key("probe"), &world.spec()).await.unwrap();
    let seen = world.bin().join("fake-agent.env");
    std::fs::remove_file(&seen).unwrap();
    runtime.prepare(&key("a"), &world.spec()).await.unwrap();

    let seen = std::fs::read_to_string(seen).unwrap();
    let has = |line: String| seen.lines().any(|seen| seen == line);
    assert!(has(format!("PLAIN={PLANTED}")), "the rest arrives");
    let home = format!("HOME={}", world.user_home().display());
    assert!(has(home), "what the launch sets goes on top");
    for key in KEYS {
        assert!(!seen.contains(key), "{key}");
    }
}
