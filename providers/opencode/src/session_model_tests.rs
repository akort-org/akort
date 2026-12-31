//! The model and reasoning effort an OpenCode session runs with.

use super::models::session_model;
use super::permissions_test_support::*;
use super::*;

const MODEL: &str = "anthropic/claude-sonnet-5-6";

fn with(effort: Option<&str>) -> impl FnOnce(&mut LaunchSpec) {
    let effort = effort.map(str::to_owned);
    move |spec| {
        spec.model = Some(MODEL.into());
        spec.effort = effort;
    }
}

fn reference(effort: &str) -> Value {
    json!({ "providerID": "anthropic", "id": "claude-sonnet-5-6", "variant": effort })
}

#[tokio::test]
async fn the_effort_reaches_a_new_and_a_resumed_session() {
    let rig = Rig::with_spec(None, with(Some("high"))).await;
    assert_eq!(
        rig.host.state.borrow().created[0]["model"],
        reference("high")
    );

    let mut spec = rig.spec();
    let rig = &rig;
    let resume = |spec: LaunchSpec| async move {
        let (key, id) = (Rig::key(), &rig.launch.external_session_id);
        let prepared = rig.adapter.prepare(&key, &spec).await.unwrap();
        let binding = SessionBinding::fresh(prepared);
        in_time("the resume", rig.adapter.resume(&key, &spec, id, &binding))
            .await
            .unwrap();
    };
    with(Some("high"))(&mut spec);
    resume(spec.clone()).await;
    assert!(rig.host.state.borrow().models.is_empty(), "nothing to set");
    with(Some("low"))(&mut spec);
    resume(spec.clone()).await;
    with(None)(&mut spec);
    resume(spec).await;
    let plain = json!({ "providerID": "anthropic", "id": "claude-sonnet-5-6" });
    assert_eq!(rig.host.state.borrow().models, [reference("low"), plain]);
}

#[tokio::test]
async fn a_reattach_needs_a_readable_record_that_names_the_running_effort() {
    let mut rig = Rig::with_spec(None, with(Some("high"))).await;
    let launcher = rig.adapter.supervisor().launcher();
    let uri = rig.launch.control_channel_uri.as_deref().unwrap();
    let (_, instance_id) = parse_host_uri(uri).unwrap();
    let sidecar = launcher
        .config
        .state_dir
        .join(instance_id)
        .join(BINDINGS_FILE);
    let good = std::fs::read(&sidecar).unwrap();
    let whole: Value = serde_json::from_slice(&good).unwrap();
    assert_eq!(whole[0]["effort"], "high");
    let (mut missing, mut other) = (whole.clone(), whole);
    missing[0].as_object_mut().unwrap().remove("effort");
    other[0]["effort"] = json!("low");

    rig.stop_daemon();
    for bad in [missing, other] {
        std::fs::write(&sidecar, bad.to_string()).unwrap();
        assert!(rig.reattach().await.is_err(), "{bad}");
    }
    std::fs::write(&sidecar, &good).unwrap();
    rig.reattach().await.unwrap();
}

#[test]
fn an_effort_without_a_model_is_refused_unless_the_session_has_one() {
    let spec = LaunchSpec {
        effort: Some("high".into()),
        ..LaunchSpec::default()
    };
    let refused = session_model(&spec, &Value::Null);
    assert!(
        matches!(refused, Err(PoolError::LaunchRefused(_))),
        "{refused:?}"
    );
    assert_eq!(
        session_model(&spec, &reference("low")),
        Ok(Some(reference("high")))
    );
    assert_eq!(
        session_model(&LaunchSpec::default(), &Value::Null),
        Ok(None)
    );
}
