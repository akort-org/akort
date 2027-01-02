use akort_daemon_mission::mission::owner_words;
use akort_proto::v1::{self, PlanNodeKind};
use chrono::{TimeZone, Utc};

use super::commit_dag::test_support::{contract, edge, node, valid_dag};
use super::commit_dag::{
    CommitDagCommitted, CommitDagInput, CommitDagNodeInput, CommitDagOutcome, evaluate_dry_run,
    execute_commit_dag,
};
use super::origin::{Mark, of_split};
use super::review_gates::triage_finding;
use crate::authz::ActorKind;
use crate::daemon::Actor;
use crate::state::{AgentMeta, DaemonState, MissionMeta};
use crate::storage::{Tx, run_detached};

const MISSION: &str = "m1";
const LEAD: &str = "root-1";
const WORDS: &str = "Please build the login page today.";

fn put_agent(tx: &mut Tx, agent_id: &str, mission_id: &str) {
    tx.put(v1::Agent {
        r#ref: Some(tx.make_ref("agents", agent_id, 1)),
        thread_id: format!("thread-{agent_id}"),
        role_key: "root".into(),
        state: Some(v1::AgentState::Running as i32),
        ..Default::default()
    });
    let meta = AgentMeta {
        mission_id: mission_id.into(),
        ..Default::default()
    };
    tx.internal().agents.insert(agent_id.into(), meta);
}

/// A mission with one agent that may change its plan.
fn with_mission(body: impl FnOnce(&mut Tx)) {
    let now = Utc.timestamp_opt(0, 0).unwrap();
    run_detached(&mut DaemonState::default(), "env", now, |tx| {
        let meta = MissionMeta {
            owner_epoch: 1,
            ..Default::default()
        };
        tx.internal().missions.insert(MISSION.into(), meta);
        tx.put(v1::Mission {
            r#ref: Some(tx.make_ref("missions", MISSION, 1)),
            root_id: LEAD.into(),
            ..Default::default()
        });
        put_agent(tx, LEAD, MISSION);
        tx.put(v1::Pin {
            r#ref: Some(tx.make_ref("pins", LEAD, 1)),
            agent_id: LEAD.into(),
            generation: 1,
            ..Default::default()
        });
        tx.sql
            .execute(
                "INSERT INTO agent_tokens (token_id, agent_id, role_key, mission_id, owner_epoch, pin_generation, secret_digest, revoked)
                 VALUES ('token', ?1, 'root', ?2, 1, 1, 'digest', 0)",
                (LEAD, MISSION),
            )
            .expect("token");
        body(tx);
        Ok(())
    })
    .expect("ledger")
    .expect("decision");
}

fn agent() -> Actor {
    Actor::agent("token", LEAD, "root", MISSION, 1, 1)
}

static OWNER: ActorKind = ActorKind::Owner;
static SOME_AGENT: ActorKind = ActorKind::Agent {
    token_id: String::new(),
    agent_id: String::new(),
    role_key: String::new(),
    mission_id: String::new(),
    owner_epoch: 1,
    pin_generation: 1,
};

/// What a command of `sender` that carries `text` leaves behind; the new row's id.
fn say(tx: &mut Tx, sender: Option<&'static ActorKind>, mission_id: &str, text: &str) -> String {
    tx.sender = sender;
    owner_words::record(tx, mission_id, None, text).expect("recorded");
    tx.sender = None;
    let newest =
        "SELECT COALESCE((SELECT item_id FROM asked_messages ORDER BY rowid DESC LIMIT 1), '')";
    tx.sql.query_row(newest, [], |row| row.get(0)).expect("row")
}

fn owner_says(tx: &mut Tx, text: &str) -> String {
    say(tx, Some(&OWNER), MISSION, text)
}

fn request(tx: &Tx, nodes: Vec<CommitDagNodeInput>, quote: Option<&str>) -> CommitDagInput {
    let revision = tx.internal_ref().missions[MISSION].plan_revision;
    CommitDagInput {
        expected_revision: revision,
        nodes,
        edges: Vec::new(),
        contracts: Vec::new(),
        quote: quote.map(str::to_owned),
        ..valid_dag(MISSION, &format!("req-{revision}"), false)
    }
}

