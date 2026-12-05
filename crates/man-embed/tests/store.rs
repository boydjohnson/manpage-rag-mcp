//! The vector store, end to end against a real manual tree.
//!
//! Only runs where the weights are on disk; see `models/README.md`.

#![cfg(have_onnx_model)]

use man_embed::{BgeSmall, VectorStore};
use man_index::ManIndex;
use man_index::query::{ReindexRequest, SearchRequest};

/// rsync's own words: nothing here says "throttle" or "speed limit".
const RSYNC: &str = r#".TH RSYNC 1 "2024-01-01" "rsync 3.2"
.SH NAME
rsync \- a fast, versatile remote file-copying tool
.SH DESCRIPTION
Rsync copies files either to or from a remote host.
.SH OPTIONS
.TP
.B \-\-bwlimit = \fIRATE\fR
Limit socket I/O bandwidth to the given rate, so a sync does not saturate a link.
.TP
.B \-z, \-\-compress
Compress file data during the transfer.
.SH SEE ALSO
.BR gzip (1)
"#;

const CHMOD: &str = r#".TH CHMOD 1 "2024-01-01" "chmod"
.SH NAME
chmod \- change file modes or Access Control Lists
.SH DESCRIPTION
The chmod utility modifies the file mode bits of the listed files.
.SH OPTIONS
.TP
.B \-R
Change the modes of the file hierarchy rooted in each file operand, descending into directories.
"#;

const LS: &str = r#".TH LS 1 "2024-01-01" "ls"
.SH NAME
ls \- list directory contents
.SH DESCRIPTION
For each operand that names a file of a type other than directory, ls displays its name.
"#;

struct Fixture {
    _temp: tempfile::TempDir,
    root: std::path::PathBuf,
    index: ManIndex,
}

impl Fixture {
    fn new() -> anyhow::Result<Self> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("man");
        std::fs::create_dir_all(root.join("man1"))?;
        for (name, source) in [("rsync.1", RSYNC), ("chmod.1", CHMOD), ("ls.1", LS)] {
            std::fs::write(root.join("man1").join(name), source)?;
        }

        let tokenizer = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("models/bge-small-en-v1.5/tokenizer.json");
        let store = VectorStore::open(&temp.path().join("vectors"), BgeSmall::new(&tokenizer)?)?;
        let mut index = ManIndex::open(temp.path().join("index"))?.with_semantic(Box::new(store));
        index.reindex(
            &ReindexRequest::new().over(vec![root.clone()]),
            &mut |_, _| {},
        )?;
        Ok(Self {
            _temp: temp,
            root,
            index,
        })
    }

    fn search(&self, query: &str) -> Vec<String> {
        self.index
            .search(&SearchRequest::new(query))
            .expect("search succeeds")
            .into_iter()
            .map(|hit| format!("{}({})/{}", hit.page_name, hit.section, hit.heading))
            .collect()
    }
}

#[test]
fn fusion_finds_a_page_that_shares_no_words_with_the_question() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    // "throttle" and "saturate a link" have no term in common, so BM25 cannot
    // connect them. This is the query the lexical index gets wrong and the
    // whole reason the vector half exists.
    let hits = fixture.search("throttle the speed of a sync");
    assert!(
        hits.iter().any(|hit| hit.starts_with("rsync(1)")),
        "{hits:?}"
    );
    Ok(())
}

#[test]
fn a_question_about_permissions_finds_the_page_that_says_modes() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    // The corpus says "file mode bits" and "file hierarchy"; the question says
    // "permissions" and "recursively". Purely lexically this query returns
    // nothing useful at all.
    let hits = fixture.search("set file permissions recursively");
    assert!(
        hits.iter().any(|hit| hit.starts_with("chmod(1)")),
        "{hits:?}"
    );
    Ok(())
}

#[test]
fn an_exact_flag_still_wins_its_own_query() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    // Fusion must not cost precision where the lexical half is already right.
    let hits = fixture.search("--bwlimit");
    assert_eq!(hits[0], "rsync(1)/OPTIONS", "{hits:?}");
    Ok(())
}

#[test]
fn stats_report_the_model_and_the_vectors() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let stats = fixture.index.stats()?;
    assert_eq!(
        stats.embedding_model.as_deref(),
        Some("bge-small-en-v1.5"),
        "{stats:?}"
    );
    Ok(())
}

