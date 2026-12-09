//! Query parsing and the two search modes.
//!
//! * **exact**: every term must occur (case- and accent-insensitive substring) somewhere in the
//!   session.
//! * **fuzzy** (default): typo-tolerant match on titles, then exact matches in the
//!   conversation, then near matches (an extra, missing, wrong or swapped character).
//!
//! Terms are separated by spaces and must all match (in any order, anywhere in the session);
//! sessions where they appear together as typed rank first. `"quoted text"` is matched as one
//! literal phrase and `-term` excludes sessions containing it. Punctuation around an unquoted
//! word (`kafka?`, `(kafka)`, `kafka*`) is ignored. Terms of one or two characters match
//! whole words only (`mv`, `s3`, `go`).

use crate::store::{SessionRow, Store};
use crate::text::{self, Snippet};
use anyhow::Result;
use nucleo_matcher::pattern::{Atom, AtomKind, CaseMatching, Normalization};
use nucleo_matcher::{Config, Matcher, Utf32Str};
use serde::Serialize;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

/// Shortest term the trigram index can look up. Shorter terms only match titles, projects
/// and branches (a 1–2 letter substring of every conversation would match nearly everything).
pub const MIN_INDEXED_CHARS: usize = 3;
/// Shortest term that always gets near-match (typo) tolerance. Shorter words produce too many
/// accidental hits (`gradle` minus one letter is `grade`, which matches every `upgrade`).
pub const NEAR_MIN_CHARS: usize = 7;
/// Shortest term that gets typo tolerance when it looks misspelled: it occurs in no session as
/// typed. (A real word, however rare, is not corrected: `form` must not find every `from`, nor
/// `react` every `create`.)
pub const TYPO_MIN_CHARS: usize = 4;
/// Most spelling corrections tried per term.
const MAX_CORRECTIONS: usize = 8;
/// Characters of context on each side of a match in snippets.
pub const SNIPPET_RADIUS: usize = 80;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Exact,
    #[default]
    Fuzzy,
}

impl Mode {
    pub fn label(self) -> &'static str {
        match self {
            Mode::Exact => "exact",
            Mode::Fuzzy => "fuzzy",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Mode::Exact => Mode::Fuzzy,
            Mode::Fuzzy => Mode::Exact,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Term {
    pub text: String,
    pub negated: bool,
    /// Written in quotes: matched literally, without typo tolerance.
    pub quoted: bool,
}

impl Term {
    fn chars(&self) -> usize {
        self.text.chars().count()
    }

    /// Long enough for the trigram index on its own.
    fn indexed(&self) -> bool {
        self.chars() >= MIN_INDEXED_CHARS
    }

    /// Matched as a whole word (`mv`, `s3`), not as a substring.
    fn whole_word(&self) -> bool {
        self.chars() <= text::WHOLE_WORD_MAX_CHARS
    }

    /// Searchable in the conversation (single characters only match titles).
    fn in_content(&self) -> bool {
        self.chars() >= 2
    }

    /// One word of letters and digits, which can be misspelled and corrected.
    fn word(&self) -> bool {
        !self.quoted && self.text.chars().all(char::is_alphanumeric)
    }
}

/// Punctuation stripped from the start of an unquoted word.
const LEADING: &[char] = &['(', '[', '{', '"', '\'', '`', '*', '“', '‘'];
/// Punctuation stripped from the end of an unquoted word (`kafka?`, `kafka,`, `kafka*`).
const TRAILING: &[char] = &[
    ')', ']', '}', '"', '\'', '`', '*', ',', ';', ':', '!', '?', '.', '…', '”', '’',
];

/// Split a query into terms: whitespace separated, `"…"` for phrases, `-` prefix to exclude.
/// A word starting with `--` (a command-line flag such as `--force`) is searched for as is.
/// Sentence punctuation and wildcards around an unquoted word are dropped.
pub fn parse_query(query: &str) -> Vec<Term> {
    let mut terms = Vec::new();
    let mut chars = query.chars().peekable();
    loop {
        while chars.next_if(|c| c.is_whitespace()).is_some() {}
        if chars.peek().is_none() {
            break;
        }
        let mut ahead = chars.clone();
        let negated = ahead.next() == Some('-') && ahead.next() != Some('-');
        if negated {
            chars.next();
        }
        let mut text = String::new();
        let quoted = chars.next_if_eq(&'"').is_some();
        if quoted {
            for c in chars.by_ref() {
                if c == '"' {
                    break;
                }
                text.push(c);
            }
        } else {
            while let Some(c) = chars.next_if(|c| !c.is_whitespace()) {
                text.push(c);
            }
        }
        let text = if quoted {
            text.trim()
        } else {
            text.trim_start_matches(LEADING).trim_end_matches(TRAILING)
        };
        if !text.is_empty() {
            terms.push(Term {
                text: text.to_string(),
                negated,
                quoted,
            });
        }
    }
    terms
}

/// Why a session is in the results. Results are ordered by this, then by score or recency.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum MatchKind {
    /// Every term is in the title, project or branch (fuzzy mode: a fuzzy title match).
    Title,
    /// The terms occur side by side, in the order typed, in the conversation.
    Phrase,
    /// Every term occurs in the conversation.
    Content,
    /// Matched only after tolerating one extra or swapped character.
    Near,
    /// Empty query: every session, most recent first.
    Recent,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Hit {
    /// Index into [`Searcher::sessions`].
    pub index: usize,
    pub kind: MatchKind,
    /// Fuzzy title score; 0 when ordering is by recency alone.
    pub score: f32,
}

/// Which part of a session a snippet comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Field {
    Prompt,
    Reply,
    Tool,
}

impl Field {
    pub fn label(self) -> &'static str {
        match self {
            Field::Prompt => "you",
            Field::Reply => "claude",
            Field::Tool => "tool",
        }
    }
}

