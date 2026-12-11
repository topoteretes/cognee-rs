//! How close an edge is to a query, from the vectors of its endpoints and its
//! own words.
//!
//! Port of Python's `cognee/modules/graph/utils/edge_distance.py` (SDK-1613).
//! Edges have no vectors of their own: cognify no longer embeds edge texts, so
//! there is no `EdgeType_relationship_name` collection to search. An edge is
//! scored from what is stored for the nodes it joins. A chunk's `contains`
//! edge says what the chunk says about the entity, so it takes the chunk's
//! distance; any other edge takes the mean of its endpoints' distances.
//!
//! The relation's own text counts too, without a vector: the share of the
//! query's words it carries ([`relation_text_matches`]) brings its distance
//! closer, by up to [`RELATION_TEXT_WEIGHT`] of it. A word is weighted by how
//! rare it is among the relations being ranked, so the words they all share
//! (the matched entity's name) count for little and a word only a few of them
//! carry (a year, a place, a verb) for much. Only the same word matches: a
//! paraphrase or another form of a word does not.
//!
//! Graph completion and hybrid search rank edges with this one rule.
//!
//! # Case handling
//!
//! Python dedupes query words with `str.casefold` and matches them with a
//! case-insensitive regex (`re.IGNORECASE`), which compares one character at a
//! time by its simple lowercase. Rust's standard library has neither, so
//! [`casefold`] approximates full case folding for the characters where it
//! differs from lowercasing, and [`char_key`] reproduces the per-character
//! comparison, including the equivalences Python's regex engine adds (`ı`/`i`,
//! `ſ`/`s`, `ς`/`σ`, `µ`/`μ`). Words are matched as whole tokens, which is what
//! the Python pattern's word-boundary lookarounds amount to.

use std::collections::HashSet;
use std::sync::LazyLock;

use regex::Regex;

use crate::utils::DEFAULT_STOP_WORDS;

/// The relationship whose edge from a chunk takes the chunk's distance.
pub(crate) const CONTAINS_RELATIONSHIP: &str = "contains";

/// The node types whose `contains` edges speak for the chunk.
const CHUNK_NODE_TYPES: [&str; 2] = ["DocumentChunk", cognee_models::DLT_ROW_TYPE];

/// How much of its distance an edge whose text carries every word of the query
/// loses. Python's `RELATION_TEXT_WEIGHT`.
pub(crate) const RELATION_TEXT_WEIGHT: f32 = 0.5;

/// A word is a run of letters and digits: relationship names join words with
/// `_`, dates with `-`. Python's `[^\W_]+` on `str` is exactly the Unicode
/// letter and number categories.
#[allow(
    clippy::expect_used,
    reason = "a constant pattern that compiles; every test in this module exercises it"
)]
static WORD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[\p{L}\p{N}]+").expect("a constant pattern of two Unicode classes compiles")
});

/// The words of a query that can tell relations apart: no stop words, and one
/// word for all its spellings in upper and lower case.
///
/// A word is kept as the query writes it (its first spelling wins).
/// Lowercasing the query first would split some words: `"İstanbul"`
/// lowercases to `i`, a combining dot and `stanbul`, and the dot is no word
/// character.
pub(crate) fn query_words(query: &str) -> Vec<String> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut words = Vec::new();
    for word in WORD.find_iter(query).map(|found| found.as_str()) {
        if DEFAULT_STOP_WORDS.contains(word.to_lowercase().as_str()) {
            continue;
        }
        if seen.insert(casefold(word)) {
            words.push(word.to_string());
        }
    }
    words
}

