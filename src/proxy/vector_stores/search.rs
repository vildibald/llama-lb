//! Searching by words and by meaning.

use std::{
    cmp::Reverse,
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Duration,
};

use anyhow::Result;
use serde_json::Value;
use tokio::time::timeout;
use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};

use super::filter::Filter;
use crate::{
    proxy::embed::{self, embed},
    state::{App, Caller},
};

/// How many chunks each way of searching adds to the ranking.
const CANDIDATES: u32 = 100;
/// More words of a question are not looked for.
const MAX_WORDS: usize = 40;
/// Shorter words are only found as they are.
const MIN_STEM: usize = 5;
/// How long the vector of a question may take. After that, only words are looked for.
const TIME: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 10 });

/// How results are chosen and put in order.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Ranking {
    /// Worse results are left out.
    pub threshold: f64,
    pub words: f64,
    pub meaning: f64,
}

impl Default for Ranking {
    fn default() -> Self {
        Self {
            threshold: 0.0,
            words: 1.0,
            meaning: 1.0,
        }
    }
}

impl Ranking {
    /// Reads `ranking_options`.
    ///
    /// # Errors
    ///
    /// What is wrong with them.
    pub fn read(options: &Value) -> Result<Self, String> {
        let number = |value: &Value, name: &str, default: f64| {
            if value.is_null() {
                return Ok(default);
            }
            let number = value.as_f64().filter(|number| *number >= 0.0);
            number.ok_or_else(|| format!("`{name}` must be a number from 0"))
        };
        let threshold = number(&options["score_threshold"], "score_threshold", 0.0)?;
        if threshold > 1.0 {
            return Err("`score_threshold` must be at most 1".to_owned());
        }
        let hybrid = &options["hybrid_search"];
        let words = number(&hybrid["text_weight"], "text_weight", 1.0)?;
        let meaning = number(&hybrid["embedding_weight"], "embedding_weight", 1.0)?;
        if words + meaning <= 0.0 {
            return Err("one of the weights in `hybrid_search` must be more than 0".to_owned());
        }
        Ok(Self {
            threshold,
            words,
            meaning,
        })
    }
}

/// What to look for.
#[derive(Debug, Clone, PartialEq)]
pub struct Question<'a> {
    /// All of them belong to the caller.
    pub stores: &'a [String],
    pub texts: &'a [String],
    pub filter: Option<&'a Filter>,
    pub ranking: Ranking,
    pub max_results: usize,
}

/// A chunk that was found.
#[derive(Debug, Clone, PartialEq)]
pub struct Hit {
    pub file_id: String,
    pub name: String,
    pub attributes: Value,
    /// From 0 to 1, compared with the other chunks for this question.
    pub score: f64,
    pub text: String,
}

/// The best chunks, best first.
pub async fn search(app: &Arc<App>, caller: &Caller, question: &Question<'_>) -> Result<Vec<Hit>> {
    let mut files = app.db.searchable(question.stores).await?;
    if let Some(filter) = question.filter {
        files.retain(|file| filter.allows(&file.attributes));
    }
    app.db.touch_stores(question.stores).await?;
    if files.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<_> = files.iter().map(|file| file.id).collect();
    let mut rankings = Vec::new();
    if question.ranking.meaning > 0.0 {
        for near in by_meaning(app, caller, question.texts, &ids).await? {
            rankings.push((question.ranking.meaning, near));
        }
    }
    // Without vectors, words are better than nothing.
    let has_vectors = !rankings.is_empty();
    let weight = match question.ranking.words {
        weight if weight > 0.0 => Some(weight),
        _ => (!has_vectors).then_some(1.0),
    };
    if let Some(weight) = weight {
        for text in question.texts {
            let found = by_words(app, question.stores, &ids, text, has_vectors).await?;
            rankings.push((weight, found));
        }
    }
    // What finds nothing at all says nothing about the others.
    rankings.retain(|(_, found)| !found.is_empty());
    let mut best = merged(&rankings);
    best.retain(|(_, score)| *score >= question.ranking.threshold);
    best.truncate(question.max_results);

    let ids: Vec<_> = best.iter().map(|(id, _)| *id).collect();
    let chunks = app.db.chunks(&ids).await?.into_iter();
    let mut chunks: HashMap<_, _> = chunks.map(|chunk| (chunk.id, chunk)).collect();
    let files: HashMap<_, _> = files.into_iter().map(|file| (file.id, file)).collect();
    let hits = best.into_iter().filter_map(|(id, score)| {
        // It may be gone by now.
        let chunk = chunks.remove(&id)?;
        let file = files.get(&chunk.store_file_id)?;
        Some(Hit {
            file_id: file.file_id.clone(),
            name: file.name.clone(),
            attributes: file.attributes.0.clone(),
            score,
            text: chunk.text,
        })
    });
    Ok(hits.collect())
}