pub struct Searcher<'a> {
    store: &'a Store,
    sessions: Vec<SessionRow>,
    /// Folded (lower-cased, accent-free) `title \n project \n branch` per session, for short terms
    /// and title matches.
    meta: Vec<String>,
    /// `title project branch` per session, as the fuzzy title matcher sees it.
    titles: Vec<String>,
    /// Folded words of four or more letters from titles and prompt previews: the spellings a
    /// misspelled term is corrected towards.
    vocabulary: Vec<String>,
    by_id: HashMap<i64, usize>,
    /// Session ids per FTS5 expression, so typing in the picker doesn't repeat lookups.
    fts_cache: RefCell<HashMap<String, std::rc::Rc<HashSet<i64>>>>,
}

/// Words too common to say anything about a session: ignored when choosing what to highlight,
/// as long as the query has other words.
const STOPWORDS: &[&str] = &[
    "a", "about", "after", "all", "also", "am", "an", "and", "any", "are", "as", "at", "be",
    "been", "but", "by", "can", "could", "did", "do", "does", "for", "from", "get", "got", "had",
    "has", "have", "how", "i", "if", "in", "into", "is", "it", "its", "me", "my", "no", "not",
    "of", "on", "or", "our", "please", "so", "some", "that", "the", "their", "them", "then",
    "there", "these", "they", "this", "to", "us", "was", "we", "were", "what", "when", "where",
    "which", "who", "why", "will", "with", "would", "you", "your",
];

fn is_stopword(t: &Term) -> bool {
    STOPWORDS.contains(&text::fold(&t.text).as_str())
}

impl<'a> Searcher<'a> {
    pub fn new(store: &'a Store) -> Result<Self> {
        let sessions = store.sessions()?;
        let meta = sessions
            .iter()
            .map(|s| text::fold(&format!("{}\n{}\n{}", s.title, s.project, s.branch)))
            .collect();
        let titles = sessions
            .iter()
            .map(|s| format!("{} {} {}", s.title, s.project, s.branch))
            .collect();
        let mut vocabulary: HashSet<String> = HashSet::new();
        for s in &sessions {
            let sources = [&s.title, &s.project, &s.branch]
                .into_iter()
                .chain(s.preview.iter());
            for source in sources {
                for word in text::fold(source).split(text::is_separator) {
                    let n = word.chars().count();
                    if (TYPO_MIN_CHARS..=40).contains(&n) && !word.chars().all(|c| c.is_numeric()) {
                        vocabulary.insert(word.to_string());
                    }
                }
            }
        }
        let mut vocabulary: Vec<String> = vocabulary.into_iter().collect();
        vocabulary.sort_unstable();
        let by_id = sessions
            .iter()
            .enumerate()
            .map(|(i, s)| (s.id, i))
            .collect();
        Ok(Self {
            store,
            sessions,
            meta,
            titles,
            vocabulary,
            by_id,
            fts_cache: RefCell::new(HashMap::new()),
        })
    }

    /// Read the index again (after a sync on another connection).
    pub fn reload(&mut self) -> Result<()> {
        *self = Searcher::new(self.store)?;
        Ok(())
    }

    /// Every indexed session, most recently active first.
    pub fn sessions(&self) -> &[SessionRow] {
        &self.sessions
    }

    pub fn session(&self, hit: &Hit) -> &SessionRow {
        &self.sessions[hit.index]
    }

    pub fn search(&self, query: &str, mode: Mode) -> Result<Vec<Hit>> {
        let terms = parse_query(query);
        if terms.is_empty() {
            return Ok(self.recent());
        }
        match mode {
            Mode::Exact => self.exact(&terms),
            Mode::Fuzzy => self.fuzzy(&terms),
        }
    }

