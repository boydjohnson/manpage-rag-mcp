//! A prior over pages, applied to the fused ranking.
//!
//! # The problem this is for
//!
//! This host's manual is 24,077 pages, and only 3,389 of them — 14% — are
//! section 1. Section 3 is 9,321, and another 9,610 live in sections an
//! ecosystem keeps for itself: 5,712 perl pages in `3pm`, 852 in `3x`, 850
//! Tcl in `3tcl`, 677 OpenSSL in `3ssl`, 445 more Tcl in `n`, 375 OCaml in
//! `3o`, 230 OpenGL in `3G`. Retrieval that knows nothing about sections
//! answers "copy a file and keep its timestamps" with `File::Copy(3pm)`,
//! because on volume alone that is where the words are.
//!
//! # Why it is three knobs and not one
//!
//! "Prefer section 1" is the obvious move and it is too blunt. Of the 24
//! cases the labelled set still misses, 10 already have a *section 1* page
//! at the top — `git-replace(1)` for replacing a process, `more(1)` for
//! searching case-insensitively, `sed(1)` for `snprintf(3)` — so a global
//! tilt towards commands would fix some cases by breaking others. The set
//! deliberately contains both kinds of intent, task-shaped and
//! library-shaped, and nothing in a bare query says which it is.
//!
//! So the three effects are separable, each defensible on its own, and each
//! measured on its own:
//!
//! - [`Prior::qualified`] takes no side between commands and library calls.
//!   It says only that an ecosystem's private namespace is not what a
//!   question about this host usually means. `3pm` is not a worse section
//!   than `3`; it is a section you reach by already being in perl.
//! - [`Prior::command`] is the blunt one, kept because it should be measured
//!   rather than assumed away.
//! - [`Prior::exact_name`] is the `page_name_exact` hook DESIGN.md §10.3 has
//!   been pointing at. It is the only one the labelled set cannot judge: the
//!   set's one-word cases are all flags, so it has no bare-page-name
//!   intents, and the risk is specific — `make`, `file`, `test`, `read`,
//!   `write` and `time` are all page names and all ordinary English, so
//!   "make a file readable by everyone" would boost `make(1)` and `file(1)`
//!   on nothing at all.

use manpage_parser::Section;

/// Multipliers applied to a fused score before the final ordering.
///
/// # Reading a multiplier as ranks
///
/// A multiplier is not an intuitive quantity; the rank it is equivalent to
/// is. Multiplying a list's rank-1 contribution `1/(k+1)` by `m` makes it
/// equal to the contribution of rank `r = (k+1)/m - k`, so at `k = 60`:
///
/// | `m` | a rank-1 hit now sits around rank |
/// | --- | --- |
/// | 0.95 | 4 |
/// | 0.90 | 8 |
/// | 0.80 | 16 |
/// | 0.75 | 21 |
/// | 0.50 | 62 |
///
/// With the shipped window — [`crate::rrf::Fusion::over_fetch`] × the
/// caller's limit, 96 by default — none of these saturates, but at the
/// 24-wide window the prior was first measured in, anything at or below
/// about 0.7 pushed a penalised page past the end of it: the prior stopped
/// being a prior and became a two-tier sort, every unqualified page above
/// every qualified one. That is why 0.50 and 0.25 scored identically in
/// DESIGN.md §3.7.5 — both saturated — and why that plateau was not the
/// evidence of robustness it looked like.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Prior {
    /// Applied to a page in a section with a qualifier — `3pm`, `3ssl`, `n`,
    /// `3o`, `1ssl` — i.e. one an ecosystem publishes into.
    pub qualified: f32,
    /// Applied to a page in an unqualified section 1 or 8: the commands.
    pub command: f32,
    /// Applied to a page whose name is one of the query's own words.
    pub exact_name: f32,
    /// Strength of the SEE ALSO citation boost, saturating.
    ///
    /// A page cited by `d` others is multiplied by `1 + importance *
    /// d/(d+10)`, so the boost approaches `1 + importance` and never runs
    /// away. Saturating rather than logarithmic on purpose: `curses(3X)` is
    /// cited 829 times and `xcb-requests(3)` 2,220, against `grep(1)`'s 19,
    /// and an unbounded term would hand the corpus to whichever library
    /// documents itself most thoroughly — which is the bias this whole
    /// section is trying to undo, not amplify.
    pub importance: f32,
}

