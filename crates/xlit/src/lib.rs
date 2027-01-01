//! IndicXlit Roman→Tamil transliteration on tract (pure Rust ONNX).
//!
//! Assets come from `tools/export/export_onnx.py`: `xlit_encoder.onnx`,
//! `xlit_decoder.onnx`, `vocab_src.json`, `vocab_tgt.json`, plus the
//! optional `ta_word_freq.bin` from `tools/export/word_freq.py`.

mod beam;
mod rescore;
mod sound;
mod vocab;
mod word_freq;

use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use sound::{SoundIndex, distance};
use tract_onnx::prelude::*;

pub use beam::{Hypo, MAX_LEN};
pub use rescore::{ALPHA as RESCORE_ALPHA, WordProb, rescore};
pub use vocab::Vocab;
pub use word_freq::WordFreq;

pub const DEFAULT_BEAM: usize = 5;
pub const WORD_FREQ_FILE: &str = "ta_word_freq.bin";
const TARGET_LANG: &str = "ta";

#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    pub text: String,
    /// fairseq score: mean natural-log probability per generated token.
    pub score: f32,
}

/// How `suggest` ranks: the beam score, plus `COMMON` times the log of the
/// word's probability (at least `RAREST`, also for unknown words), minus
/// `FIT` times its `distance` from the letters. Tuned on every other word of
/// `tests/accuracy_words.tsv`; anything near these values does as well.
const COMMON: f32 = 0.2;
const RAREST: f64 = 1e-8;
const FIT: f32 = 0.25;
/// A candidate this much further from the letters than the model's best is junk.
const MAX_OFF: f32 = 1.0;
const MAX_OFF_PER_LETTER: f32 = 0.2;

type Plan = Arc<TypedRunnableModel>;

pub struct Transliterator {
    encoder: Plan,
    decoder: Plan,
    src: Vocab,
    tgt: Vocab,
    lang_tok: u32,
    beam: usize,
    word_freq: Option<WordFreq>,
    /// The dictionary's words by sound (built with `word_freq`).
    sounds: Option<SoundIndex>,
}

impl Transliterator {
    /// Loads the model; `ta_word_freq.bin` is used for rescoring when present.
    pub fn load(assets: &Path) -> Result<Self> {
        let src = Vocab::load(&assets.join("vocab_src.json"))?;
        let tgt = Vocab::load(&assets.join("vocab_tgt.json"))?;
        let lang_tok = src
            .lang_token(TARGET_LANG)
            .context("vocab_src.json has no __ta__ token")?;
        let freq_path = assets.join(WORD_FREQ_FILE);
        // The dictionary is indexed while the model loads.
        let (dictionary, encoder, decoder) = std::thread::scope(|s| {
            let dictionary = s.spawn(|| -> Result<_> {
                if !freq_path.exists() {
                    return Ok((None, None));
                }
                let words = WordFreq::load(&freq_path)?;
                let sounds = SoundIndex::build(&words);
                Ok((Some(words), Some(sounds)))
            });
            let encoder = load_plan(&assets.join("xlit_encoder.onnx"));
            let decoder = load_plan(&assets.join("xlit_decoder.onnx"));
            let dictionary = dictionary.join().expect("indexing the dictionary");
            (dictionary, encoder, decoder)
        });
        let (word_freq, sounds) = dictionary?;
        Ok(Self {
            encoder: encoder?,
            decoder: decoder?,
            src,
            tgt,
            lang_tok,
            beam: DEFAULT_BEAM,
            word_freq,
            sounds,
        })
    }

    /// Whether `ta_word_freq.bin` was found, so `transliterate` rescores.
    pub fn has_word_freq(&self) -> bool {
        self.word_freq.is_some()
    }

    /// Drops the word-frequency dictionary (raw beam order from then on).
    pub fn without_word_freq(mut self) -> Self {
        self.word_freq = None;
        self.sounds = None;
        self
    }

    pub fn with_beam(mut self, beam: usize) -> Self {
        self.beam = beam.max(1);
        self
    }

    /// Source ids as the official engine builds them: `[__ta__, c1..cn, </s>]`
    /// from the last run of ASCII letters, lowercased.
    pub fn encode_source(&self, word: &str) -> Option<Vec<u32>> {
        let run = typed_letters(word)?;
        let mut ids = Vec::with_capacity(run.len() + 2);
        ids.push(self.lang_tok);
        let mut buf = [0u8; 4];
        ids.extend(run.chars().map(|c| self.src.id(c.encode_utf8(&mut buf))));
        ids.push(self.src.eos);
        Some(ids)
    }

