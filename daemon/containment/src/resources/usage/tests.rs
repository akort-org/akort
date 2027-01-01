use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use akort_proto::v1;

use super::super::slices::{Names, SliceFs, SliceUsage};
use super::super::{LimitState, ProjectState, Resources, Unavailable};
use super::{read, read_blocking};

#[derive(Default)]
struct FakeSlices {
    entries: BTreeMap<String, Result<Option<SliceUsage>, String>>,
}

impl FakeSlices {
    fn set_usage(&mut self, slice: String, usage: SliceUsage) {
        self.entries.insert(slice, Ok(Some(usage)));
    }

    fn set_error(&mut self, slice: String, message: &str) {
        self.entries.insert(slice, Err(message.to_owned()));
    }
}

impl SliceFs for FakeSlices {
    fn read(&self, slice: &str) -> io::Result<Option<SliceUsage>> {
        match self.entries.get(slice) {
            Some(Ok(usage)) => Ok(*usage),
            Some(Err(message)) => Err(io::Error::other(message.clone())),
            None => Ok(None),
        }
    }

    fn set(&self, _slice: &str, _max: Option<u64>, _high: Option<u64>) -> io::Result<()> {
        Ok(())
    }

    fn populated(&self, _slice: &str) -> io::Result<bool> {
        Ok(false)
    }

    fn scopes_with_prefix(&self, _prefix: &str) -> io::Result<Vec<PathBuf>> {
        Ok(Vec::new())
    }

    fn end_scope(&self, _unit: &str, _limit: Duration) -> io::Result<bool> {
        Ok(true)
    }
}

#[tokio::test]
async fn unavailable_resources_reports_reason() {
    let resources = Resources::with(Err(Unavailable {
        step: "cgroup_v2",
        detail: "unified hierarchy not mounted".into(),
    }));
    let response = read(&resources, vec!["proj-a".into()]).await.unwrap();
    assert!(
        response
            .unavailable_reason
            .as_deref()
            .is_some_and(|reason| reason.contains("cgroup_v2")),
        "{response:?}"
    );
    assert_eq!(response.pool_bytes, 0);
    assert_eq!(response.shared_max_bytes, 0);
    assert!(response.rows.is_empty());
}

#[test]
fn read_blocking_reports_read_back_limits_unlisted_absent_projects_and_read_errors() {
    let names = Names::new(Path::new("/tmp/akort-usage-test"));
    let mut slices = FakeSlices::default();
    slices.set_usage(
        names.shared(),
        SliceUsage {
            current: 5 << 30,
            max: Some(28 << 30),
            high: None,
            oom_kill: 0,
        },
    );
    slices.set_usage(
        names.own("proj-applied"),
        SliceUsage {
            current: 12 << 30,
            max: Some(26 << 30),
            high: Some(24 << 30),
            oom_kill: 0,
        },
    );
    slices.set_usage(
        names.shared_child("proj-capped"),
        SliceUsage {
            current: 4 << 30,
            max: Some(8 << 30),
            high: None,
            oom_kill: 0,
        },
    );
    slices.set_usage(
        names.shared_child("proj-unlimited-live"),
        SliceUsage {
            current: 1 << 30,
            max: None,
            high: None,
            oom_kill: 0,
        },
    );
    slices.set_error(names.own("proj-broken"), "permission denied");

    let mut states = BTreeMap::new();
    states.insert(
        "proj-applied".into(),
        ProjectState {
            limit: LimitState::Applied,
            detail: String::new(),
            max_bytes: Some(25 << 30),
            high_bytes: None,
        },
    );
    states.insert(
        "proj-capped".into(),
        ProjectState {
            limit: LimitState::Capped,
            detail: "waiting for agents".into(),
            max_bytes: Some(8 << 30),
            high_bytes: None,
        },
    );
    states.insert(
        "proj-broken".into(),
        ProjectState {
            limit: LimitState::Applied,
            detail: String::new(),
            max_bytes: Some(4 << 30),
            high_bytes: None,
        },
    );

    let response = read_blocking(
        &slices,
        &names,
        54 << 30,
        &states,
        vec![
            "proj-applied".into(),
            "proj-capped".into(),
            "proj-unlimited-live".into(),
            "proj-unlimited-idle".into(),
            "proj-broken".into(),
        ],
    );

    assert_eq!(response.unavailable_reason, None);
    assert_eq!(response.pool_bytes, 54 << 30);
    assert_eq!(response.shared_max_bytes, 28 << 30);

    let by_id: BTreeMap<String, v1::ProjectMemory> = response
        .rows
        .into_iter()
        .map(|row| (row.project_id.clone(), row))
        .collect();
    assert!(!by_id.contains_key("proj-unlimited-idle"));

    let applied = &by_id["proj-applied"];
    assert_eq!(applied.used_bytes, 12 << 30);
    assert_eq!(applied.max_bytes, Some(26 << 30));
    assert_eq!(applied.high_bytes, Some(24 << 30));
    assert_eq!(applied.state, Some(v1::LimitState::Applied as i32));

    let capped = &by_id["proj-capped"];
    assert_eq!(capped.used_bytes, 4 << 30);
    assert_eq!(capped.max_bytes, Some(8 << 30));
    assert_eq!(capped.state, Some(v1::LimitState::Capped as i32));
    assert_eq!(capped.detail, "waiting for agents");

    let unlimited = &by_id["proj-unlimited-live"];
    assert_eq!(unlimited.used_bytes, 1 << 30);
    assert_eq!(unlimited.max_bytes, None);
    assert_eq!(unlimited.state, Some(v1::LimitState::None as i32));

    let broken = &by_id["proj-broken"];
    assert_eq!(broken.state, Some(v1::LimitState::Failed as i32));
    assert!(broken.detail.contains("permission denied"), "{broken:?}");
}

