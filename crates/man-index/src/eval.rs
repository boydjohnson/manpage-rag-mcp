//! A labelled retrieval set, and the two numbers worth scoring it with.
//!
//! Every ranking decision in this crate so far was argued from a handful of
//! queries typed at a terminal: the per-page cap, the constant-score flag
//! clauses, the query-side stopwords, and most recently the discovery that
//! fusing a semantic list into a flag query made that query *worse*
//! (DESIGN.md §9.5.2). Each of those arguments was right, but none of them
//! was measured, and two of them were only noticed by accident.
//!
//! The problem with tuning against hand-picked queries is not that the
//! queries are bad. It is that there is no way to tell a fix from a
//! coincidence: every change improves the example it was written for, and
//! nothing says what it cost elsewhere. A labelled set makes a change
//! answerable — `recall@6` went up or it did not.
//!
//! ## What a label is, and what it is not
//!
//! A case is an intent and the pages that *genuinely answer it*, judged by
//! reading the pages, not by running this index. Several pages may answer
//! one intent and all of them count: "limit the transfer rate" is answered
//! by `curl(1)`'s `--limit-rate` and by `rsync(1)`'s `--bwlimit`, and a
//! retriever that finds either has done its job.
//!
//! These labels are hand-written, which bounds what they can show. They are
//! one person's judgment of what answers a question, and they are not a
//! sample of anything — nobody collected the questions agents really ask of
//! a manual. What the set can do is catch a regression and settle an
//! argument between two rankings. What it cannot do is tell you the system
//! is good.
//!
//! ## Why cases get skipped rather than failed
//!
//! The corpus is whatever manual this host carries, so a case naming
//! `bsdtar(1)` means nothing on a GNU host and a case naming `apt(8)` means
//! nothing here. A case whose accepted pages are none of them indexed is
//! **skipped and counted**, because scoring it as a miss would make the
//! number mean something different on every machine and comparable across
//! none of them.

use crate::ManIndex;
use crate::Result;
use crate::query::SearchRequest;
use man_parser::Section;

/// The labelled set, bundled so it ships with the crate and can be checked
/// for well-formedness by a test rather than at the start of a long run.
const CASES: &str = include_str!("../cases.txt");

/// One intent, and the pages that answer it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Case {
    pub intent: String,
    /// Any one of these counts as the right answer.
    pub accept: Vec<(String, Section)>,
}

impl Case {
    /// Whether a hit is one of the accepted answers.
    ///
    /// `accept` holds whatever name the label was written with, which need
    /// not be the name this host publishes the page under: `readdir(3)` is
    /// one of eleven names for `directory(3)`. So the comparison is made
    /// against names already resolved through the index — see
    /// [`ManIndex::canonical`] and [`accepted`] — and never against the raw
    /// label, which silently scored a returned page as a miss.
    fn answers(accepted: &[(String, Section)], name: &str, section: &Section) -> bool {
        accepted
            .iter()
            .any(|(page, sect)| page == name && sect == section)
    }
}

/// Each accepted label as the index would name it, duplicates removed.
///
/// Empty when this host carries none of them, which is what makes a case
/// unscoreable: answerability and matching are then the same question asked
/// once, rather than two questions that can disagree.
fn accepted(index: &ManIndex, case: &Case) -> Result<Vec<(String, Section)>> {
    let mut out: Vec<(String, Section)> = Vec::with_capacity(case.accept.len());
    for (name, section) in &case.accept {
        if let Some(page) = index.canonical(name, section)?
            && !out.contains(&page)
        {
            out.push(page);
        }
    }
    Ok(out)
}

/// The bundled cases.
///
/// Panics if the bundled file is malformed, which is a bug in this crate
/// rather than a condition a caller can do anything about; a test parses it.
pub fn cases() -> Vec<Case> {
    parse(CASES).expect("the bundled case file is well-formed")
}

/// Parse the case format: `intent = page(section) page(section) ...`.
///
/// Blank lines and `#` comments are ignored. Deliberately not TOML or JSON:
/// the file's whole purpose is to be read and argued with in a diff, and one
/// case per line with its reasoning in a comment above it does that better
/// than nested tables, at the cost of twenty lines of parser.
pub fn parse(text: &str) -> std::result::Result<Vec<Case>, String> {
    let mut cases: Vec<Case> = Vec::new();
    for (number, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let at = |message: &str| format!("line {}: {message}: {line}", number + 1);
        let (intent, targets) = line.split_once('=').ok_or_else(|| at("no `=`"))?;
        let intent = intent.trim();
        if intent.is_empty() {
            return Err(at("empty intent"));
        }
        let mut accept = Vec::new();
        for target in targets.split_whitespace() {
            let parsed = target
                .strip_suffix(')')
                .and_then(|rest| rest.split_once('('))
                .ok_or_else(|| at(&format!("{target:?} is not `name(section)`")))?;
            let (name, section) = parsed;
            if name.is_empty() || section.is_empty() {
                return Err(at(&format!("{target:?} is not `name(section)`")));
            }
            accept.push((name.to_string(), Section::new(section)));
        }
        if accept.is_empty() {
            return Err(at("no accepted pages"));
        }
        if let Some(existing) = cases.iter().find(|case| case.intent == intent) {
            return Err(at(&format!("duplicate of {:?}", existing.intent)));
        }
        cases.push(Case {
            intent: intent.to_string(),
            accept,
        });
    }
    Ok(cases)
}

/// What one case did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Outcome {
    pub intent: String,
    /// 1-based rank of the first accepted page, if one was returned.
    pub rank: Option<usize>,
    /// Set when none of the accepted pages is indexed on this host.
    pub skipped: bool,
    /// What came back first, for reading a failure without a second run.
    pub top: Option<String>,
}

