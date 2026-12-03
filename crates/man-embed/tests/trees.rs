//! The forest: arroy's tree count and its node budget.
//!
//! These are the two knobs DESIGN.md §3.7.12 measured, and the measurement
//! only means something if they reach arroy — a setter that silently did
//! nothing would read as "more trees did not help", which is the wrong
//! conclusion to be able to draw.
//!
//! No model is needed to ask that, and none is used: the encoder here is
//! eight deterministic dimensions, which is what lets this test build several
//! hundred vectors in milliseconds. A tree is built only where there is
//! something to split, and below arroy's descendant-node size the forest is
//! one node however many trees are asked for — so a corpus large enough to
//! split is the whole difficulty, and a real encoder cannot provide one
//! cheaply in a debug build.

use man_embed::VectorStore;
use man_index::semantic::SemanticIndex;
use man_parser::{ManFile, ManPage, ManParser, Section};

/// Eight dimensions from the text's own bytes. Deterministic, spread out
/// enough to split, and free.
struct Cheap;

impl man_embed::Embedder for Cheap {
    fn embed_passages(&self, texts: &[String]) -> man_embed::Result<Vec<Vec<f32>>> {
        Ok(texts.iter().map(|text| vector(text)).collect())
    }

    fn embed_query(&self, text: &str) -> man_embed::Result<Vec<f32>> {
        Ok(vector(text))
    }

    fn model_id(&self) -> &str {
        "cheap-8d"
    }

    fn dimensions(&self) -> usize {
        8
    }
}

fn vector(text: &str) -> Vec<f32> {
    // A small splitmix of the text's hash, rather than a dependency: the
    // only properties needed are determinism and spread.
    let mut state = text.bytes().fold(0xcbf2_9ce4_8422_2325u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    });
    (0..8)
        .map(|_| {
            state ^= state >> 12;
            state = state.wrapping_mul(0x2545_f491_4f6c_dd1d);
            ((state >> 40) as f32) / f32::from(u16::MAX)
        })
        .collect()
}

/// A page documenting `flags` flags, which is `flags` passages.
fn padded(name: &str, flags: usize) -> String {
    let mut page = format!(
        ".TH {} 1 \"2024-01-01\" \"{name}\"\n.SH NAME\n{name} \\- a tool\n.SH OPTIONS\n",
        name.to_uppercase()
    );
    for flag in 0..flags {
        page.push_str(&format!(
            ".TP\n.B \\-\\-option-{flag}\nThe {flag}th way to change how {name} reads its input.\n"
        ));
    }
    page
}

/// Parse one generated page. Parsing is cheap; it is embedding that is not.
fn page(dir: &std::path::Path, name: &str, flags: usize) -> anyhow::Result<ManPage> {
    let path = dir.join(format!("{name}.1"));
    std::fs::write(&path, padded(name, flags))?;
    Ok(ManParser::new().parse(&ManFile {
        root: dir.to_path_buf(),
        name: name.to_string(),
        section: Section::new("1"),
        size: std::fs::metadata(&path)?.len(),
        mtime: 0,
        path,
    })?)
}

/// `count` pages of `flags` flags each: `count` chunks, and `count × flags`
/// passages. Both numbers matter — a hit resolves to its chunk and the store
/// keeps one hit per chunk, so one page of 600 flags is 600 vectors that
/// collapse to a single result.
fn corpus(dir: &std::path::Path, count: usize, flags: usize) -> anyhow::Result<Vec<ManPage>> {
    (0..count)
        .map(|at| page(dir, &format!("padded{at}"), flags))
        .collect()
}

