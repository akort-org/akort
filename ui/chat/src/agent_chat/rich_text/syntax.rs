//! Syntax highlighting of one line of code.

use super::*;

fn tokenize_identifier(line: &str, start: usize) -> usize {
    let mut end = start;
    for (rel, ch) in line[start..].char_indices() {
        if ch.is_alphanumeric() || ch == '_' {
            end = start + rel + ch.len_utf8();
        } else {
            break;
        }
    }
    end
}

fn language_family(language: Option<&str>) -> &'static str {
    match language.unwrap_or("").trim().to_ascii_lowercase().as_str() {
        "rust" | "rs" => "rust",
        "ts" | "tsx" | "typescript" => "typescript",
        "js" | "jsx" | "javascript" | "mjs" | "cjs" => "javascript",
        "py" | "python" => "python",
        "go" | "golang" => "go",
        "json" => "json",
        "toml" => "toml",
        "yaml" | "yml" => "yaml",
        "sql" => "sql",
        "bash" | "sh" | "shell" | "zsh" => "bash",
        "css" => "css",
        _ => "plain",
    }
}

fn is_keyword(family: &str, word: &str) -> bool {
    match family {
        "rust" => matches!(
            word,
            "fn" | "let"
                | "mut"
                | "pub"
                | "use"
                | "mod"
                | "struct"
                | "enum"
                | "impl"
                | "trait"
                | "for"
                | "in"
                | "while"
                | "loop"
                | "match"
                | "if"
                | "else"
                | "return"
                | "break"
                | "continue"
                | "where"
                | "async"
                | "await"
                | "move"
                | "const"
                | "static"
                | "unsafe"
                | "extern"
                | "crate"
                | "super"
                | "self"
                | "as"
                | "ref"
                | "type"
                | "dyn"
                | "true"
                | "false"
                | "Some"
                | "None"
                | "Ok"
                | "Err"
        ),
        "typescript" | "javascript" => matches!(
            word,
            "const"
                | "let"
                | "var"
                | "function"
                | "return"
                | "if"
                | "else"
                | "for"
                | "while"
                | "do"
                | "switch"
                | "case"
                | "break"
                | "continue"
                | "class"
                | "extends"
                | "new"
                | "this"
                | "super"
                | "import"
                | "export"
                | "from"
                | "default"
                | "async"
                | "await"
                | "try"
                | "catch"
                | "finally"
                | "throw"
                | "typeof"
                | "instanceof"
                | "in"
                | "of"
                | "interface"
                | "type"
                | "enum"
                | "implements"
                | "public"
                | "private"
                | "protected"
                | "readonly"
                | "static"
                | "void"
                | "null"
                | "undefined"
                | "true"
                | "false"
                | "as"
                | "is"
                | "keyof"
                | "yield"
                | "delete"
        ),
        "python" => matches!(
            word,
            "def"
                | "class"
                | "return"
                | "if"
                | "elif"
                | "else"
                | "for"
                | "while"
                | "in"
                | "not"
                | "and"
                | "or"
                | "is"
                | "None"
                | "True"
                | "False"
                | "import"
                | "from"
                | "as"
                | "with"
                | "try"
                | "except"
                | "finally"
                | "raise"
                | "lambda"
                | "yield"
                | "async"
                | "await"
                | "pass"
                | "break"
                | "continue"
                | "global"
                | "nonlocal"
                | "assert"
                | "del"
                | "match"
                | "case"
        ),
        "go" => matches!(
            word,
            "func"
                | "package"
                | "import"
                | "var"
                | "const"
                | "type"
                | "struct"
                | "interface"
                | "map"
                | "chan"
                | "go"
                | "defer"
                | "return"
                | "if"
                | "else"
                | "for"
                | "range"
                | "switch"
                | "case"
                | "default"
                | "break"
                | "continue"
                | "select"
                | "fallthrough"
                | "goto"
                | "nil"
                | "true"
                | "false"
        ),
        "json" | "toml" => matches!(word, "true" | "false" | "null"),
        "yaml" => matches!(
            word,
            "true" | "false" | "null" | "yes" | "no" | "on" | "off"
        ),
        "sql" => matches!(
            word.to_ascii_uppercase().as_str(),
            "SELECT"
                | "FROM"
                | "WHERE"
                | "INSERT"
                | "INTO"
                | "VALUES"
                | "UPDATE"
                | "SET"
                | "DELETE"
                | "CREATE"
                | "TABLE"
                | "ALTER"
                | "DROP"
                | "INDEX"
                | "JOIN"
                | "LEFT"
                | "RIGHT"
                | "INNER"
                | "OUTER"
                | "ON"
                | "AND"
                | "OR"
                | "NOT"
                | "NULL"
                | "AS"
                | "ORDER"
                | "BY"
                | "GROUP"
                | "HAVING"
                | "LIMIT"
                | "OFFSET"
                | "DISTINCT"
                | "UNION"
                | "ALL"
                | "PRIMARY"
                | "KEY"
                | "FOREIGN"
                | "REFERENCES"
                | "DEFAULT"
                | "CASE"
                | "WHEN"
                | "THEN"
                | "ELSE"
                | "END"
        ),
        "bash" => matches!(
            word,
            "if" | "then"
                | "else"
                | "elif"
                | "fi"
                | "for"
                | "in"
                | "do"
                | "done"
                | "while"
                | "until"
                | "case"
                | "esac"
                | "function"
                | "return"
                | "local"
                | "export"
                | "echo"
                | "exit"
                | "set"
                | "unset"
                | "readonly"
                | "source"
        ),
        _ => false,
    }
}

