//! Does a release still carry the permission that lets it ship the weights?
//!
//! The encoder is compiled into the binary (DESIGN.md §47), so a release
//! redistributes `BAAI/bge-small-en-v1.5`. MIT allows that and names a
//! condition: the copyright notice and the permission notice travel with the
//! copy. §53 is the check that found neither was travelling.
//!
//! Like `weights.rs`, this looks at the source rather than at a runtime,
//! and for the same reason §47 gives: the interesting configuration is a
//! release archive on somebody else's machine, which no `#[test]` can
//! construct. What a test *can* hold is that the texts are still here, still
//! say what MIT requires them to say, and are still packed by the workflow
//! that builds the archive. All three have to hold for a release to be
//! allowed to exist, and the third is the one a refactor breaks.

const MIT: &str = include_str!("../../../third-party/licenses/bge-small-en-v1.5.MIT.txt");
const APACHE: &str =
    include_str!("../../../third-party/licenses/ms-marco-MiniLM-L6-v2.Apache-2.0.txt");
const RELEASE_YML: &str = include_str!("../../../.github/workflows/release.yml");
const OWN_MIT: &str = include_str!("../../../LICENSE-MIT");
const OWN_APACHE: &str = include_str!("../../../LICENSE-APACHE");
const WORKSPACE_TOML: &str = include_str!("../../../Cargo.toml");
const NOTICE: &str = include_str!("../../../scripts/release-notice.txt");

/// The provenance header is this project's prose; everything after the rule
/// is upstream's bytes. Only the second half is pinned, so the header can be
/// rewritten without the suite reading it as tampering.
const RULE: &str = "----------------------------------------------------------------------\n\n";

fn body<'a>(text: &'a str, name: &str) -> &'a str {
    let at = text.find(RULE).unwrap_or_else(|| {
        panic!("{name} has no provenance rule, so nothing marks where the licence starts")
    });
    &text[at + RULE.len()..]
}

#[test]
fn the_encoder_licence_carries_what_mit_asks_to_be_carried() {
    let body = body(MIT, "the MIT text");
    // The two things MIT's own condition names, in its own words.
    assert!(
        body.contains("Copyright (c) 2022 staoxiao"),
        "the copyright notice is the first half of MIT's condition and is not here"
    );
    assert!(
        body.contains(
            "The above copyright notice and this permission notice shall be included in all"
        ),
        "the permission notice is the second half and is not here"
    );
    // Byte-pinned against what was fetched from the commit the header names.
    // A reflowed or re-typed licence is not the licence that was granted.
    assert_eq!(
        body.len(),
        1065,
        "the MIT body is not the 1,065 bytes fetched from \
         FlagOpen/FlagEmbedding at c086741; re-pin it deliberately or put it back"
    );
}

#[test]
fn the_reranker_licence_is_the_real_apache_2_0() {
    let body = body(APACHE, "the Apache text");
    assert!(body.contains("Version 2.0, January 2004"));
    assert!(
        body.contains("4. Redistribution."),
        "section 4 is the clause that applies to shipping it at all"
    );
    assert!(
        body.contains("APPENDIX: How to apply the Apache License"),
        "a truncated Apache text is not the Apache text"
    );
    assert_eq!(
        body.len(),
        11_358,
        "the Apache body is not the 11,358 bytes of the canonical text"
    );
}

/// The assertion that catches the regression this is actually for.
///
/// The texts being in the repository does nothing for a user who downloads a
/// `tar.gz`. §50.4 inspected an artifact by hand and found the pooling config
/// in it; that was a person looking once. This is the part a machine holds:
/// if the pack step stops copying the directory, the suite fails here rather
/// than a release shipping without the permission that allows it.
#[test]
fn the_release_archive_packs_the_licences() {
    assert!(
        RELEASE_YML.contains("third-party/licenses"),
        "release.yml does not mention third-party/licenses, so the archive it \
         builds redistributes the weights with no licence in it"
    );
    // Named individually too, because a `cp -r` that silently matched nothing
    // is the failure §50.6's ref-name defect already demonstrated once: the
    // archive was built, the glob matched nothing, and the upload failed
    // somewhere else entirely.
    for file in [
        "bge-small-en-v1.5.MIT.txt",
        "ms-marco-MiniLM-L6-v2.Apache-2.0.txt",
    ] {
        assert!(
            RELEASE_YML.contains(file) || RELEASE_YML.contains("third-party/licenses/."),
            "{file} is not named by the pack step and no whole-directory copy is either"
        );
    }
    // And this project's own, which are two files at the root rather than a
    // directory, so nothing covers them by accident.
    assert!(
        RELEASE_YML.contains("LICENSE-MIT") && RELEASE_YML.contains("LICENSE-APACHE"),
        "the pack step does not copy this project's own licences, so the archive \
         would ship a binary under a dual licence it names and does not include"
    );
}