/// The share of the query's words each relation text carries, in `[0, 1]`.
///
/// A word weighs its inverse document frequency among `relation_texts` (as
/// BM25 does: `ln(1 + (N - f + 0.5) / (f + 0.5))`), so a word every relation
/// carries adds little. Words of the query that no relation carries are part
/// of the whole, so a relation that carries a small part of the query is
/// brought only a little closer.
pub(crate) fn relation_text_matches<S: AsRef<str>>(query: &str, relation_texts: &[S]) -> Vec<f32> {
    let mut words = query_words(query);
    if words.is_empty() || relation_texts.is_empty() {
        return vec![0.0; relation_texts.len()];
    }
    // Python builds one alternation of the words in sorted order, so a token
    // two query words both match is credited to the first of them.
    words.sort();
    let keys: Vec<String> = words.iter().map(|word| match_key(word)).collect();

    let carried: Vec<Vec<usize>> = relation_texts
        .iter()
        .map(|text| {
            let mut found: Vec<usize> = WORD
                .find_iter(text.as_ref())
                .filter_map(|token| {
                    let token_key = match_key(token.as_str());
                    keys.iter().position(|key| *key == token_key)
                })
                .collect();
            found.sort_unstable();
            found.dedup();
            found
        })
        .collect();

    let mut frequency = vec![0usize; words.len()];
    for found in &carried {
        for &word in found {
            frequency[word] += 1;
        }
    }
    let count = relation_texts.len() as f64;
    let weight: Vec<f64> = frequency
        .iter()
        .map(|&f| {
            let f = f as f64;
            (1.0 + (count - f + 0.5) / (f + 0.5)).ln()
        })
        .collect();
    let whole: f64 = weight.iter().sum();
    carried
        .iter()
        .map(|found| (found.iter().map(|&word| weight[word]).sum::<f64>() / whole) as f32)
        .collect()
}

/// The edge's distance to the query, or `None` when neither endpoint has one
/// to give.
///
/// `source_distance` and `target_distance` are the endpoints' vector
/// distances; `None` for an endpoint without a stored vector or outside the
/// scored set. `text_match` is the edge's [`relation_text_matches`] value for
/// the query. A `contains` edge from a chunk ([`CHUNK_NODE_TYPES`]) takes the
/// chunk's distance alone; any other edge the mean of the known ones.
pub(crate) fn edge_distance(
    relationship_name: Option<&str>,
    source_type: Option<&str>,
    source_distance: Option<f32>,
    target_distance: Option<f32>,
    text_match: f32,
) -> Option<f32> {
    let distance = if relationship_name == Some(CONTAINS_RELATIONSHIP)
        && source_type.is_some_and(|node_type| CHUNK_NODE_TYPES.contains(&node_type))
    {
        source_distance
    } else {
        let known: Vec<f32> = [source_distance, target_distance]
            .into_iter()
            .flatten()
            .collect();
        (!known.is_empty()).then(|| known.iter().sum::<f32>() / known.len() as f32)
    }?;
    Some(distance * (1.0 - RELATION_TEXT_WEIGHT * text_match))
}

/// A word in the form query words are deduped by: an approximation of
/// Python's `str.casefold`, which is lowercasing plus a few foldings that
/// lowercasing alone does not do.
fn casefold(word: &str) -> String {
    let mut folded = String::with_capacity(word.len());
    for c in word.chars() {
        match c {
            'ß' | 'ẞ' => folded.push_str("ss"),
            'ς' => folded.push('σ'),
            'ſ' => folded.push('s'),
            'µ' => folded.push('μ'),
            'ﬀ' => folded.push_str("ff"),
            'ﬁ' => folded.push_str("fi"),
            'ﬂ' => folded.push_str("fl"),
            'ﬃ' => folded.push_str("ffi"),
            'ﬄ' => folded.push_str("ffl"),
            'ﬅ' | 'ﬆ' => folded.push_str("st"),
            _ => folded.extend(c.to_lowercase()),
        }
    }
    folded
}

/// A word in the form two words compare equal by without regard to case: one
/// [`char_key`] per character, so it keeps the word's length as Python's
/// character-by-character case-insensitive match does.
fn match_key(word: &str) -> String {
    word.chars().map(char_key).collect()
}