    /// The best `beam` Tamil words for one romanized word, best first: the
    /// model's candidates together with the dictionary words that sound like
    /// the letters (the model often misses a doubled consonant or a long
    /// vowel), ranked by the model's score, how common the word is and how
    /// well it fits the letters. Candidates that don't fit are left out, so
    /// there may be fewer. Without the dictionary, the model's own order.
    /// `score` is the beam score; a word the model didn't come up with gets
    /// its lowest.
    pub fn suggest(&self, word: &str) -> Result<Vec<Candidate>> {
        let mut cands = self.transliterate_raw(word)?;
        let (Some(words), Some(sounds), Some(typed)) =
            (&self.word_freq, &self.sounds, typed_letters(word))
        else {
            return Ok(cands);
        };
        let lowest = cands.iter().map(|c| c.score).fold(f32::INFINITY, f32::min);
        // How loosely the model's best fits: loanwords ("computer") are typed
        // as in English, so nothing fits them closely.
        let loose = cands.first().map_or(0.0, |c| distance(&typed, &c.text));
        let limit = loose + MAX_OFF + MAX_OFF_PER_LETTER * typed.len() as f32;
        for (text, _) in sounds.lookup(words, &typed) {
            if !cands.iter().any(|c| c.text == text) {
                cands.push(Candidate {
                    text,
                    score: lowest,
                });
            }
        }
        let mut ranked: Vec<(f32, Candidate)> = cands
            .into_iter()
            .filter_map(|c| {
                let off = distance(&typed, &c.text);
                if off > limit || c.text.ends_with('ஃ') {
                    return None;
                }
                let p = words.prob(&c.text).unwrap_or(0.0).max(RAREST);
                Some((c.score + COMMON * p.ln() as f32 - FIT * off, c))
            })
            .collect();
        ranked.sort_by(|a, b| b.0.total_cmp(&a.0));
        ranked.truncate(self.beam);
        Ok(ranked.into_iter().map(|(_, c)| c).collect())
    }

    /// Top-`beam` Tamil candidates for one romanized word, best first:
    /// beam search, then word-frequency rescoring if the dictionary loaded
    /// (as the official engine does). `score` stays the beam score.
    pub fn transliterate(&self, word: &str) -> Result<Vec<Candidate>> {
        let cands = self.transliterate_raw(word)?;
        Ok(match &self.word_freq {
            Some(wf) => rescore(&cands, wf, RESCORE_ALPHA)
                .into_iter()
                .map(|(c, _)| c)
                .collect(),
            None => cands,
        })
    }

    /// The whole word the user is most likely typing, from the dictionary,
    /// but only a confident guess: the most frequent word going on from the
    /// top candidate for the letters so far, when it makes up at least
    /// `min_share` of all the words starting that way. Lower candidates are
    /// less likely readings, so they don't count: a rare word can be the
    /// only one that starts like a misreading. A final pulli is dropped, as
    /// in `predict`. None without the dictionary.
    pub fn complete(&self, candidates: &[Candidate], min_share: f32) -> Option<String> {
        let wf = self.word_freq.as_ref()?;
        let top = &candidates.first()?.text;
        let prefix = top.strip_suffix('\u{0BCD}').unwrap_or(top);
        let (word, share) = wf.best_completion(prefix)?;
        (share >= min_share && !candidates.iter().any(|c| c.text == word)).then_some(word)
    }

    /// Whole words the user may be typing, from the dictionary, best first:
    /// the most frequent words that start with one of the top candidates
    /// for the letters so far (`candidates`, best first). A candidate's final
    /// pulli (்) is dropped, since the word goes on past it; candidates
    /// further down count for less. Words among `candidates` are left out.
    /// Empty without the dictionary.
    pub fn predict(&self, candidates: &[Candidate], limit: usize) -> Vec<String> {
        /// How much each of the top candidates' completions count.
        const RANK_WEIGHT: [f32; 3] = [1.0, 0.5, 0.25];
        let Some(wf) = &self.word_freq else {
            return Vec::new();
        };
        let mut scored: Vec<(f32, String)> = Vec::new();
        for (cand, weight) in candidates.iter().zip(RANK_WEIGHT) {
            let prefix = cand.text.strip_suffix('\u{0BCD}').unwrap_or(&cand.text);
            for (word, p) in wf.completions(prefix, limit) {
                if candidates.iter().any(|c| c.text == word) {
                    continue;
                }
                let score = p * weight;
                match scored.iter_mut().find(|(_, w)| *w == word) {
                    Some(entry) => entry.0 = entry.0.max(score),
                    None => scored.push((score, word)),
                }
            }
        }
        scored.sort_by(|a, b| b.0.total_cmp(&a.0));
        scored.into_iter().take(limit).map(|(_, w)| w).collect()
    }

