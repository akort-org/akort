// SPDX-License-Identifier: AGPL-3.0-only
//! An Umcode import over loopback gRPC into the client store, live and by snapshot, and its removal.

mod host;
mod source;
mod views;

use std::path::Path;

use akort_client::{AkortStore, LoadOlder, StoreSnapshot};
use akort_proto::v1;

use self::host::{
    Host, PROJECT_VIEW, Rows, UI_PAGE, assert_sound, create_project, id, import, open_environment,
    open_project_view, open_thread, open_tree, remove, transcript, until, until_rows, within,
};
use self::source::{MAX_AGENTS, SETTINGS_PROVIDER, SIDE_STEP, Umcode, WIDE_MESSAGES, WIDE_TODOS};
use self::views::{
    SYSTEM, agent, assert_plan, assert_prs, assert_transcripts, assert_tree, mission,
};
use crate::common::{TestDir, count};

const PREFERENCES: &str = "SELECT COUNT(*) FROM meta WHERE key = 'import.preferences'";

fn canonical(path: &Path) -> String {
    let path = std::fs::canonicalize(path).expect("canonical");
    akort_daemon_kernel::fsutil::strip_windows_verbatim(&path)
        .to_string_lossy()
        .into_owned()
}

fn workspace(name: &str) -> (TestDir, String) {
    let dir = TestDir::new(name);
    let path = canonical(dir.path());
    (dir, path)
}

/// Opens every mission's tree and every agent's thread, as visiting each of them would.
async fn visit_all(store: &AkortStore) {
    let missions = store.snapshot().missions.clone();
    for mission in missions.values() {
        open_tree(store, mission).await;
    }
    let agents = store.snapshot().agents.clone();
    for agent in agents.values() {
        open_thread(store, &agent.thread_id).await;
    }
}

fn window(target: v1::Target, page_size: u32, page_token: String) -> Option<v1::Window> {
    Some(v1::Window {
        target: Some(target),
        page: Some(v1::PageRequest {
            page_size,
            page_token,
        }),
        ..Default::default()
    })
}

/// All todos of an agent and how many pages they took.
async fn todos(store: &AkortStore, agent_id: &str) -> (Vec<v1::Todo>, usize) {
    let target = v1::Target {
        entity_id: Some(agent_id.to_owned()),
        ..crate::common::local()
    };
    let (mut rows, mut token) = (Vec::new(), String::new());
    for pages in 1..10 {
        let request = v1::ListTodosRequest {
            window: window(target.clone(), 0, token),
        };
        let listed = within("todos", store.client().list_todos(request)).await;
        let listed = listed.expect("todos");
        rows.extend(listed.rows);
        let page = listed.page.expect("page");
        if !page.has_more {
            return (rows, pages);
        }
        token = page.next_page_token;
    }
    panic!("todos never end");
}

async fn mcp_servers(store: &AkortStore) -> Vec<v1::McpServer> {
    let request = v1::ListMcpServersRequest {
        window: window(crate::common::local(), 0, String::new()),
    };
    let listed = within("servers", store.client().list_mcp_servers(request)).await;
    listed.expect("servers").rows
}

/// The rows of every thread in `s` are exactly the stored ones.
fn assert_threads(host: &Host, s: &StoreSnapshot, who: &str) {
    for agent in s.agents.values() {
        let mut stored = host.daemon.transcript_rows(&agent.thread_id).expect("rows");
        stored.sort_by_key(|item| item.ordinal);
        let held = s.thread_transcript(&agent.thread_id);
        let held: Vec<v1::TranscriptItem> = held.into_iter().cloned().collect();
        assert!(!stored.is_empty(), "{}", agent.title);
        assert_eq!(held, stored, "{who}: {}", agent.title);
    }
}