    fn recent(&self) -> Vec<Hit> {
        (0..self.sessions.len())
            .map(|index| Hit {
                index,
                kind: MatchKind::Recent,
                score: 0.0,
            })
            .collect()
    }

    fn exact(&self, terms: &[Term]) -> Result<Vec<Hit>> {
        let candidates = self.content_matches(terms, false)?;
        let phrase = self.phrase_matches(terms)?;
        let mut hits: Vec<Hit> = (0..self.sessions.len())
            .filter(|&i| {
                candidates
                    .as_ref()
                    .is_none_or(|c| c.contains(&self.sessions[i].id))
            })
            .filter(|&i| self.title_only_terms_match(i, terms))
            .map(|index| {
                let kind = if terms.iter().all(|t| t.negated) {
                    // Only exclusions: nothing matched, so nothing to rank by.
                    MatchKind::Recent
                } else if self.all_in_meta(index, terms) {
                    MatchKind::Title
                } else if phrase.contains(&self.sessions[index].id) {
                    MatchKind::Phrase
                } else {
                    MatchKind::Content
                };
                Hit {
                    index,
                    kind,
                    score: 0.0,
                }
            })
            .collect();
        // `sessions` is already newest-first, and the sort is stable.
        hits.sort_by_key(|h| h.kind);
        Ok(hits)
    }

    fn fuzzy(&self, terms: &[Term]) -> Result<Vec<Hit>> {
        let excluded = self.excluded(terms)?;
        let mut seen: HashSet<usize> = HashSet::new();
        let mut hits = Vec::new();

        let positive: Vec<&Term> = terms.iter().filter(|t| !t.negated).collect();
        if !positive.is_empty() {
            let typos: Vec<bool> = positive
                .iter()
                .map(|t| self.misspelled(t))
                .collect::<Result<_>>()?;
            let matcher = TitleMatcher::from_terms(&positive, &typos);
            let mut titles: Vec<Hit> = Vec::new();
            for (index, s) in self.sessions.iter().enumerate() {
                if excluded.contains(&s.id) {
                    continue;
                }
                if let Some(score) = matcher.score(&self.titles[index]) {
                    titles.push(Hit {
                        index,
                        kind: MatchKind::Title,
                        score,
                    });
                }
            }
            titles.sort_by(|a, b| b.score.total_cmp(&a.score).then(a.index.cmp(&b.index)));
            seen.extend(titles.iter().map(|h| h.index));
            hits.extend(titles);
        }

        for hit in self.exact(terms)? {
            if seen.insert(hit.index) {
                hits.push(hit);
            }
        }

        if let Some(ids) = self.content_matches(terms, true)? {
            let mut near: Vec<usize> = ids
                .iter()
                .filter_map(|id| self.by_id.get(id).copied())
                .filter(|&i| !seen.contains(&i) && !excluded.contains(&self.sessions[i].id))
                .filter(|&i| self.title_only_terms_match(i, terms))
                .collect();
            near.sort_unstable();
            hits.extend(near.into_iter().map(|index| Hit {
                index,
                kind: MatchKind::Near,
                score: 0.0,
            }));
        }
        Ok(hits)
    }

    /// Ids of sessions matching an FTS5 expression, cached.
    fn fts(&self, expr: &str) -> Result<std::rc::Rc<HashSet<i64>>> {
        if let Some(ids) = self.fts_cache.borrow().get(expr) {
            return Ok(ids.clone());
        }
        let ids = std::rc::Rc::new(self.store.fts_ids(expr)?);
        let mut cache = self.fts_cache.borrow_mut();
        if cache.len() > 512 {
            cache.clear();
        }
        cache.insert(expr.to_string(), ids.clone());
        Ok(ids)
    }

    /// Sessions containing `t` (as a whole word, for short terms). Titles count too: the
    /// index can't see a short word at the very start of a field.
    fn term_ids(&self, t: &Term) -> Result<std::rc::Rc<HashSet<i64>>> {
        let Some(expr) = fts_expr(&t.text) else {
            let needle = text::fold(&t.text);
            return Ok(std::rc::Rc::new(
                self.meta
                    .iter()
                    .enumerate()
                    .filter(|(_, m)| text::contains_word(m, &needle))
                    .map(|(i, _)| self.sessions[i].id)
                    .collect(),
            ));
        };
        let ids = self.fts(&expr)?;
        if !t.whole_word() {
            return Ok(ids);
        }
        let needle = text::fold(&t.text);
        let mut ids = (*ids).clone();
        ids.extend(
            self.meta
                .iter()
                .enumerate()
                .filter(|(_, m)| text::contains_word(m, &needle))
                .map(|(i, _)| self.sessions[i].id),
        );
        Ok(std::rc::Rc::new(ids))
    }

