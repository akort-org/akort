//! Matching a settings search: every word has to be found, whatever its case or accents.

use icu_normalizer::DecomposingNormalizerBorrowed;

const DECOMPOSE: DecomposingNormalizerBorrowed<'static> = DecomposingNormalizerBorrowed::new_nfd();

const TITLE_WORD: u32 = 10;
const TITLE_PART: u32 = 5;
const LOCATION_WORD: u32 = 4;
const SYNONYM_WORD: u32 = 3;
const TITLE_BEGINS: u32 = 20;
const TITLE_IS: u32 = 100;
/// Above a title that begins with the query: what needs attention comes first.
const URGENT: u32 = 25;
/// Shorter parts of a word are in almost every title.
const MIN_PART: usize = 3;

/// Lower case without accents: "Ölçüm" and "olcum" read the same.
pub(super) fn fold(text: &str) -> String {
    if text.is_ascii() {
        return text.to_ascii_lowercase();
    }
    DECOMPOSE
        .normalize_iter(text.chars())
        .filter(|c| !matches!(c, '\u{300}'..='\u{36f}'))
        .flat_map(char::to_lowercase)
        .map(|c| match c {
            'ı' => 'i',
            'ł' => 'l',
            'ø' => 'o',
            'đ' => 'd',
            c => c,
        })
        .collect()
}

/// What a search is compared with; the texts are folded here.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Texts<'a> {
    pub(super) title: &'a str,
    pub(super) location: &'a str,
    pub(super) synonyms: &'a str,
    pub(super) urgent: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Query {
    whole: String,
    words: Vec<String>,
}

fn begins_word(text: &str, word: &str) -> bool {
    text.match_indices(word)
        .any(|(at, _)| !text[..at].ends_with(char::is_alphanumeric))
}

impl Query {
    /// `None` for a blank search.
    pub(super) fn parse(raw: &str) -> Option<Self> {
        let folded = fold(raw);
        let words: Vec<String> = folded.split_whitespace().map(str::to_owned).collect();
        (!words.is_empty()).then(|| Self {
            whole: words.join(" "),
            words,
        })
    }

    /// How well every word is found, or `None` when one is not.
    pub(super) fn score(&self, texts: Texts<'_>) -> Option<u32> {
        let title = fold(texts.title);
        let (mut location, mut synonyms) = (None, None);
        let mut score = 0;
        let mut all_in_title = true;
        for word in &self.words {
            score += if begins_word(&title, word) {
                TITLE_WORD
            } else if word.len() >= MIN_PART && title.contains(word.as_str()) {
                TITLE_PART
            } else {
                all_in_title = false;
                let location: &String = location.get_or_insert_with(|| fold(texts.location));
                if begins_word(location, word) {
                    LOCATION_WORD
                } else {
                    let synonyms: &String = synonyms.get_or_insert_with(|| fold(texts.synonyms));
                    if !begins_word(synonyms, word) {
                        return None;
                    }
                    SYNONYM_WORD
                }
            };
        }
        if title == self.whole {
            score += TITLE_IS;
        }
        if title.starts_with(&self.whole) {
            score += TITLE_BEGINS;
        }
        if texts.urgent && all_in_title {
            score += URGENT;
        }
        Some(score)
    }

    /// Whether a word of the search is in `names`, such as a role or a model.
    pub(super) fn names(&self, names: &str) -> bool {
        let names = fold(names);
        self.words.iter().any(|word| begins_word(&names, word))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn score(query: &str, title: &str, location: &str, synonyms: &str) -> Option<u32> {
        Query::parse(query)?.score(Texts {
            title,
            location,
            synonyms,
            urgent: false,
        })
    }

    #[test]
    fn case_and_accents_make_no_difference() {
        for (text, folded) in [
            ("Codex Studio", "codex studio"),
            ("Ölçüm Şube", "olcum sube"),
            ("İstanbul ışık", "istanbul isik"),
            ("Café Łódź", "cafe lodz"),
        ] {
            assert_eq!(fold(text), folded);
        }
        assert!(score("SUBE", "Şube", "Projects", "").is_some());
        assert!(score("şube", "Sube", "Projects", "").is_some());
    }

    #[test]
    fn every_word_has_to_be_found_somewhere() {
        let find = |query| score(query, "Release channel", "App / Updates", "stable beta");
        for found in ["channel", "beta channel", "updates stable", "  release  "] {
            assert!(find(found).is_some(), "{found}");
        }
        for missing in ["channel theme", "theme", "able"] {
            assert_eq!(find(missing), None, "{missing}");
        }
        assert_eq!(Query::parse("  "), None);
        assert!(score("gpt-5", "Keep quota free for GPT-5", "", "").is_some());
    }

    #[test]
    fn better_matches_score_higher() {
        let exact = score("models", "Models", "Settings", "");
        let begins = score("models", "Models in use", "", "");
        let word = score("models", "Switch models", "", "");
        let part = score("models", "Supermodels", "", "");
        let place = score("models", "Route chain", "Models / Lead", "");
        let synonym = score("models", "Compare", "", "models");
        let ranks = [exact, begins, word, part, place, synonym];
        assert!(ranks.iter().all(Option::is_some));
        assert!(ranks.is_sorted_by(|a, b| a > b), "{ranks:?}");
    }

    #[test]
    fn trouble_comes_first_only_when_its_title_is_what_was_searched() {
        let query = |raw: &str, urgent| {
            Query::parse(raw).and_then(|query| {
                query.score(Texts {
                    title: "Codex Studio is out of quota",
                    location: "Accounts / Codex",
                    urgent,
                    ..Texts::default()
                })
            })
        };
        assert!(query("quota", true) > score("quota", "Quota left on each account", "", ""));
        assert_eq!(query("accounts", true), query("accounts", false));
    }

    #[test]
    fn a_search_names_a_role_or_model_only_by_its_own_words() {
        let query = |raw| Query::parse(raw).expect("words");
        assert!(query("quota opus").names("Implementer Claude Opus"));
        assert!(!query("quota").names("Implementer Claude Opus"));
    }
}
