//! Notices turns that codex starts by itself. Nothing of them is shown, and the log is their only trace.

use super::*;

/// Unclaimed turns whose begin was seen: whether a message of ours is in them, and their tokens if codex names any.
#[derive(Default)]
pub(super) struct Unclaimed(HashMap<String, (bool, Option<u64>)>);

impl Unclaimed {
    pub(super) fn claimed(&mut self, turn_id: &str) {
        self.0.remove(turn_id);
    }

    /// A turn is judged when it is over: until then a message of ours may still join it and get its id.
    pub(super) fn saw(&mut self, core: &Core, turn_id: &str, event: &Value) {
        let method = str_at(event, "/method").unwrap_or_default();
        if method == "turn/started" {
            self.0.insert(turn_id.to_owned(), (false, None));
        }
        let Some((ours, tokens)) = self.0.get_mut(turn_id) else {
            return;
        };
        *ours |= str_at(event, "/params/item/type") == Some("userMessage");
        if let Some(last) = event.pointer("/params/tokenUsage/last") {
            *tokens = Some(tokens.unwrap_or(0) + u64_at(last, "/totalTokens"));
        }
        if method != "turn/completed" {
            return;
        }
        let Some((false, tokens)) = self.0.remove(turn_id) else {
            return;
        };
        let turns = core.own_turns.fetch_add(1, Ordering::Relaxed) + 1;
        // At each doubling only, so that a loop does not fill the log.
        if turns.is_power_of_two() {
            tracing::warn!(code = "codex_turn_nobody_asked_for", agent_id = %core.agent_id, conversation = %core.thread_id, turns, tokens, "codex started a turn by itself; it is not shown");
        }
    }
}
