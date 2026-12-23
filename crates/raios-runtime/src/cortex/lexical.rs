//! Keyword side of memory search: BM25 over chunk texts and Reciprocal Rank Fusion.
//!
//! Std only on purpose, so it can be tested alone (`rustc --test lexical.rs`).
//! Memory is small (a few thousand chunks), so BM25 is computed per query in memory.

use std::collections::{HashMap, HashSet};

const K1: f32 = 1.2;
const B: f32 = 0.75;
/// Tokens longer than this are cut. shortcut: crude stemming, fine for Turkish suffixes
/// and English endings; replace with a real stemmer if wrong matches show up.
const STEM_CHARS: usize = 6;

const STOPWORDS: &[&str] = &[
    "the", "and", "for", "with", "how", "what", "where", "when", "why", "are", "was", "does",
    "did",
    // Written in folded form (dotless i already turned into i), as `tokenize` returns them.
    "ile", "ve", "bir", "bu", "şu", "ne", "nasil", "neden", "nerede", "için", "var", "yok", "mi",
    "mu", "mü", "da", "de", "ki", "ama",
];

/// Lowercase alphanumeric tokens (2+ chars), cut to `STEM_CHARS`.
pub fn tokenize(text: &str) -> Vec<String> {
    let folded: String = text
        .chars()
        .flat_map(|c| match c {
            // Turkish dotted/dotless i fold to plain i, so "ÇALIŞIYOR" matches "çalışıyor".
            'İ' | 'ı' => vec!['i'],
            c => c.to_lowercase().collect(),
        })
        .collect();
    folded
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| t.chars().count() >= 2)
        .map(|t| t.chars().take(STEM_CHARS).collect())
        .collect()
}

/// Query terms: unique, stopwords removed. A query made only of stopwords keeps them.
pub fn query_terms(query: &str) -> Vec<String> {
    let all: Vec<String> = {
        let mut seen = HashSet::new();
        tokenize(query)
            .into_iter()
            .filter(|t| seen.insert(t.clone()))
            .collect()
    };
    let kept: Vec<String> = all
        .iter()
        .filter(|t| !STOPWORDS.contains(&t.as_str()))
        .cloned()
        .collect();
    if kept.is_empty() {
        all
    } else {
        kept
    }
}

#[derive(Debug, PartialEq)]
pub struct Lexical {
    /// (doc index, bm25 score, matched query terms), best first. Only docs with a match.
    pub hits: Vec<(usize, f32, usize)>,
    /// Query terms after stopword removal.
    pub terms: usize,
    /// Of those, terms that occur in at least one document.
    pub known: usize,
}

pub fn bm25(docs: &[&str], query: &str) -> Lexical {
    let terms = query_terms(query);
    let toks: Vec<Vec<String>> = docs.iter().map(|d| tokenize(d)).collect();
    let n = docs.len() as f32;
    let avg = (toks.iter().map(Vec::len).sum::<usize>() as f32 / n.max(1.0)).max(1.0);

    let mut df: HashMap<&str, usize> = HashMap::new();
    for t in &terms {
        df.insert(t, toks.iter().filter(|d| d.contains(t)).count());
    }
    let known = df.values().filter(|&&c| c > 0).count();

    let mut hits = Vec::new();
    for (i, d) in toks.iter().enumerate() {
        let (mut score, mut matched) = (0.0f32, 0usize);
        for t in &terms {
            let tf = d.iter().filter(|x| *x == t).count() as f32;
            if tf == 0.0 {
                continue;
            }
            matched += 1;
            let dfc = df[t.as_str()] as f32;
            let idf = (1.0 + (n - dfc + 0.5) / (dfc + 0.5)).ln();
            score += idf * tf * (K1 + 1.0) / (tf + K1 * (1.0 - B + B * d.len() as f32 / avg));
        }
        if matched > 0 {
            hits.push((i, score, matched));
        }
    }
    hits.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    Lexical {
        hits,
        terms: terms.len(),
        known,
    }
}

/// Reciprocal Rank Fusion: score(d) = sum over rankings of 1 / (k + rank), rank from 1.
/// Returns (doc, score), best first; ties go to the lower doc index.
pub fn rrf(rankings: &[&[usize]], k: f64) -> Vec<(usize, f64)> {
    let mut acc: HashMap<usize, f64> = HashMap::new();
    for r in rankings {
        for (pos, &doc) in r.iter().enumerate() {
            *acc.entry(doc).or_insert(0.0) += 1.0 / (k + (pos + 1) as f64);
        }
    }
    let mut out: Vec<_> = acc.into_iter().collect();
    out.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokenize_folds_turkish_capital_i_and_cuts_long_words() {
        assert_eq!(tokenize("İstanbul ÇALIŞIYOR"), vec!["istanb", "çalişi"]);
        assert_eq!(tokenize("çalışıyor"), vec!["çalişi"]);
    }

    #[test]
    fn suffixes_still_match() {
        let r = bm25(&["resurrection saves", "other text"], "resurrect");
        assert_eq!(r.hits.len(), 1);
        assert_eq!(r.hits[0].0, 0);
    }

    #[test]
    fn doc_with_both_terms_beats_doc_with_one() {
        let docs = [
            "tmux only here",
            "tmux resurrect together",
            "resurrect only",
        ];
        let r = bm25(&docs, "tmux resurrect");
        assert_eq!(r.hits[0].0, 1);
        assert_eq!(r.hits[0].2, 2);
        assert_eq!((r.terms, r.known), (2, 2));
    }

    #[test]
    fn rarer_term_weighs_more() {
        let docs = ["common common rare", "common common common", "common"];
        let r = bm25(&docs, "common rare");
        assert_eq!(r.hits[0].0, 0);
    }

    #[test]
    fn nonsense_query_has_no_known_terms() {
        let r = bm25(&["alpha beta", "gamma"], "zzqxnonsense9981");
        assert!(r.hits.is_empty());
        assert_eq!((r.terms, r.known), (1, 0));
    }

    #[test]
    fn stopwords_are_dropped_unless_nothing_else_is_left() {
        assert_eq!(query_terms("nasıl çalışır"), vec!["çalişi"]);
        assert_eq!(query_terms("the and"), vec!["the", "and"]);
    }

    #[test]
    fn empty_corpus_and_empty_query_do_not_panic() {
        assert!(bm25(&[], "anything").hits.is_empty());
        let r = bm25(&["a text"], "");
        assert_eq!((r.terms, r.known, r.hits.len()), (0, 0, 0));
    }

    #[test]
    fn rrf_puts_docs_found_by_both_rankings_first() {
        let fused = rrf(&[&[5, 7, 9], &[7, 5, 8]], 60.0);
        let order: Vec<usize> = fused.iter().map(|x| x.0).collect();
        assert_eq!(&order[..2], &[5, 7]); // equal totals, lower index first
        assert_eq!(order.len(), 4);
        assert!(fused[0].1 > fused[2].1);
    }
}
