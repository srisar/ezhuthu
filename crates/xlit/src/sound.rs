//! Dictionary lookup by sound, to go with the model.
//!
//! People spell the same Tamil word many ways in English letters: long
//! vowels doubled or not, t/th/d/dh, l/zh/z, one consonant or two. `key`
//! and `typed_keys` reduce a Tamil word and a typed one to the same rough
//! sound, so `SoundIndex` finds every dictionary word the letters may mean.
//! `distance` then tells how well one of them fits the letters typed.

use crate::word_freq::WordFreq;

const PULLI: char = '\u{0BCD}';

/// Dictionary words by the hash of their sound.
pub(crate) struct SoundIndex {
    /// (hash of the word's `key`, its record), sorted.
    entries: Vec<(u32, u32)>,
}

impl SoundIndex {
    pub(crate) fn build(words: &WordFreq) -> Self {
        let mut entries = Vec::with_capacity(words.len());
        let mut chars = Vec::new();
        for i in 0..words.len() {
            words.chars(i, &mut chars);
            let mut h = Hash::new();
            if rough_sound(&chars, |c| h.add(c)).is_some() {
                entries.push((h.0, i as u32));
            }
        }
        entries.sort_unstable();
        Self { entries }
    }

    /// The dictionary words that sound like `typed`, with their
    /// probabilities, in no particular order.
    pub(crate) fn lookup(&self, words: &WordFreq, typed: &str) -> Vec<(String, f32)> {
        let mut out: Vec<(String, f32)> = Vec::new();
        for wanted in typed_keys(typed) {
            let h = hash(&wanted);
            let start = self.entries.partition_point(|&(k, _)| k < h);
            for &(_, i) in self.entries[start..].iter().take_while(|&&(k, _)| k == h) {
                let (word, p) = words.word(i as usize);
                let same = key(&word).is_some_and(|k| k == wanted);
                if same && !out.iter().any(|(w, _)| *w == word) {
                    out.push((word, p));
                }
            }
        }
        out
    }
}

/// FNV-1a, 32 bits.
struct Hash(u32);

impl Hash {
    fn new() -> Self {
        Self(0x811C_9DC5)
    }

    fn add(&mut self, c: char) {
        self.0 = (self.0 ^ c as u32).wrapping_mul(0x0100_0193);
    }
}

fn hash(key: &str) -> u32 {
    let mut h = Hash::new();
    key.chars().for_each(|c| h.add(c));
    h.0
}

/// Adds `c` unless it repeats the last letter.
fn push(out: &mut String, c: char) {
    if !out.ends_with(c) {
        out.push(c);
    }
}

/// A Tamil word's rough sound; None if it has other characters.
fn key(word: &str) -> Option<String> {
    let chars: Vec<char> = word.chars().collect();
    let mut out = String::with_capacity(chars.len());
    rough_sound(&chars, |c| out.push(c))?;
    Some(out)
}

/// Passes each letter of a Tamil word's rough sound to `add`, repeats left
/// out; None if the word has other characters.
fn rough_sound(word: &[char], mut add: impl FnMut(char)) -> Option<()> {
    let mut last = None;
    each_sound(word, |sound, next| {
        let rough: &str = match sound {
            // ற்ற and ன்ற are said (and typed) "tr" and "ndr".
            'ற' if next == Some('ற') => "t",
            'ன' if next == Some('ற') => "nt",
            'க' | 'ஹ' => "k",
            'ச' | 'ஜ' | 'ஷ' | 'ஸ' | 'ஶ' => "s",
            'ட' | 'த' => "t",
            'ப' => "p",
            'ம' => "m",
            'ய' | 'இ' | 'ஈ' => "i",
            'வ' => "v",
            'ல' | 'ள' | 'ழ' => "l",
            'ர' | 'ற' => "r",
            'ந' | 'ன' | 'ண' | 'ஞ' | 'ங' => "n",
            'அ' | 'ஆ' => "a",
            'உ' | 'ஊ' => "u",
            'எ' | 'ஏ' => "e",
            'ஐ' => "ai",
            'ஒ' | 'ஓ' => "o",
            'ஔ' => "au",
            _ => "",
        };
        for c in rough.chars() {
            if last != Some(c) {
                add(c);
                last = Some(c);
            }
        }
    })
}