    /// Spellings worth trying instead of `t`: for long words, an extra or swapped character;
    /// for a word that is barely in the index as typed, also a swapped character and the
    /// closest words of the titles and prompts.
    fn variants(&self, t: &Term) -> Result<Vec<String>> {
        let mut out = near_variants(&t.text);
        if self.misspelled(t)? {
            out.extend(transpositions(&t.text));
            out.extend(self.corrections(&t.text));
        }
        let folded = text::fold(&t.text);
        let mut seen = HashSet::new();
        out.retain(|v| text::fold(v) != folded && seen.insert(text::fold(v)));
        Ok(out)
    }

    /// A word that occurs nowhere as typed, so probably a typo.
    fn misspelled(&self, t: &Term) -> Result<bool> {
        Ok(t.word() && t.chars() >= TYPO_MIN_CHARS && self.term_ids(t)?.is_empty())
    }

    /// Vocabulary words within one edit of `term` (two for words of nine letters or more),
    /// closest first.
    fn corrections(&self, term: &str) -> Vec<String> {
        let term = text::fold(term);
        let n = term.chars().count();
        let max = if n >= 9 { 2 } else { 1 };
        let target: Vec<char> = term.chars().collect();
        let mut found: Vec<(usize, &String)> = self
            .vocabulary
            .iter()
            .filter(|w| w.len().abs_diff(term.len()) <= max * 4)
            .filter_map(|w| {
                let chars: Vec<char> = w.chars().collect();
                if chars.len().abs_diff(n) > max {
                    return None;
                }
                let d = edit_distance(&target, &chars, max)?;
                (d > 0).then_some((d, w))
            })
            .collect();
        found.sort();
        found
            .into_iter()
            .take(MAX_CORRECTIONS)
            .map(|(_, w)| w.clone())
            .collect()
    }

    /// Sessions whose conversation contains every positive term (or, with `near`, a variant
    /// of it) and no excluded term. `None` when no term can be looked up, or, with `near`,
    /// when no term has variants.
    fn content_matches(&self, terms: &[Term], near: bool) -> Result<Option<HashSet<i64>>> {
        let positive: Vec<&Term> = terms
            .iter()
            .filter(|t| !t.negated && t.in_content())
            .collect();
        let mut any_variants = false;
        let mut matched: Option<HashSet<i64>> = None;
        for t in &positive {
            let mut ids = (*self.term_ids(t)?).clone();
            if near {
                let variants = self.variants(t)?;
                if !variants.is_empty() {
                    any_variants = true;
                    let expr: Vec<String> = variants.iter().map(|v| fts_string(v)).collect();
                    ids.extend(self.fts(&expr.join(" OR "))?.iter());
                }
            }
            matched = Some(match matched {
                None => ids,
                Some(m) => m.intersection(&ids).copied().collect(),
            });
        }
        if near && !any_variants {
            return Ok(None);
        }
        let excluded = self.excluded(terms)?;
        Ok(match matched {
            Some(m) => Some(m.difference(&excluded).copied().collect()),
            None if excluded.is_empty() => None,
            None => Some(
                self.sessions
                    .iter()
                    .map(|s| s.id)
                    .filter(|id| !excluded.contains(id))
                    .collect(),
            ),
        })
    }

    /// Sessions whose conversation has the positive terms side by side, in the order typed, so
    /// that of the hundreds of sessions mentioning kafka, consumer and lag, the ones about
    /// "kafka consumer lag" come first. Only for indexed terms, which makes these a subset of
    /// the sessions containing every term.
    fn phrase_matches(&self, terms: &[Term]) -> Result<HashSet<i64>> {
        let positive: Vec<&Term> = terms.iter().filter(|t| !t.negated).collect();
        if positive.len() < 2 || !positive.iter().all(|t| t.indexed()) {
            return Ok(HashSet::new());
        }
        let phrase: Vec<&str> = positive.iter().map(|t| t.text.as_str()).collect();
        Ok((*self.fts(&fts_string(&phrase.join(" ")))?).clone())
    }

    /// Ids of sessions any negated term rules out.
    fn excluded(&self, terms: &[Term]) -> Result<HashSet<i64>> {
        let mut out = HashSet::new();
        for t in terms.iter().filter(|t| t.negated) {
            out.extend(self.term_ids(t)?.iter());
        }
        Ok(out)
    }

    /// Single-character terms only match the title, project or branch, as whole words.
    fn title_only_terms_match(&self, index: usize, terms: &[Term]) -> bool {
        terms
            .iter()
            .filter(|t| !t.in_content() && !t.negated)
            .all(|t| text::contains_word(&self.meta[index], &text::fold(&t.text)))
    }

    fn all_in_meta(&self, index: usize, terms: &[Term]) -> bool {
        terms.iter().filter(|t| !t.negated).all(|t| {
            let needle = text::fold(&t.text);
            if t.whole_word() {
                text::contains_word(&self.meta[index], &needle)
            } else {
                self.meta[index].contains(&needle)
            }
        })
    }

