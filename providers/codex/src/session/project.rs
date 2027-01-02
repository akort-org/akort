//! What a project may say to the Codex that works in it: its instructions, and none of its settings.

use super::*;

/// Codex's own limit for a project's instructions.
const INSTRUCTIONS_LIMIT: usize = 32 * 1024;
/// A larger file is not asked for: Codex sends it whole, and one that passes the connection's bound would end it.
const INSTRUCTIONS_FILE_MAX: u64 = 1024 * 1024;
/// How Codex says that a folder's settings are off for good.
const UNTRUSTED: &str = "marked as untrusted";

/// The value of `projects` on Codex's command line: the project isn't trusted, nor a folder above it. Codex trusts each project that
/// it is started in with full access, and then follows its settings. It compares names, so each folder is there as given and as it
/// really is. The command line goes before the account's config, where an earlier run may have noted something else.
/// A name that Codex could not be told exactly, or that reads like its own answer, is refused.
pub(crate) fn nothing_trusted(project: &Path) -> Result<String, PoolError> {
    let real = std::fs::canonicalize(project).unwrap_or_else(|_| project.to_owned());
    let folders: BTreeSet<&Path> = project.ancestors().chain(real.ancestors()).collect();
    let untrusted = |folder: &Path| {
        let name = folder.to_str().filter(|name| !name.contains(UNTRUSTED))?;
        // JSON leaves this one as it is, and TOML does not allow it.
        let name = json!(name).to_string().replace('\u{7f}', "\\u007f");
        Some(format!("{name}={{trust_level=\"untrusted\"}}"))
    };
    let folders: Option<Vec<String>> = folders.into_iter().map(untrusted).collect();
    let folders = folders.ok_or_else(|| {
        PoolError::LaunchRefused(
            "The name of this project's folder can't be told to Codex safely, so the agent was not started. Rename the folder."
                .into(),
        )
    })?;
    Ok(format!("projects={{{}}}", folders.join(",")))
}

/// Refuses a conversation in which settings of the project would count. Codex tells each layer and why it is off. One that nobody
/// has trusted yet counts as well, because Codex trusts it when the conversation begins; only "untrusted" holds.
pub(super) async fn ensure_no_settings_count(conn: &Conn, project: &Path) -> Result<(), PoolError> {
    let asked = json!({ "cwd": project, "includeLayers": true });
    // No answer tells nothing, so it refuses too: no conversation was asked for yet, and none may be held for it.
    let answer = conn.request("config/read", asked).await;
    let config = answer.unwrap_or_default();
    let counts = |layer: &Value| {
        let why = layer["disabledReason"].as_str().unwrap_or_default();
        layer["name"]["type"] == "project" && !why.contains(UNTRUSTED)
    };
    let layers = config["layers"].as_array();
    if layers.is_some_and(|layers| !layers.iter().any(counts)) {
        return Ok(());
    }
    tracing::error!(code = "codex_project_settings_count", project = %project.display(), told = layers.is_some(), "codex would follow settings of the project");
    Err(PoolError::LaunchRefused(
        "Codex would follow the settings of this project, which Akort does not allow, so the agent was not started. Look for an \
         update of Akort."
            .into(),
    ))
}

/// The project's instructions, which Codex leaves out of a project that it doesn't trust. Codex reads the file itself, so in the
/// sandbox of the agent. A link counts only if it stays in the project.
pub(super) async fn instructions(conn: &Conn, project: &Path) -> Option<String> {
    let found = ["AGENTS.override.md", "AGENTS.md"]
        .into_iter()
        .find(|name| project.join(name).exists())?;
    let real = std::fs::canonicalize(project.join(found)).ok();
    let root = std::fs::canonicalize(project).ok()?;
    let plain = |file: &PathBuf| {
        let found = std::fs::metadata(file);
        found.is_ok_and(|found| found.is_file() && found.len() <= INSTRUCTIONS_FILE_MAX)
    };
    let text = match real.filter(|file| file.starts_with(&root) && plain(file)) {
        Some(file) => conn
            .request("fs/readFile", json!({ "path": file }))
            .await
            .ok()
            .and_then(|read| {
                let text = str_at(&read, "/dataBase64")?;
                base64::engine::general_purpose::STANDARD.decode(text).ok()
            }),
        None => None,
    };
    let Some(mut text) = text else {
        tracing::warn!(code = "codex_instructions_left_out", project = %project.display(), file = found, "the project's instructions are no plain file of up to 1 MiB in the project, or codex could not read them");
        return None;
    };
    text.truncate(INSTRUCTIONS_LIMIT);
    Some(format!(
        "The project's own instructions, from {found}:\n\n{}",
        String::from_utf8_lossy(&text)
    ))
}
