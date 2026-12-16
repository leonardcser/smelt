//! Local word and phrase completion from prose. Only `observe` updates the index.

mod ngram;
use ngram::{Id, Ngrams, START, UNKNOWN};

use std::collections::{BTreeMap, HashMap};
use std::ops::Bound::{Included, Unbounded};

/// A single observation is not enough to suggest a spelling.
const MIN_COUNT: u32 = 2;

/// A word or short phrase to append to the draft.
#[derive(Debug, Clone, PartialEq)]
pub struct Prediction {
    /// Text to insert at the end of the prompt.
    pub suffix: String,
    /// Estimated probability that `suffix` is the text the user would type.
    pub confidence: f64,
}

#[derive(Default)]
struct Word {
    lower: String,
    count: u32,
    /// Spellings seen inside sentences, by count. The first word of a run is
    /// left out: it is capitalized there whatever its usual casing.
    forms: HashMap<String, u32>,
}

/// An online index of the words and phrases in a corpus.
#[derive(Default)]
pub struct WordModel {
    ids: BTreeMap<String, Id>,
    words: Vec<Word>,
    grams: Ngrams,
}

impl WordModel {
    /// Learn one sample. Context does not cross sample or sentence boundaries.
    pub fn observe(&mut self, text: &str) {
        for run in prose_runs(text).runs {
            let ids: Vec<_> = run
                .into_iter()
                .enumerate()
                .map(|(i, word)| self.intern(word, i > 0))
                .collect();
            self.grams.observe(&ids);
        }
    }

    /// Predict from the observed corpus, using `text` only as context.
    pub fn complete(&self, text: &str) -> Option<Prediction> {
        self.predict(text, false)
    }

    /// Also consider words earlier in this draft, without learning them.
    pub fn complete_draft(&self, text: &str) -> Option<Prediction> {
        self.predict(text, true)
    }

    fn predict(&self, text: &str, use_draft: bool) -> Option<Prediction> {
        let token = text.rsplit(char::is_whitespace).next()?;
        let prefix = token.trim_start_matches(OPENING);
        if !token.is_empty() && !is_prose(prefix) {
            return None;
        }
        let before = text.strip_suffix(prefix)?;
        let parsed = prose_runs(before);
        let mut history = [START; 3];
        if let Some(run) = parsed.runs.last().filter(|_| parsed.open) {
            for (slot, word) in history.iter_mut().rev().zip(run.iter().rev()) {
                *slot = self
                    .ids
                    .get(&word.to_lowercase())
                    .copied()
                    .unwrap_or(UNKNOWN);
            }
        }
        let distribution = self.grams.distribution(history, self.words.len());
        let (id, mut prediction) = if prefix.is_empty() {
            if history[2] == START {
                return None;
            }
            let (id, confidence) = distribution
                .followers()
                .filter(|&id| self.words[id as usize].count >= MIN_COUNT)
                .map(|id| (id, distribution.probability(id)))
                .max_by(|a, b| a.1.total_cmp(&b.1).then_with(|| b.0.cmp(&a.0)))?;
            (
                id,
                Prediction {
                    suffix: self.spelling(id),
                    confidence,
                },
            )
        } else {
            let vocabulary = if use_draft {
                parsed.runs.as_slice()
            } else {
                &[]
            };
            self.prefix(history, &distribution, vocabulary, prefix)?
        };
        if let Some((tail, rate)) = self.grams.phrase([history[1], history[2], id]) {
            for word in tail {
                prediction.suffix.push(' ');
                prediction.suffix.push_str(&self.spelling(word));
            }
            prediction.confidence *= rate;
        }
        (!prediction.suffix.is_empty()).then_some(prediction)
    }

    fn intern(&mut self, word: &str, inside: bool) -> u32 {
        let lower = word.to_lowercase();
        let id = match self.ids.get(&lower) {
            Some(&id) => id,
            None => {
                let id = self.words.len() as u32;
                self.ids.insert(lower.clone(), id);
                self.words.push(Word {
                    lower,
                    ..Word::default()
                });
                id
            }
        };
        let entry = &mut self.words[id as usize];
        entry.count += 1;
        if inside {
            *entry.forms.entry(word.to_owned()).or_default() += 1;
        }
        id
    }