/// `recall@limit` and `MRR@limit` over the cases that this host can answer.
#[derive(Clone, Debug, Default)]
pub struct Report {
    pub limit: usize,
    /// Cases whose accepted pages exist here.
    pub scored: usize,
    pub skipped: usize,
    /// Cases where an accepted page was in the top `limit`.
    pub found: usize,
    pub mrr: f32,
    /// Scored cases whose returned hits were not all distinctly scored.
    ///
    /// Not a quality measure — a descriptive one. A tie in the returned list
    /// means the order of those hits was settled by
    /// [`crate::rrf::TieBreak`] rather than by either retriever, so this
    /// counts how much of the ranking the fusion rule declined to decide.
    pub tied: usize,
    /// Returned hits that shared a score with another returned hit, summed
    /// over the scored cases.
    pub tied_hits: usize,
    pub outcomes: Vec<Outcome>,
}

impl Report {
    pub fn recall(&self) -> f32 {
        if self.scored == 0 {
            return 0.0;
        }
        self.found as f32 / self.scored as f32
    }

    /// Cases this host could score and that came back wrong, worst first.
    pub fn misses(&self) -> Vec<&Outcome> {
        let mut misses: Vec<&Outcome> = self
            .outcomes
            .iter()
            .filter(|outcome| !outcome.skipped && outcome.rank.is_none())
            .collect();
        misses.sort_by(|a, b| a.intent.cmp(&b.intent));
        misses
    }
}

/// Score `cases` against `index`, returning at most `limit` hits per query.
///
/// `limit` is a parameter rather than the default because recall at the
/// number of hits a caller actually gets is the only recall that matters,
/// and that number is [`crate::query::DEFAULT_SEARCH_LIMIT`] today.
pub fn score(index: &ManIndex, cases: &[Case], limit: usize) -> Result<Report> {
    let mut report = Report {
        limit,
        ..Default::default()
    };
    let mut reciprocal = 0.0f32;

    for case in cases {
        let hits = index.search(&SearchRequest::new(&case.intent).with_limit(limit))?;

        // A case is unscoreable when this host carries none of its pages,
        // which is a fact about the host and not about the ranking.
        let accepted = accepted(index, case)?;
        if accepted.is_empty() {
            report.skipped += 1;
            report.outcomes.push(Outcome {
                intent: case.intent.clone(),
                rank: None,
                skipped: true,
                top: None,
            });
            continue;
        }

        report.scored += 1;
        let shared = tied_hits(&hits);
        if shared > 0 {
            report.tied += 1;
            report.tied_hits += shared;
        }
        let rank = hits
            .iter()
            .position(|hit| Case::answers(&accepted, &hit.page_name, &hit.section))
            .map(|index| index + 1);
        if let Some(rank) = rank {
            report.found += 1;
            reciprocal += 1.0 / rank as f32;
        }
        report.outcomes.push(Outcome {
            intent: case.intent.clone(),
            rank,
            skipped: false,
            top: hits
                .first()
                .map(|hit| format!("{}({})", hit.page_name, hit.section)),
        });
    }

    report.mrr = if report.scored == 0 {
        0.0
    } else {
        reciprocal / report.scored as f32
    };
    Ok(report)
}

/// How many of these hits share their score with another hit.
fn tied_hits(hits: &[crate::query::SearchHit]) -> usize {
    let mut tied = 0;
    for (index, hit) in hits.iter().enumerate() {
        if hits
            .iter()
            .enumerate()
            .any(|(other, candidate)| other != index && candidate.score == hit.score)
        {
            tied += 1;
        }
    }
    tied
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_bundled_cases_parse() {
        let cases = cases();
        assert!(cases.len() >= 40, "only {} cases", cases.len());
        for case in &cases {
            assert!(!case.accept.is_empty(), "{case:?}");
        }
    }

    #[test]
    fn a_case_accepts_any_of_its_pages() {
        let cases = parse("limit the rate = curl(1) rsync(1)").unwrap();
        assert_eq!(cases.len(), 1);
        // Already-resolved names, which is what `score` passes: a label
        // naming a page under one of its aliases has become the page's own
        // name by this point.
        let accepted = cases[0].accept.clone();
        assert!(Case::answers(&accepted, "rsync", &Section::new("1")));
        assert!(!Case::answers(&accepted, "curl", &Section::new("3")));
        assert!(!Case::answers(&accepted, "tar", &Section::new("1")));
    }

    #[test]
    fn comments_and_blank_lines_are_not_cases() {
        let cases = parse("# why this one matters\n\nfoo = bar(1)\n").unwrap();
        assert_eq!(cases.len(), 1);
        assert_eq!(cases[0].intent, "foo");
    }

    #[test]
    fn malformed_lines_name_their_line_number() {
        for (text, expect) in [
            ("ok = a(1)\nbroken", "line 2"),
            ("ok = a(1)\nbad = nosection", "line 2"),
            ("ok = a(1)\nempty =", "line 2"),
            (" = a(1)", "line 1"),
            ("dup = a(1)\ndup = b(1)", "line 2"),
        ] {
            let error = parse(text).expect_err(&format!("{text:?} should not parse"));
            assert!(error.contains(expect), "{error:?} should name {expect}");
        }
    }

    #[test]
    fn recall_and_mrr_are_zero_on_an_empty_report() {
        let report = Report::default();
        assert_eq!(report.recall(), 0.0);
        assert_eq!(report.mrr, 0.0);
    }
}