fn usage(current: u64, max: Option<u64>) -> SliceUsage {
    SliceUsage {
        current: current << 30,
        max: max.map(|max| max << 30),
        ..SliceUsage::default()
    }
}

fn failed(max: u64) -> ProjectState {
    ProjectState {
        limit: LimitState::Failed,
        detail: "Restart Akort to continue.".into(),
        max_bytes: Some(max << 30),
        high_bytes: None,
    }
}

#[test]
fn a_failed_project_shows_the_slice_whose_limit_was_read_back() {
    let names = Names::new(Path::new("/tmp/akort-usage-test"));
    let mut slices = FakeSlices::default();
    // The slice of an earlier limit is still there, but the project runs capped below `shared`.
    slices.set_usage(names.own("p"), usage(0, None));
    slices.set_usage(names.shared_child("p"), usage(4, Some(8)));
    let states = BTreeMap::from([("p".to_owned(), failed(8))]);
    let response = read_blocking(&slices, &names, 54 << 30, &states, Vec::new());
    let row = &response.rows[0];
    assert_eq!((row.used_bytes, row.max_bytes), (4 << 30, Some(8 << 30)));
    assert_eq!(row.state, Some(v1::LimitState::Failed as i32));
    assert_eq!(row.detail, "Restart Akort to continue.");
}

#[test]
fn waiting_for_agents_shows_the_slice_whose_limit_was_read_back() {
    let names = Names::new(Path::new("/tmp/akort-usage-test"));
    let mut slices = FakeSlices::default();
    slices.set_usage(names.own("p"), usage(0, None));
    slices.set_usage(names.shared_child("p"), usage(4, Some(8)));
    let states = BTreeMap::from([(
        "p".to_owned(),
        ProjectState {
            limit: LimitState::WaitingForAgents,
            detail: "Limited to 8 GB, but 1 older session still runs outside the limit.".into(),
            max_bytes: Some(8 << 30),
            high_bytes: None,
        },
    )]);
    let response = read_blocking(&slices, &names, 54 << 30, &states, Vec::new());
    let row = &response.rows[0];
    assert_eq!((row.used_bytes, row.max_bytes), (4 << 30, Some(8 << 30)));
    assert_eq!(row.state, Some(v1::LimitState::WaitingForAgents as i32));
}

#[test]
fn an_unreadable_shared_slice_is_an_error_and_a_missing_or_unlimited_one_is_not() {
    let names = Names::new(Path::new("/tmp/akort-usage-test"));
    let read =
        |slices: &FakeSlices| read_blocking(slices, &names, 54 << 30, &BTreeMap::new(), Vec::new());
    let mut slices = FakeSlices::default();
    let missing = read(&slices);
    assert_eq!((missing.shared_max_bytes, missing.shared_error), (0, None));
    slices.set_usage(names.shared(), usage(3, None));
    let unlimited = read(&slices);
    assert_eq!(
        (unlimited.shared_max_bytes, unlimited.shared_error),
        (0, None)
    );
    slices.set_error(names.shared(), "permission denied");
    let error = read(&slices).shared_error.unwrap();
    assert!(
        error.contains("permission denied") && error.contains(&names.shared()),
        "{error}"
    );
}

#[test]
fn unreadable_use_of_a_project_without_a_limit_makes_the_shared_use_unknown() {
    let names = Names::new(Path::new("/tmp/akort-usage-test"));
    let mut slices = FakeSlices::default();
    slices.set_usage(names.shared(), usage(3, Some(28)));
    slices.set_error(names.own("limited"), "permission denied");
    let states = BTreeMap::from([("limited".to_owned(), failed(8))]);
    let read =
        |slices: &FakeSlices| read_blocking(slices, &names, 54 << 30, &states, vec!["free".into()]);
    assert_eq!(read(&slices).shared_error, None);
    slices.set_error(names.shared_child("free"), "permission denied");
    let response = read(&slices);
    assert_eq!(response.shared_max_bytes, 28 << 30);
    let error = response.shared_error.unwrap();
    assert!(error.contains(&names.shared_child("free")), "{error}");
}
