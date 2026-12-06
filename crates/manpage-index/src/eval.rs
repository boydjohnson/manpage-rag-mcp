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
use crate::meta;
use crate::query::{SearchRequest, SectionFilter};
use manpage_parser::Section;

/// The labelled set, bundled so it ships with the crate and can be checked
/// for well-formedness by a test rather than at the start of a long run.
const CASES: &str = include_str!("../cases.txt");

/// The paraphrase set: the same format, the opposite vocabulary.
///
/// Separate from [`CASES`] rather than merged into it, because the two
/// measure different things and averaging them would hide both. `cases.txt`
/// asks whether a query phrased in the manual's own words finds the manual;
/// this asks whether a query phrased in the problem's words does. A single
/// number over both would move when either moved and say which neither.
const PARAPHRASES: &str = include_str!("../paraphrases.txt");

/// One intent, and the pages that answer it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Case {
    pub intent: String,
    /// Any one of these counts as the right answer.
    pub accept: Vec<(String, Section)>,
    /// The section filter a caller asking this would plausibly send, if any.
    ///
    /// A case carries its filters because DESIGN.md §13 changed what a filter
    /// *does* — it now confines both retrievers instead of one — and neither
    /// bundled set could see that change, for the simple reason that no case
    /// could express a filter. §13 was therefore argued from five queries
    /// typed by hand, which is the exact situation §0 of this module says a
    /// labelled set exists to end.
    ///
    /// Filters are part of the case, not a switch on the run, because they
    /// are part of the *question*: "which syscall locks a file" asked by an
    /// agent that knows it wants a syscall is a different query from the same
    /// words asked blind, and a set that could only ask the blind version
    /// cannot measure a feature meant for the other one.
    pub sections: Vec<SectionFilter>,
    /// Headings as a caller would write them, tolerant of spelling: they are
    /// canonicalized by [`ManIndex::search`] the same way a real request's
    /// are, so a case may say `exit codes` and mean `EXIT STATUS`.
    pub headings: Vec<String>,
}

impl Case {
    /// The request this case asks, filters included.
    pub fn request(&self, limit: usize) -> SearchRequest {
        SearchRequest::new(&self.intent)
            .in_sections(self.sections.clone())
            .in_headings(self.headings.clone())
            .with_limit(limit)
    }

    /// The same intent and answers, asked blind.
    ///
    /// This is the comparison that makes a filtered case mean something.
    /// Scoring a filtered set against the old unfiltered numbers would
    /// compare two different question sets and credit the difference to the
    /// filter; scoring the same cases both ways isolates it.
    pub fn unfiltered(&self) -> Self {
        Self {
            sections: Vec::new(),
            headings: Vec::new(),
            ..self.clone()
        }
    }

    pub fn is_filtered(&self) -> bool {
        !self.sections.is_empty() || !self.headings.is_empty()
    }