/// How well chunks fit, from 0 to 1, best first.
type Ranked = Vec<(i64, f64)>;

/// The weighted average of several rankings. A chunk that is missing in one counts as 0 there.
fn merged(rankings: &[(f64, Ranked)]) -> Ranked {
    let mut scores: HashMap<i64, f64> = HashMap::new();
    let all: f64 = rankings.iter().map(|(weight, _)| weight).sum();
    for (weight, found) in rankings {
        for (id, score) in found {
            *scores.entry(*id).or_default() += weight / all * score;
        }
    }
    let mut best: Vec<_> = scores.into_iter().collect();
    best.sort_by(|(a, x), (b, y)| y.total_cmp(x).then(a.cmp(b)));
    best
}

/// The best chunks with words of a text. Next to a search by meaning, a chunk only counts as much as
/// it has of the text: otherwise those that only share words like "how" and "my" would win.
async fn by_words(
    app: &App,
    stores: &[String],
    ids: &[i64],
    text: &str,
    has_vectors: bool,
) -> Result<Ranked> {
    let words = words(text);
    if words.is_empty() {
        return Ok(Vec::new());
    }
    let expression = expression(&words);
    let found = app
        .db
        .chunks_with_words(stores, ids, &expression, CANDIDATES);
    let mut found = found.await?;
    let best = found.first().map_or(1.0, |(_, score)| *score);
    for (_, score) in &mut found {
        *score = if best > 0.0 { *score / best } else { 1.0 };
    }
    if has_vectors {
        let ids: Vec<_> = found.iter().map(|(id, _)| *id).collect();
        let chunks = app.db.chunks(&ids).await?.into_iter();
        let shares: HashMap<_, _> = chunks
            .map(|chunk| (chunk.id, share(&words, &chunk.text)))
            .collect();
        for (id, score) in &mut found {
            *score *= shares.get(id).map_or(0.0, |share| share * share);
        }
    }
    Ok(found)
}

/// The nearest chunks for each text. There are none if the texts have no vectors.
async fn by_meaning(
    app: &Arc<App>,
    caller: &Caller,
    texts: &[String],
    ids: &[i64],
) -> Result<Vec<Ranked>> {
    let Some(maker) = embed::maker(&caller.snapshot) else {
        return Ok(Vec::new());
    };
    let prefix = &caller.snapshot.config().file_search.query_prefix;
    let texts: Vec<_> = texts.iter().map(|text| format!("{prefix}{text}")).collect();
    let vectors = match timeout(TIME, embed(app, caller, &texts, TIME)).await {
        Ok(Ok(vectors)) => vectors,
        Ok(Err(error)) => {
            tracing::warn!("searching files by words only: {error}");
            return Ok(Vec::new());
        }
        Err(_) => {
            tracing::warn!("searching files by words only: the embedding model took too long");
            return Ok(Vec::new());
        }
    };
    let mut near = vec![Vec::new(); vectors.len()];
    let see = |id: i64, data: &[u8]| {
        for (vector, near) in vectors.iter().zip(&mut near) {
            if let Some(similarity) = embed::similarity(vector, data) {
                near.push((similarity, id));
            }
        }
    };
    app.db.each_vector(ids, &maker, see).await?;
    let best = near.into_iter().map(|mut near| {
        near.sort_by(|(x, a), (y, b)| y.total_cmp(x).then(a.cmp(b)));
        near.truncate(CANDIDATES as usize);
        spread(&near)
    });
    // Without any vector, this ranking would only make the scores of the other one worse.
    Ok(best.filter(|found| !found.is_empty()).collect())
}

/// Stretches similarities, best first, from 0 to 1. Those of a model are often close together.
fn spread(near: &[(f32, i64)]) -> Ranked {
    let (Some((best, _)), Some((worst, _))) = (near.first(), near.last()) else {
        return Vec::new();
    };
    let range = f64::from(best - worst);
    let score = |similarity: f32| {
        if range > 0.0 {
            f64::from(similarity - worst) / range
        } else {
            1.0
        }
    };
    let scores = near
        .iter()
        .map(|(similarity, id)| (*id, score(*similarity)));
    scores.collect()
}

/// The words of a question. The longest ones come first, because they say the most.
fn words(text: &str) -> Vec<String> {
    let words = text.split(|c: char| !c.is_alphanumeric());
    let mut words: Vec<_> = words
        .filter(|word| word.chars().count() > 1)
        .map(str::to_lowercase)
        .collect();
    words.sort_by_key(|word| Reverse(word.chars().count()));
    let mut seen = HashSet::new();
    words.retain(|word| seen.insert(word.clone()));
    words.truncate(MAX_WORDS);
    words
}

