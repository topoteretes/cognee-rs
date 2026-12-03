//! Deterministic name-level checks shared by every place that matches text to
//! ontology keys — a port of Python's `cognee/modules/ontology/term_matching.py`.
//!
//! The resolver's fuzzy matcher is tuned for single names (`customers` vs
//! `customer`). Grounding feeds it multi-word strings too, and a ratio over the
//! whole string happily accepts `enterprise_customer_acme` for
//! `EnterpriseCustomer`, swallowing the token that named the individual. These
//! helpers are the guard rails:
//!
//! - [`multiword_match_is_sound`] — every content token of a multi-word term
//!   must appear in the matched name, so a fuzzy hit cannot drag in an
//!   unrelated word.
//! - [`lookup_words`] — the exact lookup: words as written, or with the last
//!   word singular, against a [`compact_key_index`].
//! - [`find_class_named_in`] — the "contains the class name" rule: an entity
//!   whose *name* ends its head noun phrase with an ontology class
//!   (`credit exposure to acme` → `CreditExposure`) is grounded in that class
//!   even when its extracted *type* matches nothing.
//!
//! No LLM, no I/O; every function is pure over strings.

use std::collections::HashMap;

/// Tokens this short are never singularized (`bus`, `gas`, `its`).
const MIN_SINGULAR_LENGTH: usize = 3;

/// Function words: not content words of a fuzzy match, and one alone never
/// matches a key (`will`, `may` are not the classes `Will` / `May`). Inside a
/// longer run they stay: an exact key decides (`line of credit`, `new york`).
const STOPWORDS: &[&str] = &[
    "a", "an", "the", "and", "or", "but", "if", "then", "else", "of", "for", "to", "in", "on",
    "at", "by", "with", "from", "as", "into", "onto", "about", "over", "under", "between",
    "within", "without", "across", "after", "before", "during", "through", "this", "that", "these",
    "those", "there", "here", "what", "which", "who", "whom", "whose", "when", "where", "why",
    "how", "is", "are", "was", "were", "be", "been", "being", "am", "do", "does", "did", "done",
    "have", "has", "had", "having", "will", "would", "shall", "should", "can", "could", "may",
    "might", "must", "our", "your", "their", "its", "his", "her", "my", "me", "we", "you", "they",
    "them", "us", "it", "i", "he", "she", "not", "no", "yes", "all", "any", "each", "every",
    "some", "many", "much", "more", "most", "few", "less", "least", "own", "same", "other", "such",
    "than", "too", "very", "just", "also", "only", "ever", "never", "now", "new", "old", "up",
    "down", "out", "off", "so",
];

/// Words that close an English head noun phrase: what precedes the first of
/// them is the thing named, what follows qualifies it
/// (`credit exposure *to* acme corporation`).
const PHRASE_BREAKERS: &[&str] = &[
    "of", "to", "for", "in", "on", "at", "by", "with", "from", "as", "into", "onto", "about",
    "over", "under", "between", "within", "without", "across", "after", "before", "during",
    "through", "and", "or", "but", "versus", "vs", "&", "per", "via",
];

fn is_stopword(token: &str) -> bool {
    STOPWORDS.contains(&token)
}

fn is_phrase_breaker(token: &str) -> bool {
    PHRASE_BREAKERS.contains(&token)
}

/// Strip every separator so `credit_exposure` and `CreditExposure` compare
/// equal: lowercase, then keep ASCII letters and digits only.
pub fn compact(name: &str) -> String {
    name.to_lowercase()
        .chars()
        .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        .collect()
}

/// Lowercased word tokens of a name in any casing (`camelCase` is split too).
///
/// Python's `tokens_of`: a space goes between a lowercase letter or digit and
/// the uppercase letter after it, the text is lowercased, and the tokens are
/// the matches of `[a-z0-9]+(?:['\-][a-z0-9]+)*`.
pub fn tokens_of(name: &str) -> Vec<String> {
    let mut spaced = String::with_capacity(name.len() + 8);
    let mut previous: Option<char> = None;
    for c in name.chars() {
        if c.is_ascii_uppercase()
            && previous.is_some_and(|p| p.is_ascii_lowercase() || p.is_ascii_digit())
        {
            spaced.push(' ');
        }
        spaced.push(c);
        previous = Some(c);
    }
    let chars: Vec<char> = spaced.to_lowercase().chars().collect();
    let is_word = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit();

    let mut tokens = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if !is_word(chars[i]) {
            i += 1;
            continue;
        }
        let start = i;
        while i < chars.len() && is_word(chars[i]) {
            i += 1;
        }
        // `(?:['-][a-z0-9]+)*`: a joiner continues the token only when a
        // word character follows it.
        while i + 1 < chars.len() && matches!(chars[i], '\'' | '-') && is_word(chars[i + 1]) {
            i += 1;
            while i < chars.len() && is_word(chars[i]) {
                i += 1;
            }
        }
        tokens.push(chars[start..i].iter().collect());
    }
    tokens
}