    /// Whether a returned hit falls outside what this case asked for.
    ///
    /// §13's contract, in the one place that can check it over a whole set
    /// rather than over the two queries it was argued from. A breach here is
    /// a bug and not a ranking preference: the caller said section 2 and the
    /// index answered with something else.
    fn outside(&self, section: &Section, heading: &str) -> bool {
        let wrong_section =
            !self.sections.is_empty() && !self.sections.iter().any(|want| want.matches(section));
        let wrong_heading = !self.headings.is_empty()
            && !self
                .headings
                .iter()
                .any(|want| manpage_parser::headings::matches(heading, want));
        wrong_section || wrong_heading
    }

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

/// The bundled paraphrase cases (DESIGN.md §15).
///
/// Panics on a malformed file for the same reason [`cases`] does; the same
/// test parses both.
pub fn paraphrases() -> Vec<Case> {
    parse(PARAPHRASES).expect("the bundled paraphrase file is well-formed")
}

/// How much one case's intent shares with the page that answers it.
///
/// The paraphrase set's whole claim is that its queries do not use their
/// targets' words, and a claim like that is worthless unasserted — so this
/// counts, in the retriever's own terms, how many of the intent's content
/// words appear anywhere in the target page's text. `shared` of `total`.
///
/// Overlap is not forbidden. "file" is the subject of a third of these
/// cases and no honest phrasing avoids it. What matters is that the number
/// is visible, and that a case sharing most of its words with its target is
/// recognised as belonging in `cases.txt` instead.
///
/// `PartialEq` but not `Eq`: a corpus share is a float.
#[derive(Clone, Debug, PartialEq)]
pub struct Overlap {
    pub intent: String,
    /// The target the overlap was measured against, or `None` when this
    /// host carries none of the accepted pages.
    pub against: Option<(String, Section)>,
    pub shared: Vec<String>,
    pub total: usize,
    /// The rarest word the intent and the target both use, with the share
    /// of the corpus carrying it.
    ///
    /// This, not the count, is the audit's verdict. A case whose rarest
    /// shared word is `file` — a third of the corpus — shares no vocabulary
    /// in any sense a retriever can use. A case whose rarest shared word is
    /// `screenful` was written by reading the page. `None` when nothing is
    /// shared at all.
    pub rarest: Option<(String, f32)>,
    /// Whether an accepted page is in the lexical half's own top `limit`,
    /// in BM25 order, before fusion or the page prior touch it.
    ///
    /// Narrower than "the lexical-only configuration finds it", and the gap
    /// between the two is worth knowing: on the paraphrase set this says 3
    /// of 38 while scoring the lexical half as a configuration says 6 of
    /// 38. The prior finds the other three. So this is a statement about
    /// BM25's own ranking, which is what a vocabulary audit wants, and not
    /// about what a lexical-only server would answer.
    pub lexical_found: bool,
}

impl Overlap {
    /// Whether the intent and its target share a word uncommon enough to be
    /// evidence the query was written out of the page.
    ///
    /// The threshold is a judgment, it is stated as one, and the first
    /// value chosen for it was wrong in a way worth recording. At 2% of the
    /// corpus it flagged 30 of 38 cases, because a manual is terse
    /// technical prose and ordinary English is *rare* in it: "thing" is in
    /// 0.46% of these pages, "stop" 0.58%, "child" 0.49%. Corpus rarity
    /// cannot tell a page's own technical term from everyday wording the
    /// page happens to use.
    ///
    /// 0.2% — about 33 of 16,292 pages — separates them on this corpus:
    /// below it sit `screenful`, `occurrence`, `incoming`, `packets`, which
    /// are words somebody writing the query from the page would use, and
    /// above it sit the ordinary ones. It flags cases for a person to
    /// reread and reword. It never scores a retriever, and it is not a
    /// property the set is filtered on — see §15.
    pub fn borrows_vocabulary(&self) -> bool {
        self.rarest
            .as_ref()
            .is_some_and(|(_, share)| *share < 0.002)
    }

