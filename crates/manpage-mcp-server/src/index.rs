//! The index, and the one rule for touching it.
//!
//! [`manpage_index::ManIndex`] is `Send` and deliberately not `Sync`: a rusqlite
//! `Connection` holds a `RefCell`. So it lives behind a mutex, and every
//! call that touches it runs on the blocking pool rather than on the async
//! runtime.
//!
//! Both halves of that are load-bearing rather than ceremony. Nothing the
//! index does is asynchronous — SQLite reads, tantivy searches and the
//! embedding model are all blocking work, and the model is the slow one — so
//! an async fn that called them directly would hold a runtime worker for the
//! whole query. `reindex` holds it for minutes. The stdio transport shares
//! that runtime, and a server that cannot read its own input while answering
//! cannot be cancelled, pinged, or told to stop.
//!
//! One mutex rather than a pool of connections means queries serialize. That
//! is a deliberate ceiling: this server answers one agent on one machine, a
//! reindex has to be exclusive anyway, and a second connection would buy
//! concurrency the caller has no way to use while costing a second cache and
//! a second set of locks against the same files.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use manpage_index::ManIndex;
use manpage_index::progress::{Phase, Tick};
use rmcp::ErrorData;
use rmcp::handler::server::tool::IntoCallToolResult;
use rmcp::model::{CallToolResult, ContentBlock};
use schemars::JsonSchema;
use serde::Serialize;

/// A shared handle to the index.
#[derive(Clone)]
pub struct Index {
    inner: Arc<Mutex<ManIndex>>,
    dir: PathBuf,
    /// Whether this build found an embedding model, so the server can say so
    /// rather than leaving a caller to wonder why prose queries got worse.
    semantic: bool,
}

impl Index {
    /// Open the index in `dir`, with the semantic half if this build has a
    /// model.
    pub fn open(dir: &Path) -> anyhow::Result<Self> {
        let semantic = manpage_embed::open_semantic(dir)?;
        let index = ManIndex::open(dir.join("index"))?;
        Ok(Self::new(index, dir.to_path_buf(), semantic))
    }

    /// Wrap an index that is already open.
    ///
    /// The store is attached and the flag recorded in the same place, so the
    /// two cannot come to disagree about whether this server has a semantic
    /// half. The tests use this to build a lexical-only server without
    /// loading a model, which is also what a checkout with no model gets.
    pub fn new(
        index: ManIndex,
        dir: PathBuf,
        semantic: Option<Box<dyn manpage_index::semantic::SemanticIndex>>,
    ) -> Self {
        let has_semantic = semantic.is_some();
        let index = match semantic {
            Some(store) => index.with_semantic(store),
            None => index,
        };
        Self {
            inner: Arc::new(Mutex::new(index)),
            dir,
            semantic: has_semantic,
        }
    }

    pub fn directory(&self) -> &Path {
        &self.dir
    }

    pub fn has_semantic(&self) -> bool {
        self.semantic
    }

    /// Whether this index has nothing in it at all.
    ///
    /// Asked only on a path that has already failed, so the query costs
    /// nothing a caller waits for. §42.3 uses it to tell §38.2's case — the
    /// server defaulted to `host` and there is no `host` because there is
    /// nothing — apart from §38.10's row five, where a caller named an
    /// environment that does not exist and `invalid_params` is correct.
    pub async fn is_cold(&self) -> bool {
        self.with(|index| index.environments())
            .await
            .is_ok_and(|found| found.is_empty())
    }

    /// Run `work` against the index on the blocking pool.
    ///
    /// The lock is taken inside the blocking closure and dropped at its end,
    /// so no guard is ever held across an await.
    pub async fn with<T, F>(&self, work: F) -> Result<T, ErrorData>
    where
        F: FnOnce(&mut ManIndex) -> manpage_index::Result<T> + Send + 'static,
        T: Send + 'static,
    {
        let inner = Arc::clone(&self.inner);
        let joined = tokio::task::spawn_blocking(move || {
            let mut index = inner.lock().map_err(|_| Self::poisoned())?;
            work(&mut index).map_err(into_error)
        })
        .await;
        Self::joined(joined)
    }

