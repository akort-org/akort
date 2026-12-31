//! The newest known content of each project design, so that a card elsewhere can tell that it is old.

use std::collections::VecDeque;

use gpui::{App, Global};

const MAX_DIGESTS: usize = 64;

/// Cache key and digest, the one published last at the end.
#[derive(Default)]
struct Digests(VecDeque<(String, String)>);

impl Global for Digests {}

/// The bundle digest that was last loaded for the project file under `cache_key` ([`super::AkDesignSource::cache_key`]).
pub fn latest_digest(cache_key: &str, cx: &App) -> Option<String> {
    let digests = cx.try_global::<Digests>()?;
    let (_, digest) = digests.0.iter().find(|(key, _)| key == cache_key)?;
    Some(digest.clone())
}

/// Call after loading a project file; whoever shows it and loads it again publishes too.
pub fn publish_digest(cache_key: String, digest: String, cx: &mut App) {
    let digests = &mut cx.default_global::<Digests>().0;
    digests.retain(|(key, _)| *key != cache_key);
    if digests.len() >= MAX_DIGESTS {
        digests.pop_front();
    }
    digests.push_back((cache_key, digest));
}

#[cfg(test)]
mod tests {
    use gpui::TestAppContext;

    use super::*;

    #[gpui::test]
    fn the_last_digest_counts_and_the_oldest_key_goes_first(cx: &mut TestAppContext) {
        cx.update(|cx| {
            assert_eq!(latest_digest("0", cx), None);
            for key in 0..MAX_DIGESTS {
                publish_digest(key.to_string(), "old".to_owned(), cx);
            }
            publish_digest("0".to_owned(), "new".to_owned(), cx);
            assert_eq!(latest_digest("0", cx).as_deref(), Some("new"));
            assert_eq!(latest_digest("1", cx).as_deref(), Some("old"));

            publish_digest("more".to_owned(), "x".to_owned(), cx);
            assert_eq!(latest_digest("1", cx), None);
            assert_eq!(latest_digest("0", cx).as_deref(), Some("new"));
        });
    }
}
