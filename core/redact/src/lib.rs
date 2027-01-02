//! Secret redaction rules: one set of rules for text, and one entry point per use.
//!
//! | use | entry point |
//! |---|---|
//! | kernel and everything that reads its bearers | [`redact_bearers`], [`bearer_spans`] |
//! | external MCP servers | [`KnownValues::redact`] |
//! | evals | [`KnownValues::redact_with_shapes`] |
//! | imported sessions | [`redact_imported_text`], which adds to [`redact_session_text`] |
//! | browser captures | [`is_sensitive_header`], [`redact_header`], [`redact_url`] |
//!
//! # The rule for imported sessions
//!
//! 1. [`redact_session_text`] runs first and unchanged. A second pass over its output only hides more, so nothing
//!    that the first one hides can show. Each secret is replaced by `[redacted]`.
//! 2. A name that means a secret has a value if a colon, an equals sign or, after a flag, a blank follows it on its
//!    line; quotes around the name and blanks before the sign change nothing, and a quoted text that holds a sign
//!    or a line end is no name but a place without proof.
//! 3. A value in quotes ends at its own unescaped closing quote if a space, the end of the line or one of `,` `;`
//!    `}` `]` `)` follows; behind a quoted name with a colon only the end of the line, `,` `}` or `]` after any
//!    blanks counts.
//! 4. A value whose closing quote proves nothing, is missing, or closes a name itself is a place without proof.
//! 5. A value without quotes ends with its line, whatever stands there, and so does the value of a cookie or
//!    authorization header, with or without quotes.
//! 6. A value that goes on below its line is a place without proof: it opens `{` or `[`, starts below its name, or
//!    has lines below that are indented deeper or a block sign; only a quoted name takes a value directly from the
//!    next line, and a next line with another name that is not indented deeper is no value.
//! 7. These stay readable: an empty value with or without a comment, `null`, `true`, `false`, `{}` and `[]` as the
//!    whole value after a colon, and, if the colon has no space after it or the sign has a blank before it, the
//!    common words for types, literals and rights, a path, a number of one or two digits, a count of tokens, a
//!    format mark, rights such as `secretsmanager:GetSecretValue`, and the quote that closes a text around the name;
//!    so does what follows a flag if it starts with `-`.
//! 8. In valid JSON each decoded string is judged on its own; broken JSON is plain text.
//! 9. A private key, PGP included, ends only at its own closing line that stands alone; otherwise it is a place
//!    without proof, and a closing line without its key hides everything before it.
//! 10. Everything behind a place without proof is hidden and the text is incomplete. It is also incomplete if the
//!     first pass says so, and then the end need not be hidden.
//!
//! This also hides harmless text. That is the price and not a mistake: a rule that spares `see` also shows
//! `letmein`. `[redacted]` marks each such place.
//!
//! | kind | text | shown as |
//! |---|---|---|
//! | the rest of a command | `API_KEY=x --password y count=42` | `API_KEY=[redacted]` |
//! | a comment | `password: x # comment` | `password: [redacted]` |
//! | a call | `connect(password=x).await;` | `connect(password=[redacted]` |
//! | a condition | `if(token=x)return y` | `if(token=[redacted]` |
//! | a header in a command | `-H "Cookie:a=1; b=2" url` | `-H "Cookie:[redacted]` |
//! | a URL | `?token=x&page=2` | `?token=[redacted]` |
//! | markup | `<label>Password:</label> **b**` | `<label>Password:[redacted]` |
//! | a line end in a string | `printf("password:\n")` | `printf("password:[redacted]` |
//! | own types, members, image tags | `token:AuthToken`, `auth-token:1.2.3` | `token:[redacted]` and so on |
//! | code | `let token = next();` | `let token = [redacted]` |
//! | prose | `password:see the wiki` | `password:[redacted]` |
//! | a word behind a token | `ghp_abcdefgh1: works` | `[redacted]: [redacted]` |
//! | a message after a colon | `Here is the password:`, then a line | all after the colon is hidden, the text is incomplete |
//!
//! # Known limits
//!
//! Each has an exact test, `review::limit_*`, but for the work. A part of a secret can show in these:
//!
//! | text | what shows | why |
//! |---|---|---|
//! | `PASSWORD=made\` or `password: Bearer`, then `up`; the same with another scheme, `password:api-key` | `up` | the first pass hides the sign that the value goes on; other schemes are also ordinary words |
//! | `password: x token: "a`, then `up" b` | `up" b` | the same with a quote that opens on a hidden line |
//! | `secrets={`, then a line without an indent | that line | the same with a bracket; a deeper line is hidden |
//! | `password:x`, then `# log {` and deeper lines of a valid object | the object | the first pass writes it on one line |
//! | a key in JSON with a wrong closing line, if a sign of its header is written as an escape such as `\u002d` | what follows that line | the closing line is checked in the whole text, not in each string |
//! | two opening lines of keys on one line, and the closing line of the first | what follows that line | the first pass sees one key |
//! | `password:string.made-up` | all of it | it looks like a type in code |
//! | `ask('a\') password:' made-up'` | ` made-up` | the quote behind the name looks like the end of the text around it |
//! | `{"password":"my", secret"}` | ` secret"` | it looks like two members of an object that was cut off |
//! | `password: "my" secret"` | ` secret"` | only a wrongly written value looks like that |
//! | `password = "made" +`, then `"up"` | `"up"` | a secret written in pieces in code |
//! | `password: # made-up` | the whole line | behind an empty value this is a comment |
//!
//! Others show nothing. A private key inside of a JSON object hides all behind it, and so does the quote of
//! `ask('{"a":1} password:') ok`. A JSON string that ends in an escaped quote can count as complete although its value
//! never closed. The work of both passes grows with the square of the length, for texts such as `password:x ` again and
//! again on one line, so a text of more than 256 KiB is not checked: the answer is [`TooLong`], without any text.

mod additions;
mod bearer;
mod browser;
mod fields;
mod imported;
mod matcher;
mod names;
mod scan;
mod session;
mod shapes;
mod spans;
mod values;

pub use bearer::{BearerPrefixes, bearer_spans, is_bearer_char, redact_bearers};
pub use browser::{is_sensitive_header, redact_header, redact_url};
pub use imported::{ImportedText, TooLong, redact_imported_text};
pub use names::{is_secret_variable, is_sensitive_field};
pub use session::{Scrubbed, redact_session_text};
pub use values::KnownValues;

/// What stands in place of a secret in transcripts, tool outputs and errors.
pub const REDACTED: &str = "[redacted]";
/// What stands in place of a secret in eval reports and browser captures.
pub const REDACTED_UPPERCASE: &str = "[REDACTED]";