    /// Run `work` against the index, letting it report progress as it goes.
    ///
    /// The reporter is a plain `FnMut` the closure can call from the blocking
    /// pool, because that is the shape `ManIndex::reindex` already takes. It
    /// is given a [`Tick`] and never blocks: dropping a tick is better
    /// than making the work wait on a client that is not reading.
    pub async fn with_progress<T, F>(&self, report: Progress, work: F) -> Result<T, ErrorData>
    where
        F: FnOnce(&mut ManIndex, &mut dyn FnMut(&Tick)) -> manpage_index::Result<T>
            + Send
            + 'static,
        T: Send + 'static,
    {
        let inner = Arc::clone(&self.inner);
        let joined = tokio::task::spawn_blocking(move || {
            let mut index = inner.lock().map_err(|_| Self::poisoned())?;
            let mut report = report;
            work(&mut index, &mut |tick| report.tick(tick)).map_err(into_error)
        })
        .await;
        Self::joined(joined)
    }

    fn poisoned() -> ErrorData {
        // A poisoned mutex means a previous call panicked while holding the
        // index. Reported as what it is rather than panicking again: the
        // process is still serving, and the caller deserves an error it can
        // read.
        ErrorData::internal_error(
            "the index is poisoned: a previous call panicked while holding \
             it, so this server must be restarted"
                .to_string(),
            None,
        )
    }

    fn joined<T>(
        joined: Result<Result<T, ErrorData>, tokio::task::JoinError>,
    ) -> Result<T, ErrorData> {
        match joined {
            Ok(result) => result,
            // The blocking task panicked or was cancelled. Either way the
            // caller gets an error rather than a dropped request.
            Err(error) => Err(ErrorData::internal_error(
                format!("the index call did not finish: {error}"),
                None,
            )),
        }
    }
}

/// A progress reporter for work that takes long enough to need one.
///
/// Reindexing the real manual is a 16,000-file walk: seconds when nothing has
/// changed, minutes when everything has. A client with no word from the
/// server during that cannot tell a slow pass from a hung one, and the
/// usual answer is to time the request out.
///
/// The ticks travel over a channel because the two ends live in different
/// worlds: `ManIndex::reindex` calls back from the blocking pool, and
/// `notify_progress` is async. `send` on an unbounded channel does not
/// block, which is the property that matters — the walk must never wait on
/// a client that has stopped reading.
///
/// Throttled by time rather than by count. A stride in files would fire
/// constantly through a run of cached pages and go quiet through the slow
/// ones, which is backwards: what a caller wants to know is that the server
/// is still alive, at a rate that does not depend on what it happens to be
/// doing.
pub struct Progress {
    sender: Option<tokio::sync::mpsc::UnboundedSender<Tick>>,
    last: std::time::Instant,
    /// Which phase the last tick belonged to, so a change of phase is
    /// never throttled away. A caller that hears `embedding` begin knows
    /// the pass has reached the part that takes the time; learning it half
    /// a second late is fine, and not learning it at all is the defect
    /// this whole path exists to fix.
    phase: Option<Phase>,
}

/// How often a tick may be sent.
const PROGRESS_INTERVAL: std::time::Duration = std::time::Duration::from_millis(500);

impl Progress {
    /// A reporter that forwards to `sender`.
    pub fn to(sender: tokio::sync::mpsc::UnboundedSender<Tick>) -> Self {
        Self {
            sender: Some(sender),
            // Far enough back that the first tick always goes out: a caller
            // should hear that the walk has started, not just that it ended.
            last: std::time::Instant::now() - PROGRESS_INTERVAL,
            phase: None,
        }
    }

    /// A reporter that drops everything, for a caller that asked for no
    /// progress. The protocol says to send none unless a token was given.
    pub fn none() -> Self {
        Self {
            sender: None,
            last: std::time::Instant::now(),
            phase: None,
        }
    }

    fn tick(&mut self, tick: &Tick) {
        let Some(sender) = &self.sender else {
            return;
        };
        // A phase's last tick always goes, whatever the clock says, so a
        // caller's final reading of each phase is the real total and not
        // whatever the throttle let through.
        let finished = tick.total.is_some_and(|total| tick.done >= total);
        let changed_phase = self.phase != Some(tick.phase);
        if !finished && !changed_phase && self.last.elapsed() < PROGRESS_INTERVAL {
            return;
        }
        self.last = std::time::Instant::now();
        self.phase = Some(tick.phase);
        // A closed channel means the forwarding task is gone, which is not
        // the walk's problem.
        let _ = sender.send(*tick);
    }
}