/// §53.5: `Cargo.toml` declared `MIT OR Apache-2.0` from the first commit and
/// the repository held the text of neither for four days and 53 sections.
///
/// The declaration and the files are two places saying one thing, and this is
/// the assertion that they agree — a manifest that claims a licence the tree
/// cannot produce is the same defect as a model whose notice was never
/// carried, which is why it lives in this file and not in a new one.
#[test]
fn the_project_ships_the_licences_it_declares() {
    assert!(
        WORKSPACE_TOML.contains(r#"license = "MIT OR Apache-2.0""#),
        "the workspace manifest no longer declares the dual licence these files are"
    );
    assert!(
        OWN_MIT.contains("Copyright (c) 2026 Boyd Johnson"),
        "LICENSE-MIT has no copyright line, which is the half of MIT that is not \
         boilerplate and the only half a holder has to decide"
    );
    assert!(OWN_MIT.starts_with("MIT License"));
    assert!(OWN_APACHE.contains("Version 2.0, January 2004"));
    assert!(
        OWN_APACHE.contains("APPENDIX: How to apply the Apache License"),
        "a truncated Apache text is not the Apache text, here as much as upstream"
    );
}

/// The two MIT texts in this repository differ in exactly one line.
///
/// `LICENSE-MIT` was derived from the upstream copy in
/// `third-party/licenses/` rather than retyped, so the permission wording
/// cannot drift between the licence this project grants and the one it
/// passes on. If somebody edits either body, this is where it surfaces.
#[test]
fn the_two_mit_texts_differ_only_in_who_holds_the_copyright() {
    let upstream = body(MIT, "the MIT text");
    let differing: Vec<_> = upstream
        .lines()
        .zip(OWN_MIT.lines())
        .filter(|(a, b)| a != b)
        .collect();
    assert_eq!(
        differing.len(),
        1,
        "expected one differing line, the copyright; got {differing:?}"
    );
    let (theirs, ours) = differing[0];
    assert!(theirs.starts_with("Copyright (c)") && ours.starts_with("Copyright (c)"));
    assert_eq!(
        upstream.lines().count(),
        OWN_MIT.lines().count(),
        "one of the two MIT texts has gained or lost a line"
    );
}

/// The NOTICE and the licence texts are two places saying one thing, which is
/// the shape §46.7 complains the project keeps choosing for prose. Kept here
/// because the NOTICE is what a reader opens first — but pinned, so the two
/// cannot come to disagree about which revision was shipped.
#[test]
fn the_notice_names_the_same_revisions_the_licences_do() {
    for revision in [
        "5c38ec7c405ec4b44b94cc5a9bb96e735b38267a",
        "233902d25c440f23af6f7d6e94d2946bac0bee0a",
    ] {
        assert!(
            NOTICE.contains(revision),
            "the NOTICE does not name revision {revision}"
        );
    }
    assert!(
        MIT.contains("5c38ec7c405ec4b44b94cc5a9bb96e735b38267a"),
        "the MIT text does not say which revision of the model it covers"
    );
    assert!(
        APACHE.contains("233902d25c440f23af6f7d6e94d2946bac0bee0a"),
        "the Apache text does not say which revision of the model it covers"
    );
    // And the manifest that fetches them is the third place; a pin that moved
    // in one file and not the others is the defect, not the inconsistency.
    let manifest = include_str!("../../../scripts/fetch-models.sh");
    assert!(manifest.contains("5c38ec7c405ec4b44b94cc5a9bb96e735b38267a"));
    assert!(manifest.contains("233902d25c440f23af6f7d6e94d2946bac0bee0a"));
}