fn commit(tx: &mut Tx, actor: &Actor, input: &CommitDagInput) -> CommitDagCommitted {
    match execute_commit_dag(tx, actor, input, 0) {
        Ok((_, committed)) => committed,
        Err((_, rejected)) => panic!("{} {:?}", rejected.detail, rejected.diagnostics),
    }
}

/// One new step `id` by the agent; the answer's reason when its quote does not count.
fn add_step(tx: &mut Tx, id: &str, quote: Option<&str>) -> Option<String> {
    let step = node(id, PlanNodeKind::Lane, &[&format!("src/{id}.rs")]);
    let input = request(tx, vec![step], quote);
    commit(tx, &agent(), &input).quote_refused
}

#[track_caller]
fn assert_asked(tx: &Tx, id: &str, item_id: Option<&str>) {
    let node = tx.get::<v1::PlanNode>(id).expect("node");
    assert_eq!(node.origin, Some(v1::PlanNodeOrigin::Asked as i32), "{id}");
    assert_eq!(node.asked_item_id.as_deref(), item_id, "{id}");
}

#[track_caller]
fn assert_extra(tx: &Tx, id: &str) {
    let node = tx.get::<v1::PlanNode>(id).expect("node");
    assert_eq!((node.origin, &node.asked_item_id), (None, &None), "{id}");
}

#[track_caller]
fn assert_refused(reason: Option<String>, part: &str) {
    let reason = reason.expect("the answer says why");
    assert!(reason.contains(part), "{reason}");
}

/// The used rows, each with the request that used it.
fn used_messages(tx: &Tx) -> Vec<(String, String)> {
    let mut stmt = tx
        .sql
        .prepare("SELECT item_id, request_id FROM asked_messages WHERE request_id IS NOT NULL")
        .expect("prepare");
    let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)));
    rows.expect("query")
        .collect::<Result<_, _>>()
        .expect("rows")
}

#[test]
fn an_owner_message_marks_the_step_asked() {
    with_mission(|tx| {
        let item = owner_says(tx, WORDS);
        let quote = "  build THE login, page ";
        assert_eq!(add_step(tx, "a", Some(quote)), None);
        assert_asked(tx, "a", Some(&item));
        assert_eq!(used_messages(tx), [(item, "req-0".to_owned())]);
    });
}

#[test]
fn a_step_the_owner_adds_is_asked_without_a_message() {
    for actor in [Actor::owner(), Actor::device("owner", "phone-1")] {
        with_mission(|tx| {
            let step = node("a", PlanNodeKind::Lane, &["src/a.rs"]);
            let input = request(tx, vec![step], None);
            commit(tx, &actor, &input);
            assert_asked(tx, "a", None);
            assert!(used_messages(tx).is_empty());
        });
    }
}

#[test]
fn a_step_without_a_quote_is_extra() {
    with_mission(|tx| {
        owner_says(tx, WORDS);
        assert_eq!(add_step(tx, "a", None), None);
        assert_extra(tx, "a");
    });
}

#[test]
fn a_reused_quote_is_extra() {
    with_mission(|tx| {
        owner_says(tx, WORDS);
        add_step(tx, "a", Some("build the login page"));
        let reason = add_step(tx, "b", Some("the login page today"));
        assert_refused(reason, "already used");
        assert_extra(tx, "b");
        assert_eq!(used_messages(tx).len(), 1);

        let next = owner_says(tx, "Also build the login page for phones.");
        assert_eq!(add_step(tx, "c", Some("build the login page")), None);
        assert_asked(tx, "c", Some(&next));
    });
}

/// F266.
#[test]
fn a_message_sent_again_counts_once() {
    with_mission(|tx| {
        let first = owner_says(tx, WORDS);
        assert_eq!(owner_says(tx, WORDS), first, "no second row");
        add_step(tx, "a", Some("build the login page"));
        let reason = add_step(tx, "b", Some("build the login page"));
        assert_refused(reason, "already used");
        assert_extra(tx, "b");
    });
}

