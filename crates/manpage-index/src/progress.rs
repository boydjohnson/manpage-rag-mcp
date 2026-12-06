//! What a reindex says about itself while it runs.
//!
//! A pass is not one kind of work, and that is the whole reason this module
//! exists. Parsing a roff file and embedding its passages differ by two
//! orders of magnitude in cost, and the tree build at the end is neither —
//! it is one indivisible step over every vector at once.
//!
//! Before this, the callback carried `(done, total)` and nothing else, so
//! all three were reported in one unit, which in practice meant the slow
//! two were not reported at all. A 32-page pass over `/usr/share/man/man7`
//! took 124.6 seconds and sent exactly one report: `32 of 32`, about a
//! second in, because `progress(total, total)` fired at the end of the
//! parse loop and the embedding happens afterwards, in
//! [`crate::semantic::SemanticIndex::commit`]. A caller watching that saw
//! the pass finish and then waited two minutes for the response. One number
//! cannot describe three phases, so a [`Tick`] names the phase it belongs
//! to and counts in that phase's own unit.

/// Which phase of a reindex a tick belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// Parsing pages and writing their rows. Counted in pages.
    Parse,
    /// Embedding passages. Counted in passages, which is a finer
    /// granularity than pages and a coarser one than the encoder's own
    /// batch: see [`Phase::Embed`]'s total in [`Tick::total`].
    Embed,
    /// Building the approximate index over every vector at once. One step,
    /// because arroy offers no way to observe it part-done.
    Build,
}

impl Phase {
    /// What this phase counts, for a caller putting a tick into words.
    pub fn unit(self) -> &'static str {
        match self {
            Phase::Parse => "pages",
            Phase::Embed => "passages",
            Phase::Build => "steps",
        }
    }

    /// The phase in words, for the same reason.
    pub fn label(self) -> &'static str {
        match self {
            Phase::Parse => "parsing",
            Phase::Embed => "embedding",
            Phase::Build => "building the vector index",
        }
    }
}

/// One progress report.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tick {
    pub phase: Phase,
    /// How much of this phase is done, in the phase's own unit, counted
    /// from the start of the pass rather than of the batch.
    pub done: usize,
    /// How much there is in all, where that is known.
    ///
    /// Exact for [`Phase::Parse`] and [`Phase::Build`]. For
    /// [`Phase::Embed`] it is an **estimate**, and it has to be: a page's
    /// passages are produced from the parsed page, so the passage count of
    /// a pass is not known until its last page has been parsed — and the
    /// pass is reporting long before that. The estimate is the passages
    /// seen so far scaled by the pages left to go, so it firms up as the
    /// pass proceeds and is exact by the final batch. It is never less than
    /// `done`, so a caller drawing a bar from these two never sees it run
    /// backwards or past its end.
    ///
    /// `None` where even an estimate would be a guess, which is any pass
    /// whose first batch has not been embedded yet.
    pub total: Option<usize>,
}

impl Tick {
    pub fn new(phase: Phase, done: usize, total: Option<usize>) -> Self {
        Self { phase, done, total }
    }
}

/// How many reports a pass makes per phase, when the caller names no number.
///
/// The figure is a compromise between two costs that pull opposite ways. A
/// report is a notification on the wire and a line in somebody's log, so
/// thousands are worse than useless; but the gaps between them are what a
/// caller is left staring at, and on the slowest backend measured
/// (`flex`, DESIGN.md §9.4) a full pass is hours, so a hundred reports is
/// one every couple of minutes. The consumer throttles by time as well —
/// see `manpage_mcp_server::index::Progress` — so this is an upper bound on
/// what is sent, not a promise to send it.
pub const DEFAULT_REPORTS: usize = 100;

/// Turns a phase's raw counts into about `reports` ticks.
///
/// The stride is computed from the target rather than fixed, which is the
/// point: a fixed stride of 100 pages — what this replaces — sent 162
/// reports for the host's 16,292-page manual and *none at all* for a pass
/// of 32, because 32 never reaches a multiple of 100. A stride derived
/// from the total is the same number of reports either way.
pub struct Strider {
    reports: usize,
    /// The last `done` that was reported, so a stride is measured from the
    /// report that went out rather than from the count that happened to
    /// cross it.
    last: Option<usize>,
}

