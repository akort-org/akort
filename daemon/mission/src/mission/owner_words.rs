//! `asked_messages`: the record of the owner's own words. The transcript records the conversation; never merge the two.

use akort_daemon_kernel::identity::ActorKind;
use akort_daemon_kernel::redact::redact_bearers;
use akort_proto::v1::{self, IssueCode};
use rusqlite::{Connection, params};

use crate::error::{Rejection, issue};
use crate::storage::Tx;

const MIN_QUOTED_WORDS: usize = 3;
const MAX_QUOTE_BYTES: usize = 2_000;

/// The owner, at the desktop or on a paired device.
pub fn is_owner(kind: &ActorKind) -> bool {
    matches!(kind, ActorKind::Owner | ActorKind::Device)
}

fn unwritable(error: rusqlite::Error) -> Rejection {
    tracing::error!(%error, "the owner's words could not be recorded");
    issue(IssueCode::Unsupported)
}

/// Whether the owner sent the command of this transaction.
pub(super) fn from_owner(tx: &Tx) -> bool {
    tx.sender.is_some_and(is_owner)
}

/// Records `text` if the owner sent this command; the same text has one unused row per mission, the same message one in all. `message_id` is its staged body.
pub fn record(
    tx: &mut Tx,
    mission_id: &str,
    message_id: Option<&str>,
    text: &str,
) -> Result<(), Rejection> {
    insert(tx, mission_id, message_id, text, false)
}

/// Records what the owner wrote about each quoted passage, never the passage: that is an agent's text.
pub(super) fn record_comments(
    tx: &mut Tx,
    mission_id: &str,
    message_id: &str,
    citations: &[v1::MessageCitation],
) -> Result<(), Rejection> {
    for citation in citations {
        insert(tx, mission_id, Some(message_id), &citation.comment, true)?;
    }
    Ok(())
}

fn insert(
    tx: &mut Tx,
    mission_id: &str,
    message_id: Option<&str>,
    text: &str,
    is_comment: bool,
) -> Result<(), Rejection> {
    // Known limit: "Assign to" in the Land view sends a copy of a finding's text as the owner, so that text counts too.
    if !from_owner(tx) || text.trim().is_empty() {
        return Ok(());
    }
    let item_id = tx.next_id("asked");
    tx.sql
        .execute(
            "INSERT INTO asked_messages (item_id, mission_id, message_id, is_comment, body)
             SELECT ?1, ?2, ?3, ?4, ?5
             WHERE NOT EXISTS (
               SELECT 1 FROM asked_messages
               WHERE mission_id = ?2 AND body = ?5 AND (request_id IS NULL OR message_id = ?3))",
            params![
                item_id,
                mission_id,
                message_id,
                is_comment,
                redact_bearers(text)
            ],
        )
        .map(drop)
        .map_err(unwritable)
}

/// The owner replaced the queued body `from` with `to`; its comments stay. After an agent's edit no row names `from`.
pub(super) fn follow_edit(
    tx: &mut Tx,
    mission_id: &str,
    from: &str,
    to: &str,
    text: &str,
) -> Result<(), Rejection> {
    if !from_owner(tx) || from == to {
        return Ok(());
    }
    let named =
        "SELECT EXISTS (SELECT 1 FROM asked_messages WHERE mission_id = ?1 AND message_id = ?2)";
    let is_named: bool = tx
        .sql
        .query_row(named, params![mission_id, from], |row| row.get(0))
        .map_err(unwritable)?;
    if !is_named {
        return Ok(());
    }
    tx.sql
        .execute(
            "UPDATE asked_messages SET message_id = ?3
             WHERE mission_id = ?1 AND message_id = ?2 AND is_comment = 1 AND request_id IS NULL",
            params![mission_id, from, to],
        )
        .map_err(unwritable)?;
    withdraw(tx, mission_id, from)?;
    record(tx, mission_id, Some(to), text)
}

/// The owner took the message `message_id` back, its comments too; a used row stays, because a plan step points to it.
pub(super) fn withdraw(tx: &Tx, mission_id: &str, message_id: &str) -> Result<(), Rejection> {
    if !from_owner(tx) {
        return Ok(());
    }
    tx.sql
        .execute(
            "DELETE FROM asked_messages WHERE mission_id = ?1 AND message_id = ?2 AND request_id IS NULL",
            params![mission_id, message_id],
        )
        .map(drop)
        .map_err(unwritable)
}