    /// Excerpts around the query terms, from the user's prompts first, then Claude's replies,
    /// then tool activity. Where the terms appear together as typed, only those places are shown
    /// (they are why the session ranks high); otherwise the excerpts that hold the most different
    /// terms, or else near variants and corrections of them.
    pub fn snippets(
        &self,
        session: &SessionRow,
        query: &str,
        max: usize,
    ) -> Result<Vec<(Field, Snippet)>> {
        let parsed: Vec<Term> = parse_query(query)
            .into_iter()
            .filter(|t| !t.negated)
            .collect();
        // Highlighting every "the" and "a" buries the words that matter.
        let parsed: Vec<Term> = if parsed.iter().any(|t| t.indexed() && !is_stopword(t)) {
            parsed
                .into_iter()
                .filter(|t| t.in_content() && !is_stopword(t))
                .collect()
        } else {
            parsed
        };
        let terms: Vec<String> = parsed.iter().map(|t| t.text.clone()).collect();
        let Some(content) = self.store.content(session.id)? else {
            return Ok(Vec::new());
        };
        let fields = [
            (Field::Prompt, &content.prompts),
            (Field::Reply, &content.replies),
            (Field::Tool, &content.tools),
        ];
        let collect = |words: &[String], limit: usize| -> Vec<(Field, Snippet)> {
            let Some(re) = text::terms_regex(words) else {
                return Vec::new();
            };
            let mut out = Vec::new();
            for (field, body) in fields {
                for s in text::snippets(body, &re, SNIPPET_RADIUS, limit - out.len()) {
                    out.push((field, s));
                }
                if out.len() >= limit {
                    break;
                }
            }
            out
        };
        if terms.len() > 1 {
            let together = collect(&[terms.join(" ")], max);
            if !together.is_empty() {
                return Ok(together);
            }
        }
        let found = best_snippets(collect(&terms, max * 8), max);
        if !found.is_empty() {
            return Ok(found);
        }
        let mut variants: Vec<String> = Vec::new();
        for t in &parsed {
            variants.extend(near_variants(&t.text));
            if t.word() && t.chars() >= TYPO_MIN_CHARS {
                variants.extend(transpositions(&t.text));
                variants.extend(self.corrections(&t.text));
            }
        }
        Ok(best_snippets(collect(&variants, max * 8), max))
    }
}

/// Up to `max` of `snippets`, preferring those that show more different terms (so one
/// common word can't fill every excerpt), each term shown at least once when possible.
fn best_snippets(snippets: Vec<(Field, Snippet)>, max: usize) -> Vec<(Field, Snippet)> {
    if snippets.len() <= max {
        return snippets;
    }
    let terms = |s: &Snippet| -> HashSet<String> {
        s.highlights
            .iter()
            .map(|h| text::fold(&s.text[h.clone()]))
            .collect()
    };
    let sets: Vec<HashSet<String>> = snippets.iter().map(|(_, s)| terms(s)).collect();
    let mut chosen: Vec<usize> = Vec::new();
    let mut shown: HashSet<String> = HashSet::new();
    while chosen.len() < max {
        // Most terms not shown yet, then most terms, then earliest.
        let best = (0..snippets.len())
            .filter(|i| !chosen.contains(i))
            .max_by_key(|&i| {
                (
                    sets[i].difference(&shown).count(),
                    sets[i].len(),
                    std::cmp::Reverse(i),
                )
            });
        let Some(i) = best else { break };
        shown.extend(sets[i].iter().cloned());
        chosen.push(i);
    }
    chosen.sort_unstable();
    let mut snippets: Vec<Option<(Field, Snippet)>> = snippets.into_iter().map(Some).collect();
    chosen
        .into_iter()
        .filter_map(|i| snippets[i].take())
        .collect()
}