impl Default for Prior {
    /// What the labelled set and the queries it cannot see agreed on:
    /// qualified sections at 0.8, no command boost, no name boost.
    ///
    /// 0.8 is worth one case and 0.027 of MRR@6 (§3.7.5), and it is chosen
    /// from the *top* of its plateau rather than the middle, which is the
    /// opposite of how the fusion weights were chosen and for a stated
    /// reason: this knob's downside is invisible to the set. Every accepted
    /// answer in all 74 cases is in a plain section — 83 in 1, 20 in 3, 19
    /// in 2, 4 each in 5 and 8, and none at all in `3pm`, `3ssl` or `n` — so
    /// the set can only ever reward a bigger penalty. 0.50 scores better on
    /// it and was rejected: asked `perl module to copy a file` it puts
    /// `perlfaq5(1)` and `perlmod(1)` above `File::Copy(3pm)`, and 0.75
    /// drops `X509_new(3ssl)` out of the six for `openssl function to free
    /// an x509 certificate` in favour of three gnutls pages. 0.8 leaves both
    /// of those queries intact. The wider window of §3.7.6 did not change
    /// that: at 0.65 `gnutls` takes the first two places for the OpenSSL
    /// question, and at 0.50 there is no OpenSSL page in the six at all,
    /// while the set goes on rewarding both.
    ///
    /// `importance` 0.4 is the SEE ALSO citation boost of §3.7.7, worth two
    /// more cases on top. The ridge is bumpy — 51, 52, 51, 53, 54, 52, 52
    /// cases across 0.1 to 1.5 — so no value in 0.2–0.6 is distinguishable
    /// from another on 74 cases, and 0.4 is the middle of that band rather
    /// than its best row. The low end is also the safe end for the same
    /// reason as above: a bigger boost lets a famous page intrude on a
    /// question that was not about it, and `ls(1)` already appears at rank 4
    /// for "list the entries of a directory from c".
    fn default() -> Self {
        Self {
            qualified: 0.8,
            importance: 0.4,
            ..Self::none()
        }
    }
}

impl Prior {
    pub const fn none() -> Self {
        Self {
            qualified: 1.0,
            command: 1.0,
            exact_name: 1.0,
            importance: 0.0,
        }
    }

    /// Whether this prior would change any ordering.
    pub fn is_identity(&self) -> bool {
        self.qualified == 1.0
            && self.command == 1.0
            && self.exact_name == 1.0
            && self.importance == 0.0
    }

    /// Whether the caller needs to supply citation counts at all.
    pub fn needs_indegree(&self) -> bool {
        self.importance != 0.0
    }