fn is_type_word(word: &str) -> bool {
    if matches!(
        word,
        "i8" | "i16"
            | "i32"
            | "i64"
            | "i128"
            | "u8"
            | "u16"
            | "u32"
            | "u64"
            | "u128"
            | "f32"
            | "f64"
            | "usize"
            | "isize"
            | "bool"
            | "str"
            | "void"
            | "number"
            | "string"
            | "boolean"
            | "any"
            | "unknown"
    ) {
        return true;
    }
    word.chars().next().is_some_and(|c| c.is_uppercase())
}

fn comment_prefix(family: &str) -> &'static str {
    match family {
        "python" | "bash" | "yaml" | "toml" => "#",
        "sql" => "--",
        _ => "//",
    }
}

fn scans_block_comments(family: &str) -> bool {
    matches!(family, "rust" | "typescript" | "javascript" | "go" | "css")
}

pub fn highlight_code_line(
    language: Option<&str>,
    line: &str,
) -> Vec<(Range<usize>, SyntaxTokenKind)> {
    let family = language_family(language);
    let comment = comment_prefix(family);
    let mut tokens = Vec::new();
    let mut i = 0usize;
    while i < line.len() {
        let ch = line[i..].chars().next().unwrap();
        if ch.is_whitespace() {
            i += ch.len_utf8();
            continue;
        }
        if line[i..].starts_with(comment) {
            tokens.push((i..line.len(), SyntaxTokenKind::Comment));
            break;
        }
        if scans_block_comments(family)
            && line[i..].starts_with("/*")
            && let Some(end) = line[i + 2..].find("*/")
        {
            let finish = i + 2 + end + 2;
            tokens.push((i..finish, SyntaxTokenKind::Comment));
            i = finish;
            continue;
        }
        if family == "css" && ch == '@' {
            let end = tokenize_identifier(line, i + 1);
            let finish = end.max(i + 1);
            tokens.push((i..finish, SyntaxTokenKind::Keyword));
            i = finish;
            continue;
        }
        if family == "css" && ch == '#' {
            let mut end = i + 1;
            while end < line.len() {
                let c = line[end..].chars().next().unwrap();
                if c.is_ascii_hexdigit() {
                    end += c.len_utf8();
                } else {
                    break;
                }
            }
            if end > i + 1 {
                tokens.push((i..end, SyntaxTokenKind::Number));
                i = end;
                continue;
            }
        }
        if ch == '"' || ch == '\'' || (ch == '`' && family != "rust" && family != "python") {
            if ch == '\''
                && family == "rust"
                && let Some(next) = line[i + 1..].chars().next()
                && next.is_alphabetic()
                && !line[i + 1 + next.len_utf8()..].starts_with('\'')
            {
                i += 1;
                continue;
            }
            let start = i;
            i += ch.len_utf8();
            let mut escaped = false;
            while i < line.len() {
                let c = line[i..].chars().next().unwrap();
                i += c.len_utf8();
                if escaped {
                    escaped = false;
                    continue;
                }
                if c == '\\' {
                    escaped = true;
                    continue;
                }
                if c == ch {
                    break;
                }
            }
            tokens.push((start..i, SyntaxTokenKind::String));
            continue;
        }
        if ch.is_ascii_digit() {
            let start = i;
            i += 1;
            while i < line.len() {
                let c = line[i..].chars().next().unwrap();
                if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | 'x' | 'X') {
                    i += c.len_utf8();
                } else {
                    break;
                }
            }
            tokens.push((start..i, SyntaxTokenKind::Number));
            continue;
        }
        if ch.is_alphabetic() || ch == '_' {
            let end = tokenize_identifier(line, i);
            let word = &line[i..end];
            if is_keyword(family, word) {
                tokens.push((i..end, SyntaxTokenKind::Keyword));
            } else if is_type_word(word) {
                tokens.push((i..end, SyntaxTokenKind::Type));
            }
            i = end;
            continue;
        }
        i += ch.len_utf8();
    }
    tokens
}

pub(super) fn highlight_style_for(kind: SyntaxTokenKind) -> HighlightStyle {
    let color = match kind {
        SyntaxTokenKind::Keyword => theme::ACCENT,
        SyntaxTokenKind::String => theme::BRAND,
        SyntaxTokenKind::Comment => theme::TERTIARY,
        SyntaxTokenKind::Number => AgentState::Running.color(),
        SyntaxTokenKind::Type => theme::FOCUS,
    };
    HighlightStyle {
        color: Some(color.hsla()),
        ..Default::default()
    }
}
