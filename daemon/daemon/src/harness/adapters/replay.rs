//! Renders a [`HandoffReplay`] as the leading context block of a replacement session's first turn.

use crate::harness::pool::HandoffReplay;

/// Plain-text replay that says it is not a native resume; adapters prepend it to the turn text.
pub(crate) fn render_replay(replay: &HandoffReplay) -> String {
    let mut text = format!(
        "<akort-handoff packet=\"{}\" covered=\"{}..={}\">\nThis is a replacement session. The previous session's transcript was not resumed natively; it is replayed below.\n",
        replay.packet_id, replay.covered_from, replay.covered_to
    );
    if let Some(summary) = &replay.summary {
        text.push_str(&format!("<summary>\n{summary}\n</summary>\n"));
    }
    for message in &replay.messages {
        text.push_str(&format!(
            "<message ordinal=\"{}\" role=\"{}\">\n{}\n</message>\n",
            message.ordinal, message.role, message.text
        ));
    }
    text.push_str("</akort-handoff>");
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harness::pool::{ReplayMessage, ReplayRole};

    #[test]
    fn renders_summary_and_messages_in_ordinal_order() {
        let replay = HandoffReplay {
            packet_id: "pkt-1".into(),
            covered_from: 3,
            covered_to: 4,
            summary: Some("earlier work".into()),
            messages: vec![
                ReplayMessage {
                    ordinal: 3,
                    role: ReplayRole::Owner,
                    text: "fix it".into(),
                },
                ReplayMessage {
                    ordinal: 4,
                    role: ReplayRole::Agent,
                    text: "done".into(),
                },
            ],
        };
        assert_eq!(
            render_replay(&replay),
            "<akort-handoff packet=\"pkt-1\" covered=\"3..=4\">\n\
             This is a replacement session. The previous session's transcript was not resumed natively; it is replayed below.\n\
             <summary>\nearlier work\n</summary>\n\
             <message ordinal=\"3\" role=\"owner\">\nfix it\n</message>\n\
             <message ordinal=\"4\" role=\"agent\">\ndone\n</message>\n\
             </akort-handoff>"
        );
    }

    #[test]
    fn omits_absent_summary() {
        let replay = HandoffReplay {
            packet_id: "pkt-2".into(),
            covered_from: 1,
            covered_to: 1,
            summary: None,
            messages: Vec::new(),
        };
        let text = render_replay(&replay);
        assert!(!text.contains("<summary>"));
        assert!(text.ends_with("</akort-handoff>"));
    }
}