    pub fn share(&self) -> f32 {
        if self.total == 0 {
            return 0.0;
        }
        self.shared.len() as f32 / self.total as f32
    }
}

/// Measure every case's vocabulary overlap with its best-matching target.
///
/// "Best-matching" is deliberate and it is the conservative choice: a case
/// accepting `flock(2)`, `fcntl(2)` and `lockf(3)` is audited against
/// whichever of them shares the *most* words with the intent, so the
/// reported overlap is the highest a retriever could exploit rather than an
/// average that hides it.
pub fn audit(index: &ManIndex, cases: &[Case], limit: usize) -> Result<Vec<Overlap>> {
    let mut out = Vec::with_capacity(cases.len());
    for case in cases {
        let words = index.content_words(&case.intent)?;
        let mut worst: Option<(Vec<String>, (String, Section))> = None;
        for (name, section) in accepted(index, case)? {
            let page: std::collections::HashSet<String> = index
                .page_words(&name, Some(&section))?
                .into_iter()
                .collect();
            let shared: Vec<String> = words
                .iter()
                .filter(|word| page.contains(*word))
                .cloned()
                .collect();
            if worst
                .as_ref()
                .is_none_or(|(seen, _)| shared.len() > seen.len())
            {
                worst = Some((shared, (name, section)));
            }
        }
        let lexical = index.lexical_search(&case.request(limit))?;
        let ids: Vec<String> = lexical
            .iter()
            .take(limit)
            .map(|hit| hit.chunk_id.clone())
            .collect();
        let rows = index.chunks(&ids)?;
        let accepted_pages = accepted(index, case)?;
        let lexical_found = ids.iter().take(limit).any(|id| {
            rows.get(id)
                .is_some_and(|row| Case::answers(&accepted_pages, &row.page_name, &row.section))
        });
        let (shared, against) = match worst {
            Some((shared, against)) => (shared, Some(against)),
            None => (Vec::new(), None),
        };
        let mut rarest: Option<(String, f32)> = None;
        for word in &shared {
            let (carrying, total) = index.word_frequency(word)?;
            if total == 0 {
                continue;
            }
            let share = carrying as f32 / total as f32;
            if rarest.as_ref().is_none_or(|(_, seen)| share < *seen) {
                rarest = Some((word.clone(), share));
            }
        }
        out.push(Overlap {
            intent: case.intent.clone(),
            against,
            shared,
            total: words.len(),
            rarest,
            lexical_found,
        });
    }
    Ok(out)
}

/// Parse the case format:
/// `intent = page(section) ... [| sections 2,3 headings OPTIONS]`.
///
/// Blank lines and `#` comments are ignored. Deliberately not TOML or JSON:
/// the file's whole purpose is to be read and argued with in a diff, and one
/// case per line with its reasoning in a comment above it does that better
/// than nested tables, at the cost of twenty lines of parser.
///
/// The filter clause keeps that property, which is why it is a trailing `|`
/// on the same line rather than a second line or a nested table: a case and
/// the filters it asks with are one thing to read and one thing to argue
/// with. `|` is the delimiter because it cannot occur in an intent that a
/// person would write or in a `name(section)` target, and it is looked for
/// only *after* the `=`, so an intent containing one is still parsed as an
/// intent.
pub fn parse(text: &str) -> std::result::Result<Vec<Case>, String> {
    let mut cases: Vec<Case> = Vec::new();
    for (number, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let at = |message: &str| format!("line {}: {message}: {line}", number + 1);
        let (intent, rest) = line.split_once('=').ok_or_else(|| at("no `=`"))?;
        let intent = intent.trim();
        if intent.is_empty() {
            return Err(at("empty intent"));
        }
        let (targets, clause) = match rest.split_once('|') {
            Some((targets, clause)) => (targets, Some(clause)),
            None => (rest, None),
        };
        let (sections, headings) = match clause {
            Some(clause) => parse_filters(clause).map_err(|message| at(&message))?,
            None => (Vec::new(), Vec::new()),
        };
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
            sections,
            headings,
        });
    }
    Ok(cases)
}