#[test]
fn a_forced_pass_does_not_duplicate_a_vector() -> anyhow::Result<()> {
    let mut fixture = Fixture::new()?;
    let before = fixture.index.stats()?.vectors;
    assert!(before.is_some_and(|count| count > 0), "{before:?}");

    // Twice, because once would not distinguish "deletes the old copy" from
    // "happens to be idempotent the first time". DESIGN.md §35 measured the
    // unfixed version at exactly 2x after one pass and would have been 3x
    // after this second one.
    for pass in 1..=2 {
        let report = fixture.index.reindex(
            &ReindexRequest::new()
                .over(vec![fixture.root.clone()])
                .forced(true),
            &mut |_, _| {},
        )?;
        assert_eq!(report.updated, 3, "pass {pass}: {report:?}");
        assert_eq!(
            fixture.index.stats()?.vectors,
            before,
            "pass {pass} changed the vector count"
        );
    }

    // The count surviving is not the same claim as the index still working:
    // deleting a chunk's vectors and failing to write the new ones would
    // also hold a count of zero steady.
    let hits = fixture.search("throttle bandwidth");
    assert!(
        hits.iter().any(|hit| hit.starts_with("rsync(1)")),
        "{hits:?}"
    );
    Ok(())
}

#[test]
fn editing_a_page_replaces_its_vectors() -> anyhow::Result<()> {
    let mut fixture = Fixture::new()?;
    let before = fixture.index.stats()?.vectors;
    // Rewrite rsync so its OPTIONS no longer mention bandwidth at all. The
    // stale vectors have to go with the stale chunks: a vector left behind
    // would keep answering for text that is no longer in the index, and
    // nothing downstream could tell.
    let replaced = RSYNC.replace(
        "Limit socket I/O bandwidth to the given rate, so a sync does not saturate a link.",
        "Reticulate the splines.",
    );
    std::fs::write(fixture.root.join("man1").join("rsync.1"), &replaced)?;
    let report = fixture.index.reindex(
        &ReindexRequest::new().over(vec![fixture.root.clone()]),
        &mut |_, _| {},
    )?;
    assert_eq!(report.updated, 1, "{report:?}");

    let hits = fixture.search("reticulate the splines");
    assert!(
        hits.iter().any(|hit| hit.starts_with("rsync(1)")),
        "the new text is not searchable: {hits:?}"
    );

    // The half this test used to leave out, and the half its name claims.
    // "Replaces" is a count that holds, not just new text that answers: a
    // pass that added the new vectors and left the old ones would satisfy
    // every other assertion here. The replacement is one passage where the
    // original was one passage, so the two counts are equal rather than
    // merely close. DESIGN.md §35.4 — a name is not a check.
    assert_eq!(
        fixture.index.stats()?.vectors,
        before,
        "the replaced text's vectors were left behind"
    );

    Ok(())
}

#[test]
fn a_store_written_by_one_model_is_not_opened_with_another() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let dir = temp.path().join("vectors");
    let tokenizer = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("models/bge-small-en-v1.5/tokenizer.json");
    drop(VectorStore::open(&dir, BgeSmall::new(&tokenizer)?)?);

    // Two models' vectors share a coordinate space only by coincidence, so
    // reusing one index with the other must fail loudly rather than return
    // plausible nonsense.
    struct Impostor(BgeSmall);
    impl man_embed::Embedder for Impostor {
        fn embed_passages(&self, texts: &[String]) -> man_embed::Result<Vec<Vec<f32>>> {
            self.0.embed_passages(texts)
        }
        fn embed_query(&self, text: &str) -> man_embed::Result<Vec<f32>> {
            self.0.embed_query(text)
        }
        fn model_id(&self) -> &str {
            "some-other-model"
        }
        fn dimensions(&self) -> usize {
            384
        }
    }

    let reopened = VectorStore::open(&dir, Impostor(BgeSmall::new(&tokenizer)?));
    assert!(
        matches!(reopened, Err(man_embed::Error::ModelMismatch { .. })),
        "a different model was allowed to reuse the index"
    );
    Ok(())
}

#[test]
fn deleting_a_page_takes_its_vectors_with_it() -> anyhow::Result<()> {
    let mut fixture = Fixture::new()?;
    // Only rsync says anything about saturating a link, so before the delete
    // this query reaches it through the vector half alone.
    let before = fixture.search("avoid saturating a slow network link");
    assert!(
        before.iter().any(|hit| hit.starts_with("rsync(1)")),
        "the query did not reach rsync to begin with: {before:?}"
    );

    std::fs::remove_file(fixture.root.join("man1").join("rsync.1"))?;
    let report = fixture.index.reindex(
        &ReindexRequest::new().over(vec![fixture.root.clone()]),
        &mut |_, _| {},
    )?;
    assert_eq!(report.removed, 1, "{report:?}");

    // A vector that outlives its chunk keeps answering for text that is no
    // longer in the index, and since it resolves to a chunk id, nothing
    // downstream can tell the answer is a ghost.
    let after = fixture.search("avoid saturating a slow network link");
    assert!(
        !after.iter().any(|hit| hit.starts_with("rsync(1)")),
        "a vector outlived its page: {after:?}"
    );
    Ok(())
}
