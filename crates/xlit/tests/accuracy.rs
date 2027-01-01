//! How often `suggest` gets the word meant, on `tests/accuracy_words.tsv`.
//! The ranking was tuned on every other word (the first, third…); the rest
//! check that it wasn't fitted to those. Run with `--nocapture` for the
//! words it gets wrong. Needs the assets, as tests/words.rs does.

use std::path::PathBuf;
use std::sync::OnceLock;

use ezhuthu_xlit::{Candidate, Transliterator};

fn workspace() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn xlit() -> &'static Transliterator {
    static XLIT: OnceLock<Transliterator> = OnceLock::new();
    XLIT.get_or_init(|| {
        let assets = std::env::var_os("EZHUTHU_ASSETS")
            .map_or_else(|| workspace().join("assets"), PathBuf::from);
        Transliterator::load(&assets).expect("loading the assets")
    })
}

/// (words, right word first, right word in the top five) over every other
/// word from `start`.
fn score(
    start: usize,
    run: impl Fn(&str) -> anyhow::Result<Vec<Candidate>>,
) -> (usize, usize, usize) {
    let list = std::fs::read_to_string(workspace().join("tests/accuracy_words.tsv")).unwrap();
    let rows = list.lines().filter(|l| !l.starts_with('#'));
    let (mut words, mut first, mut shown) = (0, 0, 0);
    for row in rows.skip(start).step_by(2) {
        let (typed, meant) = row.split_once('\t').expect("tab-separated line");
        let got: Vec<String> = run(typed).unwrap().into_iter().map(|c| c.text).collect();
        let rank = got.iter().position(|w| meant.split('|').any(|m| m == w));
        words += 1;
        first += (rank == Some(0)) as usize;
        shown += rank.is_some_and(|r| r < 5) as usize;
        if rank != Some(0) {
            println!("{typed}: meant {meant}, got {}", got.join(" "));
        }
    }
    println!("{first} of {words} first, {shown} in the top five\n");
    (words, first, shown)
}

#[test]
fn gets_the_words_it_was_tuned_on() {
    let (words, first, shown) = score(0, |w| xlit().suggest(w));
    assert!(first * 100 >= words * 93, "{first} of {words} first");
    assert!(shown * 100 >= words * 98, "{shown} of {words} in the top 5");
}

#[test]
fn gets_words_it_was_not_tuned_on() {
    let (words, first, shown) = score(1, |w| xlit().suggest(w));
    assert!(first * 100 >= words * 90, "{first} of {words} first");
    assert!(shown * 100 >= words * 97, "{shown} of {words} in the top 5");
}

/// For comparison, the model with the official rescoring alone.
#[test]
#[ignore]
fn model_alone() {
    score(0, |w| xlit().transliterate(w));
    score(1, |w| xlit().transliterate(w));
}

/// The model alone offers fragments such as சு for "puththagam", and words
/// with a stray ஃ.
#[test]
fn leaves_out_junk_but_not_loanword_spellings() {
    let texts = |typed| -> Vec<String> {
        let cands = xlit().suggest(typed).unwrap();
        cands.into_iter().map(|c| c.text).collect()
    };
    for typed in ["puththagam", "kuzhandhaigal", "veettil", "kudumbam"] {
        for word in texts(typed) {
            assert!(
                word.chars().count() > 4 && !word.ends_with('ஃ'),
                "{typed}: {word}"
            );
        }
    }
    for typed in ["computer", "facebook", "whatsapp"] {
        assert!(texts(typed).len() >= 3, "{typed}: {:?}", texts(typed));
    }
}