    // Normalize over the matching vocabulary, including the probability that
    // the prefix itself is already complete. A complete word can start a phrase.
    fn prefix(
        &self,
        history: [Id; 3],
        distribution: &ngram::Distribution<'_>,
        vocabulary: &[Vec<&str>],
        prefix: &str,
    ) -> Option<(Id, Prediction)> {
        let lower = prefix.to_lowercase();
        let letters = prefix.chars().count();
        let mut mass = 0.0;
        let mut best = None;
        let mut high = 0.0;
        let mut draft = BTreeMap::new();
        let mut total = 0;
        if letters >= 2 {
            for &word in vocabulary.iter().flatten() {
                if word.len() > 36 {
                    continue;
                }
                total += 1;
                let key = word.to_lowercase();
                if key.starts_with(&lower) {
                    draft.entry(key).or_insert((word, 0)).1 += 1;
                }
            }
        }
        for (word, &id) in self
            .ids
            .range::<str, _>((Included(lower.as_str()), Unbounded))
        {
            if !word.starts_with(&lower) {
                break;
            }
            let p = distribution.probability(id);
            mass += p;
            if self.words[id as usize].count < MIN_COUNT {
                continue;
            }
            let score = if word == &lower {
                self.grams
                    .phrase([history[1], history[2], id])
                    .map_or(0.0, |(_, rate)| p * rate)
            } else {
                p
            };
            if score > high {
                high = score;
                best = Some((id, p, None));
            }
        }
        // Give the draft a small share of the mass. Three pseudo-observations
        // keep the very first word in a draft from dominating the model.
        for (key, (word, count)) in draft {
            let bonus = 0.06 * f64::from(count) / f64::from(total + 3);
            mass += bonus;
            let id = self.ids.get(&key).copied();
            let p = bonus + id.map_or(0.0, |id| distribution.probability(id));
            if key != lower && p > high {
                high = p;
                best = Some((id.unwrap_or(UNKNOWN), p, Some(word)));
            }
        }
        let (id, p, local) = best?;
        let spelling = local.map_or_else(|| self.spelling(id), str::to_owned);
        let suffix = if spelling.to_lowercase() == lower {
            String::new()
        } else {
            rest_after(&spelling, &lower, prefix)?
        };
        let mut confidence = p / mass;
        if id == UNKNOWN || self.words[id as usize].count < MIN_COUNT {
            confidence = confidence.min(match letters {
                2 => 0.5,
                3 => 0.74,
                _ => 0.89,
            });
        }
        Some((id, Prediction { suffix, confidence }))
    }

    /// The usual spelling of a word inside sentences, else its lowercase.
    fn spelling(&self, id: u32) -> String {
        let word = &self.words[id as usize];
        word.forms
            .iter()
            .max_by(|a, b| a.1.cmp(b.1).then_with(|| b.0.cmp(a.0)))
            .map_or_else(|| word.lower.clone(), |(form, _)| form.clone())
    }
}

/// The letters of `spelling` after those typed in `prefix`, cased like the
/// prefix when it is all capitals.
fn rest_after(spelling: &str, lower_prefix: &str, prefix: &str) -> Option<String> {
    let letters = prefix.chars().count();
    let at = smelt_text::byte_of_char(spelling, letters);
    let rest = smelt_text::slice(spelling, at..spelling.len());
    if rest.is_empty() || smelt_text::slice(spelling, 0..at).to_lowercase() != lower_prefix {
        return None;
    }
    let shouting = letters > 1
        && prefix
            .chars()
            .filter(|c| c.is_alphabetic())
            .all(char::is_uppercase);
    Some(if shouting {
        rest.to_uppercase()
    } else {
        rest.to_owned()
    })
}

const OPENING: &[char] = &['(', '"', '\'', '“', '‘'];
const CLOSING: &[char] = &[',', '.', '!', '?', ';', ':', ')', '"', '\'', '”', '’'];
const SENTENCE_END: &[char] = &['.', '!', '?', ';', ':'];

/// A word of prose: letters with inner apostrophes, not an identifier such
/// as `showSidebar`.
fn is_prose(word: &str) -> bool {
    let mut chars = word.chars();
    if !chars.next().is_some_and(char::is_alphabetic) {
        return false;
    }
    let mut lower_seen = false;
    for ch in word.chars() {
        if !(ch.is_alphabetic() || ch == '\'' || ch == '’') {
            return false;
        }
        if ch.is_lowercase() {
            lower_seen = true;
        } else if ch.is_uppercase() && lower_seen {
            return false;
        }
    }
    true
}

/// Prose words in source order, with original spelling and no surrounding punctuation.
pub fn prose_words(text: &str) -> impl Iterator<Item = &str> {
    text.split_whitespace().filter_map(prose_word)
}

fn prose_word(chunk: &str) -> Option<&str> {
    let word = chunk.trim_start_matches(OPENING).trim_end_matches(CLOSING);
    is_prose(word).then_some(word)
}

struct Runs<'a> {
    /// Consecutive prose words, each run ended by a line, a sentence end or a
    /// token that is not prose.
    runs: Vec<Vec<&'a str>>,
    /// Whether the last run continues to the end of the text.
    open: bool,
}

fn flush<'a>(run: &mut Vec<&'a str>, runs: &mut Vec<Vec<&'a str>>) {
    if !run.is_empty() {
        runs.push(std::mem::take(run));
    }
}