async fn assert_todos_and_servers(store: &AkortStore) {
    use v1::TodoState::{Blocked, Cancelled, Done, InProgress, Pending};
    let s = store.snapshot();
    let (listed, _) = todos(store, &mission(&s, "Mission main").root_id).await;
    let rows: Vec<_> = listed
        .iter()
        .map(|todo| {
            (
                (todo.ordinal, todo.title.as_str()),
                v1::TodoState::try_from(todo.state.expect("state")).expect("known"),
                (todo.reason.as_deref(), todo.unblock_when.as_deref()),
            )
        })
        .collect();
    assert_eq!(
        rows,
        [
            ((1, "Todo t0"), Pending, (None, None)),
            ((2, "Todo t1"), InProgress, (None, None)),
            (
                (3, "Todo t2"),
                Blocked,
                (Some("Slow CI"), Some("CI is green"))
            ),
            (
                (4, "Todo t3"),
                Blocked,
                (Some("Needs owner: Pick a name"), Some("Owner answers")),
            ),
            ((5, "Todo t4"), Done, (None, None)),
            ((6, "Todo t5"), Cancelled, (Some("Not needed"), None)),
        ]
    );
    let (listed, _) = todos(store, id(&agent(&s, "Lead the reader · was waiting").r#ref)).await;
    let titles: Vec<&str> = listed.iter().map(|todo| todo.title.as_str()).collect();
    assert_eq!(titles, ["Todo l0"]);

    let servers = mcp_servers(store).await;
    let disabled = Some(v1::McpServerState::Disabled as i32);
    let rows: Vec<_> = servers
        .iter()
        .map(|server| (server.server_key.as_str(), server.state, server.tool_count))
        .collect();
    assert_eq!(rows, [("files", disabled, 0)]);
}

#[tokio::test]
async fn an_umcode_import_reaches_live_and_late_stores_alike_and_leaves_both() {
    let (_shared, shared) = workspace("umcode-shared");
    let (_fresh, fresh) = workspace("umcode-fresh");
    let source = Umcode::new(&shared, &fresh);
    let host = Host::start().await;

    let live = host.store().await;
    open_environment(&live).await;
    let project_id = create_project(&live, &shared).await;
    let live_view = host.store().await;
    open_project_view(&live_view, &project_id, UI_PAGE).await;

    let (manifest, copy) = import(&live, &source.path()).await;
    let stored = Rows::stored(&host.daemon);
    let s = until_rows(&live, "live", &stored).await;
    assert_threads(&host, &s, "live");
    assert_eq!((s.projects.len(), s.missions.len()), (2, 3));
    assert_tree(&s);
    assert_plan(&s);
    assert_prs(&s, &[11, 12, 13, 21, 31]);
    assert_transcripts(&s);

    let late = host.store().await;
    open_environment(&late).await;
    visit_all(&late).await;
    let s = until_rows(&late, "late", &stored).await;
    assert_threads(&host, &s, "late");
    assert_transcripts(&s);

    let shared_rows = stored.in_project(&s, &project_id);
    let side = |rows: &Rows| {
        rows.nodes
            .values()
            .filter(|n| n.title() == SIDE_STEP)
            .count()
    };
    assert_eq!((side(&stored), side(&shared_rows)), (1, 0));
    assert_eq!(shared_rows.missions.len(), 2);
    assert_eq!(shared_rows.prs.len(), 4);
    let late_view = host.store().await;
    open_project_view(&late_view, &project_id, 2).await;
    visit_all(&late_view).await;
    for (who, store) in [("live view", &live_view), ("late view", &late_view)] {
        let s = until_rows(store, who, &shared_rows).await;
        assert_tree(&s);
        assert_plan(&s);
        assert_prs(&s, &[11, 12, 13, 21]);
        assert!(s.interest(PROJECT_VIEW).is_some());
    }
    assert_threads(&host, &late_view.snapshot(), "late view");

    let items = within("items", live.import_items(manifest.clone())).await;
    let items = items.expect("items").rows;
    let imported = Some(v1::ImportItemDisposition::Imported as i32);
    for path in ["thread:main", "thread:forked", "thread:side", "mcp:files"] {
        let item = items.iter().find(|item| item.source_path == path);
        assert_eq!(item.expect(path).disposition, imported, "{path}");
    }
    let preferences = items
        .iter()
        .find(|i| i.source_path == "preferences:default");
    assert_eq!(preferences.expect("preferences").disposition, imported);
    let provider = format!(
        "{PREFERENCES} AND json_extract(value, '$.default_provider') = '{SETTINGS_PROVIDER}'"
    );
    assert_eq!(count(&host.daemon, &provider), 1);

    let stores = [&live, &late, &live_view, &late_view];
    for store in stores {
        assert_todos_and_servers(store).await;
        assert_sound(&store.snapshot());
    }

    let threads: Vec<String> = stored
        .agents
        .values()
        .map(|a| a.thread_id.clone())
        .collect();
    remove(&live, &manifest, copy).await;
    let left = Rows::stored(&host.daemon);
    left.assert_none_left(&project_id);
    for (who, store) in ["live", "late", "live view", "late view"]
        .iter()
        .zip(stores)
    {
        until_rows(store, who, &left).await;
        let gone = threads.clone();
        let s = until(store, "transcripts gone", move |s| {
            gone.iter()
                .all(|thread| s.thread_transcript(thread).is_empty())
        })
        .await;
        assert_sound(&s);
        assert_eq!(mcp_servers(store).await, []);
    }
    assert_eq!(
        count(&host.daemon, "SELECT COUNT(*) FROM transcript_items"),
        0
    );
    assert_eq!(count(&host.daemon, PREFERENCES), 0);
    let root = &stored.missions.values().next().expect("mission").root_id;
    assert_eq!(todos(&live, root).await.0, []);
    host.stop(&stores).await;
}

#[tokio::test]
async fn a_wide_import_needs_second_pages_and_arrives_complete() {
    let (_shared, shared) = workspace("umcode-shared");
    let (_fresh, fresh) = workspace("umcode-fresh");
    let source = Umcode::new(&shared, &fresh);
    source.widen();
    let host = Host::start().await;
    let live = host.store().await;
    open_environment(&live).await;
    let project_id = create_project(&live, &shared).await;
    let (manifest, copy) = import(&live, &source.path()).await;
    let stored = Rows::stored(&host.daemon);
    until_rows(&live, "live", &stored).await;

    let late = host.store().await;
    open_environment(&late).await;
    let wide = mission(&late.snapshot(), "Mission wide").clone();
    let request = v1::ListSubtreeRequest {
        window: window(crate::common::local(), UI_PAGE, String::new()),
        root_id: wide.root_id.clone(),
        ..Default::default()
    };
    let first = within("first page", late.client().list_subtree(request)).await;
    let first = first.expect("first page");
    assert_eq!(first.rows.len(), UI_PAGE as usize);
    assert!(first.page.expect("page").has_more);
    for mission in late.snapshot().missions.clone().values() {
        open_tree(&late, mission).await;
    }
    let s = until_rows(&late, "late", &stored).await;
    let root = &s.agents[&wide.root_id];
    assert_eq!(root.child_count, MAX_AGENTS as u64);
    let children = s.agents.values();
    let children = children.filter(|a| a.parent_id.as_deref() == Some(wide.root_id.as_str()));
    assert_eq!(children.count(), MAX_AGENTS);

    let (listed, pages) = todos(&late, &wide.root_id).await;
    assert_eq!((listed.len(), pages), (WIDE_TODOS, 2));

    let thread = root.thread_id.clone();
    let messages = WIDE_MESSAGES + 1;
    for store in [&live, &late] {
        open_thread(store, &thread).await;
        loop {
            let held = transcript(&store.snapshot(), &thread).len();
            if held >= messages {
                break;
            }
            let older = within("older page", store.load_older(&thread)).await;
            let older = older.expect("older page");
            assert!(
                matches!(older, LoadOlder::Loaded { rows } if rows > 0),
                "{older:?}"
            );
            let now = transcript(&store.snapshot(), &thread).len();
            assert!(now > held, "an older page added nothing to {held} rows");
        }
        let texts = transcript(&store.snapshot(), &thread);
        assert_eq!(texts.len(), messages);
        for (n, (_, text)) in texts[..WIDE_MESSAGES].iter().enumerate() {
            assert_eq!(text, &format!("Wide message {n:03}"));
        }
        assert_eq!(texts[WIDE_MESSAGES].0, SYSTEM);
        assert_sound(&store.snapshot());
    }

    remove(&live, &manifest, copy).await;
    let left = Rows::stored(&host.daemon);
    left.assert_none_left(&project_id);
    for (who, store) in [("live", &live), ("late", &late)] {
        assert_sound(&*until_rows(store, who, &left).await);
    }
    host.stop(&[&live, &late]).await;
}
