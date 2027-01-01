//! The words the user has inserted, for predicting a word from its first
//! letters: `%APPDATA%\ezhuthu\history.tsv`, one `key<TAB>word<TAB>count
//! <TAB>last used` line per word (key = the romanized letters typed for it,
//! lowercase; last used = Unix seconds). Only Tamil words typed in Tamil
//! mode are kept (never in password fields: nothing is composed there).
//!
//! Written via a temporary file so it is never half-written; the least
//! used words make room when it is full.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Result;

use crate::{files, learned};

/// Words kept at most; the least used make room for new ones.
const MAX_WORDS: usize = 20_000;
/// A word is offered as a completion once it was inserted this many times:
/// one use may be a slip or a one-off.
const LEARNED_AFTER: u32 = 2;

#[derive(Debug, Clone, PartialEq)]
struct Use {
    count: u32,
    last: u64,
}

#[derive(Debug, Default)]
pub struct History {
    words: HashMap<(String, String), Use>,
}

/// A word in the history, as listed in Settings.
#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub key: String,
    pub word: String,
    pub count: u32,
    /// Unix seconds.
    pub last: u64,
}

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

impl History {
    pub fn path() -> Result<PathBuf> {
        files::path("history.tsv")
    }

    /// Reads the file; a missing file is an empty history, and lines that
    /// don't parse are skipped.
    pub fn load(path: &Path) -> Result<Self> {
        Ok(Self::parse(&files::read(path)?))
    }

    fn parse(text: &str) -> Self {
        let mut words = HashMap::new();
        for line in text.lines().take(MAX_WORDS) {
            let mut fields = line.split('\t');
            let (Some(key), Some(word), Some(count), Some(last)) =
                (fields.next(), fields.next(), fields.next(), fields.next())
            else {
                continue;
            };
            let (Ok(count), Ok(last)) = (count.parse(), last.parse()) else {
                continue;
            };
            if learned::valid(key, word) && count > 0 {
                words.insert((key.to_string(), word.to_string()), Use { count, last });
            }
        }
        Self { words }
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.words.len()
    }

    /// Records that `word` was inserted for the letters `key`.
    pub fn record(&mut self, key: &str, word: &str) {
        self.record_at(key, word, now());
    }

    fn record_at(&mut self, key: &str, word: &str, at: u64) {
        if !learned::valid(key, word) {
            return;
        }
        let entry = (key.to_string(), word.to_string());
        if !self.words.contains_key(&entry) && self.words.len() >= MAX_WORDS {
            // Make room: forget the least used (then the oldest) word.
            if let Some(worst) = self
                .words
                .iter()
                .min_by_key(|(_, u)| (u.count, u.last))
                .map(|(k, _)| k.clone())
            {
                self.words.remove(&worst);
            }
        }
        let used = self
            .words
            .entry(entry)
            .or_insert(Use { count: 0, last: at });
        used.count = used.count.saturating_add(1);
        used.last = at;
    }

    /// Takes back one use of `word`: it was corrected right after.
    pub fn take_back(&mut self, key: &str, word: &str) {
        let entry = (key.to_string(), word.to_string());
        if let Some(used) = self.words.get_mut(&entry) {
            used.count -= 1;
            if used.count == 0 {
                self.words.remove(&entry);
            }
        }
    }

    /// The word to complete `typed` to: the best word once inserted for
    /// letters that start with `typed` and go on past it (most used, then
    /// most recent), as (those letters, the word). Only a word used
    /// `LEARNED_AFTER` times, and more often than `typed` itself was typed
    /// as a whole word: else that is the word meant.
    pub fn complete(&self, typed: &str) -> Option<(&str, &str)> {
        let mut whole = 0;
        let mut best: Option<(&(String, String), &Use)> = None;
        for (entry, used) in &self.words {
            let key = &entry.0;
            if key == typed {
                whole = whole.max(used.count);
            } else if key.starts_with(typed)
                && best.is_none_or(|(_, b)| (used.count, used.last) > (b.count, b.last))
            {
                best = Some((entry, used));
            }
        }
        let ((key, word), used) = best?;
        (used.count >= LEARNED_AFTER && used.count > whole).then_some((key, word))
    }

    /// Every word, most used first, then most recent.
    pub fn entries(&self) -> Vec<Entry> {
        let mut list: Vec<Entry> = self
            .words
            .iter()
            .map(|((key, word), used)| Entry {
                key: key.clone(),
                word: word.clone(),
                count: used.count,
                last: used.last,
            })
            .collect();
        list.sort_by(|a, b| {
            (b.count, b.last, &a.key, &a.word).cmp(&(a.count, a.last, &b.key, &b.word))
        });
        list
    }

    /// Forgets these (key, word) pairs; true if any were kept.
    pub fn forget(&mut self, words: &[(String, String)]) -> bool {
        let before = self.words.len();
        for pair in words {
            self.words.remove(pair);
        }
        self.words.len() != before
    }

    fn to_tsv(&self) -> String {
        let mut lines: Vec<String> = self
            .words
            .iter()
            .map(|((k, w), u)| format!("{k}\t{w}\t{}\t{}\n", u.count, u.last))
            .collect();
        lines.sort();
        lines.concat()
    }

