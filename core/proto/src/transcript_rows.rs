//! IDs of the transcript rows a live session writes: `transcript-<attempt>-<n>`, with `n` from 1.

const PREFIX: &str = "transcript-";

pub fn live_row_id(attempt: &str, n: u64) -> String {
    format!("{PREFIX}{attempt}-{n}")
}

/// The attempt and the row number; `None` for a row no live session wrote.
pub fn parse_live_row_id(id: &str) -> Option<(&str, u64)> {
    let (attempt, n) = id.strip_prefix(PREFIX)?.rsplit_once('-')?;
    if attempt.is_empty() || n.is_empty() {
        return None;
    }
    let n = n.parse::<u64>().ok().filter(|n| *n >= 1)?;
    Some((attempt, n))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_row_id_reads_back() {
        for (attempt, n) in [("a", 1), ("turn-7-2", 40), ("x", u64::MAX)] {
            assert_eq!(
                parse_live_row_id(&live_row_id(attempt, n)),
                Some((attempt, n))
            );
        }
    }

    #[test]
    fn other_ids_are_no_live_rows() {
        for id in [
            "",
            "transcript-",
            "transcript-a",
            "transcript-a-",
            "transcript--1",
            "transcript-a-0",
            "transcript-a-x",
            "transcript-a-18446744073709551616",
            "row-a-1",
        ] {
            assert_eq!(parse_live_row_id(id), None, "{id:?}");
        }
    }
}