/// Passes each sound of a Tamil word to `f`, vowel signs and the inherent அ
/// as vowel letters, with the consonant straight after it (joined by a
/// pulli). None if the word has other characters.
fn each_sound(word: &[char], mut f: impl FnMut(char, Option<char>)) -> Option<()> {
    let mut i = 0;
    while let Some(&c) = word.get(i) {
        let next = word.get(i + 1).copied();
        i += 1;
        match c {
            'க'..='ஹ' => {
                if next == Some(PULLI) {
                    f(c, word.get(i + 1).copied());
                    i += 1;
                } else {
                    f(c, None);
                    let vowel = next.and_then(vowel_of);
                    f(vowel.unwrap_or('அ'), None);
                    i += vowel.is_some() as usize;
                }
            }
            'அ'..='ஔ' | 'ஃ' => f(c, None),
            _ => return None,
        }
    }
    Some(())
}

fn vowel_of(sign: char) -> Option<char> {
    Some(match sign {
        'ா' => 'ஆ',
        'ி' => 'இ',
        'ீ' => 'ஈ',
        'ு' => 'உ',
        'ூ' => 'ஊ',
        'ெ' => 'எ',
        'ே' => 'ஏ',
        'ை' => 'ஐ',
        'ொ' => 'ஒ',
        'ோ' => 'ஓ',
        'ௌ' => 'ஔ',
        _ => return None,
    })
}

/// The rough sounds typed letters may stand for, where they are ambiguous:
/// "oo" is ஊ or ஓ, "ee" ஈ or ஏ, "z" ழ or ஸ, and ன்ற may lose its "d".
fn typed_keys(typed: &str) -> Vec<String> {
    const SAME: [(&str, &str); 12] = [
        ("zh", "l"),
        ("sh", "s"),
        ("ch", "s"),
        ("th", "t"),
        ("dh", "t"),
        ("bh", "p"),
        ("ph", "p"),
        ("gh", "k"),
        ("kh", "k"),
        ("gn", "n"),
        ("ny", "n"),
        ("ae", "e"),
    ];
    const EITHER: [(&str, [&str; 2]); 4] = [
        ("oo", ["u", "o"]),
        ("ee", ["i", "e"]),
        ("z", ["l", "s"]),
        ("nr", ["ntr", "nr"]),
    ];
    let mut word = typed.to_ascii_lowercase();
    for (from, to) in SAME {
        word = word.replace(from, to);
    }
    let mut all = vec![word];
    for (from, to) in EITHER {
        if all[0].contains(from) {
            all = (to.iter())
                .flat_map(|t| all.iter().map(move |w| w.replace(from, t)))
                .collect();
        }
    }
    let mut keys: Vec<String> = Vec::with_capacity(all.len());
    for word in all {
        let mut out = String::with_capacity(word.len());
        for c in word.chars() {
            let rough = match c {
                'd' => 't',
                'g' | 'h' | 'q' | 'c' => 'k',
                'b' | 'f' => 'p',
                'w' => 'v',
                'j' => 's',
                'y' => 'i',
                'x' => {
                    push(&mut out, 'k');
                    's'
                }
                c => c,
            };
            push(&mut out, rough);
        }
        if !keys.contains(&out) {
            keys.push(out);
        }
    }
    keys
}

/// Cost of a letter typed for nothing, or a sound not typed at all.
const EXTRA: f32 = 1.2;
const MISSING_VOWEL: f32 = 1.0;
const MISSING_CONSONANT: f32 = 1.5;