/// Why a quote does not count.
#[derive(Debug)]
pub enum Refusal {
    TooShort,
    TooLong,
    NotFound,
    AlreadyUsed,
    Unreadable(rusqlite::Error),
    NotMarked(rusqlite::Error),
}

impl Refusal {
    pub fn reason(&self) -> &'static str {
        match self {
            Self::TooShort => "the quote has fewer than three words",
            Self::TooLong => "the quote is longer than 2,000 bytes; quote only the part that asks",
            Self::NotFound => "the quote is not in a message the owner wrote in this mission",
            Self::AlreadyUsed => "the quoted message was already used for an earlier plan change",
            Self::Unreadable(_) => "the owner's messages could not be read",
            Self::NotMarked(_) => "the quoted message could not be marked as used",
        }
    }
}

impl From<rusqlite::Error> for Refusal {
    fn from(error: rusqlite::Error) -> Self {
        Self::Unreadable(error)
    }
}

/// The mission's newest unused row that holds the whole `quote`, as whole words in the same order. Writes nothing.
pub fn find_quoted(sql: &Connection, mission_id: &str, quote: &str) -> Result<String, Refusal> {
    if quote.len() > MAX_QUOTE_BYTES {
        return Err(Refusal::TooLong);
    }
    let quoted = words(quote);
    if quoted.len().min(certain_words(quote)) < MIN_QUOTED_WORDS {
        return Err(Refusal::TooShort);
    }
    // Reads every row of the mission: measured 4 ms for 300 messages of 1 KB and 27 ms for 2,000, once per quoted change.
    let mut stmt = sql.prepare_cached(
        "SELECT item_id, body, request_id IS NOT NULL FROM asked_messages
         WHERE mission_id = ?1 ORDER BY rowid DESC",
    )?;
    let mut rows = stmt.query([mission_id])?;
    let mut refusal = Refusal::NotFound;
    while let Some(row) = rows.next()? {
        let body = words(&row.get::<_, String>(1)?);
        if !body.windows(quoted.len()).any(|run| run == quoted) {
            continue;
        }
        if !row.get::<_, bool>(2)? {
            return Ok(row.get(0)?);
        }
        refusal = Refusal::AlreadyUsed;
    }
    Err(refusal)
}

/// Spends the row `item_id` on the plan change `request_id`; a row counts for one change only.
pub fn use_up(sql: &Connection, item_id: &str, request_id: &str) -> Result<(), Refusal> {
    let marked = sql
        .execute(
            "UPDATE asked_messages SET request_id = ?2 WHERE item_id = ?1 AND request_id IS NULL",
            params![item_id, request_id],
        )
        .map_err(Refusal::NotMarked)?;
    match marked {
        0 => Err(Refusal::AlreadyUsed),
        _ => Ok(()),
    }
}

/// The words without capitals, punctuation and combining accents. All four Turkish i letters become one.
fn words(text: &str) -> Vec<String> {
    // Known limit: a Greek final sigma or a composed beside a decomposed accent can hide a match.
    let mut folded = String::with_capacity(text.len());
    for letter in text.chars() {
        match letter {
            '\'' | '\u{2019}' => {}
            _ if is_accent(letter) => {}
            'İ' | 'I' | 'ı' => folded.push('i'),
            _ => folded.extend(letter.to_lowercase()),
        }
    }
    let words = folded.split(|letter: char| !letter.is_alphanumeric());
    words
        .filter(|word| !word.is_empty())
        .map(str::to_owned)
        .collect()
}

/// How many words `text` has at least. [`words`] also splits at the marks of some scripts, so one Hindi word can be three there.
fn certain_words(text: &str) -> usize {
    let has_letter = |word: &&str| {
        word.chars()
            .any(|sign| sign.is_alphanumeric() && !is_accent(sign))
    };
    text.split(separates).filter(has_letter).count()
}

fn is_accent(sign: char) -> bool {
    matches!(sign, '\u{300}'..='\u{36f}')
}

/// Spaces and common punctuation, full-width forms included for texts without spaces.
fn separates(sign: char) -> bool {
    let is_word = sign.is_alphanumeric();
    !is_word && (sign.is_ascii() || sign.is_whitespace())
        || matches!(sign, '،' | '؛' | '؟' | '।' | '\u{2010}'..='\u{205f}' | '\u{3000}'..='\u{3020}' | '\u{ff01}'..='\u{ff0f}' | '\u{ff1a}'..='\u{ff20}')
}

#[cfg(test)]
mod tests;