    /// The multiplier for one page.
    ///
    /// `terms` are the query's text words, already lowercased by the caller
    /// — the flag tokens are not here, because a flag is matched as a flag
    /// and never looks like a page name.
    pub fn weight(&self, name: &str, section: &Section, terms: &[String], indegree: u32) -> f32 {
        let mut weight = 1.0;
        if !section.suffix().is_empty() {
            weight *= self.qualified;
        } else if matches!(section.group(), Some(1) | Some(8)) {
            weight *= self.command;
        }
        if self.exact_name != 1.0 && terms.iter().any(|term| term == &name.to_lowercase()) {
            weight *= self.exact_name;
        }
        if self.importance != 0.0 {
            let cited = indegree as f32;
            weight *= 1.0 + self.importance * cited / (cited + 10.0);
        }
        weight
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn terms(words: &[&str]) -> Vec<String> {
        words.iter().map(|word| word.to_string()).collect()
    }

    #[test]
    fn no_prior_changes_nothing() {
        let prior = Prior::none();
        assert!(prior.is_identity());
        for section in ["1", "3", "3pm", "n", "8"] {
            let weight = prior.weight("tar", &Section::new(section), &terms(&["tar"]), 0);
            assert_eq!(weight, 1.0, "{section}");
        }
    }

    #[test]
    fn a_qualified_section_is_the_ecosystems_own_namespace() {
        let prior = Prior {
            qualified: 0.5,
            ..Prior::none()
        };
        // Every one of these is a section an ecosystem publishes into, and
        // `n` has no digits at all, which is why `suffix` and not `group`
        // decides.
        for section in ["3pm", "3ssl", "3tcl", "3o", "3G", "n", "1ssl", "7ssl"] {
            assert_eq!(
                prior.weight("whatever", &Section::new(section), &[], 0),
                0.5,
                "{section}"
            );
        }
        for section in ["1", "2", "3", "5", "7", "8"] {
            assert_eq!(
                prior.weight("whatever", &Section::new(section), &[], 0),
                1.0,
                "{section}"
            );
        }
    }

    #[test]
    fn the_command_boost_does_not_reach_a_qualified_section_one() {
        // `1ssl` is OpenSSL's, not the host's command set; it must take the
        // qualified multiplier and not the command one.
        let prior = Prior {
            qualified: 0.5,
            command: 2.0,
            ..Prior::none()
        };
        assert_eq!(prior.weight("x", &Section::new("1ssl"), &[], 0), 0.5);
        assert_eq!(prior.weight("x", &Section::new("1"), &[], 0), 2.0);
        assert_eq!(prior.weight("x", &Section::new("8"), &[], 0), 2.0);
        assert_eq!(prior.weight("x", &Section::new("3"), &[], 0), 1.0);
    }

    #[test]
    fn an_exact_name_match_is_case_insensitive_on_the_page() {
        let prior = Prior {
            exact_name: 3.0,
            ..Prior::none()
        };
        // The caller lowercases the query; page names keep their own case,
        // so DBI(3pm) has to match a query word "dbi".
        assert_eq!(
            prior.weight("DBI", &Section::new("3pm"), &terms(&["dbi"]), 0),
            3.0
        );
        assert_eq!(
            prior.weight("tar", &Section::new("1"), &terms(&["tar"]), 0),
            3.0
        );
        assert_eq!(
            prior.weight("tar", &Section::new("1"), &terms(&["untar"]), 0),
            1.0
        );
    }

    #[test]
    fn the_exact_name_boost_fires_on_ordinary_english_too() {
        // Pinned because it is the argument against this knob, not a
        // surprise: these are real pages on this host and real words in a
        // real labelled case, "make a file readable by everyone".
        let prior = Prior {
            exact_name: 3.0,
            ..Prior::none()
        };
        let query = terms(&["make", "a", "file", "readable", "by", "everyone"]);
        assert_eq!(prior.weight("make", &Section::new("1"), &query, 0), 3.0);
        assert_eq!(prior.weight("file", &Section::new("1"), &query, 0), 3.0);
    }

    #[test]
    fn the_default_penalises_a_namespace_without_erasing_it() {
        let prior = Prior::default();
        assert!(!prior.is_identity());
        // The property that makes it a prior and not a tier sort: a
        // penalised page still outranks an unpenalised one far enough down
        // the same window.
        let fusion = crate::rrf::Fusion::default();
        let window = (fusion.over_fetch * crate::query::DEFAULT_SEARCH_LIMIT) as f32;
        let k = fusion.k;
        let penalised_best = prior.qualified / (k + 1.0);
        assert!(
            penalised_best > 1.0 / (k + window),
            "saturated into a tier sort"
        );
        assert!(penalised_best < 1.0 / (k + 1.0), "not a penalty at all");
        // No opinion about commands or names: both were measured and lost.
        assert_eq!(prior.command, 1.0);
        assert_eq!(prior.exact_name, 1.0);
        // Citations are on, and bounded well below the section penalty so
        // that being famous cannot undo being in the wrong namespace.
        assert!(prior.importance > 0.0);
        assert!(1.0 + prior.importance < 1.0 / prior.qualified * 1.2);
    }

    #[test]
    fn a_uniformly_qualified_candidate_set_is_left_alone() {
        // `tcl list command` returns nothing but `n` and `3tcl` pages, and
        // the same multiplier on every candidate cancels. Worth pinning:
        // the prior must not disturb a query that lives entirely inside one
        // ecosystem.
        let prior = Prior::default();
        let sections = ["n", "3tcl", "3tcl", "3tcl"];
        let weights: Vec<f32> = sections
            .iter()
            .map(|section| prior.weight("x", &Section::new(*section), &[], 0))
            .collect();
        assert!(
            weights.windows(2).all(|pair| pair[0] == pair[1]),
            "{weights:?}"
        );
    }

    #[test]
    fn the_citation_boost_saturates() {
        let prior = Prior {
            importance: 0.5,
            ..Prior::none()
        };
        let at = |cited| prior.weight("x", &Section::new("1"), &[], cited);
        // Uncited is untouched; the boost rises and then stops.
        assert_eq!(at(0), 1.0);
        assert!(at(5) < at(19) && at(19) < at(89));
        assert!(at(89) < 1.5, "{}", at(89));
        // The point of saturating: curses(3X) is cited 829 times and
        // xcb-requests(3) 2,220 against grep(1)'s 19, and they must not be
        // able to buy their way to the top with citations alone.
        assert!(at(2220) - at(89) < 0.06, "{} vs {}", at(2220), at(89));
    }

    #[test]
    fn the_multipliers_compose() {
        let prior = Prior {
            qualified: 0.5,
            command: 1.0,
            exact_name: 4.0,
            importance: 0.0,
        };
        // DBI(3pm) asked for by name: penalised for its namespace and
        // boosted for being exactly what was asked for.
        assert_eq!(
            prior.weight("DBI", &Section::new("3pm"), &terms(&["dbi"]), 0),
            2.0
        );
    }
}