/// How far `word` is from the usual ways of typing it, given the letters
/// `typed`: 0 when they fit exactly, about 0.3 for each everyday shortcut
/// (one vowel for a long one, one consonant for a double one) and more than
/// 1 for each letter that doesn't belong.
pub(crate) fn distance(typed: &str, word: &str) -> f32 {
    let typed = typed.to_ascii_lowercase();
    let letters = typed.as_bytes();
    let n = letters.len();
    let chars: Vec<char> = word.chars().collect();
    let mut sounds = Vec::with_capacity(chars.len() + 2);
    if each_sound(&chars, |sound, joined| sounds.push((sound, joined))).is_none() {
        return n as f32 * EXTRA;
    }
    // best[i]: the least cost of the sounds so far typed as letters[..i].
    let mut best: Vec<f32> = (0..=n).map(|i| i as f32 * EXTRA).collect();
    let mut before = None;
    for (at, &(sound, joined)) in sounds.iter().enumerate() {
        let doubled = joined == Some(sound);
        let missing = match sound {
            'ஃ' => 0.5,
            // The first of a pair, typed once.
            _ if doubled => 0.3,
            'ற' if joined.is_some() => 0.3,
            'அ'..='ஔ' => MISSING_VOWEL,
            _ => MISSING_CONSONANT,
        };
        let mut next: Vec<f32> = best.iter().map(|c| c + missing).collect();
        // க is said "k" at the start and doubled, else "g".
        let hard = at == 0 || doubled || before == Some(sound);
        for &(spelling, cost) in spellings(sound, before, hard) {
            let s = spelling.as_bytes();
            for i in 0..=n.saturating_sub(s.len()) {
                if i + s.len() <= n && &letters[i..i + s.len()] == s {
                    next[i + s.len()] = next[i + s.len()].min(best[i] + cost);
                }
            }
        }
        for i in 1..=n {
            // A repeated letter is a lesser slip.
            let again = i > 1 && letters[i - 1] == letters[i - 2];
            next[i] = next[i].min(next[i - 1] + if again { 0.6 } else { EXTRA });
        }
        best = next;
        before = joined.map(|_| sound);
    }
    best[n]
}