#[track_caller]
fn assert_nobody_asked(tx: &mut Tx) {
    let reason = add_step(tx, "a", Some("build the login page"));
    assert_refused(reason, "not in a message the owner wrote");
    assert_extra(tx, "a");
}

#[test]
fn an_agents_own_words_are_extra() {
    with_mission(|tx| {
        say(tx, Some(&SOME_AGENT), MISSION, WORDS);
        assert_nobody_asked(tx);
    });
}

#[test]
fn a_system_text_is_extra() {
    with_mission(|tx| {
        say(tx, None, MISSION, WORDS);
        assert_nobody_asked(tx);
    });
}

/// An import writes transcript rows that name the owner as their author.
#[test]
fn an_imported_message_is_extra() {
    with_mission(|tx| {
        tx.put(v1::TranscriptItem {
            r#ref: Some(tx.make_ref("transcript", "old-1", 1)),
            thread_id: format!("thread-{LEAD}"),
            ordinal: 1,
            body: Some(v1::transcript_item::Body::Text(v1::TextSegment {
                author_id: "owner".into(),
                text: WORDS.into(),
                author_role: Some(v1::TranscriptSpeakerRole::TranscriptSpeakerOwner as i32),
                ..Default::default()
            })),
            ..Default::default()
        });
        assert_nobody_asked(tx);
    });
}

#[test]
fn a_message_of_another_mission_is_extra() {
    with_mission(|tx| {
        say(tx, Some(&OWNER), "m2", WORDS);
        assert_nobody_asked(tx);
    });
}

#[test]
fn unreadable_owner_messages_make_the_step_extra() {
    with_mission(|tx| {
        owner_says(tx, WORDS);
        tx.sql
            .execute("DROP TABLE asked_messages", [])
            .expect("drop");
        let reason = add_step(tx, "a", Some("build the login page"));
        assert_refused(reason, "could not be read");
        assert_extra(tx, "a");
    });
}

/// F267.
#[test]
fn a_row_that_cannot_be_marked_as_used_lets_the_change_through_as_extra() {
    with_mission(|tx| {
        owner_says(tx, WORDS);
        tx.sql
            .execute_batch(
                "CREATE TRIGGER refuse_use BEFORE UPDATE ON asked_messages
                 BEGIN SELECT RAISE(ABORT, 'refused'); END;",
            )
            .expect("trigger");
        let reason = add_step(tx, "a", Some("build the login page"));
        assert_refused(reason, "could not be marked as used");
        assert_extra(tx, "a");
        assert!(used_messages(tx).is_empty());
    });
}

/// F262.
#[test]
fn a_quote_is_counted_and_compared_in_the_same_words() {
    with_mission(|tx| {
        let item = owner_says(tx, "Make: build, login, page.");
        assert_eq!(add_step(tx, "a", Some("build,login,page")), None);
        assert_asked(tx, "a", Some(&item));
    });
}

/// F262.
#[test]
fn an_over_long_quote_is_extra() {
    with_mission(|tx| {
        let long = "build the login page ".repeat(100);
        owner_says(tx, &long);
        assert_refused(add_step(tx, "a", Some(&long)), "longer than 2,000 bytes");
        assert_extra(tx, "a");
        assert_eq!(add_step(tx, "b", Some(&long[..840])), None);
    });
}

#[test]
fn a_two_word_quote_is_extra() {
    with_mission(|tx| {
        owner_says(tx, "Don't stop, the login page!");
        for (id, quote) in [
            ("a", "login page"),
            ("b", "login - page"),
            ("c", "don't stop"),
        ] {
            assert_refused(add_step(tx, id, Some(quote)), "fewer than three words");
            assert_extra(tx, id);
        }
    });
}

#[test]
fn a_decomposed_accent_does_not_split_a_word() {
    with_mission(|tx| {
        let item = owner_says(tx, "Send the re\u{301}sume\u{301} today");
        let two_words = add_step(tx, "a", Some("the re\u{301}sume\u{301}"));
        assert_refused(two_words, "fewer than three words");
        let quote = "SEND THE RE\u{301}SUME\u{301}";
        assert_eq!(add_step(tx, "b", Some(quote)), None);
        assert_asked(tx, "b", Some(&item));
    });
}

