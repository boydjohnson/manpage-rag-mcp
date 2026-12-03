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
    let generous = store.hits_with(query, 40, None)?;
    let miserly = store.hits_with(query, 40, std::num::NonZeroUsize::new(4))?;
    assert!(!generous.is_empty());
    assert!(
        miserly.len() < generous.len(),
        "a four-node budget returned {} of {}",
        miserly.len(),
        generous.len()
    );
    Ok(())
}