/// Parse the clause after `|`: `sections 2,3 headings EXIT STATUS,OPTIONS`.
///
/// Values are comma-separated and a value may contain spaces, which is why
/// the keyword does the splitting rather than whitespace: `EXIT STATUS` is a
/// real heading and `headings EXIT,STATUS` would be two wrong ones. So each
/// keyword takes everything up to the next keyword, and the commas inside it
/// separate the values.
///
/// A repeated keyword is an error rather than an append, because
/// `sections 2 sections 3` is almost certainly someone reaching for
/// `sections 2,3` and getting the same answer either way would hide it.
fn parse_filters(clause: &str) -> std::result::Result<(Vec<SectionFilter>, Vec<String>), String> {
    let mut groups: Vec<(&str, Vec<&str>)> = Vec::new();
    for word in clause.split_whitespace() {
        match word {
            "sections" | "headings" => {
                if groups.iter().any(|(key, _)| *key == word) {
                    return Err(format!("`{word}` given twice"));
                }
                groups.push((word, Vec::new()));
            }
            _ => match groups.last_mut() {
                Some((_, words)) => words.push(word),
                None => {
                    return Err(format!(
                        "{word:?} before `sections` or `headings` in the filter clause"
                    ));
                }
            },
        }
    }
    if groups.is_empty() {
        return Err("empty filter clause after `|`".to_string());
    }
    let mut sections = Vec::new();
    let mut headings = Vec::new();
    for (key, words) in groups {
        let values: Vec<String> = words
            .join(" ")
            .split(',')
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .collect();
        if values.is_empty() {
            return Err(format!("`{key}` with no values"));
        }
        match key {
            "sections" => {
                for value in values {
                    let filter = value
                        .parse::<SectionFilter>()
                        .map_err(|error| format!("section {value:?}: {error}"))?;
                    sections.push(filter);
                }
            }
            _ => headings = values,
        }
    }
    Ok((sections, headings))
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
    /// Scored cases that carried a section or heading filter.
    ///
    /// The denominator for [`Self::outside`], and a reminder of what a run
    /// measured: a report with `filtered: 0` says nothing about filtering,
    /// which is the whole reason DESIGN.md §13 had to be argued from
    /// hand-typed queries.
    pub filtered: usize,
    /// Returned hits that fell outside their case's filter, summed over the
    /// scored cases.
    ///
    /// §13's contract as a number. This is not a recall measure and it must
    /// be zero: a non-zero value means the index answered a narrower
    /// question with a wider answer, which is the bug §12.4 found by hand.
    pub outside: usize,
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
///
/// Each case is asked with its own filters, and the hits are checked against
/// them — see [`Report::outside`]. To measure what the filters are worth,
/// score the same cases twice; [`unfiltered`] strips them.
pub fn score(index: &ManIndex, cases: &[Case], limit: usize) -> Result<Report> {
    let mut report = Report {
        limit,
        ..Default::default()
    };
    let mut reciprocal = 0.0f32;

    for case in cases {
        let hits = index.search(&case.request(limit))?;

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
        if case.is_filtered() {
            report.filtered += 1;
            report.outside += hits
                .iter()
                .filter(|hit| case.outside(&hit.section, &hit.heading))
                .count();
        }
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

/// The same cases, asked blind.
pub fn unfiltered(cases: &[Case]) -> Vec<Case> {
    cases.iter().map(Case::unfiltered).collect()
}

/// The same cases, asked one group too narrow.
///
/// §16's filters are all *correct*: each admits every page its case accepts,
/// so §16.4's +8 is what confinement is worth to a caller who knows the
/// shape of the answer. This is the first of the two ways to be wrong, and
/// the milder one: the caller names a real part of the answer and excludes
/// the rest. A case accepting `kill(1)`, `kill(2)` and `signal(3)` asked
/// under `sections 1` can still be answered — by `kill(1)` — so unlike
/// [`misdirected`] the recall here is not settled by construction, and
/// whether tighter confinement outweighs the lost answers is a real
/// question rather than an arithmetic one.
///
/// The surviving group is the lowest, which is a choice and not a
/// principle: it makes the variant deterministic, and on this set the
/// lowest group is the one a caller is likeliest to reach for, since
/// section 1 is where somebody who has not decided between a command and a
/// system call usually looks first. Cases that already name one group are
/// returned unchanged and are counted as such by the harness, because they
/// cannot be narrowed without becoming [`misdirected`] instead.
pub fn narrowed(cases: &[Case]) -> Vec<Case> {
    cases
        .iter()
        .map(|case| {
            let mut groups: Vec<u8> = case.accept.iter().filter_map(|(_, s)| s.group()).collect();
            groups.sort_unstable();
            match groups.first() {
                Some(lowest) if case.is_filtered() => Case {
                    sections: vec![SectionFilter::Group(*lowest)],
                    headings: Vec::new(),
                    ..case.clone()
                },
                _ => case.clone(),
            }
        })
        .collect()
}

/// The same cases, asked in a section that holds none of their answers.
///
/// The other way to be wrong, and the one §16.6 says confinement should
/// make worse: the caller has misjudged the *kind* of answer, so every page
/// that could answer them is outside the window they asked for. Recall is
/// therefore zero by construction and is not the measurement — what is
/// being measured is whether the index honours the mistake, and what the
/// old leak (§12.4) was accidentally rescuing when it did not.
///
/// The mistake is the command/API confusion, because that is the one a
/// caller actually makes and the only one this corpus makes plausible:
///
///   * answers all in section 1 → asked in section 2, by somebody who
///     thinks they want a system call;
///   * no answer in section 1 → asked in section 1, by somebody who thinks
///     they want a command.
///
/// A case whose answers straddle section 1 and something else has no
/// coherent single mistake of this kind — any group excluding the section-1
/// answer still admits the other, or the reverse — so it is returned
/// **unfiltered** and [`Case::is_filtered`] reports that, letting the
/// harness count how much of the set this variant can speak for rather than
/// inventing an implausible mistake to fill it out. On the bundled
/// paraphrase set that is 24 of 38.
pub fn misdirected(cases: &[Case]) -> Vec<Case> {
    cases
        .iter()
        .map(|case| {
            let groups: Vec<u8> = case.accept.iter().filter_map(|(_, s)| s.group()).collect();
            let wrong = match (
                groups.contains(&1),
                groups.iter().all(|group| *group == 1),
                groups.is_empty(),
            ) {
                (_, _, true) => None,
                (false, _, _) => Some(1),
                (true, true, _) => Some(2),
                // Section 1 and something else: no single wrong group
                // excludes both halves of the answer.
                (true, false, _) => None,
            };
            match wrong {
                Some(group) if case.is_filtered() => Case {
                    sections: vec![SectionFilter::Group(group)],
                    headings: Vec::new(),
                    ..case.clone()
                },
                _ => case.unfiltered(),
            }
        })
        .collect()
}

/// What the semantic half reaches when nothing confines it.
///
/// `PartialEq` but not `Eq`: [`Self::outside_mean`] is a float.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Reach {
    /// Cases the probe could ask: filtered, and answerable on this host.
    pub asked: usize,
    pub skipped: usize,
    /// Cases with an accepted page in the unconfined semantic top `limit`.
    pub reached: usize,
    /// Mean share of the unconfined window that falls outside the caller's
    /// own filter.
    ///
    /// Not a quality measure: a *signal*. §17 shows that a misdirected
    /// filter costs a caller everything, and this is the evidence the index
    /// already holds about it — if the best unconfined answers all sit in
    /// sections the caller excluded, the filter is probably wrong. Whether
    /// the signal separates a wrong filter from a right one is the question
    /// §17.4 asks of it, and it is asked rather than assumed.
    pub outside_mean: f32,
    /// Cases where *every* hit in the unconfined window is outside the
    /// filter: the sharp form of the same signal.
    pub all_outside: usize,
}

/// How many cases the semantic half answers with no confinement at all.
///
/// This exists to price §12.4's leak. Before §13 the semantic list was
/// asked for its own global best and fused in whole, so a caller who
/// confined a query to the wrong section was partly *rescued* by the bug:
/// the list that decided the answer had never heard of their filter. §16.4
/// measured what sealing that leak bought on correct filters; this is the
/// other side of the same ledger, and §17 is where the two meet.
///
/// It is an upper bound on the rescue rather than the rescue itself. The
/// pre-§13 answer was the *fusion* of an unconfined semantic list with a
/// confined lexical one, and fusion can rank an answer out of the top
/// `limit` that the semantic list had inside it. So a case this reports as
/// reached is a case the leak *could* have rescued; §17.3 states the exact
/// figure from a run with the confinement removed, and it is lower.
pub fn unconfined_reach(index: &ManIndex, cases: &[Case], limit: usize) -> Result<Reach> {
    let mut reach = Reach::default();
    let mut outside_total = 0.0f32;
    for case in cases.iter().filter(|case| case.is_filtered()) {
        let accepted = accepted(index, case)?;
        if accepted.is_empty() {
            reach.skipped += 1;
            continue;
        }
        reach.asked += 1;
        let hits = index.semantic_search(&case.intent, limit)?;
        let ids: Vec<String> = hits.iter().map(|hit| hit.chunk_id.clone()).collect();
        let rows = index.chunks(&ids)?;
        if ids.iter().any(|id| {
            rows.get(id)
                .is_some_and(|row| Case::answers(&accepted, &row.page_name, &row.section))
        }) {
            reach.reached += 1;
        }
        let seen: Vec<&meta::ChunkRow> = ids.iter().filter_map(|id| rows.get(id)).collect();
        if seen.is_empty() {
            continue;
        }
        let outside = seen
            .iter()
            .filter(|row| case.outside(&row.section, &row.heading))
            .count();
        outside_total += outside as f32 / seen.len() as f32;
        if outside == seen.len() {
            reach.all_outside += 1;
        }
    }
    reach.outside_mean = if reach.asked == 0 {
        0.0
    } else {
        outside_total / reach.asked as f32
    };
    Ok(reach)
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

    /// Both bundled sets, and they must not overlap.
    ///
    /// An intent in both files would be scored twice and argued about
    /// once — and worse, a paraphrase that drifted into `cases.txt` would
    /// quietly make the vocabulary-sharing set look better than it is.
    #[test]
    fn the_bundled_paraphrases_parse_and_are_not_in_the_other_set() {
        let paraphrases = paraphrases();
        assert!(
            paraphrases.len() >= 30,
            "only {} paraphrase cases",
            paraphrases.len()
        );
        for case in &paraphrases {
            assert!(!case.accept.is_empty(), "{case:?}");
            // A paraphrase is a sentence, not a keyword: the shortest here
            // is six words, and anything shorter is a `cases.txt` entry
            // that landed in the wrong file.
            assert!(
                case.intent.split_whitespace().count() >= 5,
                "too short to be a paraphrase: {:?}",
                case.intent
            );
        }
        let labelled: Vec<String> = cases().into_iter().map(|case| case.intent).collect();
        for case in &paraphrases {
            assert!(
                !labelled.contains(&case.intent),
                "{:?} is in both sets",
                case.intent
            );
        }
    }

    /// The paraphrase set now asks with filters, and a filter that excluded
    /// one of its own accepted pages would be scoring a different question
    /// from the unfiltered run it is compared against — crediting the filter
    /// with answers it had removed from the key rather than with ranking
    /// them better.
    #[test]
    fn a_bundled_filter_never_excludes_an_accepted_page() {
        let paraphrases = paraphrases();
        assert!(
            paraphrases.iter().all(Case::is_filtered),
            "the paraphrase set exists partly to measure §13; an unfiltered \
             case there measures nothing about it"
        );
        for case in &paraphrases {
            for (name, section) in &case.accept {
                assert!(
                    case.sections.iter().any(|want| want.matches(section)),
                    "{:?} filters out its own answer {name}({section})",
                    case.intent
                );
            }
        }
        assert!(
            cases().iter().all(|case| !case.is_filtered()),
            "cases.txt is the unfiltered baseline, so its numbers stay \
             comparable with every earlier section of DESIGN.md"
        );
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
    fn a_case_can_carry_the_filters_a_caller_would_send() {
        let cases = parse("lock a file = flock(2) | sections 2,3pm headings OPTIONS").unwrap();
        let case = &cases[0];
        assert_eq!(case.intent, "lock a file");
        assert_eq!(case.accept, vec![("flock".to_string(), Section::new("2"))]);
        assert_eq!(
            case.sections,
            vec![
                SectionFilter::Group(2),
                SectionFilter::Exact(Section::new("3pm")),
            ],
            "a bare number is a group and a qualified one is exact, the same \
             way a caller's filter is"
        );
        assert_eq!(case.headings, vec!["OPTIONS".to_string()]);
        assert!(case.is_filtered());
    }

    /// `EXIT STATUS` is one heading, not two.
    #[test]
    fn a_heading_value_may_contain_spaces() {
        let cases = parse("why did it fail = sh(1) | headings EXIT STATUS,OPTIONS").unwrap();
        assert_eq!(
            cases[0].headings,
            vec!["EXIT STATUS".to_string(), "OPTIONS".to_string()]
        );
        assert!(cases[0].sections.is_empty(), "every section");
    }

    /// The clause is looked for after the `=`, so an intent keeps its own
    /// punctuation.
    #[test]
    fn a_pipe_in_the_intent_is_part_of_the_intent() {
        let cases = parse("send stdout | to another program = pipe(2)").unwrap();
        assert_eq!(cases[0].intent, "send stdout | to another program");
        assert!(!cases[0].is_filtered());
    }

    #[test]
    fn malformed_filter_clauses_name_their_line_number() {
        for (text, expect) in [
            ("ok = a(1)\nbad = a(1) | sections", "line 2"),
            ("ok = a(1)\nbad = a(1) |", "line 2"),
            ("ok = a(1)\nbad = a(1) | 2,3", "line 2"),
            ("ok = a(1)\nbad = a(1) | sections 2 sections 3", "line 2"),
            ("ok = a(1)\nbad = a(1) | sections 999", "line 2"),
        ] {
            let error = parse(text).expect_err(&format!("{text:?} should not parse"));
            assert!(error.contains(expect), "{error:?} should name {expect}");
        }
    }

    /// A section group of 999 does not fit a `u8`, and the parse error says
    /// which value it came from rather than only that a number was bad.
    #[test]
    fn a_section_that_is_not_a_group_names_itself() {
        let error = parse("bad = a(1) | sections 999").expect_err("999 is not a group");
        assert!(error.contains("999"), "{error:?}");
    }

    #[test]
    fn stripping_a_cases_filters_keeps_its_question() {
        let cases = parse("lock a file = flock(2) fcntl(2) | sections 2").unwrap();
        let blind = unfiltered(&cases);
        assert_eq!(blind[0].intent, cases[0].intent);
        assert_eq!(blind[0].accept, cases[0].accept);
        assert!(!blind[0].is_filtered());
        assert!(blind[0].request(6).sections.is_empty());
    }

    #[test]
    fn a_hit_outside_the_filter_is_recognised() {
        let cases = parse("lock a file = flock(2) | sections 2 headings DESCRIPTION").unwrap();
        let case = &cases[0];
        assert!(!case.outside(&Section::new("2"), "DESCRIPTION"));
        assert!(
            case.outside(&Section::new("1"), "DESCRIPTION"),
            "the right heading in the wrong section is still outside"
        );
        assert!(case.outside(&Section::new("2"), "NOTES"));
        // An unfiltered case cannot be breached: it asked for everything.
        assert!(!case.unfiltered().outside(&Section::new("8"), "BUGS"));
    }

    #[test]
    fn narrowing_keeps_one_of_the_answers_reachable() {
        let cases = parse("stop a program = kill(1) kill(2) signal(3) | sections 1,2,3").unwrap();
        let narrow = narrowed(&cases);
        assert_eq!(narrow[0].sections, vec![SectionFilter::Group(1)]);
        assert!(
            narrow[0]
                .accept
                .iter()
                .any(|(_, section)| narrow[0].sections[0].matches(section)),
            "a narrowed filter is the mild mistake precisely because one \
             answer survives it; a variant that excluded them all would be \
             measuring misdirection instead"
        );
        // Already one group: nothing to narrow, and narrowing it further
        // would make it the other variant.
        let single = parse("lock a file = flock(2) | sections 2").unwrap();
        assert_eq!(narrowed(&single)[0].sections, single[0].sections);
    }

    #[test]
    fn misdirection_excludes_every_answer_or_declines_to_guess() {
        // All in section 1: the caller thought they wanted a syscall.
        let command = parse("how much room = du(1) | sections 1").unwrap();
        let wrong = misdirected(&command);
        assert_eq!(wrong[0].sections, vec![SectionFilter::Group(2)]);

        // Nothing in section 1: the caller thought they wanted a command.
        let api = parse("lock a file = flock(2) lockf(3) | sections 2,3").unwrap();
        let wrong = misdirected(&api);
        assert_eq!(wrong[0].sections, vec![SectionFilter::Group(1)]);

        for case in [&misdirected(&command)[0], &misdirected(&api)[0]] {
            assert!(
                case.accept
                    .iter()
                    .all(|(_, section)| !case.sections[0].matches(section)),
                "a misdirected filter has to exclude every answer, or the \
                 cost it measures is diluted by the cases it still admits"
            );
        }

        // Straddling section 1: no single wrong group excludes both halves,
        // so the variant declines rather than inventing a mistake nobody
        // makes.
        let mixed = parse("stop a program = kill(1) kill(2) | sections 1,2").unwrap();
        assert!(
            !misdirected(&mixed)[0].is_filtered(),
            "declined, and visibly so, because the harness counts how much \
             of the set this variant can speak for"
        );
    }

    /// The bundled set, so the recorded coverage is asserted and not just
    /// written down.
    #[test]
    fn the_misdirected_variant_speaks_for_most_of_the_paraphrase_set() {
        let paraphrases = paraphrases();
        let wrong = misdirected(&paraphrases);
        let spoken = wrong.iter().filter(|case| case.is_filtered()).count();
        assert_eq!(spoken, 24, "DESIGN.md §17 reports 24 of 38");
        for (case, original) in wrong.iter().zip(&paraphrases) {
            assert_eq!(case.accept, original.accept, "the answer key is fixed");
            if !case.is_filtered() {
                continue;
            }
            assert!(
                case.accept
                    .iter()
                    .all(|(_, section)| !case.sections[0].matches(section)),
                "{:?} can still be answered under its wrong filter",
                case.intent
            );
        }
    }

    #[test]
    fn recall_and_mrr_are_zero_on_an_empty_report() {
        let report = Report::default();
        assert_eq!(report.recall(), 0.0);
        assert_eq!(report.mrr, 0.0);
    }
}