impl Strider {
    pub fn new(reports: usize) -> Self {
        Self {
            // Zero reports would divide by zero below, and a caller asking
            // for none is better served by a stride nothing reaches than
            // by an error: `wants` returns false forever.
            reports: reports.max(1),
            last: None,
        }
    }

    /// Whether this count has already been reported.
    ///
    /// For the caller that wants to close a phase on its exact total
    /// without sending it twice: a phase whose last unit of work landed on
    /// a stride boundary has already said so.
    pub fn already_reported(&self, done: usize) -> bool {
        self.last == Some(done)
    }

    /// Whether `done` out of `total` is far enough along to report.
    ///
    /// Always true for the first call and for a `done` that has reached
    /// `total`, so a phase always reports its start and its end however
    /// short it is. That is what makes a one-page pass visible at all.
    pub fn wants(&mut self, done: usize, total: Option<usize>) -> bool {
        let stride = match total {
            // `div_ceil`, so the stride is never zero and the reports are
            // never more than asked for.
            Some(total) if total > 0 => total.div_ceil(self.reports),
            // Nothing to divide yet. One report per call is the honest
            // answer: the caller already decided the call was worth
            // making, and the producer's own batch is the floor on how
            // often that happens.
            _ => 1,
        };
        let far_enough = match self.last {
            None => true,
            Some(last) => done.saturating_sub(last) >= stride,
        };
        let finished = total.is_some_and(|total| done >= total);
        if far_enough || finished {
            self.last = Some(done);
            return true;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_short_phase_is_reported_rather_than_skipped() {
        // The defect this module exists for: 32 of anything, against a
        // stride of 100, used to report nothing.
        let mut strider = Strider::new(DEFAULT_REPORTS);
        let mut reported = 0;
        for done in 1..=32 {
            if strider.wants(done, Some(32)) {
                reported += 1;
            }
        }
        assert_eq!(
            reported, 32,
            "a phase shorter than the report target reports every step, \
             because the stride cannot be finer than one"
        );
    }

    #[test]
    fn a_long_phase_reports_about_the_number_asked_for() {
        let mut strider = Strider::new(10);
        let mut reported = 0;
        for done in 1..=16_292 {
            if strider.wants(done, Some(16_292)) {
                reported += 1;
            }
        }
        // One per stride, plus the first, and the last is already on a
        // stride boundary here.
        assert!(
            (10..=12).contains(&reported),
            "asked for 10 reports over 16,292 pages, got {reported}"
        );
    }

    #[test]
    fn an_unknown_total_reports_every_call() {
        // The embed phase before its first batch: the producer's own batch
        // size is the floor on how often this is even asked.
        let mut strider = Strider::new(DEFAULT_REPORTS);
        assert!(strider.wants(32, None));
        assert!(strider.wants(64, None));
    }

    #[test]
    fn asking_for_no_reports_sends_none_rather_than_dividing_by_zero() {
        let mut strider = Strider::new(0);
        // The first is unconditional, and nothing after it lands.
        assert!(strider.wants(1, Some(1_000_000)));
        assert!(!strider.wants(2, Some(1_000_000)));
        assert!(!strider.wants(500_000, Some(1_000_000)));
    }

    #[test]
    fn a_count_already_reported_is_not_reported_again() {
        let mut strider = Strider::new(DEFAULT_REPORTS);
        assert!(strider.wants(500, Some(500)));
        assert!(
            strider.already_reported(500),
            "closing a phase on a count the stride just sent would send it twice"
        );
        assert!(!strider.already_reported(499));
    }

    #[test]
    fn a_phase_always_reports_its_end() {
        let mut strider = Strider::new(2);
        assert!(strider.wants(0, Some(1_000)));
        assert!(!strider.wants(1, Some(1_000)));
        assert!(
            strider.wants(1_000, Some(1_000)),
            "the last tick is what tells a caller the phase is over"
        );
    }
}
