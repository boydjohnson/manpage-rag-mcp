//! Can the release archive's manifest still go stale?
//!
//! `scripts/verify-archive.sh` asserts a release archive's exact contents,
//! and it runs in `release.yml`'s `publish` job — which is to say at a tag,
//! three times in this project's history so far. That is the right place for
//! it (DESIGN.md §60 argues why) and it leaves one thing uncovered: the
//! manifest the script compares against is a hand-written list, and a
//! hand-written list is the thing §60 exists because of. §50.7's five
//! entries were correct when they were counted and stopped being correct in
//! §54, and nobody found out until somebody counted again.
//!
//! So this is the half that runs on a pull request, with no tag, no weights
//! and no `--release` build: the assertions that say the verifier's tables
//! still describe this tree. Add a licence text to `third-party/licenses/`
//! and the archive gains an entry — that is the exact shape of what went
//! stale last time, and it fails here rather than at the next release.
//!
//! Next to `licences.rs` rather than in `manpage-mcp-server`, because that
//! file already reads `release.yml` as text and asserts the pack step still
//! copies the licences. The two make different claims about the same step:
//! `licences.rs` asks whether the permission travels, this asks whether the
//! thing that checks it is still describing the archive it will be given.

use std::collections::BTreeSet;
use std::path::PathBuf;

const SCRIPT: &str = include_str!("../../../scripts/verify-archive.sh");
const RELEASE_YML: &str = include_str!("../../../.github/workflows/release.yml");
const FETCH: &str = include_str!("../../../scripts/fetch-models.sh");

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// One of the script's `NAME=$(cat <<'EOF' … EOF)` tables, as its lines.
///
/// The tables are read out of the script rather than restated here on
/// purpose: a copy in this file would be a second place to keep in step,
/// which is the defect being tested for wearing a test's clothes.
fn table(name: &str) -> Vec<&'static str> {
    let opener = format!("{name}=$(cat <<'EOF'\n");
    let at = SCRIPT
        .find(&opener)
        .unwrap_or_else(|| panic!("verify-archive.sh has no {name} table"));
    let rest = &SCRIPT[at + opener.len()..];
    let end = rest
        .find("\nEOF\n")
        .unwrap_or_else(|| panic!("{name}'s heredoc is not terminated"));
    rest[..end].lines().filter(|l| !l.is_empty()).collect()
}

/// `third-party/licenses/`, which the pack step copies wholesale.
fn licence_files() -> BTreeSet<String> {
    let dir = repo_root().join("third-party/licenses");
    std::fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("{}: {e}", dir.display()))
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect()
}

/// The assertion for the regression this file is actually for.
///
/// `cp -R third-party/licenses/. "dist/$name/licenses/"` copies whatever is
/// in that directory, so the archive's shape is decided by the directory and
/// the manifest only records it. §54 added three files there and §50.7's
/// count was wrong from that commit onwards.
#[test]
fn the_manifest_lists_exactly_the_licences_the_tree_holds() {
    let declared: BTreeSet<String> = table("MANIFEST")
        .iter()
        .filter_map(|e| e.strip_prefix("licenses/"))
        .filter(|e| !e.is_empty())
        .map(str::to_owned)
        .collect();
    assert_eq!(
        declared,
        licence_files(),
        "third-party/licenses/ and verify-archive.sh's MANIFEST disagree. The \
         pack step copies that whole directory, so the archive follows the \
         directory and the manifest has to be told. This is §50.7's stale \
         count, caught on a pull request instead of at a tag."
    );
}

/// Every file the archive copies out of the tree is still in the tree.
///
/// A licence renamed in the repository would otherwise be a release-time
/// failure: the archive would hold a file the pack step copied under its new
/// name, and `verify-archive.sh` would go looking for the old one.
#[test]
fn every_copied_file_still_exists_where_the_verifier_looks_for_it() {
    for line in table("COPIED") {
        let (in_archive, in_repo) = line
            .split_once(' ')
            .unwrap_or_else(|| panic!("COPIED row is not a pair: {line:?}"));
        let path = repo_root().join(in_repo);
        assert!(
            path.is_file(),
            "verify-archive.sh compares the archive's {in_archive} against \
             {in_repo}, which is not in the tree"
        );
        assert!(
            table("MANIFEST").contains(&in_archive),
            "{in_archive} is compared against the tree and is not in MANIFEST"
        );
    }
}

