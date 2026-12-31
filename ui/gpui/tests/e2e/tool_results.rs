//! A turn with tools: the rows show what the host recorded of each call.

use akort_client::MemoryDeviceStorage;
use akort_daemon_harness::transcript::Output;
use akort_gpui::v1::transcript_item::Body;
use akort_gpui::v1::{ToolOutcome, WorktreePolicy};

use crate::host::Host;
use crate::window::{App, VERSION};

const QUESTION: &str = "Run the checks";

struct Call {
    id: &'static str,
    input: &'static str,
    output: &'static str,
    succeeded: bool,
}

const CALLS: [Call; 2] = [
    Call {
        id: "call-check",
        input: "cargo check",
        output: "Checking courier v0.1.0\nFinished in 1.2s",
        succeeded: true,
    },
    Call {
        id: "call-test",
        input: "cargo nextest run",
        output: "1 test run: 0 passed, 1 failed\nerror: test run failed",
        succeeded: false,
    },
];

fn outcomes(app: &App, thread: &str) -> Vec<(String, ToolOutcome)> {
    let rows = app.messages(thread, |item| matches!(item.body, Some(Body::Tool(_))));
    let rows = rows.into_iter().map(|item| match item.body {
        Some(Body::Tool(tool)) => (item.r#ref.expect("a ref").id, tool.outcome()),
        _ => unreachable!("only tools were kept"),
    });
    rows.collect()
}

#[test]
fn a_call_that_succeeds_and_one_that_fails_both_show_their_result_and_output() {
    let host = Host::new();
    let root = host.mission(WorktreePolicy::SharedCheckout, "ready");
    let mut app = App::open(&host, &MemoryDeviceStorage::default(), VERSION, &root);
    app.type_message(QUESTION);
    app.press_enter();
    app.until("the question", |app| {
        !app.messages(
            &root.thread,
            |item| matches!(&item.body, Some(Body::Text(text)) if text.text == QUESTION),
        )
        .is_empty()
    });
    host.turn(&root, QUESTION);

    for (at, call) in CALLS.iter().enumerate() {
        let started = Output::Tool {
            call_id: call.id.to_owned(),
            key: "shell".to_owned(),
            summary: call.input.to_owned(),
        };
        host.output(&root.agent, started);
        app.until("the call", |app| {
            outcomes(app, &root.thread).len() == at + 1
        });
        let (row, outcome) = outcomes(&app, &root.thread).remove(at);
        assert_eq!(outcome, ToolOutcome::Pending);
        app.click_when_there(&format!("tool-row-{row}"));
        assert!(app.has(&format!("tool-note-{row}:Running")));

        app.forget_text();
        let ended = Output::ToolResult {
            call_id: call.id.to_owned(),
            succeeded: call.succeeded,
            output: call.output.to_owned(),
        };
        host.output(&root.agent, ended);
        app.until("the output", |app| app.has(&format!("tool-output-{row}")));
        let expected = if call.succeeded {
            ToolOutcome::Succeeded
        } else {
            ToolOutcome::Failed
        };
        assert_eq!(outcomes(&app, &root.thread)[at].1, expected);
        assert!(call.succeeded || app.saw("Failed"), "the row says so");
        app.click(&format!("copy-tool-output-{row}:Copy"));
        let copied = app.vcx.read_from_clipboard().and_then(|item| item.text());
        assert_eq!(copied.as_deref(), Some(call.output));
    }
    host.end_turn(&root.agent, "One check failed");
    app.quit();
}
