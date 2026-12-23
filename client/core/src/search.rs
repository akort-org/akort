use crate::v1::SearchKind;

/// Resolves a ⌘K scope prefix (`>`, `@`, `#`, `/`, `~`) to search kinds; no prefix searches every kind.
pub fn parse_query(raw: &str) -> (String, Vec<SearchKind>) {
    let trimmed = raw.trim_start();
    let mut chars = trimmed.chars();
    let kinds = match chars.next() {
        Some('>') => vec![SearchKind::Command],
        Some('@') => vec![SearchKind::Agent],
        Some('#') => vec![SearchKind::Pr],
        Some('/') => vec![
            SearchKind::Setting,
            SearchKind::Harness,
            SearchKind::Model,
            SearchKind::Pool,
            SearchKind::Account,
        ],
        Some('~') => vec![SearchKind::Mission, SearchKind::Stage, SearchKind::Request],
        _ => return (trimmed.trim().to_owned(), Vec::new()),
    };
    (chars.as_str().trim().to_owned(), kinds)
}