/// What this server can retrieve with, right now.
// An enum's own doc comment *is* published, as `$defs.Retrieval.description`,
// where a struct's is not — §45 measured the asymmetry. So the argument below
// is a `//` comment: DESIGN.md §41 is the argument and §38.6 is the defect.
// `search_man` used to publish `semantic: bool`, which was
// `cfg(have_onnx_model)` and the vector store opening — *could this process
// embed a query* — while a caller read it off an answer as *did both halves
// answer this*. The two differ whenever a corpus indexed without the weights
// is served by a build that has them, which is this project's own CI shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Retrieval {
    /// Both halves answer: this build can embed a query and this index holds
    /// vectors to compare it against.
    Hybrid,
    /// The lexical half alone. Prose questions do measurably worse.
    // DESIGN.md §10 for the measurement. Published rather than left to be
    // inferred from poor results.
    Lexical,
    /// Nothing is indexed. Reachable through `man://index/stats` only: a
    /// tool call against an empty index fails before it could return an
    /// answer carrying this.
    // §42.3.
    None,
}

/// A retrieval mode and, when it is not `Hybrid`, the reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
pub struct RetrievalState {
    pub retrieval: Retrieval,
    /// One fixed sentence naming the cause, or `null` for `hybrid`.
    pub retrieval_reason: Option<&'static str>,
}

/// The one derivation, which both doors call.
///
/// §41.4 asks for this shape rather than for two booleans a caller has to
/// conjoin: "two doors onto one fact, one function behind them", which is
/// what §39.2 did for the list budget and §26.9 for a codec. §38.6 is
/// titled "two resources of one process disagree"; this is the construction
/// under which they cannot.
///
/// `pages` is `None` from the search path, which cannot see a cold index —
/// §42.3 fails that call before it reaches an answer — and `Some` from
/// `man://index/stats`, which answers on one. §41.5 is the table this
/// implements, and the reason it is total: where `vectors` cannot be
/// counted, the answer does not depend on the count.
pub fn derive_retrieval(
    has_model: bool,
    semantic_ready: bool,
    pages: Option<u64>,
) -> RetrievalState {
    if pages == Some(0) {
        return RetrievalState {
            retrieval: Retrieval::None,
            retrieval_reason: Some("this index holds no pages; call reindex_man_pages to build it"),
        };
    }
    if !has_model {
        return RetrievalState {
            retrieval: Retrieval::Lexical,
            retrieval_reason: Some("this build has no embedding model"),
        };
    }
    if !semantic_ready {
        return RetrievalState {
            retrieval: Retrieval::Lexical,
            retrieval_reason: Some("this index holds no vectors"),
        };
    }
    RetrievalState {
        retrieval: Retrieval::Hybrid,
        retrieval_reason: None,
    }
}

/// Why a tool call did not return an answer.
///
/// The two variants are the two channels the 2025-11-25 spec keeps apart,
/// and §38.10 is the finding that this server was using each for the
/// other's traffic. rmcp's own `CallToolResult::error` documentation draws
/// the line in the same words this file does: "the right one to use depends
/// on **whose problem it is**".
///
/// `Protocol` is a request the server would not route: a value out of
/// range, an environment nobody registered, a query with nothing in it.
/// `Ran` is a tool that ran and failed for a reason in the server's own
/// state, which the caller can fix by calling another tool — the cold index
/// of §38.2. rmcp sets `isError: true` on it, which is what the channel is
/// for and what makes the text reach the model rather than being rendered
/// opaquely.
#[derive(Debug)]
pub enum Failure {
    Protocol(ErrorData),
    Ran(String),
}

impl From<ErrorData> for Failure {
    fn from(error: ErrorData) -> Self {
        Failure::Protocol(error)
    }
}

impl IntoCallToolResult for Failure {
    fn into_call_tool_result(self) -> Result<rmcp::model::CallToolResponse, ErrorData> {
        match self {
            // Off to the JSON-RPC error channel, where the caller's own
            // mistakes belong.
            Failure::Protocol(error) => Err(error),
            // A success-shaped result, which rmcp's `Result` impl then marks
            // `isError: true` because it arrived in the `Err` arm. Checked
            // against rmcp 3.12.1, which §41.8 left open.
            Failure::Ran(text) => {
                Ok(CallToolResult::success(vec![ContentBlock::text(text)]).into())
            }
        }
    }
}

/// Map an index error to a protocol error.
///
/// The distinction worth keeping is whose fault it is. A query with no
/// searchable terms and a name for an environment nobody registered are
/// things the caller can fix by sending something else, so they come back as
/// invalid parameters; everything else is this server's problem and says so.
fn into_error(error: manpage_index::Error) -> ErrorData {
    use manpage_index::Error;
    match error {
        Error::EmptyQuery | Error::NoSuchEnvironment { .. } => {
            ErrorData::invalid_params(error.to_string(), None)
        }
        other => ErrorData::internal_error(other.to_string(), None),
    }
}