/// The beginning of a long word, because many languages change the ends of words.
fn stem(word: &str) -> Option<String> {
    let length = word.chars().count();
    let is_long = length >= MIN_STEM && !word.contains(|c: char| c.is_ascii_digit());
    is_long.then(|| word.chars().take(length - (length / 4).min(3)).collect())
}

/// Any of the words, for FTS5.
fn expression(words: &[String]) -> String {
    let terms = words.iter().map(|word| {
        let stem = stem(word).map(|stem| format!(" OR \"{stem}\"*"));
        format!("\"{word}\"{}", stem.unwrap_or_default())
    });
    terms.collect::<Vec<_>>().join(" OR ")
}

/// A text as the index sees it: in lower case, without accents.
fn folded(text: &str) -> String {
    let text = text.nfd().filter(|c| !is_combining_mark(*c));
    text.collect::<String>().to_lowercase()
}

/// How much of the words is in a text, by their length.
fn share(words: &[String], text: &str) -> f64 {
    let text = folded(text);
    let there: HashSet<_> = text.split(|c: char| !c.is_alphanumeric()).collect();
    let (mut all, mut found) = (0_u32, 0_u32);
    for word in words {
        let length = u32::try_from(word.chars().count()).unwrap_or(u32::MAX);
        all = all.saturating_add(length);
        let has = there.contains(folded(word).as_str())
            || stem(word).is_some_and(|stem| {
                let stem = folded(&stem);
                there.iter().any(|word| word.starts_with(&stem))
            });
        if has {
            found = found.saturating_add(length);
        }
    }
    f64::from(found) / f64::from(all.max(1))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn words_cannot_be_operators() {
        let words = words("Aká je \"zmluva\" OR NEAR(x)* č. A123-45?");
        assert_eq!(
            expression(&words),
            "\"zmluva\" OR \"zmluv\"* OR \"near\" OR \"a123\" OR \"aká\" OR \"je\" OR \"or\" OR \"45\""
        );
        assert_eq!(super::words("? a !"), [""; 0]);
    }

    #[test]
    fn rankings_are_merged() {
        let best = merged(&[
            (1.0, vec![(1, 1.0), (2, 0.9), (3, 0.0)]),
            (1.0, vec![(2, 1.0), (4, 0.8)]),
        ]);
        let ids: Vec<_> = best.iter().map(|(id, _)| *id).collect();
        assert_eq!(ids, [2, 1, 4, 3]);
        assert!(best.iter().all(|(_, score)| (0.0..=1.0).contains(score)));
        let best = merged(&[(0.1, vec![(1, 1.0)]), (0.9, vec![(2, 1.0)])]);
        assert_eq!(best[0].0, 2);
    }

    #[test]
    fn similarities_are_spread() {
        let near = spread(&[(0.75, 5), (0.5, 6), (0.25, 7)]);
        assert_eq!(near, [(5, 1.0), (6, 0.5), (7, 0.0)]);
        assert_eq!(spread(&[(0.3, 5)]), [(5, 1.0)]);
        assert_eq!(spread(&[]), []);
    }

    #[test]
    fn long_words_say_more_than_short_ones() {
        let words = words("Kde je moja VÝPLATA?");
        let share = |text| share(&words, text);
        assert!(share("Je to tu.") < 0.2);
        // Without accents, and with another end.
        assert!(share("O vyplate rozhoduje vedúci.") > 0.4);
        assert!((share("kde je moja výplata") - 1.0).abs() < 1e-9);
        assert!(share("") < 1e-9);
    }

    #[test]
    fn ranking_options_are_checked() {
        assert_eq!(Ranking::read(&Value::Null), Ok(Ranking::default()));
        let options = json!({
            "ranker": "auto", "score_threshold": 0.5,
            "hybrid_search": {"text_weight": 0, "embedding_weight": 2},
        });
        let ranking = Ranking {
            threshold: 0.5,
            words: 0.0,
            meaning: 2.0,
        };
        assert_eq!(Ranking::read(&options), Ok(ranking));
        for wrong in [
            json!({"score_threshold": 2}),
            json!({"score_threshold": "x"}),
            json!({"hybrid_search": {"text_weight": -1}}),
            json!({"hybrid_search": {"text_weight": 0, "embedding_weight": 0}}),
        ] {
            assert!(Ranking::read(&wrong).is_err(), "{wrong}");
        }
    }
}
