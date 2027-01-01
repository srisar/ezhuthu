//! Which word was meant after which other word, for letters that can be read
//! in more than one way ("puli": புலி or புளி), in
//! `%APPDATA%\ezhuthu\context.tsv`: one `previous<TAB>key<TAB>word<TAB>last
//! used` line per choice (key = the letters typed, last used = Unix seconds).
//!
//! Only letters the user has chosen different words for are kept, not
//! everything typed.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::Result;

use crate::{files, history, learned};

/// Choices kept at most; the oldest make room for new ones.
const MAX_CHOICES: usize = 20_000;

#[derive(Debug, Clone, PartialEq)]
struct Choice {
    word: String,
    last: u64,
}

#[derive(Debug, Default)]
pub struct Context {
    /// By the letters typed, then by the word before.
    choices: HashMap<String, HashMap<String, Choice>>,
}

impl Context {
    pub fn path() -> Result<PathBuf> {
        files::path("context.tsv")
    }

    pub fn load(path: &Path) -> Result<Self> {
        Ok(Self::parse(&files::read(path)?))
    }

    /// Lines that don't parse are skipped.
    fn parse(text: &str) -> Self {
        let mut context = Self::default();
        for line in text.lines().take(MAX_CHOICES) {
            let fields: Vec<&str> = line.split('\t').collect();
            if let [previous, key, word, last] = fields[..]
                && let Ok(last) = last.parse()
            {
                context.set(previous, key, word, last);
            }
        }
        context
    }

    fn set(&mut self, previous: &str, key: &str, word: &str, last: u64) -> bool {
        if !learned::valid(key, word) || !learned::valid(key, previous) {
            return false;
        }
        let choice = Choice {
            word: word.to_string(),
            last,
        };
        let after = self.choices.entry(key.to_string()).or_default();
        let old = after.insert(previous.to_string(), choice);
        old.is_none_or(|old| old.word != word)
    }

    /// The word chosen for `key` after `previous`, if any.
    pub fn get(&self, previous: &str, key: &str) -> Option<&str> {
        let choice = self.choices.get(key)?.get(previous)?;
        Some(&choice.word)
    }

    /// Records that `chosen` was inserted for `key` after `previous`, where
    /// `usual` comes first without looking at the word before. Kept only if
    /// it differs, or once any choice for `key` is. True if anything changed.
    pub fn record(&mut self, previous: &str, key: &str, chosen: &str, usual: Option<&str>) -> bool {
        if usual == Some(chosen) && !self.choices.contains_key(key) {
            return false;
        }
        let changed = self.set(previous, key, chosen, history::now());
        if changed && self.len() > MAX_CHOICES {
            self.forget_oldest();
        }
        changed
    }

    fn len(&self) -> usize {
        self.choices.values().map(HashMap::len).sum()
    }

    fn forget_oldest(&mut self) {
        let oldest = (self.choices.iter())
            .flat_map(|(key, after)| after.iter().map(move |(p, c)| (c.last, key, p)))
            .min()
            .map(|(_, key, previous)| (key.clone(), previous.clone()));
        if let Some((key, previous)) = oldest {
            self.retain(|k, p, _| k != key || p != previous);
        }
    }

    /// Keeps the choices `keep(key, previous, word)` is true for.
    fn retain(&mut self, keep: impl Fn(&str, &str, &str) -> bool) -> bool {
        let before = self.len();
        self.choices.retain(|key, after| {
            after.retain(|previous, choice| keep(key, previous, &choice.word));
            !after.is_empty()
        });
        self.len() != before
    }

    /// Forgets what was learned for `key` (it was edited in Settings).
    pub fn forget_key(&mut self, key: &str) -> bool {
        self.choices.remove(key).is_some()
    }

    /// Forgets `word` typed as `key`, and every choice made after it.
    pub fn forget_word(&mut self, key: &str, word: &str) -> bool {
        self.retain(|k, previous, w| (k, w) != (key, word) && previous != word)
    }

