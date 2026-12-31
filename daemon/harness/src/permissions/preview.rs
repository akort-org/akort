//! What a card shows of a call: masked, short, and never cut without saying so.

use akort_daemon_kernel::redact::redact_bearers;
use akort_providers::permission::{PermissionAsk, ToolEffect};
use serde_json::Value;

pub(super) const PREVIEW_BYTES: usize = 2 * 1024;
/// Room for the note about what is missing, whatever its number.
const NOTE_BYTES: usize = 48;
const TOOL_BYTES: usize = 200;

/// The command alone if the rest of the input is only its description, else the whole input.
pub(super) fn of_input(ask: &PermissionAsk) -> String {
    let command = match ask.effect {
        ToolEffect::Execute => plain_command(&ask.input_json),
        _ => None,
    };
    cut(command.as_deref().unwrap_or(&ask.input_json))
}

/// `None` when showing only the command would hide another argument from the owner.
fn plain_command(input_json: &str) -> Option<String> {
    let Ok(Value::Object(input)) = serde_json::from_str(input_json) else {
        return None;
    };
    let known = |field: &String| field == "command" || field == "description";
    let command = input.get("command")?.as_str()?;
    input.keys().all(known).then(|| command.to_owned())
}

fn cut(text: &str) -> String {
    let text = redact_bearers(text);
    if text.len() <= PREVIEW_BYTES {
        return text.into_owned();
    }
    let kept = text.floor_char_boundary(PREVIEW_BYTES - NOTE_BYTES);
    let missing = text.len() - kept;
    format!("{}\n[{missing} more bytes not shown]", &text[..kept])
}

pub(super) fn tool_name(tool: &str) -> String {
    let tool = redact_bearers(tool);
    if tool.len() <= TOOL_BYTES {
        return tool.into_owned();
    }
    format!("{}…", &tool[..tool.floor_char_boundary(TOOL_BYTES)])
}
