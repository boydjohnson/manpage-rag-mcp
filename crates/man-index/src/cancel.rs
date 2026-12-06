//! Whether the caller still wants the pass that is running.
//!
//! A reindex is the one call in this crate long enough that the answer can
//! change while it runs. A full pass over this host's manual is 7,447
//! seconds (DESIGN.md §3.7.3), it holds the one mutex the server has for all
//! of it, and before this existed there was no way to stop it: a client that
//! sent `notifications/cancelled`, dropped the request, or disconnected
//! outright got the same thing a client that waited got, two hours later.
//!
//! The token that says so was already in the argument list. rmcp puts a
//! `CancellationToken` on `RequestContext`, the reindex tool takes a
//! `RequestContext`, and nothing read it.
//!
//! ## Why a closure and not a token
//!
//! This crate knows nothing about rmcp or tokio and should not start: the
//! same `reindex` is called by three examples and a test suite that have no
//! runtime between them. So the shape is the one [`crate::semantic`] uses
//! for the retriever — a boundary this crate defines and somebody else
//! implements — and the server adapts its token to it in one line.
//!
//! ## What a cancelled pass leaves behind
//!
//! A consistent index, which is the whole design constraint. Stopping is
//! not aborting: the pass stops *taking new work* and then runs the same
//! completion it always runs — commit the lexical writer, embed what is
//! buffered, build the trees, sweep what the pass removed, rebuild the
//! facets. Everything it had already committed stays, and every page it
//! never reached has no fingerprint written, so the next pass picks it up.
//! That state is not a new one to reason about: it is an incremental pass
//! that did less, which is what every pass after the first one is.
//!
//! Three things a cancelled pass must therefore *not* do, each of which
//! would be a defect this file has a name for:
//!
//! * Release the claims of a page it never rewrote. `displaced` is built
//!   during the decision phase for every page the pass *means* to rewrite,
//!   and releasing a claim is only correct once the bytes have actually
//!   moved. §50.4 has the narrowing.
//! * Set the lexical environment scheme. That flag means "every live page
//!   was written this pass, so the clause can be required", and a pass that
//!   stopped early did not. §50.4.
//! * Record a recall check. §49.9.6's lesson in a different costume: a
//!   figure measured over a corpus half-built would sit in `semantic_recall`
//!   describing nothing anybody could reproduce.

/// Whether the caller still wants this pass.
///
/// Checked at a page, a batch and an embed flush — the three places the
/// pass already stops to report — so cancelling costs one predicate per
/// page rather than a thread to watch.
pub struct Cancel<'a> {
    asked: Option<&'a (dyn Fn() -> bool + Send + Sync)>,
}

impl<'a> Cancel<'a> {
    /// A pass nobody can stop, for the callers that have nobody to ask:
    /// the examples, the sweeps, and every test that is not about this.
    pub fn none() -> Self {
        Self { asked: None }
    }

    /// A pass that stops when `asked` says so.
    ///
    /// Called often — once per page over 16,292 of them — so an
    /// implementation that does real work here will be felt. An atomic load
    /// is the intended cost, which is what `CancellationToken::is_cancelled`
    /// is.
    pub fn when(asked: &'a (dyn Fn() -> bool + Send + Sync)) -> Self {
        Self { asked: Some(asked) }
    }

    /// Whether the caller has withdrawn.
    ///
    /// `false` for [`Self::none`], which is what makes a caller with nobody
    /// to ask pay nothing for the possibility.
    pub fn cancelled(&self) -> bool {
        self.asked.is_some_and(|asked| asked())
    }
}

impl std::fmt::Debug for Cancel<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // A closure has no useful representation; which kind this is, is
        // the part worth seeing in a log.
        f.debug_struct("Cancel")
            .field("cancellable", &self.asked.is_some())
            .finish()
    }
}

impl Default for Cancel<'_> {
    fn default() -> Self {
        Self::none()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pass_nobody_can_stop_is_never_cancelled() {
        let cancel = Cancel::none();
        assert!(!cancel.cancelled());
        // Asked twice, because a `none` that latched would be a different
        // and much worse bug than one that never fires.
        assert!(!cancel.cancelled());
    }

    #[test]
    fn the_answer_is_read_every_time_rather_than_once() {
        // The property the reindex loop depends on: it asks per page, and a
        // token that flips mid-pass has to be seen.
        let flag = std::sync::atomic::AtomicBool::new(false);
        let asked = || flag.load(std::sync::atomic::Ordering::Relaxed);
        let cancel = Cancel::when(&asked);
        assert!(!cancel.cancelled());
        flag.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(
            cancel.cancelled(),
            "a Cancel that cached its first answer would run the pass to the end"
        );
    }
}