/// A cheap singular form, good enough for suffix comparison (never for
/// display).
pub fn singular(token: &str) -> String {
    if token.chars().count() <= MIN_SINGULAR_LENGTH {
        return token.to_string();
    }
    if let Some(stem) = token.strip_suffix("ies") {
        return format!("{stem}y");
    }
    if ["ses", "xes", "zes", "ches", "shes"]
        .iter()
        .any(|suffix| token.ends_with(suffix))
    {
        return token[..token.len() - 2].to_string();
    }
    if token.ends_with('s') && !["ss", "us", "is"].iter().any(|s| token.ends_with(s)) {
        return token[..token.len() - 1].to_string();
    }
    token.to_string()
}

/// Whether a fuzzy match of `term` to `matched_name` is sound: every content
/// word of a multi-word term must appear in the matched name (plural
/// stripped). A single word keeps the resolver's own judgement.
pub fn multiword_match_is_sound(term: &str, matched_name: &str) -> bool {
    let tokens: Vec<String> = tokens_of(term)
        .into_iter()
        .filter(|token| !is_stopword(token))
        .collect();
    if tokens.len() <= 1 {
        return true;
    }
    let compact_name = compact(matched_name);
    tokens
        .iter()
        .all(|token| compact_name.contains(&singular(token)))
}

/// Tokens of the head noun phrase: everything before the first phrase
/// breaker. A name that *starts* with a breaker keeps it out of the head.
pub fn head_phrase_tokens(name: &str) -> Vec<String> {
    let mut head = Vec::new();
    for token in tokens_of(name) {
        if is_phrase_breaker(&token) {
            if head.is_empty() {
                continue;
            }
            break;
        }
        head.push(token);
    }
    head
}

/// `{compact form: key}` for one category's lookup keys; build once per use.
///
/// When two keys compact alike, the lexicographically smallest wins, so the
/// index does not depend on hash order (Python keeps the first in the
/// ontology's own order).
pub fn compact_key_index<I, S>(keys: I) -> HashMap<String, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut sorted: Vec<String> = keys.into_iter().map(|k| k.as_ref().to_string()).collect();
    sorted.sort_unstable();
    let mut index = HashMap::with_capacity(sorted.len());
    for key in sorted {
        let compact_key = compact(&key);
        if !compact_key.is_empty() {
            index.entry(compact_key).or_insert(key);
        }
    }
    index
}

/// The key of `index` (a [`compact_key_index`]) that `words` name, or `None`.
///
/// The words are compared in compact form as written and with the last word
/// singular, so `credit exposures` finds `creditexposure`. A lone stopword
/// never matches.
pub fn lookup_words<'a, S: AsRef<str>>(
    words: &[S],
    index: &'a HashMap<String, String>,
) -> Option<&'a str> {
    let (last, rest) = words.split_last()?;
    if rest.is_empty() && is_stopword(last.as_ref()) {
        return None;
    }
    let joined: String = words.iter().map(AsRef::as_ref).collect();
    let singular_form: String = rest
        .iter()
        .map(AsRef::as_ref)
        .chain(std::iter::once(singular(last.as_ref()).as_str()))
        .collect();
    [joined, singular_form]
        .iter()
        .find_map(|form| index.get(&compact(form)).map(String::as_str))
}