/// Optimal string alignment distance (edits: insert, delete, substitute, swap neighbours), or
/// `None` once it exceeds `max`.
fn edit_distance(a: &[char], b: &[char], max: usize) -> Option<usize> {
    if a.len().abs_diff(b.len()) > max {
        return None;
    }
    let (n, m) = (a.len(), b.len());
    let mut prev2 = vec![0; m + 1];
    let mut prev: Vec<usize> = (0..=m).collect();
    let mut cur = vec![0; m + 1];
    for i in 1..=n {
        cur[0] = i;
        let mut row_min = cur[0];
        for j in 1..=m {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            let mut v = (prev[j] + 1).min(cur[j - 1] + 1).min(prev[j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                v = v.min(prev2[j - 2] + 1);
            }
            cur[j] = v;
            row_min = row_min.min(v);
        }
        if row_min > max {
            return None;
        }
        std::mem::swap(&mut prev2, &mut prev);
        std::mem::swap(&mut prev, &mut cur);
    }
    (prev[m] <= max).then_some(prev[m])
}

/// How one query term is matched against a title.
enum TitleTerm {
    /// A compact fuzzy match of the term, else of one of its typo variants (at a discount).
    Fuzzy {
        atom: Atom,
        len: usize,
        variants: Vec<(Atom, usize)>,
    },
    /// Short or symbol-laden terms (`mv`, `-rf`, `#183`), where fuzzy matching finds noise:
    /// a folded substring, or a whole word for one or two characters.
    Literal { folded: String, whole_word: bool },
}

/// Typo-tolerant title matching: every term must match as a *compact* subsequence, i.e. its
/// letters appear in order with at most a few others in between (`kfka` → `Kafka`,
/// `rtention` → `retention`). Letters scattered across a long title don't count, which is what
/// lets plain fuzzy scoring match `gradle` against "Grand plan for the deadline". A term that
/// doesn't match is retried with one character dropped or two neighbours swapped (`kafak`,
/// `refreshabel`, `kafla`).
pub struct TitleMatcher {
    terms: Vec<TitleTerm>,
    matcher: RefCell<(Matcher, Vec<char>, Vec<u32>)>,
}

/// Score kept by a match through a typo variant, relative to a direct match.
const VARIANT_DISCOUNT: f32 = 0.75;

impl TitleMatcher {
    pub fn new(terms: &[&str]) -> Self {
        let terms: Vec<Term> = terms
            .iter()
            .map(|t| Term {
                text: (*t).to_string(),
                negated: false,
                quoted: t.contains(char::is_whitespace),
            })
            .collect();
        let typos = vec![true; terms.len()];
        Self::from_terms(&terms.iter().collect::<Vec<_>>(), &typos)
    }

    /// `typos[i]`: whether `terms[i]` may be retried with typo variants (it occurs nowhere as typed).
    fn from_terms(terms: &[&Term], typos: &[bool]) -> Self {
        let atom = |t: &str| {
            Atom::new(
                t,
                CaseMatching::Ignore,
                Normalization::Smart,
                AtomKind::Fuzzy,
                false,
            )
        };
        let terms = terms
            .iter()
            .zip(typos)
            .map(|(t, &typo)| {
                let fuzzy = t.chars() >= MIN_INDEXED_CHARS
                    && t.text.chars().all(|c| c.is_alphanumeric() || c == ' ');
                if !fuzzy {
                    return TitleTerm::Literal {
                        folded: text::fold(&t.text),
                        whole_word: t.whole_word(),
                    };
                }
                let mut variants: Vec<String> = Vec::new();
                if typo && t.word() {
                    variants.extend(transpositions(&t.text));
                    if t.chars() >= NEAR_MIN_CHARS {
                        variants.extend(deletions(&t.text));
                    }
                }
                TitleTerm::Fuzzy {
                    atom: atom(&t.text),
                    len: t.chars(),
                    variants: variants
                        .iter()
                        .map(|v| (atom(v), v.chars().count()))
                        .collect(),
                }
            })
            .collect();
        Self {
            terms,
            matcher: RefCell::new((Matcher::new(Config::DEFAULT), Vec::new(), Vec::new())),
        }
    }

    /// Letters allowed between the first and last matched one, beyond the term's own length.
    fn slack(len: usize) -> usize {
        (len / 4).max(1)
    }

    /// The summed match score if every term matches.
    pub fn score(&self, haystack: &str) -> Option<f32> {
        let mut guard = self.matcher.borrow_mut();
        let (matcher, buf, indices) = &mut *guard;
        let mut folded: Option<String> = None;
        let mut total = 0.0;
        for term in &self.terms {
            match term {
                TitleTerm::Literal {
                    folded: needle,
                    whole_word,
                } => {
                    let hay = folded.get_or_insert_with(|| text::fold(haystack));
                    let found = if *whole_word {
                        text::contains_word(hay, needle)
                    } else {
                        hay.contains(needle.as_str())
                    };
                    if !found {
                        return None;
                    }
                    total += 16.0 * needle.chars().count() as f32;
                }
                TitleTerm::Fuzzy {
                    atom,
                    len,
                    variants,
                } => {
                    let utf32 = Utf32Str::new(haystack, buf);
                    let direct = compact_score(atom, *len, utf32, matcher, indices);
                    let score = match direct {
                        Some(s) => s,
                        None => variants
                            .iter()
                            .filter_map(|(a, l)| compact_score(a, *l, utf32, matcher, indices))
                            .map(|s| s * VARIANT_DISCOUNT)
                            .max_by(f32::total_cmp)?,
                    };
                    total += score;
                }
            }
        }
        Some(total)
    }
}

fn compact_score(
    atom: &Atom,
    len: usize,
    haystack: Utf32Str<'_>,
    matcher: &mut Matcher,
    indices: &mut Vec<u32>,
) -> Option<f32> {
    indices.clear();
    let score = atom.indices(haystack, matcher, indices)?;
    let (first, last) = (*indices.iter().min()?, *indices.iter().max()?);
    if (last - first + 1) as usize > len + TitleMatcher::slack(len) {
        return None;
    }
    Some(f32::from(score))
}

/// An FTS5 string literal: matched as a substring by the trigram tokenizer.
fn fts_string(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\"\""))
}