#[test]
fn a_mark_of_another_script_does_not_split_a_word() {
    with_mission(|tx| {
        // "Make the page clean now": the third word alone has two viramas.
        let item = owner_says(tx, "अभी पेज स्वच्छ करो।");
        let one_word = add_step(tx, "a", Some("स्वच्छ"));
        assert_refused(one_word, "fewer than three words");
        assert_extra(tx, "a");
        assert_eq!(add_step(tx, "b", Some("पेज स्वच्छ करो")), None);
        assert_asked(tx, "b", Some(&item));
    });
}

#[test]
fn a_sign_between_two_numbers_still_tells_texts_apart() {
    with_mission(|tx| {
        owner_says(tx, "set size 3×4 inches");
        let other = add_step(tx, "a", Some("set size 34 inches"));
        assert_refused(other, "not in a message");
        assert_extra(tx, "a");
        assert_eq!(add_step(tx, "b", Some("set size 3×4")), None);
    });
}

#[test]
fn a_quote_counts_only_as_a_whole_and_in_whole_words() {
    with_mission(|tx| {
        owner_says(tx, WORDS);
        for (id, quote) in [
            ("a", "build the login page and a shop"),
            ("b", "build the page login"),
            ("c", "uild the login"),
        ] {
            assert_refused(add_step(tx, id, Some(quote)), "not in a message");
            assert_extra(tx, id);
        }
    });
}

#[test]
fn turkish_capitals_match_their_small_letters() {
    for (message, quote) in [
        ("iyi olur bu", "İYİ OLUR BU"),
        ("İYİ OLUR BU", "iyi olur bu"),
        ("IŞIĞI AÇIK BIRAK", "ışığı açık bırak"),
        ("ışığı açık bırak", "Işığı Açık Bırak"),
        ("i\u{307}yi olur bu", "İyi olur bu"),
    ] {
        with_mission(|tx| {
            let item = owner_says(tx, message);
            assert_eq!(add_step(tx, "a", Some(quote)), None, "{message} {quote}");
            assert_asked(tx, "a", Some(&item));
        });
    }
}

/// A step asked for with a message, then one the agent puts behind it with `files`; the message's row.
fn split(tx: &mut Tx, files: &[&str]) -> String {
    let item = owner_says(tx, WORDS);
    let whole = node("whole", PlanNodeKind::Lane, &["src/a.rs", "src/b.rs"]);
    let input = request(tx, vec![whole], Some("build the login page"));
    commit(tx, &agent(), &input);
    let mut input = request(tx, vec![node("part", PlanNodeKind::Lane, files)], None);
    input.edges = vec![edge("whole", "part", "contract:part_api@>=1")];
    input.contracts = vec![contract("part_api", "whole", 1)];
    commit(tx, &agent(), &input);
    item
}

#[test]
fn a_split_inside_the_planned_files_inherits() {
    with_mission(|tx| {
        let item = split(tx, &["src/b.rs"]);
        assert_asked(tx, "part", Some(&item));
        assert_eq!(used_messages(tx).len(), 1);
    });
}

#[test]
fn a_split_outside_them_is_extra() {
    for files in [&["src/b.rs", "src/c.rs"][..], &["src/c.rs"], &[]] {
        with_mission(|tx| {
            split(tx, files);
            assert_extra(tx, "part");
        });
    }
}

/// F260.
#[test]
fn only_the_agent_that_owns_the_open_step_splits_it() {
    with_mission(|tx| {
        let item = owner_says(tx, WORDS);
        add_step(tx, "a", Some("build the login page"));
        let repo_id = tx.internal_ref().node_specs["a"].repo_id.clone();
        let mark = |tx: &Tx, actor: &Actor, repo_id: &str| {
            let files = ["src/a.rs".to_owned()];
            of_split(tx.state(), actor, &["a".to_owned()], repo_id, &files)
        };
        let other = Actor::agent("token-2", "lead-2", "lead", MISSION, 1, 1);
        assert_eq!(mark(tx, &agent(), &repo_id), Mark::Asked(Some(item)));
        assert_eq!(mark(tx, &other, &repo_id), Mark::Extra);
        assert_eq!(mark(tx, &agent(), "another-repo"), Mark::Extra);
        tx.internal().nodes.modify("a", |meta| meta.done = true);
        assert_eq!(mark(tx, &agent(), &repo_id), Mark::Extra);
    });
}