    /// Forgets everything.
    pub fn clear(&mut self) -> bool {
        let any = !self.choices.is_empty();
        self.choices.clear();
        any
    }

    fn to_tsv(&self) -> String {
        let mut lines: Vec<String> = (self.choices.iter())
            .flat_map(|(key, after)| {
                (after.iter()).map(move |(p, c)| format!("{p}\t{key}\t{}\t{}\n", c.word, c.last))
            })
            .collect();
        lines.sort();
        lines.concat()
    }

    /// Writes the file, or deletes it when there are no choices.
    pub fn save(&self, path: &Path) -> Result<()> {
        files::write(path, &self.to_tsv())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TIGER: &str = "புலி";
    const TAMARIND: &str = "புளி";

    #[test]
    fn the_word_before_decides_between_two_words() {
        let mut c = Context::default();
        // புலி comes first; புளி is picked after உப்பு.
        assert!(c.record("உப்பு", "puli", TAMARIND, Some(TIGER)));
        assert_eq!(c.get("உப்பு", "puli"), Some(TAMARIND));
        assert_eq!(c.get("காட்டு", "puli"), None);
        // From now on the usual word is remembered with its context too.
        assert!(c.record("காட்டு", "puli", TIGER, Some(TIGER)));
        assert_eq!(c.get("காட்டு", "puli"), Some(TIGER));
        // The latest choice wins.
        assert!(c.record("உப்பு", "puli", TIGER, Some(TIGER)));
        assert_eq!(c.get("உப்பு", "puli"), Some(TIGER));
        assert!(!c.record("உப்பு", "puli", TIGER, Some(TIGER)));
    }

    #[test]
    fn ordinary_typing_is_not_kept() {
        let mut c = Context::default();
        assert!(!c.record("என்", "amma", "அம்மா", Some("அம்மா")));
        assert!(!c.record("hello", "puli", TAMARIND, Some(TIGER)));
        assert!(!c.record("என்", "hello", "hello", Some("ஹலோ")));
        assert_eq!(c.len(), 0);
        assert!(!c.choices.contains_key("amma"));
    }

    #[test]
    fn forgets_words_removed_in_settings() {
        let mut c = Context::default();
        c.record("உப்பு", "puli", TAMARIND, Some(TIGER));
        c.record(TAMARIND, "kari", "கறி", Some("கரி"));
        c.record("என்", "pal", "பல்", Some("பால்"));
        assert!(c.forget_word("puli", TAMARIND));
        assert_eq!(c.len(), 1, "as a choice and as the word before");
        assert!(!c.forget_word("puli", TAMARIND));
        assert!(c.forget_key("pal"));
        assert_eq!(c.len(), 0);
        assert!(!c.clear());
        c.record("உப்பு", "puli", TAMARIND, Some(TIGER));
        assert!(c.clear());
        assert_eq!(c.to_tsv(), "", "the file is deleted");
    }

    #[test]
    fn makes_room_by_forgetting_the_oldest() {
        let mut c = Context::default();
        for i in 0..MAX_CHOICES {
            c.set(&format!("அ{i}"), "puli", TAMARIND, i as u64 + 1);
        }
        assert!(c.record("உப்பு", "puli", TAMARIND, Some(TIGER)));
        assert_eq!(c.len(), MAX_CHOICES);
        assert_eq!(c.get("அ0", "puli"), None);
        assert_eq!(c.get("உப்பு", "puli"), Some(TAMARIND));
    }

    #[test]
    fn file_round_trip_skips_bad_lines() {
        let mut c = Context::default();
        c.record("உப்பு", "puli", TAMARIND, Some(TIGER));
        let text = format!("{}bad line\nஅ\tpuli\tபுளி\tx\n", c.to_tsv());
        assert_eq!(Context::parse(&text).choices, c.choices);
    }
}