/// A character's case-insensitive identity: its simple lowercase, taken once
/// more through uppercase so characters Python's regex engine treats as equal
/// (`ı`, `ſ`, `ς`, `µ`) meet their plain forms. A character whose uppercase is
/// several characters (`ß`) keeps its lowercase.
fn char_key(c: char) -> char {
    let lower = simple_lowercase(c);
    let mut upper = lower.to_uppercase();
    match (upper.next(), upper.next()) {
        (Some(single), None) => simple_lowercase(single),
        _ => lower,
    }
}

/// The first character of a character's lowercase: its simple lowercase
/// mapping. Only `İ` lowercases to more than one character, and its simple
/// mapping is the `i` this keeps.
fn simple_lowercase(c: char) -> char {
    c.to_lowercase().next().unwrap_or(c)
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
mod tests {
    //! Ports of Python's `tests/unit/modules/graph/test_edge_distance.py`.

    use std::collections::HashSet;

    use super::*;

    fn approx(left: Option<f32>, right: f32) -> bool {
        left.is_some_and(|left| (left - right).abs() < 1e-6)
    }

    fn word_set(query: &str) -> HashSet<String> {
        query_words(query).into_iter().collect()
    }

    fn set(words: &[&str]) -> HashSet<String> {
        words.iter().map(|word| (*word).to_string()).collect()
    }

    #[test]
    fn a_chunk_contains_edge_takes_the_chunk_distance() {
        assert_eq!(
            edge_distance(
                Some("contains"),
                Some("DocumentChunk"),
                Some(0.2),
                Some(0.9),
                0.0
            ),
            Some(0.2)
        );
        assert_eq!(
            edge_distance(Some("contains"), Some("DltRow"), Some(0.3), Some(0.9), 0.0),
            Some(0.3)
        );
    }

    #[test]
    fn a_chunk_contains_edge_without_a_chunk_vector_is_unscored() {
        assert_eq!(
            edge_distance(
                Some("contains"),
                Some("DocumentChunk"),
                None,
                Some(0.9),
                0.0
            ),
            None
        );
    }

    #[test]
    fn any_other_edge_takes_the_mean_of_its_endpoints() {
        assert!(approx(
            edge_distance(Some("works_at"), Some("Entity"), Some(0.2), Some(0.6), 0.0),
            0.4
        ));
        // "contains" from something that is not a chunk is an ordinary edge.
        assert!(approx(
            edge_distance(Some("contains"), Some("Entity"), Some(0.2), Some(0.6), 0.0),
            0.4
        ));
    }

    #[test]
    fn an_endpoint_without_a_distance_does_not_count() {
        assert_eq!(
            edge_distance(Some("joined_on"), Some("Entity"), Some(0.3), None, 0.0),
            Some(0.3)
        );
        assert_eq!(
            edge_distance(Some("joined_on"), Some("Timestamp"), None, Some(0.5), 0.0),
            Some(0.5)
        );
        assert_eq!(
            edge_distance(Some("rel"), Some("Entity"), None, None, 0.0),
            None
        );
    }

    #[test]
    fn a_relation_that_carries_the_query_s_words_comes_closer() {
        assert!(approx(
            edge_distance(Some("works_at"), Some("Entity"), Some(0.4), Some(0.6), 1.0),
            0.25
        ));
        assert!(approx(
            edge_distance(Some("works_at"), Some("Entity"), Some(0.4), Some(0.6), 0.5),
            0.375
        ));
        assert!(approx(
            edge_distance(
                Some("contains"),
                Some("DocumentChunk"),
                Some(0.4),
                Some(0.9),
                1.0
            ),
            0.2
        ));
        // Words alone do not score an edge no endpoint scores.
        assert_eq!(
            edge_distance(Some("rel"), Some("Entity"), None, None, 1.0),
            None
        );
    }

    /// The distinguishing word (the year) decides, not the name every
    /// relation shares.
    #[test]
    fn a_word_only_a_few_relations_carry_outweighs_one_they_all_carry() {
        let mut texts: Vec<String> = (0..30)
            .map(|index| {
                format!(
                    "Person{index} joined Northwind Labs on 2018-0{}-12.",
                    1 + index % 9
                )
            })
            .collect();
        texts.push("Ada joined Northwind Labs on 2019-06-22.".to_string());
        texts.push("Northwind Labs launched Foxglove.".to_string());
        let matches = relation_text_matches("Who joined Northwind Labs in 2019?", &texts);
        let max = matches.iter().copied().fold(f32::MIN, f32::max);
        assert_eq!(matches[30], max);
        assert!(matches[30] > 2.0 * matches[0]);
        assert!(matches[0] > 0.0);
        assert!(matches[31] < matches[0]);
    }

    #[test]
    fn a_query_word_no_relation_carries_still_counts_in_the_whole() {
        let matches =
            relation_text_matches("Where is Acme located?", &["Acme has an office in Oslo."]);
        assert_eq!(matches.len(), 1);
        assert!(0.0 < matches[0] && matches[0] < 1.0);
    }

    /// A relationship name's words are joined by `_`, a date's by `-`.
    #[test]
    fn words_are_letters_and_digits_and_stop_words_do_not_count() {
        assert_eq!(
            word_set("Who has an office in Oslo?"),
            set(&["office", "Oslo"])
        );
        assert_eq!(
            word_set("WHO moved to Oslo, and who left oslo?"),
            set(&["moved", "Oslo", "left"])
        );
        let matches =
            relation_text_matches("Who has an office in Oslo?", &["has_office_in", "works_at"]);
        assert!(matches[0] > 0.0);
        assert_eq!(matches[1], 0.0);
        assert_eq!(
            relation_text_matches("Who joined in 2021?", &["joined on 2021-03-14"]),
            [1.0]
        );
        assert_eq!(relation_text_matches("what is it?", &["anything"]), [0.0]);
        assert_eq!(relation_text_matches("Oslo", &["Osloville"]), [0.0]);
    }

    /// `"İstanbul"` matches `"istanbul"` without regard to case, and its
    /// lowercase is `"i̇stanbul"` (with a combining dot), which is no word of
    /// the query.
    #[test]
    fn a_match_that_lowercases_to_another_string_counts_as_the_query_s_word() {
        assert_eq!(
            relation_text_matches(
                "istanbul",
                &["Ada lives in İstanbul.", "Ada lives in Oslo."]
            ),
            [1.0, 0.0]
        );
        // The other way round, and the same spelling on both sides.
        assert_eq!(
            word_set("Who lives in İstanbul?"),
            set(&["lives", "İstanbul"])
        );
        assert_eq!(
            relation_text_matches("Who lives in İstanbul?", &["Ada lives in istanbul."]),
            [1.0]
        );
        assert_eq!(
            relation_text_matches("Who lives in İstanbul?", &["Ada lives in İstanbul."]),
            [1.0]
        );
    }

    /// Rust-only: no relation texts yield no matches, and a query of stop
    /// words alone matches nothing.
    #[test]
    fn no_texts_or_no_words_match_nothing() {
        assert!(relation_text_matches::<&str>("Oslo", &[]).is_empty());
        assert_eq!(relation_text_matches("Who is it?", &["it is"]), [0.0]);
    }

    /// Rust-only: the case equivalences Python's regex engine applies, and
    /// the foldings `casefold` adds over lowercasing.
    #[test]
    fn case_equivalences_follow_python() {
        assert_eq!(relation_text_matches("STRASSE", &["Straße"]), [0.0]);
        assert_eq!(relation_text_matches("Straße", &["STRAẞE"]), [1.0]);
        assert_eq!(relation_text_matches("ΟΔΟΣ", &["οδος", "οδοσ"]), [1.0, 1.0]);
        // One word for both spellings: casefold makes them the same word.
        assert_eq!(query_words("Straße STRASSE"), ["Straße"]);
    }
}