#[test]
fn a_planned_file_holds_only_itself_and_a_planned_folder_what_is_in_it() {
    with_mission(|tx| {
        owner_says(tx, WORDS);
        let whole = node("whole", PlanNodeKind::Lane, &["src/item", "src/dir/"]);
        let input = request(tx, vec![whole], Some("build the login page"));
        commit(tx, &agent(), &input);
        let repo_id = tx.internal_ref().node_specs["whole"].repo_id.clone();
        for (file, is_part) in [
            ("src/item", true),
            ("src/item/", false),
            ("src/item/child", false),
            ("src/dir/", true),
            ("src/dir/child", true),
            ("src/dir", false),
            ("src/directory", false),
        ] {
            let steps = ["whole".to_owned()];
            let mark = of_split(tx.state(), &agent(), &steps, &repo_id, &[file.to_owned()]);
            assert_eq!(mark != Mark::Extra, is_part, "{file}");
        }
    });
}

#[test]
fn a_step_another_agent_adds_to_an_asked_one_is_extra() {
    with_mission(|tx| {
        owner_says(tx, WORDS);
        add_step(tx, "a", Some("build the login page"));
        let mut step = tx.get::<v1::PlanNode>("a").cloned().expect("step");
        step.owner = "lead-2".into();
        tx.put(step);
        let mut input = request(
            tx,
            vec![node("part", PlanNodeKind::Lane, &["src/a.rs"])],
            None,
        );
        input.edges = vec![edge("a", "part", "contract:part_api@>=1")];
        input.contracts = vec![contract("part_api", "a", 1)];
        commit(tx, &agent(), &input);
        assert_extra(tx, "part");
    });
}

#[test]
fn a_hotfix_takes_the_mark_of_its_step() {
    for quote in [Some("build the login page"), None] {
        with_mission(|tx| {
            let item = owner_says(tx, WORDS);
            add_step(tx, "a", quote);
            tx.put(v1::Finding {
                r#ref: Some(tx.make_ref("findings", "f1", 1)),
                lane_id: "a".into(),
                ..Default::default()
            });
            let request = v1::TriageFindingRequest {
                meta: Some(v1::CommandMeta {
                    target: Some(v1::Target {
                        entity_id: Some("f1".into()),
                        ..Default::default()
                    }),
                    expected_revision: 1,
                    ..Default::default()
                }),
                disposition: Some(v1::TriageDisposition::HotfixSpawned as i32),
                ..Default::default()
            };
            triage_finding(tx, &request).expect("triaged");
            let finding = tx.get::<v1::Finding>("f1").expect("finding");
            let hotfix = finding.prerequisite.clone().expect("hotfix").id;
            match quote {
                Some(_) => assert_asked(tx, &hotfix, Some(&item)),
                None => assert_extra(tx, &hotfix),
            }
        });
    }
}

#[test]
fn a_dry_run_uses_up_no_message() {
    with_mission(|tx| {
        let item = owner_says(tx, WORDS);
        let step = || vec![node("a", PlanNodeKind::Lane, &["src/a.rs"])];
        let dry = |tx: &Tx, quote| {
            let input = CommitDagInput {
                dry_run: true,
                ..request(tx, step(), Some(quote))
            };
            match evaluate_dry_run(Some(tx.sql), tx.state(), &agent(), &input, 0) {
                CommitDagOutcome::Accepted(committed) => committed.quote_refused,
                CommitDagOutcome::Rejected(rejected) => panic!("{}", rejected.detail),
            }
        };
        assert_eq!(dry(tx, "build the login page"), None);
        assert_refused(dry(tx, "build the shop page"), "not in a message");
        assert!(used_messages(tx).is_empty());
        assert_eq!(add_step(tx, "a", Some("build the login page")), None);
        assert_asked(tx, "a", Some(&item));
    });
}