    /// Top-`beam` candidates in raw beam-search order (no rescoring).
    pub fn transliterate_raw(&self, word: &str) -> Result<Vec<Candidate>> {
        let Some(src) = self.encode_source(word) else {
            bail!("no latin letters in {word:?}");
        };
        let src_tensor = tensor_i64(&[1, src.len()], src.iter().map(|&t| t as i64))?;
        let mut cross = self.encoder.run(tvec![src_tensor.into()])?;
        let (cross_k, cross_v) = (cross.remove(0), cross.remove(0));
        // cross_k: [L, 1, H, S, hd]; the self-attention cache shares L, H, hd.
        let (layers, heads, head_dim) = match cross_k.shape() {
            &[l, 1, h, _, d] => (l, h, d),
            other => bail!("unexpected cross_k shape {other:?}"),
        };

        // Self-attention cache [L, n, H, P, hd] from the previous step.
        let mut cache: Option<(TValue, TValue)> = None;
        let vocab = self.tgt.len();
        let sp = beam::Specials {
            eos: self.tgt.eos,
            pad: self.tgt.pad,
        };
        let hypos = beam::beam_search(
            |prefixes, parents| {
                let n = prefixes.len();
                let (past_k, past_v) = match &cache {
                    None => {
                        let empty = Tensor::zero::<f32>(&[layers, n, heads, 0, head_dim])?;
                        (empty.clone().into(), empty.into())
                    }
                    Some((k, v)) => (
                        gather_rows(k, parents)?.into(),
                        gather_rows(v, parents)?.into(),
                    ),
                };
                let tokens =
                    tensor_i64(&[n, 1], prefixes.iter().map(|p| *p.last().unwrap() as i64))?;
                let mut out = self.decoder.run(tvec![
                    tokens.into(),
                    past_k,
                    past_v,
                    cross_k.clone(),
                    cross_v.clone(),
                ])?;
                let lprobs = out[0].try_as_plain_ram()?.as_slice::<f32>()?.to_vec();
                cache = Some((out.remove(1), out.remove(1)));
                Ok(lprobs)
            },
            vocab,
            sp,
            self.beam,
        )?;
        Ok(hypos
            .into_iter()
            .map(|h| Candidate {
                text: self.tgt.decode(&h.tokens),
                score: h.score,
            })
            .collect())
    }
}

/// The last run of ASCII letters in `word`, lowercased.
fn typed_letters(word: &str) -> Option<String> {
    let run = word
        .split(|c: char| !c.is_ascii_alphabetic())
        .rfind(|s| !s.is_empty())?;
    Some(run.to_ascii_lowercase())
}

fn tensor_i64(shape: &[usize], data: impl Iterator<Item = i64>) -> Result<Tensor> {
    let data: Vec<i64> = data.collect();
    Tensor::from_shape(shape, &data)
}

/// Selects batch rows (axis 1) of a `[L, B, H, P, hd]` cache: row `r` of the
/// result is row `parents[r]` of `t`. This is the beam reorder.
fn gather_rows(t: &TValue, parents: &[usize]) -> Result<Tensor> {
    let shape = t.shape();
    let (layers, batch) = (shape[0], shape[1]);
    let block: usize = shape[2..].iter().product();
    let src = t.try_as_plain_ram()?;
    let src = src.as_slice::<f32>()?;
    let mut data = Vec::with_capacity(layers * parents.len() * block);
    for l in 0..layers {
        for &p in parents {
            let start = (l * batch + p) * block;
            data.extend_from_slice(&src[start..start + block]);
        }
    }
    let mut new_shape = shape.to_vec();
    new_shape[1] = parents.len();
    Tensor::from_shape(&new_shape, &data)
}

/// Both graphs declare their dynamic axes (S, B, P) as ONNX dim params,
/// which tract turns into symbols, so no input facts are needed.
fn load_plan(path: &Path) -> Result<Plan> {
    tract_onnx::onnx()
        .model_for_path(path)
        .with_context(|| format!("loading {}", path.display()))?
        .into_optimized()
        .with_context(|| format!("optimizing {}", path.display()))?
        .into_runnable()
        .with_context(|| format!("planning {}", path.display()))
}