    /// Writes the file, or deletes it when the history is empty.
    pub fn save(&self, path: &Path) -> Result<()> {
        files::write(path, &self.to_tsv())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completes_to_words_typed_before_most_used_first() {
        let mut h = History::default();
        h.record_at("natchathiram", "நட்சத்திரம்", 10);
        h.record_at("natchathiram", "நட்சத்திரம்", 11);
        h.record_at("natpu", "நட்பு", 20);
        h.record_at("natpu", "நட்பு", 25);
        h.record_at("natpu", "நட்பு", 30);
        h.record_at("amma", "அம்மா", 40);
        h.record_at("amma", "அம்மா", 41);
        assert_eq!(h.complete("nat"), Some(("natpu", "நட்பு")));
        assert_eq!(h.complete("natc"), Some(("natchathiram", "நட்சத்திரம்")));
        // only words that go on past the letters typed
        assert_eq!(h.complete("amma"), None);
        assert_eq!(h.complete("xyz"), None);
    }

    #[test]
    fn a_word_used_once_is_not_offered() {
        let mut h = History::default();
        h.record_at("ammavukku", "அம்மாவுக்கு", 10);
        assert_eq!(h.complete("amma"), None);
        h.record_at("ammavukku", "அம்மாவுக்கு", 20);
        assert_eq!(h.complete("amma"), Some(("ammavukku", "அம்மாவுக்கு")));
    }

    #[test]
    fn a_finished_word_is_not_completed_to_a_rarer_one() {
        let mut h = History::default();
        for at in 0..500 {
            h.record_at("amma", "அம்மா", at);
        }
        for at in 500..503 {
            h.record_at("ammavukku", "அம்மாவுக்கு", at);
        }
        assert_eq!(h.complete("amma"), None, "amma is the word meant");
        assert_eq!(
            h.complete("ammav"),
            Some(("ammavukku", "அம்மாவுக்கு")),
            "past it, the longer one is"
        );
    }

    #[test]
    fn lists_most_used_first_and_forgets_words() {
        let mut h = History::default();
        h.record_at("amma", "அம்மா", 10);
        h.record_at("natpu", "நட்பு", 20);
        h.record_at("natpu", "நட்பு", 30);
        h.record_at("kadal", "கடல்", 40);
        let keys = |h: &History| h.entries().into_iter().map(|e| e.key).collect::<Vec<_>>();
        assert_eq!(keys(&h), ["natpu", "kadal", "amma"]);
        assert_eq!(
            h.entries()[0],
            Entry {
                key: "natpu".into(),
                word: "நட்பு".into(),
                count: 2,
                last: 30
            }
        );
        let gone = |k: &str, w: &str| (k.to_string(), w.to_string());
        assert!(h.forget(&[gone("natpu", "நட்பு"), gone("nope", "இல்லை")]));
        assert_eq!(keys(&h), ["kadal", "amma"]);
        assert!(!h.forget(&[gone("natpu", "நட்பு")]));
    }

    #[test]
    fn a_corrected_word_does_not_count() {
        let mut h = History::default();
        h.record_at("puli", "புலி", 10);
        h.record_at("puli", "புலி", 20);
        h.take_back("puli", "புலி");
        assert_eq!(h.entries()[0].count, 1);
        h.take_back("puli", "புலி");
        h.take_back("puli", "புலி");
        assert_eq!(h.len(), 0);
    }

    #[test]
    fn keeps_only_tamil_words_for_plain_keys() {
        let mut h = History::default();
        h.record("hello", "hello");
        h.record("Amma", "அம்மா");
        assert_eq!(h.len(), 0);
    }

    #[test]
    fn makes_room_by_forgetting_the_least_used() {
        let mut h = History::default();
        for i in 0..MAX_WORDS {
            let used = Use {
                count: if i == 7 { 1 } else { 2 },
                last: i as u64,
            };
            h.words.insert((format!("k{i}"), format!("அ{i}")), used);
        }
        h.record_at("kadal", "கடல்", 99);
        h.record_at("kadal", "கடல்", 100);
        assert_eq!(h.len(), MAX_WORDS);
        assert!(!h.words.contains_key(&("k7".to_string(), "அ7".to_string())));
        assert_eq!(h.complete("kad"), Some(("kadal", "கடல்")));
    }

    #[test]
    fn file_round_trip_skips_bad_lines() {
        let mut h = History::default();
        h.record_at("kadal", "கடல்", 5);
        h.record_at("kadal", "கடல்", 6);
        let text = format!("{}bad line\nx\tகடல்\tnotanumber\t1\n", h.to_tsv());
        let back = History::parse(&text);
        assert_eq!(back.words, h.words);

        let dir = std::env::temp_dir().join(format!("ezhuthu-history-{}", std::process::id()));
        let path = dir.join("history.tsv");
        h.save(&path).unwrap();
        assert_eq!(History::load(&path).unwrap().words, h.words);
        History::default().save(&path).unwrap();
        assert!(!path.exists(), "an empty history deletes the file");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