/// The class key that ends the head noun phrase of `name`, if any.
///
/// The class must be a token-aligned *suffix* of the head phrase — the head
/// noun is what the entity is: `customer feedback form` is a `Form`, not a
/// `Customer`, while `acme customer` and `credit exposure to acme` ground in
/// `Customer` / `CreditExposure`. The longest class wins. `class_index` is the
/// classes' [`compact_key_index`].
pub fn find_class_named_in<'a>(
    name: &str,
    class_index: &'a HashMap<String, String>,
) -> Option<&'a str> {
    let head = head_phrase_tokens(name);
    (0..head.len()).find_map(|start| lookup_words(&head[start..], class_index))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn index(keys: &[&str]) -> HashMap<String, String> {
        compact_key_index(keys.iter().copied())
    }

    // The cases of Python's tests/unit/modules/ontology/test_term_matching.py.

    #[test]
    fn multiword_match_rejects_a_swallowed_token() {
        assert!(!multiword_match_is_sound(
            "enterprise_customer_acme",
            "EnterpriseCustomer"
        ));
        assert!(multiword_match_is_sound(
            "enterprise customers",
            "EnterpriseCustomer"
        ));
        assert!(multiword_match_is_sound(
            "credit exposure",
            "CreditExposure"
        ));
        assert!(multiword_match_is_sound("customers", "Customer"));
    }

    #[test]
    fn head_phrase_stops_at_the_first_preposition() {
        assert_eq!(
            head_phrase_tokens("credit exposure to acme corporation"),
            ["credit", "exposure"]
        );
        assert_eq!(
            head_phrase_tokens("customer feedback form"),
            ["customer", "feedback", "form"]
        );
        assert_eq!(head_phrase_tokens("of the customer"), ["the", "customer"]);
    }

    #[test]
    fn find_class_named_in_requires_the_class_to_be_the_head_noun() {
        let classes = index(&["customer", "creditexposure", "company", "form"]);
        assert_eq!(
            find_class_named_in("credit exposure to acme corporation", &classes),
            Some("creditexposure")
        );
        assert_eq!(
            find_class_named_in("credit exposures", &classes),
            Some("creditexposure")
        );
        assert_eq!(
            find_class_named_in("acme customer", &classes),
            Some("customer")
        );
        assert_eq!(
            find_class_named_in("customer feedback form", &classes),
            Some("form")
        );
        assert_eq!(
            find_class_named_in("enterprise customer acme", &classes),
            None
        );
        assert_eq!(find_class_named_in("", &classes), None);
    }

    #[test]
    fn find_class_named_in_skips_only_a_lone_stopword() {
        let classes = index(&["newcustomer", "will"]);
        assert_eq!(
            find_class_named_in("acme new customer", &classes),
            Some("newcustomer")
        );
        assert_eq!(find_class_named_in("the last will", &classes), None);
    }

    #[test]
    fn lookup_words_tries_the_singular_and_skips_a_lone_stopword() {
        let classes = index(&["credit_exposure", "will"]);
        assert_eq!(
            lookup_words(&["credit", "exposures"], &classes),
            Some("credit_exposure")
        );
        assert_eq!(lookup_words(&["will"], &classes), None);
        assert_eq!(lookup_words::<&str>(&[], &classes), None);
    }

    #[test]
    fn singular_forms() {
        assert_eq!(singular("companies"), "company");
        assert_eq!(singular("addresses"), "address");
        assert_eq!(singular("customers"), "customer");
        assert_eq!(singular("status"), "status");
        assert_eq!(singular("bus"), "bus");
    }

    #[test]
    fn tokens_split_camel_case_and_keep_inner_apostrophes() {
        assert_eq!(tokens_of("CreditExposure"), ["credit", "exposure"]);
        assert_eq!(
            tokens_of("acme corporation's credit_exposure"),
            ["acme", "corporation's", "credit", "exposure"]
        );
        assert_eq!(compact("Credit-Exposure_2"), "creditexposure2");
    }

    #[test]
    fn tokens_follow_the_python_pattern() {
        assert_eq!(
            tokens_of("state-of-the-art X--y"),
            ["state-of-the-art", "x", "y"]
        );
        assert_eq!(tokens_of("it's 'quoted' ok-"), ["it's", "quoted", "ok"]);
        assert_eq!(tokens_of("HTTPServer2Go"), ["httpserver2", "go"]);
        assert_eq!(tokens_of("café au lait"), ["caf", "au", "lait"]);
    }

    #[test]
    fn colliding_compact_keys_resolve_deterministically() {
        let classes = index(&["credit_exposure", "creditexposure"]);
        assert_eq!(classes["creditexposure"], "credit_exposure");
    }
}