#[test]
fn the_tree_count_is_asked_for_and_honoured() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let source = temp.path().join("man");
    std::fs::create_dir_all(&source)?;
    let pages = corpus(&source, 200, 3)?;

    let dir = temp.path().join("vectors");
    let mut store = VectorStore::open(&dir, Cheap)?.with_tree_count(9);
    store.index_pages(&pages)?;
    store.commit()?;
    assert!(store.len() >= 600, "{} vectors", store.len());

    assert_eq!(store.trees()?, 9, "the count asked for at build time");

    // A rebuild at another count replaces them, which `commit` alone would
    // not do: changing the count changes nothing arroy tracks, so there is
    // nothing for it to notice.
    store = store.with_tree_count(4);
    store.commit()?;
    assert_eq!(store.trees()?, 9, "commit has nothing to rebuild for");
    store.rebuild_trees()?;
    assert_eq!(store.trees()?, 4, "and rebuild_trees does");
    Ok(())
}

#[test]
fn the_node_budget_reaches_the_query() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let source = temp.path().join("man");
    std::fs::create_dir_all(&source)?;
    let pages = corpus(&source, 200, 3)?;

    let dir = temp.path().join("vectors");
    let mut store = VectorStore::open(&dir, Cheap)?.with_tree_count(9);
    store.index_pages(&pages)?;
    store.commit()?;

    // Asked for 40 chunks with a budget of four nodes, the search cannot
    // have looked at much -- and the point is that it looked at less. A
    // budget that reached nothing would return the same list as no budget at
    // all, which is how a knob wired to nothing looks.
    let query = "the 2nd way to change how padded7 reads its input";
    let generous = store.hits_with(query, 40, None, None)?;
    let miserly = store.hits_with(query, 40, std::num::NonZeroUsize::new(4), None)?;
    assert!(!generous.is_empty());
    assert!(
        miserly.len() < generous.len(),
        "a four-node budget returned {} of {}",
        miserly.len(),
        generous.len()
    );
    Ok(())
}

/// The candidate bitmap is the fix DESIGN.md §10.5 measured the need for:
/// an approximate retriever returns its own top-N, so confining a query has
/// to happen inside the search and not after it.
///
/// Three states are worth separating, and the middle one is the trap. A
/// store with no environments recorded must search all of it — filtering
/// there would answer nothing for every query, on an index that is
/// otherwise perfectly good. A store that has environments and not the one
/// asked for must answer nothing, because that is true.
#[test]
fn an_environment_confines_the_search_to_its_own_chunks() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let source = temp.path().join("man");
    std::fs::create_dir_all(&source)?;
    let pages = corpus(&source, 200, 3)?;

    let dir = temp.path().join("vectors");
    let mut store = VectorStore::open(&dir, Cheap)?;
    store.index_pages(&pages)?;
    store.commit()?;

    let query = "the 2nd way to change how padded7 reads its input";
    let whole = store.search(query, 20, None)?;
    assert!(!whole.is_empty());

    // Nothing recorded yet: a named environment is not an empty one.
    assert_eq!(
        store.search(query, 20, Some("host"))?,
        whole,
        "a store with no environments recorded searches all of it"
    );
    assert_eq!(store.environment_len("host")?, None);

    let half: Vec<String> = pages[..100]
        .iter()
        .flat_map(|page| page.chunks.iter().map(|chunk| chunk.chunk_id.clone()))
        .collect();
    assert!(
        whole.iter().any(|hit| !half.contains(&hit.chunk_id)),
        "the unconfined search must reach outside the half, or this proves nothing"
    );

    store.set_environment("half", &half)?;
    let reach = store.environment_len("half")?.expect("recorded");
    assert!(
        reach > 0 && reach < store.len(),
        "{reach} of {}",
        store.len()
    );

    let confined = store.search(query, 20, Some("half"))?;
    assert!(!confined.is_empty());
    for hit in &confined {
        assert!(
            half.contains(&hit.chunk_id),
            "{} is outside the environment",
            hit.chunk_id
        );
    }

    // Now that one is recorded, an unknown environment reaches nothing.
    assert!(store.search(query, 20, Some("elsewhere"))?.is_empty());

    // And forgetting it puts the store back to searching all of it, because
    // it was the only one.
    store.forget_environment("half")?;
    assert_eq!(store.search(query, 20, Some("half"))?, whole);
    Ok(())
}
