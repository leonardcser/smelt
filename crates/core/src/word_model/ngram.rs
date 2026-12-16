//! An interpolated Kneser-Ney 4-gram and the short phrases actually observed
//! after each context. Both use the same word IDs and three-word history.

use std::collections::HashMap;

pub(super) type Id = u32;
pub(super) const START: Id = Id::MAX;
pub(super) const UNKNOWN: Id = START - 1;
const DISCOUNT: f64 = 0.9;

#[derive(Default)]
struct Context {
    total: u32,
    counts: HashMap<Id, u32>,
    // Unlike continuation counts, phrases need raw occurrences, including
    // stops. A stop must count against extending the prompt.
    tails: Vec<[Id; 3]>,
}

#[derive(Default)]
pub(super) struct Ngrams {
    contexts: HashMap<Vec<Id>, Context>,
}

impl Ngrams {
    pub fn observe(&mut self, run: &[Id]) {
        let mut history = [START; 3];
        for (i, &word) in run.iter().enumerate() {
            // Count raw 4-grams. Each lower order counts the distinct left
            // neighbours of its gram, so recurse only on the first sighting.
            for offset in 0..=3 {
                let ctx = self.contexts.entry(history[offset..].to_vec()).or_default();
                ctx.total += 1;
                let count = ctx.counts.entry(word).or_default();
                *count += 1;
                if *count > 1 {
                    break;
                }
            }
            history.rotate_left(1);
            history[2] = word;
            let rest = &run[i + 1..];
            let mut tail = [START; 3];
            let len = rest.len().min(3);
            tail[..len].copy_from_slice(&rest[..len]);
            for offset in 2usize.saturating_sub(i)..3 {
                self.contexts
                    .entry(history[offset..].to_vec())
                    .or_default()
                    .tails
                    .push(tail);
            }
        }
    }

    pub fn distribution(&self, history: [Id; 3], vocabulary: usize) -> Distribution<'_> {
        Distribution {
            uniform: 1.0 / (vocabulary + 1) as f64,
            levels: std::array::from_fn(|n| {
                self.contexts.get(&history[3 - n..]).filter(|c| c.total > 0)
            }),
        }
    }

    /// Prefer the longest context with enough evidence. Extend only along a
    /// repeated joint continuation, never by chaining independent predictions.
    pub fn phrase(&self, history: [Id; 3]) -> Option<(Vec<Id>, f64)> {
        let ctx = (0..3)
            .filter_map(|i| self.contexts.get(&history[i..]))
            .find(|c| c.tails.len() >= 3)?;
        let mut phrase = Vec::new();
        let mut confidence = 0.0;
        for i in 0..3 {
            let mut counts = HashMap::new();
            for tail in &ctx.tails {
                if tail[i] != START && tail.starts_with(&phrase) {
                    *counts.entry(tail[i]).or_insert(0usize) += 1;
                }
            }
            let Some((word, count)) = counts.into_iter().max_by_key(|&(_, n)| n) else {
                break;
            };
            let p = count as f64 / (ctx.tails.len() + 1) as f64;
            if count < 3 || p < 0.7 || p < 0.85 * confidence {
                break;
            }
            phrase.push(word);
            confidence = p;
        }
        (!phrase.is_empty()).then_some((phrase, confidence))
    }
}

pub(super) struct Distribution<'a> {
    uniform: f64,
    levels: [Option<&'a Context>; 4],
}

impl Distribution<'_> {
    pub fn probability(&self, word: Id) -> f64 {
        self.levels
            .iter()
            .flatten()
            .fold(self.uniform, |lower, ctx| {
                let count = ctx.counts.get(&word).copied().unwrap_or_default();
                let reserved = DISCOUNT * ctx.counts.len() as f64;
                ((f64::from(count) - DISCOUNT).max(0.0) + reserved * lower) / f64::from(ctx.total)
            })
    }

    // Every longer context's followers are also bigram followers.
    pub fn followers(&self) -> impl Iterator<Item = Id> + '_ {
        self.levels[1]
            .into_iter()
            .flat_map(|ctx| ctx.counts.keys().copied())
    }
}