/// Characters that can sit on either side of a word, for finding two-character words with a
/// substring index: `mv` is found as ` mv `, `_mv.`, `(mv)` and so on.
const BEFORE_WORD: &[char] = &[
    ' ', '\n', '\t', '(', '[', '{', '"', '\'', '`', '/', '\\', '_', '.', '-', '#', '*', '<', '=',
    '|', '@', '$', ':', ',',
];
const AFTER_WORD: &[char] = &[
    ' ', '\n', '\t', ')', ']', '}', '"', '\'', '`', '/', '\\', '_', '.', ',', ':', ';', '-', '=',
    '*', '>', '!', '?', '|',
];

/// The FTS5 expression finding `term` in the index: the term itself, or for a two-character term
/// every way of writing it as a separate word. `None` for single characters.
fn fts_expr(term: &str) -> Option<String> {
    match term.chars().count() {
        0 | 1 => None,
        2 => Some(
            BEFORE_WORD
                .iter()
                .flat_map(|b| {
                    AFTER_WORD
                        .iter()
                        .map(move |a| fts_string(&format!("{b}{term}{a}")))
                })
                .collect::<Vec<_>>()
                .join(" OR "),
        ),
        _ => Some(fts_string(term)),
    }
}

/// Each character of `term` dropped in turn.
fn deletions(term: &str) -> Vec<String> {
    let chars: Vec<char> = term.chars().collect();
    (0..chars.len())
        .map(|i| {
            chars
                .iter()
                .enumerate()
                .filter(|(j, _)| *j != i)
                .map(|(_, c)| *c)
                .collect()
        })
        .collect()
}

/// Each pair of neighbouring characters of `term` swapped in turn.
fn transpositions(term: &str) -> Vec<String> {
    let chars: Vec<char> = term.chars().collect();
    (0..chars.len().saturating_sub(1))
        .filter(|&i| chars[i] != chars[i + 1])
        .map(|i| {
            let mut swapped = chars.clone();
            swapped.swap(i, i + 1);
            swapped.into_iter().collect()
        })
        .collect()
}