fn prose_runs(text: &str) -> Runs<'_> {
    let mut runs = Vec::new();
    let mut run = Vec::new();
    let mut open = false;
    for line in text.split('\n') {
        flush(&mut run, &mut runs);
        open = false;
        for chunk in line.split_whitespace() {
            let Some(core) = prose_word(chunk) else {
                flush(&mut run, &mut runs);
                open = false;
                continue;
            };
            run.push(core);
            open = true;
            if chunk.contains(SENTENCE_END) {
                flush(&mut run, &mut runs);
                open = false;
            }
        }
    }
    flush(&mut run, &mut runs);
    Runs { runs, open }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trained(prompts: &[&str]) -> WordModel {
        let mut model = WordModel::default();
        for prompt in prompts {
            model.observe(prompt);
        }
        model
    }

    fn suffix(model: &WordModel, text: &str) -> Option<String> {
        model.complete(text).map(|p| p.suffix)
    }

    #[test]
    fn completes_the_word_most_likely_after_its_context() {
        let model = trained(&[
            "run the tests",
            "run the tests again",
            "fix the template",
            "fix the template now",
            "fix the template please",
        ]);
        assert_eq!(suffix(&model, "run the te").as_deref(), Some("sts"));
        assert_eq!(suffix(&model, "fix the te").as_deref(), Some("mplate"));
    }

    #[test]
    fn phrases_require_repeated_joint_evidence_including_stops() {
        let mut model = trained(&[
            "commit and push",
            "please commit and push",
            "now commit and push",
        ]);
        assert_eq!(suffix(&model, "c").as_deref(), Some("ommit and push"));
        assert_eq!(suffix(&model, "commit").as_deref(), Some(" and push"));
        for _ in 0..4 {
            model.observe("commit");
        }
        assert_eq!(suffix(&model, "commit"), None);
    }

    #[test]
    fn draft_vocabulary_is_temporary() {
        let model = WordModel::default();
        let text = "validate ferrite then fer";
        assert_eq!(model.complete(text), None);
        assert_eq!(model.complete_draft(text).unwrap().suffix, "rite");
        assert_eq!(model.complete_draft("then fer"), None);
    }

    #[test]
    fn predicts_the_next_word_after_a_space() {
        let model = trained(&[
            "please run tests",
            "please run tests",
            "please run tests now",
        ]);
        let next = model.complete("please run ").unwrap();
        assert_eq!(next.suffix, "tests");
        assert!(next.confidence > 0.65);
        assert_eq!(model.complete("please run tests. "), None);
        assert_eq!(model.complete("unknown words "), None);
    }

    #[test]
    fn confidence_is_the_share_of_words_with_the_typed_letters() {
        let tied = trained(&["deploy", "deploy", "deploy", "depend", "depend", "depend"]);
        let tie = tied.complete("dep").unwrap();
        assert!((tie.confidence - 0.5).abs() < 1e-9);
        let known = trained(&["add", "add", "add", "add", "add", "address", "address"]);
        let partial = known.complete("ad").unwrap();
        assert_eq!(partial.suffix, "d");
        assert!(known.complete("add").unwrap().confidence < 0.5);
    }

    #[test]
    fn suggests_only_words_seen_often_enough() {
        let model = trained(&["refactor once"]);
        assert_eq!(model.complete("ref"), None);
    }

    #[test]
    fn keeps_the_usual_casing_and_follows_typed_capitals() {
        let model = trained(&["ask Ozan about it", "tell Ozan now"]);
        assert_eq!(suffix(&model, "ask oz").as_deref(), Some("an"));
        let lower = trained(&["so please go", "so please stop"]);
        assert_eq!(suffix(&lower, "PLE").as_deref(), Some("ASE"));
        assert_eq!(suffix(&lower, "Ple").as_deref(), Some("ase"));
        assert_eq!(suffix(&lower, "P").as_deref(), Some("lease"));
    }

    #[test]
    fn samples_are_prose_not_prompt_commands() {
        let sample = format!("{}\n/model graphite", "long sample\n".repeat(400));
        let model = trained(&[&sample, &sample]);
        assert_eq!(suffix(&model, "/model gra").as_deref(), Some("phite"));
        assert_eq!(model.complete("see src/ma"), None);
    }

    #[test]
    fn sentence_ends_and_lines_break_the_context() {
        let model = trained(&["go now. later", "go now. later", "go now\nlater"]);
        assert_eq!(model.complete("go now "), None);
        assert_eq!(model.complete("go now. "), None);
    }

    #[test]
    fn completes_words_with_multibyte_letters() {
        let model = trained(&["un café noir", "un café crème"]);
        assert_eq!(suffix(&model, "un ca").as_deref(), Some("fé"));
        assert_eq!(suffix(&model, "un CA").as_deref(), Some("FÉ"));
    }
}
