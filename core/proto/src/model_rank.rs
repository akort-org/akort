//! Which model to offer first when nobody chose one; the daemon and the desktop share this order.

use std::cmp::Reverse;

/// Best first. Premium comes last: a top-price model is never the unasked default while another one is offered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum ModelTier {
    Flagship,
    Standard,
    Small,
    Unknown,
    Premium,
}

/// Sorts ascending, best default first.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct DefaultModelRank {
    place: usize,
    tier: ModelTier,
    version: Reverse<Vec<u32>>,
    /// Opus before Sonnet of the same version.
    family: u8,
}

/// Models in `preferred` keep that order; the others follow by tier, then newest version. Break ties by key.
pub fn default_model_rank(preferred: &[&str], model_key: &str) -> DefaultModelRank {
    let name = model_key.rsplit('/').next().unwrap_or(model_key);
    let name = name.to_ascii_lowercase();
    let words: Vec<&str> = name
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect();
    let version = version_of(&words);
    let place = preferred.iter().position(|key| *key == model_key);
    DefaultModelRank {
        place: place.unwrap_or(preferred.len()),
        tier: tier_of(&words, &version),
        version: Reverse(version),
        family: u8::from(words.contains(&"sonnet")),
    }
}

fn tier_of(words: &[&str], version: &[u32]) -> ModelTier {
    let has = |names: &[&str]| words.iter().any(|word| names.contains(word));
    let plain_gpt = words.first() == Some(&"gpt")
        && !version.is_empty()
        && words[1..].iter().all(|word| is_number(word));
    if has(&["fable", "astra"]) {
        ModelTier::Premium
    } else if has(&["haiku", "luna", "mini", "nano"]) {
        ModelTier::Small
    } else if has(&["terra"]) {
        ModelTier::Standard
    } else if has(&["opus", "sonnet", "sol"]) || plain_gpt {
        ModelTier::Flagship
    } else {
        ModelTier::Unknown
    }
}

fn is_number(word: &str) -> bool {
    word.bytes().all(|byte| byte.is_ascii_digit())
}

/// The first run of short numbers; a longer number is a release date.
fn version_of(words: &[&str]) -> Vec<u32> {
    let part = |word: &&str| {
        (word.len() <= 2)
            .then(|| word.parse::<u32>().ok())
            .flatten()
    };
    words
        .iter()
        .skip_while(|word| part(word).is_none())
        .map_while(part)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sorted(preferred: &[&str], keys: &[&'static str]) -> Vec<&'static str> {
        let mut keys = keys.to_vec();
        keys.sort_by_key(|key| (default_model_rank(preferred, key), *key));
        keys
    }

    #[test]
    fn unlisted_models_go_by_tier_and_then_by_number_not_by_name() {
        for best_first in [
            &[
                "claude-opus-5-10",
                "claude-opus-5-7",
                "claude-sonnet-5-7",
                "claude-opus-5-20260101",
                "claude-haiku-5-5",
                "claude-next-1",
                "claude-fable-5-2",
            ][..],
            &[
                "gpt-7",
                "gpt-6.10-sol",
                "gpt-6.4-sol",
                "gpt-6.5-terra",
                "gpt-7-mini",
                "gpt-6-luna",
                "gpt-6.3-astra",
            ],
            &[
                "anthropic/claude-opus-5-7[1m]",
                "anthropic/claude-fable-5-2",
            ],
        ] {
            let mut shuffled = best_first.to_vec();
            shuffled.sort_unstable();
            assert_eq!(sorted(&[], &shuffled), best_first);
        }
    }

    #[test]
    fn the_preferred_order_wins_over_the_tier() {
        let keys = ["claude-opus-5-7", "claude-haiku-5-5", "claude-fable-5-2"];
        let expected = ["claude-haiku-5-5", "claude-opus-5-7", "claude-fable-5-2"];
        assert_eq!(sorted(&["claude-haiku-5-5"], &keys), expected);
    }
}