/// The manifest is in tar's unit, and tar emits a directory entry for every
/// directory it walks into. A hand-edited list gains a file and forgets the
/// directory above it; that is a release-time failure for no reason.
#[test]
fn the_declared_directories_are_exactly_the_ones_the_files_imply() {
    let entries = table("MANIFEST");
    let declared: BTreeSet<&str> = entries
        .iter()
        .copied()
        .filter(|e| e.ends_with('/'))
        .collect();

    // `./` is the top-level directory, which every archive has and no file
    // implies.
    let mut implied: BTreeSet<String> = BTreeSet::new();
    implied.insert("./".to_owned());
    for file in entries.iter().filter(|e| !e.ends_with('/')) {
        let mut parts: Vec<&str> = file.split('/').collect();
        parts.pop();
        let mut prefix = String::new();
        for part in parts {
            prefix.push_str(part);
            prefix.push('/');
            implied.insert(prefix.clone());
        }
    }

    let declared: BTreeSet<String> = declared.iter().map(|d| (*d).to_owned()).collect();
    assert_eq!(
        declared, implied,
        "MANIFEST's directory entries and its file entries disagree about the \
         shape of the archive"
    );
}

/// A build leg added without teaching the verifier what its binary should be.
///
/// The script errors on an unknown target rather than skipping the check, so
/// the release would fail — correctly, and at the worst moment. This is the
/// same question asked on the pull request that adds the leg.
#[test]
fn every_target_the_matrix_builds_has_an_expected_architecture() {
    let matrix: BTreeSet<&str> = RELEASE_YML
        .lines()
        .filter_map(|l| l.trim().strip_prefix("- target: "))
        .collect();
    assert!(
        matrix.len() >= 3,
        "found {} targets in release.yml's matrix, which is fewer than the \
         three that have shipped; the parse is wrong, not the workflow",
        matrix.len()
    );
    let known: BTreeSet<&str> = table("ARCH_FOR")
        .iter()
        .filter_map(|row| row.split_once(' ').map(|(target, _)| target))
        .collect();
    for target in &matrix {
        assert!(
            known.contains(target),
            "release.yml builds {target} and verify-archive.sh's ARCH_FOR does \
             not say what architecture its binary should be, so a release \
             carrying that asset would fail the check instead of passing it"
        );
    }
}

/// The pinned digests live in one file.
///
/// `verify-archive.sh` checks the archive's two `config.json` files by
/// reading `fetch-models.sh`'s manifest, which is the file that fetched them.
/// Copying the digests into the verifier would make two places say one thing
/// — §46.7's complaint — and the copy is the one that would rot, because the
/// fetch script is the one a pin bump edits.
#[test]
fn the_verifier_reads_the_digests_rather_than_repeating_them() {
    for digest in [
        "094f8e891b932f2000c92cfc663bac4c62069f5d8af5b5278c4306aef3084750",
        "d1caf60c96f5fba2157c0c26b76d80818fad6cf0b8eb5e73ec372ff9818eba5c",
    ] {
        assert!(
            FETCH.contains(digest),
            "fetch-models.sh no longer pins {digest}; if the encoder's revision \
             moved deliberately, this list moves with it"
        );
        assert!(
            !SCRIPT.contains(digest),
            "verify-archive.sh repeats the digest {digest} instead of reading it \
             out of fetch-models.sh, so a pin bump would now have to edit two files"
        );
    }
    assert!(
        SCRIPT.contains("scripts/fetch-models.sh"),
        "verify-archive.sh does not read fetch-models.sh, so nothing checks the \
         archive's config.json files against the digests they were fetched under"
    );
}

/// CLAUDE.md: keep `1_Pooling/config.json` beside the model weights, even
/// though no code reads it.
///
/// Three files now carry that rule — the pack step that copies it, the fetch
/// manifest that pins it, and the verifier that checks the copy. A rule no
/// code reads is exactly the kind that disappears in a tidy-up, so the
/// assertion is that all three still name it.
#[test]
fn the_pooling_config_is_named_by_everything_that_has_to_name_it() {
    let path = "1_Pooling/config.json";
    assert!(
        RELEASE_YML.contains(path),
        "the pack step no longer copies {path}; CLAUDE.md says it travels with \
         the weights even though nothing reads it"
    );
    assert!(
        FETCH.contains(path),
        "fetch-models.sh no longer fetches {path}"
    );
    assert!(
        table("MANIFEST").contains(&"models/bge-small-en-v1.5/1_Pooling/config.json"),
        "the archive manifest no longer expects {path}"
    );
}