/// One-edit variants of `term` that are still specific enough to search for: each single
/// character deleted (an extra keystroke) and each adjacent pair swapped (a transposition).
pub fn near_variants(term: &str) -> Vec<String> {
    if term.chars().count() < NEAR_MIN_CHARS {
        return Vec::new();
    }
    let mut out: Vec<String> = Vec::new();
    for v in deletions(term).into_iter().chain(transpositions(term)) {
        // Dropping or moving the last letter of a phrase like "import x" leaves "import ":
        // a different, much broader search rather than a typo of the phrase.
        if v != term && v.trim() == v && !out.contains(&v) {
            out.push(v);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(text: &str, negated: bool) -> Term {
        Term {
            text: text.into(),
            negated,
            quoted: false,
        }
    }

    fn q(text: &str, negated: bool) -> Term {
        Term {
            quoted: true,
            ..t(text, negated)
        }
    }

    #[test]
    fn parses_terms_phrases_and_exclusions() {
        assert_eq!(
            parse_query("  kafka   lag "),
            [t("kafka", false), t("lag", false)]
        );
        assert_eq!(
            parse_query(r#""consumer lag" -staging"#),
            [q("consumer lag", false), t("staging", true)]
        );
        assert_eq!(
            parse_query(r#"-"two words" x"#),
            [q("two words", true), t("x", false)]
        );
        assert_eq!(
            parse_query(r#""unterminated phrase"#),
            [q("unterminated phrase", false)]
        );
        assert_eq!(parse_query(r#"it's "" -"#), [t("it's", false)]);
        assert_eq!(
            parse_query(r#"--force -rf "-rf""#),
            [t("--force", false), t("rf", true), q("-rf", false)],
            "flags are searchable; a single dash excludes unless quoted"
        );
        assert!(parse_query("   ").is_empty());
    }

    #[test]
    fn punctuation_around_unquoted_words_is_ignored() {
        for query in [
            "kafka?", "kafka,", "(kafka)", "kafka*", "kafka\"", "kafka.", "'kafka'",
        ] {
            assert_eq!(parse_query(query), [t("kafka", false)], "{query}");
        }
        assert_eq!(parse_query("-(kafka)"), [t("kafka", true)]);
        assert_eq!(
            parse_query("c++ foo.bar user_region ? *"),
            [
                t("c++", false),
                t("foo.bar", false),
                t("user_region", false)
            ],
            "inner punctuation stays; punctuation alone is no term"
        );
        assert_eq!(
            parse_query("\"kafka?\""),
            [q("kafka?", false)],
            "quotes keep it literal"
        );
    }

    #[test]
    fn edit_distance_counts_swaps_as_one_edit() {
        let d = |a: &str, b: &str, max| {
            edit_distance(
                &a.chars().collect::<Vec<_>>(),
                &b.chars().collect::<Vec<_>>(),
                max,
            )
        };
        assert_eq!(d("kafak", "kafka", 2), Some(1));
        assert_eq!(d("clikhouse", "clickhouse", 2), Some(1));
        assert_eq!(d("clickhose", "clickhouse", 2), Some(1));
        assert_eq!(d("kafla", "kafka", 2), Some(1));
        assert_eq!(d("kafka", "kafka", 1), Some(0));
        assert_eq!(d("kafka", "nova", 1), None);
        assert_eq!(d("refershable", "refreshable", 2), Some(1));
    }

    #[test]
    fn two_character_terms_are_looked_up_as_words() {
        let expr = fts_expr("mv").unwrap();
        assert!(
            expr.contains(r#"" mv ""#) && expr.contains(r#""_mv.""#),
            "{expr}"
        );
        assert_eq!(fts_expr("x"), None);
        assert_eq!(fts_expr("kafka").unwrap(), r#""kafka""#);
    }

    #[test]
    fn fts_strings_escape_quotes() {
        assert_eq!(fts_string(r#"say "hi""#), r#""say ""hi""""#);
        assert_eq!(fts_string("a OR b"), r#""a OR b""#);
    }

    #[test]
    fn near_variants_never_start_or_end_with_a_space() {
        let variants = near_variants("import x");
        assert!(variants.contains(&"importx".to_string()));
        assert!(variants.iter().all(|v| v.trim() == v), "{variants:?}");
    }

    #[test]
    fn near_variants_cover_extra_and_swapped_characters() {
        assert!(
            near_variants("react").is_empty(),
            "short words get no typo tolerance"
        );
        let v = near_variants("karabassan");
        assert!(
            v.contains(&"karabasan".to_string()),
            "extra character removed"
        );
        let v = near_variants("postgers");
        assert!(v.contains(&"postgres".to_string()), "adjacent swap undone");
        assert!(!v.contains(&"postgers".to_string()));
        assert_eq!(
            v.len(),
            v.iter().collect::<HashSet<_>>().len(),
            "no duplicates"
        );
    }

    #[test]
    fn title_matcher_accepts_typos_but_not_scattered_letters() {
        let m = TitleMatcher::new(&["kfka"]);
        assert!(m.score("Kafka consumer lag").is_some(), "missing letter");
        assert!(
            TitleMatcher::new(&["rtention"])
                .score("Kafka retention policy")
                .is_some()
        );
        assert!(
            TitleMatcher::new(&["gradle"])
                .score("Grand plan for the deadline")
                .is_none()
        );
        assert!(
            TitleMatcher::new(&["gradle"])
                .score("great ideas for the release deadline")
                .is_none()
        );
        assert!(
            TitleMatcher::new(&["gradle"])
                .score("Migrate the Gradle build")
                .is_some()
        );
        let both = TitleMatcher::new(&["kafka", "lag"]);
        assert!(
            both.score("lag in kafka consumers").is_some(),
            "terms in any order"
        );
        assert!(
            both.score("kafka consumers").is_none(),
            "every term must match"
        );
        let exact = TitleMatcher::new(&["kafka"]).score("kafka").unwrap();
        let typo = TitleMatcher::new(&["kfka"]).score("kafka").unwrap();
        assert!(exact > typo, "exact matches rank above typos");
        for typo in ["kafak", "akfka"] {
            let s = TitleMatcher::new(&[typo]).score("Kafka retention policy");
            assert!(s.is_some_and(|s| s < exact), "{typo}: swapped letters");
        }
        assert!(
            TitleMatcher::new(&["refreshabel"])
                .score("ClickHouse refreshable MV failure")
                .is_some()
        );
        assert!(
            TitleMatcher::new(&["mv"]).score("Move the files").is_none(),
            "two letters match a whole word only"
        );
        assert!(
            TitleMatcher::new(&["mv"])
                .score("Refreshable MV failure")
                .is_some()
        );
        assert!(
            TitleMatcher::new(&["-rf"])
                .score("for the review")
                .is_none(),
            "symbols are not matched fuzzily"
        );
        assert!(
            TitleMatcher::new(&["dunya"])
                .score("Dünya haritası")
                .is_some()
        );
    }

    #[test]
    fn mode_cycles() {
        assert_eq!(Mode::Fuzzy.next(), Mode::Exact);
        assert_eq!(Mode::Exact.next(), Mode::Fuzzy);
    }
}