/// The ways a sound is typed, with their costs. `before` is the consonant
/// joined to it (by a pulli), `hard` is for one at the start or doubled.
fn spellings(sound: char, before: Option<char>, hard: bool) -> &'static [(&'static str, f32)] {
    match sound {
        'அ' => &[("a", 0.0), ("u", 0.8), ("e", 0.8), ("aa", 0.9)],
        'ஆ' => &[("aa", 0.0), ("a", 0.3), ("ah", 0.3)],
        'இ' => &[("i", 0.0), ("e", 0.6), ("y", 0.5), ("ee", 0.9)],
        'ஈ' => &[("ee", 0.0), ("ii", 0.0), ("i", 0.3), ("ea", 0.5)],
        'உ' => &[("u", 0.0), ("oo", 0.8), ("o", 0.9)],
        'ஊ' => &[("oo", 0.0), ("uu", 0.0), ("u", 0.3)],
        'எ' => &[("e", 0.0), ("ye", 0.3), ("a", 0.9)],
        'ஏ' => &[
            ("e", 0.1),
            ("ae", 0.0),
            ("ea", 0.1),
            ("ee", 0.4),
            ("ye", 0.3),
        ],
        'ஐ' => &[
            ("ai", 0.0),
            ("ei", 0.2),
            ("ay", 0.2),
            ("i", 0.7),
            ("e", 0.6),
            ("a", 0.7),
        ],
        'ஒ' => &[("o", 0.0), ("oo", 0.8), ("u", 0.9)],
        'ஓ' => &[("o", 0.1), ("oo", 0.2), ("oa", 0.1), ("oh", 0.2)],
        'ஔ' => &[("au", 0.0), ("ow", 0.1), ("ou", 0.1), ("av", 0.3)],
        'க' if hard => &[("k", 0.0), ("c", 0.3), ("g", 0.2), ("q", 0.3)],
        'க' => &[("g", 0.0), ("k", 0.1), ("h", 0.3), ("gh", 0.2), ("kh", 0.2)],
        'ச' if before == Some('ஞ') => &[("j", 0.0), ("ch", 0.0), ("s", 0.3)],
        'ச' => &[("s", 0.0), ("ch", 0.0), ("c", 0.3), ("sh", 0.3), ("j", 0.8)],
        'ஜ' => &[("j", 0.0), ("g", 0.5), ("s", 0.8), ("z", 0.5)],
        'ஷ' => &[("sh", 0.0), ("s", 0.3)],
        'ஸ' | 'ஶ' => &[("s", 0.0), ("sh", 0.3), ("z", 0.5)],
        'ஹ' => &[("h", 0.0), ("g", 0.8)],
        'ட' => &[("t", 0.0), ("d", 0.0), ("th", 0.8), ("dh", 0.9)],
        'த' => &[("th", 0.0), ("dh", 0.0), ("t", 0.4), ("d", 0.3)],
        'ப' => &[("p", 0.0), ("b", 0.0), ("bh", 0.1), ("f", 0.4), ("ph", 0.3)],
        'ம' => &[("m", 0.0)],
        'ய' => &[("y", 0.0), ("i", 0.1)],
        'வ' => &[("v", 0.0), ("w", 0.0)],
        'ர' => &[("r", 0.0)],
        'ற' if matches!(before, Some('ற' | 'ன')) => {
            &[("r", 0.1), ("dr", 0.0), ("tr", 0.0), ("t", 0.5), ("d", 0.5)]
        }
        'ற' => &[("r", 0.1), ("t", 0.3)],
        'ல' => &[("l", 0.0), ("zh", 1.0)],
        'ள' => &[("l", 0.1), ("zh", 0.9)],
        'ழ' => &[("zh", 0.0), ("z", 0.1), ("l", 0.3)],
        'ந' => &[("n", 0.0)],
        'ன' => &[("n", 0.0)],
        'ண' => &[("n", 0.1)],
        'ஞ' => &[("n", 0.0), ("gn", 0.0), ("ny", 0.0), ("nj", 0.2)],
        'ங' => &[("n", 0.0), ("ng", 0.2)],
        _ => &[],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_ways_of_typing_a_word_share_its_sound() {
        for (word, typed) in [
            ("வாழ்க்கை", ["vaazhkai", "vazhkkai", "valkai"]),
            ("தண்ணீர்", ["thanneer", "thannir", "tanneer"]),
            ("நன்றி", ["nandri", "nanri", "nantri"]),
            ("காற்று", ["kaatru", "katru", "kaattru"]),
            ("ஞாயிறு", ["gnayiru", "nyayiru", "gnaayiru"]),
            ("தேர்தல்", ["therthal", "theerdhal", "therdhal"]),
            ("தமிழ்", ["thamizh", "tamil", "tamiz"]),
        ] {
            let sound = key(word).unwrap();
            for t in typed {
                assert!(typed_keys(t).contains(&sound), "{t} for {word} ({sound})");
            }
        }
        assert_eq!(key("a"), None);
    }

    #[test]
    fn distance_grows_with_what_does_not_fit() {
        assert_eq!(distance("vanakkam", "வனக்கம்"), 0.0);
        assert!(distance("thozhi", "தோழி") < 0.2);
        assert!(distance("tholi", "தோழி") < 0.5, "a usual shortcut");
        let wrong_vowel = distance("thozhi", "தொழை");
        assert!(wrong_vowel > distance("thozhi", "தோழி"));
        assert!(distance("puththagam", "சு") > 6.0, "nothing fits");
        assert!(distance("xyz", "") > 3.0);
    }
}
