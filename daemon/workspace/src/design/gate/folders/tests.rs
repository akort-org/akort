// SPDX-License-Identifier: AGPL-3.0-only
use super::super::list::gates_revision;
use super::*;

fn view() -> FolderView {
    let folder = || Some(PathBuf::from("/work/atlas"));
    FolderView {
        project: Some("p1".into()),
        workspace_ref: Some(v1::Ref {
            kind: "workspaces".into(),
            id: "ws".into(),
            ..Default::default()
        }),
        targets: vec!["/work/atlas".into()],
        tracked: vec!["/work/atlas".into(), "/work/api".into()],
        bound_root: folder(),
        configured: Some(ConfiguredFolders::from([("ws".into(), folder())])),
        launch: BTreeMap::from([(("m1".into(), "p1".into()), folder())]),
        checkouts: vec![(PathBuf::from("/work/tree"), 1)],
    }
}

#[test]
fn a_change_of_any_field_changes_the_revision() {
    let original = gates_revision(&[], &view());
    assert_eq!(gates_revision(&[], &view()), original);
    type Change = (&'static str, fn(&mut FolderView));
    let changes: [Change; 16] = [
        ("project", |view| view.project = Some("p2".into())),
        ("no project", |view| view.project = None),
        ("workspace", |view| {
            view.workspace_ref.as_mut().expect("workspace").id = "ws2".into();
        }),
        ("no workspace", |view| view.workspace_ref = None),
        ("target", |view| view.targets[0] = "/work/api".into()),
        ("no target", |view| view.targets.clear()),
        ("untracked", |view| {
            view.tracked.pop();
        }),
        ("tracked in another order", |view| view.tracked.reverse()),
        ("tracked folders joined", |view| {
            view.tracked = vec!["/work/atlas/work/api".into()];
        }),
        ("bound root", |view| view.bound_root = None),
        ("configured", |view| {
            view.configured = Some(ConfiguredFolders::from([("ws".into(), None)]));
        }),
        ("configuration unknown", |view| view.configured = None),
        ("launch refuses", |view| {
            view.launch.values_mut().for_each(|folder| *folder = None);
        }),
        ("another runner", |view| {
            view.launch.insert(("m2".into(), "p1".into()), None);
        }),
        ("checkout generation", |view| view.checkouts[0].1 = 2),
        ("no checkout", |view| view.checkouts.clear()),
    ];
    let mut seen = std::collections::BTreeSet::from([original]);
    for (name, change) in changes {
        let mut changed = view();
        change(&mut changed);
        assert!(seen.insert(gates_revision(&[], &changed)), "{name}");
    }
}

#[test]
fn neighbouring_lists_do_not_run_into_each_other() {
    let moved = FolderView {
        targets: vec!["/work/atlas".into(), "/work/atlas".into()],
        tracked: vec!["/work/api".into()],
        ..view()
    };
    assert_ne!(gates_revision(&[], &moved), gates_revision(&[], &view()));
}
