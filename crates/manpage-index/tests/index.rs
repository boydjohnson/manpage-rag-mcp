//! End-to-end tests over a real manual tree on disk.
//!
//! These build an actual index from actual files, so discovery, parsing,
//! SQLite, tantivy and fusion are all exercised together — the places this
//! breaks are the seams between them, not inside any one of them.

use std::path::{Path, PathBuf};
use std::str::FromStr;

use manpage_index::ManIndex;
use manpage_index::query::{
    FlagRequest, ReindexRequest, SearchRequest, SectionFilter, SectionRequest,
};

const TAR: &str = r#".Dd April 23, 2024
.Dt TAR 1
.Os
.Sh NAME
.Nm tar
.Nd manipulate tape archives
.Sh SYNOPSIS
.Nm
.Op Fl cx
.Ar file
.Sh DESCRIPTION
The
.Nm
utility creates and manipulates streaming archive files.
.Sh OPTIONS
.Bl -tag -width indent
.It Fl Fl strip-components Ar count
Remove the specified number of leading path elements when extracting.
.It Fl a , Fl Fl auto-compress
Use the archive suffix to decide the compression format.
.It Fl C Ar directory
Change to the given directory before processing.
.It Fl x
Extract files from an archive.
.It Fl z
Compress the resulting archive with gzip.
.It Fl f Ar archive
Read or write the named archive file.
.El
.Sh EXIT STATUS
.Ex -std
.Sh SEE ALSO
.Xr cpio 1 ,
.Xr gzip 1 ,
.Xr nowhere 9
"#;

const RSYNC: &str = r#".TH RSYNC 1 "2024-01-01" "rsync 3.2"
.SH NAME
rsync \- a fast, versatile remote file-copying tool
.SH DESCRIPTION
Rsync copies files either to or from a remote host. It can limit bandwidth
and throttle transfers so a sync does not saturate a link.
.SH OPTIONS
.TP
.B \-\-bwlimit = \fIRATE\fR
Limit socket I/O bandwidth to the given rate.
.TP
.B \-z, \-\-compress
Compress file data during the transfer.
.SH SEE ALSO
.BR gzip (1)
"#;

const GZIP: &str = r#".Dd January 1, 2024
.Dt GZIP 1
.Os
.Sh NAME
.Nm gzip
.Nd compression utility
.Sh DESCRIPTION
The
.Nm
utility compresses files.
"#;

/// Mentions `--strip-components` without documenting it, the way
/// npm-install(1) does on the real host. A flag query must rank the page that
/// *defines* a flag above the one that name-drops it, which BM25 alone gets
/// backwards: this page's flag field holds one token, tar(1)'s holds seven.
const NPM: &str = r#".TH NPM-INSTALL 1 "2024-01-01" "npm"
.SH NAME
npm-install \- install a package
.SH DESCRIPTION
npm strips one directory layer when installing a package, an equivalent of
running tar x \-\-strip-components=1 on the tarball.
"#;

/// Shares only function words and one common noun with a query about
/// bandwidth. It exists to stay *out* of those results.
const FTP: &str = r#".TH FTP 1 "2024-01-01" "ftp"
.SH NAME
ftp \- file transfer program
.SH DESCRIPTION
The user may transfer files during an interactive session.
"#;

const DBI: &str = r#".TH DBI 3pm "2026-10-04" "perl v5.34.0" "Perl Documentation"
.SH "NAME"
DBI \- Database independent interface for Perl
.SH "DESCRIPTION"
DBI is a database access module for Perl.
"#;

/// A page in BSD style: options documented inside a long `DESCRIPTION`
/// rather than in an `OPTIONS` section of their own, which is what the real
/// `grep(1)` does. The padding is there to make the chunk long enough for
/// field-length normalization to bury what is in it — the defect §3.7.8
/// records, where an 8,906-byte `DESCRIPTION` hid `--ignore-case` so
/// thoroughly that `git-check-ignore(1)` answered a question about
/// case-insensitive search.
const SEARCHER: &str = r#".Dd January 1, 2026
.Dt SEARCHER 1
.Os
.Sh NAME
.Nm searcher
.Nd look for lines in files
.Sh DESCRIPTION
The
.Nm
utility walks the named files looking for lines that match.
It is a long section with a great deal of prose about file arguments,
standard input, exit conventions, locale handling, regular expression
dialects, binary file detection, recursion into directories, symbolic
link treatment, and the many historical spellings of its own name, none
of which answers any particular question but all of which lengthens the
field it lives in.
.Bl -tag -width indent
.It Fl i , Fl Fl ignore-case
Perform case insensitive matching.
.It Fl v
Select lines not matching the pattern.
.El
.Sh SEE ALSO
.Xr tar 1
"#;

/// A page that mentions the question's words in passing, in a section short
/// enough for BM25's length normalization to reward. This is the shape of
/// `git-check-ignore(1)` answering "ignore case while searching": it is not
/// the answer, it is merely brief.
const MENTIONER: &str = r#".Dd January 1, 2026
.Dt MENTIONER 1
.Os
.Sh NAME
.Nm mentioner
.Nd name things
.Sh DESCRIPTION
Case insensitive matching applies to the names.
"#;

/// A manual tree plus an index over it.
struct Fixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
    index: ManIndex,
}

impl Fixture {
    fn new() -> anyhow::Result<Self> {
        Self::with_pages(&[
            ("man1", "tar.1", TAR),
            ("man1", "rsync.1", RSYNC),
            ("man1", "gzip.1", GZIP),
            ("man1", "npm-install.1", NPM),
            ("man1", "ftp.1", FTP),
            ("man3", "DBI.3pm", DBI),
        ])
    }

    /// An index over exactly the given pages, for a test that needs a corpus
    /// of its own rather than the six every other test counts.
    fn with_pages(pages: &[(&str, &str, &str)]) -> anyhow::Result<Self> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("man");
        for (section, name, source) in pages {
            let dir = root.join(section);
            std::fs::create_dir_all(&dir)?;
            std::fs::write(dir.join(name), source)?;
        }
        let index = ManIndex::open(temp.path().join("index"))?;
        let mut fixture = Self {
            _temp: temp,
            root,
            index,
        };
        fixture.reindex(false)?;
        Ok(fixture)
    }

    fn reindex(&mut self, force: bool) -> anyhow::Result<manpage_index::query::ReindexReport> {
        self.reindex_with(ReindexRequest::new().forced(force))
    }

    /// A pass over this fixture's root with whatever else the request asks
    /// for — a scope, most usefully.
    fn reindex_with(
        &mut self,
        request: ReindexRequest,
    ) -> anyhow::Result<manpage_index::query::ReindexReport> {
        let request = ReindexRequest {
            roots: vec![self.root.clone()],
            ..request
        };
        Ok(self.index.reindex(
            &request,
            &mut |_| {},
            &manpage_index::cancel::Cancel::none(),
        )?)
    }

    fn page_path(&self, section: &str, file: &str) -> PathBuf {
        self.root.join(section).join(file)
    }

    fn search(&self, request: SearchRequest) -> Vec<String> {
        self.index
            .search(&request)
            .expect("search succeeds")
            .into_iter()
            .map(|hit| format!("{}({})/{}", hit.page_name, hit.section, hit.heading))
            .collect()
    }

    fn chunk_ids(&self, request: SearchRequest) -> Vec<String> {
        self.index
            .search(&request)
            .expect("search succeeds")
            .into_iter()
            .map(|hit| hit.chunk_id)
            .collect()
    }

    fn index_dir(&self) -> PathBuf {
        self._temp.path().join("index")
    }

    /// The hits themselves, for a test about something other than order.
    fn hits(&self, request: SearchRequest) -> Vec<manpage_index::query::SearchHit> {
        self.index.search(&request).expect("search succeeds")
    }
}

#[test]
fn a_flag_query_reports_which_flag_the_chunk_matched_on() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let hits = fixture.hits(SearchRequest::new("--strip-components"));
    let hit = hits.first().expect("a hit");
    assert_eq!(
        (hit.page_name.as_str(), hit.heading.as_str()),
        ("tar", "OPTIONS")
    );
    // The chunk documents six flags and the hit now says which of them
    // answered, which is the whole of §52: the retriever knew, and the
    // boundary used to drop it.
    let matched = hit.matched_entry.as_ref().expect("an attributed entry");
    assert!(
        matched
            .flags
            .iter()
            .any(|flag| flag == "--strip-components"),
        "{:?}",
        matched.flags
    );
    assert!(
        matched.term.contains("strip-components"),
        "{:?}",
        matched.term
    );
    Ok(())
}

#[test]
fn an_attributed_entry_carries_every_spelling_it_documents() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let hits = fixture.hits(SearchRequest::new("--auto-compress"));
    let matched = hits
        .first()
        .expect("a hit")
        .matched_entry
        .as_ref()
        .expect("an attributed entry");
    // `.It Fl a , Fl Fl auto-compress` is one entry documenting two
    // spellings, and a caller asking about either should be handed both --
    // which is what makes this worth passing to `lookup_flag`. Sorted, as
    // `FlagMatch::flags` is, so the two tools agree about the order they
    // list one entry's spellings in.
    assert_eq!(matched.flags, vec!["--auto-compress", "-a"]);
    Ok(())
}

#[test]
fn a_prose_hit_is_attributed_to_no_flag() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    // tar(1)'s DESCRIPTION has no flag entries at all, so a hit on it has
    // no entry to name. Naming the nearest one would be a guess.
    let hits = fixture.hits(SearchRequest::new("streaming archive files"));
    let hit = hits
        .iter()
        .find(|hit| hit.page_name == "tar" && hit.heading == "DESCRIPTION")
        .expect("the DESCRIPTION chunk");
    assert_eq!(hit.matched_entry, None);
    Ok(())
}

#[test]
fn a_page_named_in_a_query_is_not_attributed_to_one_of_its_flags() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    // The chunk document is the one that carries the page name, so a query
    // that is only a page name wins on the chunk and not on any entry of
    // it. Attribution follows the document that actually won.
    let hits = fixture.hits(SearchRequest::new("gzip"));
    let hit = hits
        .iter()
        .find(|hit| hit.page_name == "gzip" && hit.heading == "NAME")
        .expect("gzip's NAME chunk");
    assert_eq!(hit.matched_entry, None);
    Ok(())
}

/// A semantic retriever that is confidently wrong about everything.
///
/// A real embedder's failures are not weak, they are *confident*: asked to
/// represent `--strip-components` as a sentence, bge-small returns a vector
/// whose nearest neighbours on this host are glTexImage2D(3G) and its
/// siblings, because texture images have *components*. RRF cannot tell a
/// confident irrelevance from a confident answer — both lists' rank 1 score
/// `1/(60+1)` — so the tie fell to whichever chunk id sorted first.
///
/// Testing that with real vectors needs the whole corpus, since the fixture
/// has no OpenGL in it to be wrong about. Testing it with a retriever that is
/// wrong on purpose needs six pages, and gates the behaviour at any scale.
struct Hostile {
    junk: Vec<String>,
    asked: std::sync::Mutex<Vec<String>>,
    /// The sections and headings it was asked to confine to, per query.
    ///
    /// Recorded and then ignored, which is the second hostile thing about
    /// it: a retriever that cannot confine itself must not be able to break
    /// the caller's filter, and the only way to test that is to have one
    /// that doesn't.
    confined: std::sync::Mutex<Vec<(Vec<String>, Vec<String>)>>,
}

impl Hostile {
    fn new(junk: Vec<String>) -> Self {
        assert!(!junk.is_empty(), "a hostile retriever needs junk to serve");
        Self {
            junk,
            asked: std::sync::Mutex::new(Vec::new()),
            confined: std::sync::Mutex::new(Vec::new()),
        }
    }

    fn queries(&self) -> Vec<String> {
        self.asked.lock().expect("not poisoned").clone()
    }

    /// What it was told to confine to, per query.
    fn confinements(&self) -> Vec<(Vec<String>, Vec<String>)> {
        self.confined.lock().expect("not poisoned").clone()
    }
}

/// The index owns its retriever, so the test keeps a handle through this.
struct Shared(std::sync::Arc<Hostile>);

impl manpage_index::semantic::SemanticIndex for Shared {
    fn search(
        &self,
        query: &str,
        limit: usize,
        confine: &manpage_index::semantic::Confinement<'_>,
    ) -> manpage_index::Result<Vec<manpage_index::semantic::SemanticHit>> {
        self.0
            .asked
            .lock()
            .expect("not poisoned")
            .push(query.to_string());
        self.0
            .confined
            .lock()
            .expect("not poisoned")
            .push((confine.sections.to_vec(), confine.headings.to_vec()));
        // Confident about all of it, which is the hostile part: a retriever
        // that knew it was guessing would be easy to discount.
        Ok(self
            .0
            .junk
            .iter()
            .take(limit)
            .map(|chunk_id| manpage_index::semantic::SemanticHit {
                chunk_id: chunk_id.clone(),
                // Junk with no entry behind it, which is also what a
                // window over prose looks like.
                entry_id: None,
                score: 1.0,
            })
            .collect())
    }

    fn model_id(&self) -> Option<String> {
        Some("hostile".to_string())
    }

    fn is_ready(&self) -> bool {
        true
    }
}

#[test]
fn a_flag_query_is_never_handed_to_the_embedder() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    // Chunks of a page that answers nothing anyone would ask tar about.
    let junk = fixture.chunk_ids(SearchRequest::new("DBI").with_limit(4));
    assert!(!junk.is_empty(), "the fixture should have DBI chunks");

    let hostile = std::sync::Arc::new(Hostile::new(junk));
    let index = ManIndex::open(fixture.index_dir())?
        .with_semantic(Box::new(Shared(std::sync::Arc::clone(&hostile))));

    let hits: Vec<String> = index
        .search(&SearchRequest::new("--strip-components"))?
        .into_iter()
        .map(|hit| format!("{}({})/{}", hit.page_name, hit.section, hit.heading))
        .collect();
    assert_eq!(hits[0], "tar(1)/OPTIONS", "{hits:?}");
    assert!(
        !hits.iter().any(|hit| hit.starts_with("DBI")),
        "junk reached a flag query's results: {hits:?}"
    );
    assert!(
        hostile.queries().is_empty(),
        "a query with no prose in it should never be embedded: {:?}",
        hostile.queries()
    );

    // The gate is about flag tokens, not about switching semantics off: a
    // query with prose in it still consults the retriever.
    index.search(&SearchRequest::new("extract an archive"))?;
    assert_eq!(hostile.queries(), vec!["extract an archive".to_string()]);

    // And a query that mixes the two is prose enough to be worth embedding.
    index.search(&SearchRequest::new("what does --strip-components do"))?;
    assert_eq!(hostile.queries().len(), 2, "{:?}", hostile.queries());
    Ok(())
}

#[test]
fn first_reindex_indexes_everything_and_the_second_skips_it() -> anyhow::Result<()> {
    let mut fixture = Fixture::new()?;
    let stats = fixture.index.stats()?;
    assert_eq!(stats.pages, 6, "{stats:?}");
    // tar 6 + rsync 4 + gzip 2 + npm 2 + ftp 2 + DBI 2 headings.
    assert_eq!(stats.chunks, 18, "{stats:?}");
    // tar --strip-components, -a/--auto-compress, -C, -x, -z, -f;
    // rsync --bwlimit, -z/--compress.
    assert_eq!(stats.flag_entries, 8, "{stats:?}");
    // tar -> cpio(1), gzip(1), nowhere(9); rsync -> gzip(1).
    assert_eq!(stats.see_also_edges, 4, "{stats:?}");
    assert_eq!(
        stats.per_section,
        [("1".to_string(), 5), ("3pm".to_string(), 1)]
    );
    assert!(stats.updated_at.is_some());

    // Nothing changed on disk, so nothing should be reparsed.
    let again = fixture.reindex(false)?;
    assert_eq!(again.skipped, 6, "{again:?}");
    assert_eq!(again.indexed, 0, "{again:?}");
    assert_eq!(again.updated, 0, "{again:?}");
    assert_eq!(again.removed, 0, "{again:?}");

    // `force` reparses regardless. This says nothing about duplication,
    // which it used to claim: this fixture has no semantic half, so there is
    // nothing here for a vector to be duplicated in, and the two numbers
    // below are the report and the page count. DESIGN.md §35.4 — the claim
    // held for six months over assertions that could not have caught it.
    // `manpage-embed/tests/store.rs` makes it against a real store.
    let forced = fixture.reindex(true)?;
    assert_eq!(forced.updated, 6, "{forced:?}");
    assert_eq!(fixture.index.stats()?.pages, 6);
    Ok(())
}

#[test]
fn prose_search_finds_the_right_chunk() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let hits = fixture.search(SearchRequest::new("throttle bandwidth"));
    assert!(
        hits.iter().any(|hit| hit.starts_with("rsync(1)")),
        "{hits:?}"
    );
    Ok(())
}

#[test]
fn a_flag_query_is_matched_exactly_not_as_prose() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    // A leading dash means negation in tantivy's grammar; if the query
    // reached the parser intact this would return the wrong pages or none.
    let hits = fixture.search(SearchRequest::new("--strip-components"));
    assert!(!hits.is_empty(), "a flag query returned nothing");
    assert_eq!(hits[0], "tar(1)/OPTIONS", "{hits:?}");
    Ok(())
}

#[test]
fn defining_a_flag_outranks_mentioning_it() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    // Both pages carry `--strip-components`. tar(1) documents it; npm-install
    // name-drops it while explaining what it does to a tarball. BM25 divides
    // by field length, so it preferred the name-drop: tar's flag field holds
    // seven tokens and npm's holds one. A constant score settles it on whether
    // the chunk defines the flag, not on how many others it documents.
    let hits = fixture.search(SearchRequest::new("--strip-components"));
    assert_eq!(hits[0], "tar(1)/OPTIONS", "{hits:?}");
    assert!(
        hits.iter().any(|hit| hit.starts_with("npm-install(1)")),
        "the mention should still be found, just not first: {hits:?}"
    );
    Ok(())
}

#[test]
fn function_words_cannot_carry_a_query() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    // Of these four words only three say anything, and ftp(1) has exactly one
    // of the three. If "during" counted, ftp would clear the two-word bar on
    // "during" plus "transfer" and crowd out the page that actually throttles
    // bandwidth.
    let hits = fixture.search(SearchRequest::new("throttle bandwidth during transfer"));
    assert!(
        hits.iter().any(|hit| hit.starts_with("rsync(1)")),
        "{hits:?}"
    );
    assert!(
        !hits.iter().any(|hit| hit.starts_with("ftp(1)")),
        "a function word pulled in an unrelated page: {hits:?}"
    );
    Ok(())
}

#[test]
fn a_query_the_corpus_does_not_share_still_answers() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    // Nothing here is about Zoroastrianism, so requiring two of two words
    // finds nothing. Relaxing to one word finds the page about bandwidth,
    // which is the better of the two available answers to a bad query.
    let hits = fixture.search(SearchRequest::new("bandwidth zoroastrian"));
    assert!(
        hits.iter().any(|hit| hit.starts_with("rsync(1)")),
        "the relaxed pass found nothing: {hits:?}"
    );
    Ok(())
}

#[test]
fn an_aliased_page_is_one_page_answering_to_every_name() -> anyhow::Result<()> {
    let mut fixture = Fixture::new()?;
    // `slogin.1 -> ssh.1` is how the manual aliases a page, and both names
    // are expected to work. The page declares `.Dt SSH 1`, so it is ssh(1)
    // whichever name the directory walk reached first.
    let man1 = fixture.root.join("man1");
    std::fs::write(
        man1.join("ssh.1"),
        ".Dd April 1, 2024\n.Dt SSH 1\n.Os\n.Sh NAME\n.Nm ssh\n\
         .Nd OpenSSH remote login client\n.Sh DESCRIPTION\n\
         Connects and logs into the specified destination.\n",
    )?;
    std::os::unix::fs::symlink("ssh.1", man1.join("slogin.1"))?;
    let report = fixture.reindex(false)?;

    // One page and one extra name, not two pages.
    assert_eq!(report.indexed, 1, "{report:?}");
    assert_eq!(report.aliases, 1, "{report:?}");

    for asked in ["ssh", "slogin"] {
        let response = fixture
            .index
            .get_section(&SectionRequest::new(asked))?
            .unwrap_or_else(|| panic!("{asked} should resolve"));
        assert_eq!(
            response.page_name, "ssh",
            "{asked} should answer as the name the page declares"
        );
    }

    // The alias is searchable, not merely resolvable: an agent that reads
    // `slogin` in a script and searches for it must land on this page.
    let hits = fixture.search(SearchRequest::new("slogin"));
    assert!(
        hits.iter().any(|hit| hit.starts_with("ssh(1)")),
        "searching an alias should find its page: {hits:?}"
    );

    // And the page is counted once, not once per name.
    let stats = fixture.index.stats()?;
    assert_eq!(
        stats.pages, 7,
        "six fixture pages plus ssh(1), counted once: {stats:?}"
    );
    Ok(())
}

#[test]
fn a_shadowed_duplicate_is_indexed_once_and_reported() -> anyhow::Result<()> {
    let mut fixture = Fixture::new()?;
    // A second manual root supplying tar(1) is another toolchain's copy, not
    // another page. Its chunk ids are identical to the first's, so indexing it
    // would overwrite the winner's chunks with the loser's text under ids that
    // look stable.
    let other = fixture.root.parent().expect("parent").join("man-extra");
    std::fs::create_dir_all(other.join("man1"))?;
    std::fs::write(other.join("man1").join("tar.1"), TAR)?;

    let roots = vec![fixture.root.clone(), other.clone()];
    let report = fixture.index.reindex(
        &ReindexRequest::new().over(roots.clone()).forced(true),
        &mut |_| {},
        &manpage_index::cancel::Cancel::none(),
    )?;
    assert_eq!(report.shadowed, 1, "{report:?}");
    assert_eq!(fixture.index.stats()?.pages, 6, "{report:?}");

    // Precedence is manpath order, so putting the other root first hands it
    // the page — exactly what `man tar` would show.
    let report = fixture.index.reindex(
        &ReindexRequest::new()
            .over(vec![other, fixture.root.clone()])
            .forced(true),
        &mut |_| {},
        &manpage_index::cancel::Cancel::none(),
    )?;
    assert_eq!(report.shadowed, 1, "{report:?}");
    Ok(())
}

#[test]
fn a_bundled_flag_query_finds_the_page_documenting_its_letters() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    // No page documents `-xzf`; tar documents `-x`, `-z` and `-f` separately.
    let hits = fixture.search(SearchRequest::new("-xzf"));
    assert!(!hits.is_empty(), "bundled flags found nothing");
    assert_eq!(hits[0], "tar(1)/OPTIONS", "{hits:?}");
    Ok(())
}

#[test]
fn cluster_expansion_does_not_pollute_ordinary_flag_queries() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    // `--bwlimit` matches exactly, so the fallback must never run and rsync
    // must not be crowded out by pages that merely document some letters.
    let hits = fixture.search(SearchRequest::new("--bwlimit"));
    assert_eq!(hits, ["rsync(1)/OPTIONS"], "{hits:?}");
    Ok(())
}

#[test]
fn search_results_are_bounded_and_carry_a_snippet() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let hits = fixture
        .index
        .search(&SearchRequest::new("archive").with_limit(2))?;
    assert!(hits.len() <= 2, "limit ignored: {}", hits.len());
    for hit in &hits {
        assert!(!hit.snippet.is_empty(), "no snippet for {}", hit.chunk_uri);
        assert!(hit.chunk_uri.starts_with("man://"), "{}", hit.chunk_uri);
        assert!(hit.flags.len() <= 12);
    }
    Ok(())
}

#[test]
fn one_page_cannot_fill_the_whole_response() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    // "archive" appears in five of tar(1)'s six chunks. A caller asking for
    // six results wants six chances at an answer, not one page read aloud.
    let hits = fixture.search(SearchRequest::new("archive").with_limit(6));
    let tar = hits.iter().filter(|hit| hit.starts_with("tar(1)")).count();
    assert!(tar <= 2, "one page took {tar} of the slots: {hits:?}");
    assert!(tar >= 1, "the page that answers it was dropped: {hits:?}");
    Ok(())
}

#[test]
fn section_and_heading_filters_restrict_results() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;

    // A bare group matches qualified sections: 3 finds 3pm.
    let in_three =
        fixture.search(SearchRequest::new("database").in_sections([SectionFilter::Group(3)]));
    assert!(
        in_three.iter().all(|hit| hit.contains("(3pm)")),
        "{in_three:?}"
    );
    assert!(!in_three.is_empty(), "group filter excluded 3pm");

    // The same query confined to section 1 must find nothing.
    let in_one =
        fixture.search(SearchRequest::new("database").in_sections([SectionFilter::Group(1)]));
    assert!(in_one.is_empty(), "{in_one:?}");

    // Heading filters tolerate the caller's spelling.
    let headings = fixture.search(SearchRequest::new("archive").in_headings(["exit codes"]));
    assert!(
        headings.iter().all(|hit| hit.ends_with("/EXIT STATUS")),
        "{headings:?}"
    );
    Ok(())
}

#[test]
fn get_section_defaults_to_name_and_synopsis() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let response = fixture
        .index
        .get_section(&SectionRequest::new("tar"))?
        .expect("tar is indexed");

    let headings: Vec<&str> = response
        .sections
        .iter()
        .map(|section| section.heading.as_str())
        .collect();
    assert_eq!(headings, ["NAME", "SYNOPSIS"]);
    assert_eq!(
        response.summary.as_deref(),
        Some("manipulate tape archives")
    );
    assert!(
        response.available_headings.contains(&"OPTIONS".to_string()),
        "{:?}",
        response.available_headings
    );
    assert!(!response.see_also.is_empty());
    Ok(())
}

#[test]
fn get_section_caps_text_and_says_so() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let mut request = SectionRequest::new("tar");
    request.headings = vec!["options".to_string()];
    request.max_chars = Some(200);

    let response = fixture
        .index
        .get_section(&request)?
        .expect("tar is indexed");
    let options = &response.sections[0];
    assert_eq!(options.heading, "OPTIONS");
    assert!(options.truncated, "a 200 char cap should have bitten");
    assert!(options.omitted_chars > 0);
    assert!(options.body.chars().count() <= 200);
    Ok(())
}

#[test]
fn get_section_reports_the_same_name_in_other_sections() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let response = fixture
        .index
        .get_section(&SectionRequest::new("gzip"))?
        .unwrap();
    assert_eq!(response.section.as_str(), "1");
    assert!(response.other_sections.is_empty());

    assert!(
        fixture
            .index
            .get_section(&SectionRequest::new("nope"))?
            .is_none()
    );
    Ok(())
}

#[test]
fn lookup_flag_returns_the_definition() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let response = fixture
        .index
        .lookup_flag(&FlagRequest::new("tar", "--strip-components"))?;

    assert!(response.page_found);
    assert_eq!(response.exact.len(), 1, "{:?}", response.exact);
    let found = &response.exact[0];
    assert_eq!(found.heading, "OPTIONS");
    assert!(found.body.contains("leading path elements"), "{found:?}");
    assert!(response.near.is_empty());
    Ok(())
}

#[test]
fn lookup_flag_finds_both_spellings_of_one_entry() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    for spelling in ["-a", "--auto-compress"] {
        let response = fixture
            .index
            .lookup_flag(&FlagRequest::new("tar", spelling))?;
        assert_eq!(response.exact.len(), 1, "{spelling}: {:?}", response.exact);
        assert!(
            response.exact[0].body.contains("archive suffix"),
            "{spelling}"
        );
    }
    Ok(())
}

#[test]
fn lookup_flag_offers_near_matches_and_distinguishes_a_missing_page() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;

    // Close but not exact: the entry should still be offered.
    let near = fixture
        .index
        .lookup_flag(&FlagRequest::new("tar", "--strip"))?;
    assert!(near.page_found);
    assert!(near.exact.is_empty());
    assert!(
        near.near
            .iter()
            .any(|found| found.flags.contains(&"--strip-components".to_string())),
        "{:?}",
        near.near
    );

    // A page that exists but has no such flag is a different answer from a
    // page that does not exist.
    let absent = fixture
        .index
        .lookup_flag(&FlagRequest::new("tar", "--zzzz"))?;
    assert!(absent.page_found);
    assert!(absent.exact.is_empty());

    let missing = fixture.index.lookup_flag(&FlagRequest::new("nope", "-x"))?;
    assert!(!missing.page_found);
    Ok(())
}

#[test]
fn a_misspelled_flag_finds_the_one_it_meant() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;

    // One character too many, which containment alone cannot see: the
    // stored flag does not contain the query, the query contains it. This
    // is the commonest way to get a flag wrong, so an empty near list here
    // was the worst place to have one.
    for (page, typed, meant) in [
        ("rsync", "--bwlimits", "--bwlimit"),
        ("tar", "--stripcomponents", "--strip-components"),
        ("tar", "--auto-compres", "--auto-compress"),
        ("rsync", "--compres", "--compress"),
    ] {
        let found = fixture.index.lookup_flag(&FlagRequest::new(page, typed))?;
        assert!(found.page_found, "{page}({typed}) did not find its page");
        assert!(found.exact.is_empty(), "{typed} matched exactly: {found:?}");
        // First, not merely present. An unfloored containment put every
        // single-letter flag on the page ahead of the answer — `bwlimits`
        // contains `b`, so rsync's `-b` was a hit — and eight of those fill
        // the list before the one the caller meant.
        assert!(
            found
                .near
                .first()
                .is_some_and(|hit| hit.flags.iter().any(|flag| flag == meant)),
            "{typed} did not offer {meant} first: {:?}",
            found.near.iter().map(|hit| &hit.flags).collect::<Vec<_>>()
        );
    }

    // And a short flag has to be nearly right, or the near list is every
    // single-letter flag the page documents — or, for a group of them,
    // every letter in the group.
    for typed in ["-q", "-lah"] {
        let short = fixture.index.lookup_flag(&FlagRequest::new("tar", typed))?;
        assert!(short.page_found);
        assert!(
            short.near.is_empty(),
            "{typed} reached the whole page: {:?}",
            short.near.iter().map(|hit| &hit.flags).collect::<Vec<_>>()
        );
    }

    // Nothing resembling it at all is still nothing.
    let nonsense = fixture
        .index
        .lookup_flag(&FlagRequest::new("tar", "--qqqqqqqqqqqq"))?;
    assert!(nonsense.page_found);
    assert!(
        nonsense.near.is_empty(),
        "{:?}",
        nonsense
            .near
            .iter()
            .map(|hit| &hit.flags)
            .collect::<Vec<_>>()
    );
    Ok(())
}

#[test]
fn lookup_flag_works_on_man7_pages_too() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let response = fixture
        .index
        .lookup_flag(&FlagRequest::new("rsync", "--bwlimit"))?;
    assert_eq!(response.exact.len(), 1, "{:?}", response.exact);
    assert!(response.exact[0].body.contains("bandwidth"));
    Ok(())
}

#[test]
fn see_also_resolves_targets_against_the_index() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let refs = fixture
        .index
        .see_also("tar", None, None)?
        .expect("tar is indexed");

    let gzip = refs
        .iter()
        .find(|reference| reference.target_name == "gzip")
        .expect("tar references gzip");
    assert!(gzip.exists_locally, "gzip is in this tree");
    assert_eq!(
        gzip.one_line_summary.as_deref(),
        Some("compression utility")
    );

    let missing = refs
        .iter()
        .find(|reference| reference.target_name == "nowhere")
        .expect("tar references nowhere(9)");
    assert!(!missing.exists_locally);
    assert!(missing.one_line_summary.is_none());

    assert!(fixture.index.see_also("nope", None, None)?.is_none());
    Ok(())
}

#[test]
fn editing_a_page_replaces_its_old_chunks() -> anyhow::Result<()> {
    let mut fixture = Fixture::new()?;
    assert!(!fixture.search(SearchRequest::new("tape")).is_empty());

    // Rewrite gzip(1) with different prose. Size changes, so the fingerprint
    // check cannot mistake it for unchanged even within the same second.
    let replaced = GZIP.replace(
        "The\n.Nm\nutility compresses files.",
        "A completely different description mentioning quasars and nothing else at all.",
    );
    std::fs::write(fixture.page_path("man1", "gzip.1"), &replaced)?;

    let report = fixture.reindex(false)?;
    assert_eq!(report.updated, 1, "{report:?}");
    assert_eq!(report.skipped, 5, "{report:?}");

    assert!(
        !fixture.search(SearchRequest::new("quasars")).is_empty(),
        "new text is not searchable"
    );
    assert!(
        fixture.search(SearchRequest::new("compresses")).is_empty(),
        "stale chunk survived the update"
    );
    assert_eq!(fixture.index.stats()?.pages, 6, "page was duplicated");
    Ok(())
}

#[test]
fn deleting_a_page_removes_it_from_the_index() -> anyhow::Result<()> {
    let mut fixture = Fixture::new()?;
    std::fs::remove_file(fixture.page_path("man1", "gzip.1"))?;

    let report = fixture.reindex(false)?;
    assert_eq!(report.removed, 1, "{report:?}");
    assert_eq!(fixture.index.stats()?.pages, 5);
    assert!(
        fixture.search(SearchRequest::new("compression")).is_empty()
            || !fixture
                .search(SearchRequest::new("compression"))
                .iter()
                .any(|hit| hit.starts_with("gzip")),
        "deleted page still searchable"
    );
    // The cross reference to it survives, now marked as not present.
    let refs = fixture.index.see_also("tar", None, None)?.unwrap();
    let gzip = refs
        .iter()
        .find(|reference| reference.target_name == "gzip")
        .unwrap();
    assert!(!gzip.exists_locally);
    Ok(())
}

#[test]
fn an_index_survives_being_reopened() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let dir = fixture.index.directory().to_path_buf();
    let before = fixture.search(SearchRequest::new("--strip-components"));
    drop(fixture.index);

    let reopened = ManIndex::open(&dir)?;
    let after: Vec<String> = reopened
        .search(&SearchRequest::new("--strip-components"))?
        .into_iter()
        .map(|hit| format!("{}({})/{}", hit.page_name, hit.section, hit.heading))
        .collect();
    assert_eq!(before, after);
    assert_eq!(reopened.stats()?.pages, 6);
    Ok(())
}

#[test]
fn an_empty_query_is_an_error_not_a_panic() {
    let fixture = Fixture::new().expect("fixture builds");
    assert!(fixture.index.search(&SearchRequest::new("")).is_err());
    assert!(fixture.index.search(&SearchRequest::new("   ")).is_err());
}

#[test]
fn indexing_an_empty_tree_is_not_an_error() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let empty = temp.path().join("empty-man");
    std::fs::create_dir_all(&empty)?;
    let mut index = ManIndex::open(temp.path().join("index"))?;

    let report = index.reindex(
        &ReindexRequest::new().over(vec![empty]),
        &mut |_| {},
        &manpage_index::cancel::Cancel::none(),
    )?;
    assert_eq!(report.indexed, 0);
    assert_eq!(index.stats()?.pages, 0);
    Ok(())
}

#[test]
fn progress_is_reported_during_a_build() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("man");
    std::fs::create_dir_all(root.join("man1"))?;
    std::fs::write(root.join("man1").join("tar.1"), TAR)?;
    let mut index = ManIndex::open(temp.path().join("index"))?;

    let mut calls: Vec<manpage_index::progress::Tick> = Vec::new();
    index.reindex(
        &ReindexRequest::new().over(vec![root]),
        &mut |tick| calls.push(*tick),
        &manpage_index::cancel::Cancel::none(),
    )?;

    use manpage_index::progress::Phase;
    let parse: Vec<_> = calls
        .iter()
        .filter(|tick| tick.phase == Phase::Parse)
        .collect();
    let last = parse.last().expect("the parse phase reported");
    assert_eq!(
        Some(last.done),
        last.total,
        "the parse phase did not finish at its total"
    );

    // The tree build is announced starting and finished. It is the longest
    // step of a first index and before this it had no tick of its own at
    // all, so a caller could not tell it apart from a hung process.
    let build: Vec<_> = calls
        .iter()
        .filter(|tick| tick.phase == Phase::Build)
        .collect();
    assert_eq!(
        build.len(),
        2,
        "expected the build to be announced and completed, got {build:?}"
    );
    assert_eq!(build[0].done, 0);
    assert_eq!(build[1].done, 1);
    Ok(())
}

/// The report target is honoured, not merely accepted.
///
/// Tested here rather than through the server because the server throttles
/// to one notification every 500ms, which collapses a fast phase to a
/// couple of ticks whatever the target is. The stride is what this checks,
/// and this is the layer that has one.
#[test]
fn asking_for_fewer_reports_gets_fewer() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("man");
    std::fs::create_dir_all(root.join("man1"))?;
    for n in 0..40 {
        std::fs::write(
            root.join("man1").join(format!("page{n}.1")),
            format!(
                ".Dd January 1, 2026\n.Dt page{n} 1\n.Os\n.Sh NAME\n\
                 .Nm page{n}\n.Nd page number {n} of the fixture\n"
            ),
        )?;
    }

    let count = |reports: usize| -> anyhow::Result<usize> {
        let dir = tempfile::tempdir()?;
        let mut index = ManIndex::open(dir.path().join("index"))?;
        let mut ticks = 0usize;
        index.reindex(
            &ReindexRequest::new()
                .over(vec![root.clone()])
                .reporting(reports),
            &mut |tick| {
                if tick.phase == manpage_index::progress::Phase::Parse {
                    ticks += 1;
                }
            },
            &manpage_index::cancel::Cancel::none(),
        )?;
        Ok(ticks)
    };

    let few = count(2)?;
    let many = count(40)?;
    assert!(
        few < many,
        "a lower target should report less often: {few} against {many}"
    );
    // 40 pages at a target of 40 is one report a page; at 2 it is the
    // first, the halfway mark and the last.
    assert!(
        many >= 20,
        "a target of 40 over 40 pages reported only {many} times"
    );
    assert!(few <= 4, "a target of 2 reported {few} times");
    Ok(())
}

/// A pass of 32 pages used to report nothing at all.
///
/// The stride was a fixed 100 files, so any pass shorter than that crossed
/// no multiple of it and the only tick a caller got was the unconditional
/// one after the loop. With the stride computed from the report target
/// instead, a short pass reports every page and a long one still reports
/// about as many times as it was asked to.
#[test]
fn a_pass_shorter_than_the_old_stride_reports_as_it_goes() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("man");
    std::fs::create_dir_all(root.join("man1"))?;
    // Distinct content per page: identical bytes are folded into one page
    // and would be one unit of work, not four.
    for (name, title) in [
        ("alpha", "alpha - the first"),
        ("beta", "beta - the second"),
        ("gamma", "gamma - the third"),
        ("delta", "delta - the fourth"),
    ] {
        std::fs::write(
            root.join("man1").join(format!("{name}.1")),
            format!(".Dd January 1, 2026\n.Dt {name} 1\n.Os\n.Sh NAME\n.Nm {name}\n.Nd {title}\n"),
        )?;
    }
    let mut index = ManIndex::open(temp.path().join("index"))?;

    let mut parse_ticks = 0usize;
    index.reindex(
        &ReindexRequest::new().over(vec![root]),
        &mut |tick| {
            if tick.phase == manpage_index::progress::Phase::Parse {
                parse_ticks += 1;
            }
        },
        &manpage_index::cancel::Cancel::none(),
    )?;

    assert!(
        parse_ticks >= 4,
        "four pages should report four times, got {parse_ticks}"
    );
    Ok(())
}

/// Guards the claim in the docs that prose lives in SQLite alone.
#[test]
fn body_text_is_not_stored_twice() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let needle = b"leading path elements";
    let tantivy_dir = fixture.index.directory().join("tantivy");

    let mut found_in = Vec::new();
    for entry in std::fs::read_dir(&tantivy_dir)? {
        let path = entry?.path();
        if path.is_file() && contains(&path, needle)? {
            found_in.push(path);
        }
    }
    assert!(
        found_in.is_empty(),
        "body prose was stored in the lexical index: {found_in:?}"
    );
    // The WAL is read first, and the order is load-bearing. A committed write
    // lands in the WAL and a checkpoint later moves it into the database file;
    // it never travels the other way. Reading the database first leaves a
    // window where a checkpoint between the two reads hides the bytes from
    // both — absent from the database when that was read, gone from the WAL by
    // the time this read it. Reading the WAL first cannot lose: either it is
    // still there, or it has already reached the file this checks next.
    assert!(
        wal_contains(fixture.index.directory(), needle)?
            || contains(&fixture.index.directory().join("meta.db"), needle)?,
        "body prose is missing from the metadata store"
    );
    Ok(())
}

fn contains(path: &Path, needle: &[u8]) -> anyhow::Result<bool> {
    let bytes = std::fs::read(path)?;
    Ok(bytes.windows(needle.len()).any(|window| window == needle))
}

fn wal_contains(dir: &Path, needle: &[u8]) -> anyhow::Result<bool> {
    // WAL mode may leave recent writes beside the database file.
    let wal = dir.join("meta.db-wal");
    if wal.exists() {
        return contains(&wal, needle);
    }
    Ok(false)
}

#[test]
fn a_buried_flag_entry_is_not_penalized_for_the_length_of_its_section() -> anyhow::Result<()> {
    // searcher(1) documents --ignore-case inside a long DESCRIPTION, in the
    // BSD style that real grep(1) uses. mentioner(1) says the same words once,
    // in passing, in a section four lines long.
    //
    // Indexing a chunk as one document, BM25's length normalization reads that
    // difference as relevance: the short page scored 3.1x the page that
    // actually documents the flag. One document per flag entry removes the
    // penalty -- the entry competes on its own length, not its section's --
    // and the two land level. The assertion is on the ratio rather than the
    // order because a two-page corpus has degenerate IDF, and because the
    // ratio is the defect: a factor of three is what buries a real answer in
    // a corpus of 24,000 pages.
    let fixture = Fixture::with_pages(&[
        ("man1", "searcher.1", SEARCHER),
        ("man1", "mentioner.1", MENTIONER),
    ])?;
    let scored = fixture
        .index
        .lexical_search(&SearchRequest::new("case insensitive matching").with_limit(10))?;
    assert_eq!(scored.len(), 2, "{scored:?}");
    assert!(
        scored[0].score / scored[1].score < 1.5,
        "the buried entry is still being charged for its section: {scored:?}"
    );
    Ok(())
}

#[test]
fn one_chunk_cannot_fill_the_results_through_its_own_flag_entries() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    // Every flag entry of a chunk is its own document now, and tar(1)'s
    // OPTIONS has several. A query matching more than one must still come
    // back as distinct chunks, or the per-page cap and the over-fetch window
    // are both working on a list that is secretly one chunk repeated.
    let ids = fixture.chunk_ids(SearchRequest::new("archive extract compress directory"));
    let mut unique = ids.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(ids.len(), unique.len(), "duplicate chunks: {ids:?}");
    assert!(!ids.is_empty());
    Ok(())
}

#[test]
fn a_case_naming_an_alias_is_scored_against_the_page_it_names() -> anyhow::Result<()> {
    let mut fixture = Fixture::new()?;
    // `slogin.1 -> ssh.1`: the page declares `.Dt SSH 1`, so a hit on it
    // reports ssh(1) and nothing ever reports slogin(1). A labelled case
    // written as `slogin(1)` is therefore asking about this page under a name
    // the index will never answer with, and comparing the two by string
    // equality scored a correct answer as a miss -- quietly, because the
    // case still counted as answerable, `has_page` resolving the alias that
    // the match did not.
    let man1 = fixture.root.join("man1");
    std::fs::write(
        man1.join("ssh.1"),
        ".Dd April 1, 2024\n.Dt SSH 1\n.Os\n.Sh NAME\n.Nm ssh\n\
         .Nd OpenSSH remote login client\n.Sh DESCRIPTION\n\
         Connects and logs into the specified destination.\n",
    )?;
    std::os::unix::fs::symlink("ssh.1", man1.join("slogin.1"))?;
    fixture.reindex(false)?;

    let cases = manpage_index::eval::parse("log into a remote machine = slogin(1)")
        .map_err(anyhow::Error::msg)?;
    let report = manpage_index::eval::score(&fixture.index, &cases, 6)?;
    assert_eq!(report.skipped, 0, "the page is here, under another name");
    assert_eq!(report.scored, 1, "{report:?}");
    assert_eq!(report.found, 1, "the page answers, so the case is found");

    // And a name no page answers to is still a miss, not an alias away from
    // one: the resolution has to be a lookup, not a loosening.
    let cases = manpage_index::eval::parse("log into a remote machine = telnet(1)")
        .map_err(anyhow::Error::msg)?;
    let report = manpage_index::eval::score(&fixture.index, &cases, 6)?;
    assert_eq!(report.skipped, 1, "no telnet(1) on this fixture");
    Ok(())
}

#[test]
fn a_new_stub_names_its_target_without_the_target_changing() -> anyhow::Result<()> {
    let mut fixture = Fixture::with_pages(&[("man1", "gzip.1", GZIP)])?;
    // Nothing has changed yet, so nothing is reindexed. This is the baseline
    // the rest of the test is measured against.
    let report = fixture.reindex(false)?;
    assert_eq!(report.skipped, 1, "{report:?}");

    // A `.so` stub is the manual's other kind of alias: not a symlink but a
    // one-line page that sources the real one, resolved from the manual root
    // the way man(1) resolves it.
    std::fs::write(
        fixture.root.join("man1").join("gunzip.1"),
        ".so man1/gzip.1\n",
    )?;
    let report = fixture.reindex(false)?;

    // The stub is not a page of its own, and gzip.1 is byte-for-byte what it
    // was — so a reindex that asked only about fingerprints would skip the
    // one page there is, index nothing, and lose the name altogether.
    //
    // It is `folded` rather than `updated` because the page's *text* did not
    // change, only the set of names claiming it: the claims are rewritten
    // and the chunks and vectors, which are hashes of that text, are left
    // where they are.
    assert_eq!((report.indexed, report.updated), (0, 0), "{report:?}");
    assert_eq!(report.folded, 1, "{report:?}");
    assert_eq!(report.aliases, 1, "{report:?}");

    let response = fixture
        .index
        .get_section(&SectionRequest::new("gunzip"))?
        .expect("the stub's name should resolve");
    assert_eq!(response.page_name, "gzip");

    // And the stub does not linger as an empty page beside it.
    assert_eq!(fixture.index.stats()?.pages, 1);
    Ok(())
}

#[test]
fn a_page_answering_to_many_names_is_still_found_by_each_one() -> anyhow::Result<()> {
    // ncurses ships 117 byte-identical `*_sp` pages and the RPC family 64,
    // so `resolve()` folds them into one page with 117 names (DESIGN.md
    // §3.4). Every alias goes into that page's `page_name` field, which is
    // `TEXT` and therefore length-normalized — the same granularity problem
    // §3.7.8 found for flag entries, arriving from the other direction. A
    // name diluted by 29 siblings must still retrieve its own page.
    const FAMILY: &str = r#".TH CURS_SP_FUNCS 3X "2025-02-01" "ncurses 6.6"
.SH NAME
curs_sp_funcs \- curses screen-pointer extension
.SH DESCRIPTION
These functions take an explicit screen pointer so a program driving two
terminals can say which one it means.
"#;
    // One real page to compete with, so the family is not the only answer.
    const OTHER: &str = r#".TH UNRELATED 3X "2025-02-01" "something else"
.SH NAME
unrelated \- a page about screens and pointers and terminals
.SH DESCRIPTION
This page shares vocabulary with the family above without being it.
"#;

    // 131 members, which is what ncurses actually ships: a smaller number
    // could pass where the real one dilutes too far.
    let mut pages: Vec<(String, String, &str)> = (0..131)
        .map(|at| ("man3".to_string(), format!("member{at}_sp.3x"), FAMILY))
        .collect();
    // The name the page declares is itself one of the family's files, which
    // is how ncurses ships it: `curs_sp_funcs.3x` sits beside the 131 others.
    // Without it `canonical` has no choice but to pick a member at random,
    // because a declared name nothing on disk publishes would resolve to
    // nothing.
    pages.push(("man3".to_string(), "curs_sp_funcs.3x".to_string(), FAMILY));
    pages.push(("man3".to_string(), "unrelated.3x".to_string(), OTHER));
    let borrowed: Vec<(&str, &str, &str)> = pages
        .iter()
        .map(|(s, n, src)| (s.as_str(), n.as_str(), *src))
        .collect();
    let fixture = Fixture::with_pages(&borrowed)?;

    // 132 files, one page, 132 names.
    let stats = fixture.index.stats()?;
    assert_eq!(stats.pages, 2, "the family should be one page: {stats:?}");

    for asked in ["member0_sp", "member17_sp", "member130_sp"] {
        let response = fixture
            .index
            .get_section(&SectionRequest::new(asked))?
            .unwrap_or_else(|| panic!("{asked} should resolve"));
        assert_eq!(response.page_name, "curs_sp_funcs");

        let hits = fixture.search(SearchRequest::new(asked));
        assert!(
            hits.iter().any(|hit| hit.starts_with("curs_sp_funcs(3x)")),
            "searching {asked} should find the page it names: {hits:?}"
        );
    }
    Ok(())
}

/// The same name, two pages, and which one answers depends on the
/// environment asking — DESIGN.md §10.5, end to end through discovery,
/// resolution, both retrievers and the store.
///
/// The second tree is one copied off another machine over ssh and dropped at
/// a path of its own, which is the case the mechanism was asked for: it is
/// not on this host's manpath, so nothing discovers it until an environment
/// names it.
#[test]
fn a_registered_environment_resolves_a_name_to_its_own_page() -> anyhow::Result<()> {
    const BSD_TAR: &str = r#".Dd April 23, 2024
.Dt TAR 1
.Os
.Sh NAME
.Nm tar
.Nd manipulate tape archives
.Sh DESCRIPTION
The BSD tar utility creates and manipulates streaming archive files.
.Sh OPTIONS
.Bl -tag -width indent
.It Fl Fl strip-components Ar count
Remove the specified number of leading path elements when extracting.
.El
"#;
    const GNU_TAR: &str = r#".TH TAR 1 "2024-01-01" "GNU tar 1.35"
.SH NAME
tar \- an archiving utility
.SH DESCRIPTION
GNU tar saves many files together into a single tape or disk archive.
.SH OPTIONS
.TP
.B \-\-wildcards
Use wildcards when matching member names against the archive.
"#;

    let mut fixture =
        Fixture::with_pages(&[("man1", "tar.1", BSD_TAR), ("man1", "rsync.1", RSYNC)])?;

    // The other machine's manual, at a path of this host's choosing.
    let elsewhere = fixture.root.parent().unwrap().join("host-b").join("man");
    std::fs::create_dir_all(elsewhere.join("man1"))?;
    std::fs::write(elsewhere.join("man1").join("tar.1"), GNU_TAR)?;

    // Before it is registered, the tree is simply not there: it is on no
    // manpath, and reindexing does not go looking.
    assert!(
        matches!(
            fixture
                .index
                .search(&SearchRequest::new("wildcards").in_environment("host-b")),
            Err(manpage_index::Error::NoSuchEnvironment { .. })
        ),
        "an unregistered environment is not an empty one"
    );

    fixture
        .index
        .register_environment("host-b", vec![elsewhere.clone()])?;
    let report = fixture.reindex(false)?;
    assert_eq!(
        report.indexed, 1,
        "the other machine's tar, and nothing else"
    );

    let names: Vec<String> = fixture
        .index
        .environments()?
        .into_iter()
        .map(|env| env.name)
        .collect();
    assert!(names.contains(&"host".to_string()), "{names:?}");
    assert!(names.contains(&"host-b".to_string()), "{names:?}");

    // One name, two pages. The summaries are the proof that the two
    // resolutions reached different files rather than the same one twice.
    let here = fixture
        .index
        .get_section(&SectionRequest::new("tar"))?
        .expect("tar is on this host");
    let there = fixture
        .index
        .get_section(&SectionRequest::new("tar").in_environment("host-b"))?
        .expect("tar is on the other host too");
    assert_eq!(here.summary.as_deref(), Some("manipulate tape archives"));
    assert_eq!(there.summary.as_deref(), Some("an archiving utility"));

    // A flag only one of them documents is found only there, which is the
    // filter working on the retrievers' own output rather than on names.
    assert!(
        fixture
            .index
            .lookup_flag(&FlagRequest::new("tar", "--wildcards").in_environment("host-b"))?
            .exact
            .len()
            == 1
    );
    assert!(
        fixture
            .index
            .lookup_flag(&FlagRequest::new("tar", "--wildcards"))?
            .exact
            .is_empty(),
        "this host's tar does not document it"
    );

    // And a page the registered environment has no root for is invisible
    // there, while staying in the index for the host that does have it.
    assert!(
        fixture
            .index
            .get_section(&SectionRequest::new("rsync").in_environment("host-b"))?
            .is_none()
    );
    assert!(
        fixture
            .index
            .get_section(&SectionRequest::new("rsync"))?
            .is_some()
    );
    assert_eq!(fixture.index.stats()?.pages, 3);

    // Searching reaches the same answer as the exact lookups. Both tars are
    // tar(1), so a hit's name cannot tell them apart — what can is a query
    // only one of the two pages answers, and a page only one of the two
    // environments has a root for.
    let there = fixture
        .search(SearchRequest::new("match member names with wildcards").in_environment("host-b"));
    assert!(
        there.iter().any(|hit| hit.starts_with("tar(1)")),
        "{there:?}"
    );

    let query = SearchRequest::new("copy files to or from a remote host over a link");
    let here = fixture.search(query.clone());
    assert!(
        here.iter().any(|hit| hit.starts_with("rsync(1)")),
        "{here:?}"
    );
    let there = fixture.search(query.in_environment("host-b"));
    assert!(
        !there.iter().any(|hit| hit.starts_with("rsync(1)")),
        "the other machine has no rsync page: {there:?}"
    );

    // Forgetting it takes its resolution with it and leaves the pages.
    assert!(fixture.index.forget_environment("host-b")?);
    assert_eq!(fixture.index.stats()?.pages, 3);
    assert!(matches!(
        fixture
            .index
            .get_section(&SectionRequest::new("tar").in_environment("host-b")),
        Err(manpage_index::Error::NoSuchEnvironment { .. })
    ));
    Ok(())
}

/// The lexical half confines a query to one environment by itself.
///
/// Asked through [`ManIndex::lexical_search`], which is the retriever's own
/// list with no claims filter applied to it — so anything missing from it
/// was excluded inside tantivy, which is the whole claim. DESIGN.md §10.5.
#[test]
fn the_lexical_half_answers_only_where_it_was_asked() -> anyhow::Result<()> {
    const GNU_TAR: &str = r#".TH TAR 1 "2024-01-01" "GNU tar 1.35"
.SH NAME
tar \- an archiving utility
.SH DESCRIPTION
GNU tar saves many files together into a single tape or disk archive.
.SH OPTIONS
.TP
.B \-\-wildcards
Use wildcards when matching member names against the archive.
"#;

    let mut fixture = Fixture::with_pages(&[("man1", "tar.1", TAR), ("man1", "rsync.1", RSYNC)])?;
    let elsewhere = fixture.root.parent().unwrap().join("host-b").join("man");
    std::fs::create_dir_all(elsewhere.join("man1"))?;
    std::fs::write(elsewhere.join("man1").join("tar.1"), GNU_TAR)?;
    fixture
        .index
        .register_environment("host-b", vec![elsewhere])?;
    // The second pass writes one page and skips two, which is the case the
    // labelling gate has to get right from the other side: the corpus was
    // fully labelled by the first pass, so an incremental pass must leave
    // the clause on rather than re-earn it.
    let report = fixture.reindex(false)?;
    assert_eq!((report.indexed, report.skipped), (1, 2));

    // One query per environment, each naming a flag only the *other*
    // environment's pages document. Both tars are tar(1), so a page name
    // cannot tell them apart, and prose cannot either: a query's words are
    // relaxed until something matches, so "wildcards when matching member
    // names" finds this host's tar(1) on "matching member names" alone.
    // A flag token is matched exactly or not at all, which makes an empty
    // list mean what the test needs it to mean.
    let only_there = SearchRequest::new("--wildcards");
    let only_here = SearchRequest::new("--bwlimit");

    assert!(
        !fixture
            .index
            .lexical_search(&only_there.clone().in_environment("host-b"))?
            .is_empty(),
        "the other machine's tar documents exactly this"
    );
    assert!(
        fixture.index.lexical_search(&only_there)?.is_empty(),
        "no page this host can reach says it, and the clause — not the \
         claims filter — is what has to notice"
    );
    assert!(
        !fixture.index.lexical_search(&only_here)?.is_empty(),
        "this host has rsync(1)"
    );
    assert!(
        fixture
            .index
            .lexical_search(&only_here.in_environment("host-b"))?
            .is_empty(),
        "the other machine has no rsync page"
    );

    // The labelling outlives the process that did it: a reopened index
    // reads whether the corpus is fully labelled rather than re-deriving
    // it, and confines on the answer.
    let reopened = ManIndex::open(fixture.index.directory())?;
    assert!(
        reopened
            .lexical_search(&SearchRequest::new("--wildcards"))?
            .is_empty(),
        "a reopened index forgot that it could confine"
    );

    // And an environment nobody registered is still an error rather than
    // an empty answer, which a bare term filter would have made it.
    assert!(matches!(
        fixture
            .index
            .search(&SearchRequest::new("wildcards").in_environment("host-c")),
        Err(manpage_index::Error::NoSuchEnvironment { .. })
    ));
    Ok(())
}

/// A page reached only through a `.so` stub pointing out of its own root
/// survives a second reindex.
///
/// `/usr/share/man/man1/cvcp.1` on this host is one line — `.so
/// ../../../../System/Library/Filesystems/acfs.fs/.../cvcp.1` — so the file
/// the group is parsed from lies under no manual root at all, and no walk
/// will ever return it. A removal pass that decides what still exists from
/// the walk alone therefore deletes it, and the pass after re-indexes it:
/// 75 pages on this host, oscillating, reported as removed by a reindex
/// that changed nothing.
#[test]
fn a_page_sourced_from_outside_every_root_is_not_removed_next_pass() -> anyhow::Result<()> {
    let mut fixture = Fixture::with_pages(&[("man1", "tar.1", TAR)])?;
    // The real page, somewhere no manual root reaches.
    let outside = fixture.root.parent().unwrap().join("vendor");
    std::fs::create_dir_all(&outside)?;
    std::fs::write(
        outside.join("cvcp.1"),
        ".TH CVCP 1\n.SH NAME\ncvcp \\- copy files on a StorNext volume\n\
         .SH DESCRIPTION\nCopies files, preserving extended attributes.\n",
    )?;
    // And the stub on the manpath that is the only way to reach it.
    std::fs::write(
        fixture.root.join("man1").join("cvcp.1"),
        format!(".so {}\n", outside.join("cvcp.1").display()),
    )?;

    // The fixture indexed tar(1) when it was built, so this pass adds the
    // one page the stub reaches.
    let first = fixture.reindex(false)?;
    assert_eq!((first.indexed, first.skipped), (1, 1), "{first:?}");
    assert!(
        fixture
            .index
            .get_section(&SectionRequest::new("cvcp"))?
            .is_some(),
        "the stub did not reach the page it sources"
    );

    let second = fixture.reindex(false)?;
    assert_eq!(
        (second.indexed, second.updated, second.removed),
        (0, 0, 0),
        "a pass that changed nothing removed a page: {second:?}"
    );
    assert!(
        fixture
            .index
            .get_section(&SectionRequest::new("cvcp"))?
            .is_some(),
        "the page sourced from outside every root was removed"
    );
    Ok(())
}

/// A reindex scoped to one environment indexes that environment and leaves
/// the rest of the corpus — pages, claims and labels — exactly as it was.
///
/// The case it exists for, end to end: a manual tree copied off another
/// machine, registered, and indexed without walking this host's twenty
/// roots to prove nothing on them changed. DESIGN.md §10.5.
#[test]
fn a_scoped_pass_rewriting_its_own_copy_leaves_another_environment_its_page() -> anyhow::Result<()>
{
    // The window DESIGN.md §10.5 recorded, and what keying pages by content
    // closes. Two environments hold byte-identical copies of a page, which
    // the content fold makes one page row claimed by both. A pass scoped to
    // one environment then rewrites its copy. The other environment's file
    // is untouched and still on disk, so the bytes it supplies are still a
    // page and it must still be able to reach them.
    //
    // Keyed by path, the page row belonged to the copy that happened to
    // represent it; rewriting that path deleted the row and cascaded every
    // environment's claim on it away.
    let mut fixture = Fixture::with_pages(&[("man1", "tar.1", TAR), ("man1", "rsync.1", RSYNC)])?;
    let elsewhere = fixture.root.parent().unwrap().join("host-b").join("man");
    std::fs::create_dir_all(elsewhere.join("man1"))?;
    std::fs::write(elsewhere.join("man1").join("tar.1"), TAR)?;
    fixture
        .index
        .register_environment("host-b", vec![elsewhere.clone()])?;

    // One pass over everything, so the two copies fold into one page and
    // both environments claim it. This is the state a scoped pass cannot
    // reconstruct for itself, and the one the old keying lost.
    fixture.reindex(false)?;
    assert_eq!(
        fixture.index.stats()?.pages,
        2,
        "the two copies of tar(1) are one page"
    );
    for environment in ["host", "host-b"] {
        assert!(
            fixture
                .index
                .get_section(&SectionRequest::new("tar").in_environment(environment))?
                .is_some(),
            "tar(1) is already missing from {environment}, so what follows \
             would prove nothing"
        );
    }

    // This host's copy changes. Only this host is reindexed.
    std::fs::write(
        fixture.page_path("man1", "tar.1"),
        TAR.replace("manipulate tape archives", "unpack tape archives"),
    )?;
    let report = fixture.reindex_with(ReindexRequest::new().in_environment("host"))?;
    assert_eq!(
        (report.updated, report.removed, report.dropped),
        (1, 0, 0),
        "one page rewritten; no file left disk, and no page was dropped \
         because the other environment's copy still holds the old bytes: \
         {report:?}"
    );

    // This host has the new text.
    let host = fixture
        .index
        .get_section(&SectionRequest::new("tar"))?
        .expect("this host's tar(1)");
    assert_eq!(host.summary.as_deref(), Some("unpack tape archives"));

    // The other environment still has the page its own file still holds,
    // with the text that file still contains.
    let other = fixture
        .index
        .get_section(&SectionRequest::new("tar").in_environment("host-b"))?;
    assert!(
        other.is_some_and(|page| page.summary.as_deref() == Some("manipulate tape archives")),
        "host-b lost the page its own copy supplies, which no pass touched"
    );
    assert_eq!(
        fixture.index.stats()?.pages,
        3,
        "the old bytes are still a page, and the new ones are another"
    );

    // The surviving page's lexical documents say so too. Confined to this
    // host the clause must offer one tar(1) and not two: the page this host
    // stopped supplying was relabelled when its claim was released, so it
    // is still there for the environment that does supply it.
    assert!(
        fixture.index.stats()?.confines_lexically,
        "nothing below is being tested unless the clause is on"
    );
    assert_eq!(
        fixture
            .index
            .lexical_search(&SearchRequest::new("--strip-components"))?
            .len(),
        1,
        "this host is still offered the page it stopped holding"
    );
    assert_eq!(
        fixture
            .index
            .lexical_search(&SearchRequest::new("--strip-components").in_environment("host-b"))?
            .len(),
        1,
        "and the environment that does hold it can still reach it"
    );

    // And the state the scoped pass left is one a full pass agrees with:
    // nothing to index, nothing to remove, and the same two tars.
    let full = fixture.reindex(false)?;
    assert_eq!(
        (full.indexed, full.updated, full.removed),
        (0, 0, 0),
        "a full pass disagreed with the scoped one: {full:?}"
    );
    assert_eq!(fixture.index.stats()?.pages, 3);
    Ok(())
}

#[test]
fn a_page_whose_last_copy_goes_away_is_removed() -> anyhow::Result<()> {
    // The other half of the same rule. A page survives a rewrite because
    // some file still holds its bytes -- so when no file does, it has to go,
    // or the index keeps pages nothing on disk supplies any more.
    let mut fixture = Fixture::with_pages(&[("man1", "tar.1", TAR), ("man1", "rsync.1", RSYNC)])?;
    let elsewhere = fixture.root.parent().unwrap().join("host-b").join("man");
    std::fs::create_dir_all(elsewhere.join("man1"))?;
    std::fs::write(elsewhere.join("man1").join("tar.1"), TAR)?;
    fixture
        .index
        .register_environment("host-b", vec![elsewhere.clone()])?;
    fixture.reindex(false)?;
    assert_eq!(fixture.index.stats()?.pages, 2);

    // One of the two copies goes. The page stays: the other still holds it.
    std::fs::remove_file(elsewhere.join("man1").join("tar.1"))?;
    let report = fixture.reindex(false)?;
    assert_eq!(
        (report.removed, report.dropped),
        (1, 0),
        "a file went away, and no page with it: {report:?}"
    );
    assert_eq!(
        fixture.index.stats()?.pages,
        2,
        "a copy went away, not a page"
    );
    assert!(
        fixture
            .index
            .get_section(&SectionRequest::new("tar"))?
            .is_some()
    );

    // Now the last copy goes too.
    std::fs::remove_file(fixture.page_path("man1", "tar.1"))?;
    let report = fixture.reindex(false)?;
    assert_eq!(
        (report.removed, report.dropped),
        (1, 1),
        "the last file holding the page went, so the page went: {report:?}"
    );
    assert_eq!(
        fixture.index.stats()?.pages,
        1,
        "no file holds those bytes any more"
    );
    assert!(
        fixture
            .index
            .get_section(&SectionRequest::new("tar"))?
            .is_none()
    );
    assert!(
        fixture
            .index
            .lexical_search(&SearchRequest::new("--strip-components"))?
            .is_empty(),
        "the page went but its lexical documents stayed"
    );
    Ok(())
}

#[test]
fn a_scoped_reindex_indexes_one_environment_and_folds_the_rest() -> anyhow::Result<()> {
    const CLIMB: &str = r#".TH CLIMB 1 "2024-01-01" "climb 2.0"
.SH NAME
climb \- ascend a directory tree looking for a marker file
.SH DESCRIPTION
Climb walks upwards from the working directory until it finds a marker.
.SH OPTIONS
.TP
.B \-\-marker = \fINAME\fR
Stop at the first directory containing NAME.
"#;

    let mut fixture = Fixture::with_pages(&[("man1", "tar.1", TAR), ("man1", "rsync.1", RSYNC)])?;
    // An alias on this host's tar, which only this host's tree knows about.
    // The folded page's lexical documents get rewritten from the *other*
    // tree's group, so this is the name that goes missing if the rewrite
    // forgets what the page was already claimed as.
    std::os::unix::fs::symlink(
        fixture.page_path("man1", "tar.1"),
        fixture.root.join("man1").join("gtar.1"),
    )?;
    fixture.reindex(false)?;
    assert!(
        !fixture
            .index
            .lexical_search(&SearchRequest::new("gtar"))?
            .is_empty(),
        "the alias has to be findable before the scoped pass, or the test \
         below proves nothing"
    );

    // The other machine's manual: one page byte-identical to this host's,
    // and one page this host has never heard of.
    let elsewhere = fixture.root.parent().unwrap().join("host-b").join("man");
    std::fs::create_dir_all(elsewhere.join("man1"))?;
    std::fs::write(elsewhere.join("man1").join("tar.1"), TAR)?;
    std::fs::write(elsewhere.join("man1").join("climb.1"), CLIMB)?;
    fixture
        .index
        .register_environment("host-b", vec![elsewhere.clone()])?;

    // An environment nobody registered is an error rather than an empty
    // pass, exactly as it is for a search.
    assert!(
        fixture
            .reindex_with(ReindexRequest::new().in_environment("host-c"))
            .is_err()
    );

    let report = fixture.reindex_with(ReindexRequest::new().in_environment("host-b"))?;
    assert_eq!(report.scope.as_deref(), Some("host-b"));
    assert_eq!(
        (
            report.indexed,
            report.folded,
            report.removed,
            report.skipped
        ),
        (1, 1, 0, 0),
        "one new page, one byte-identical copy folded into the page already \
         here, and nothing removed: this host's own pages were never looked \
         for, so their absence from this pass is not evidence that they are \
         gone — {report:?}"
    );
    // Two pages written, one of which folded, so only one page row appeared.
    assert_eq!(fixture.index.stats()?.pages, 3);

    // The folded page is claimed by both environments, out of one row.
    for environment in ["host", "host-b"] {
        let tar = fixture
            .index
            .get_section(&SectionRequest::new("tar").in_environment(environment))?;
        assert!(
            tar.is_some_and(|page| page.summary.as_deref() == Some("manipulate tape archives")),
            "tar went missing in {environment}"
        );
    }

    // Its lexical documents were rewritten, and kept everything the rewrite
    // could have dropped: this host's environment label, and this host's
    // alias for the page.
    assert!(
        !fixture
            .index
            .lexical_search(&SearchRequest::new("--strip-components"))?
            .is_empty(),
        "the folded page lost its `host` label, so the clause now excludes it"
    );
    assert!(
        !fixture
            .index
            .lexical_search(&SearchRequest::new("gtar"))?
            .is_empty(),
        "the folded page lost the alias only this host's tree supplied"
    );

    // What each environment can and cannot reach, after a pass that only
    // ever looked at one of them.
    assert!(
        fixture
            .index
            .get_section(&SectionRequest::new("rsync"))?
            .is_some(),
        "a scoped pass removed a page it never walked"
    );
    assert!(
        fixture
            .index
            .get_section(&SectionRequest::new("climb").in_environment("host-b"))?
            .is_some()
    );
    assert!(
        fixture
            .index
            .get_section(&SectionRequest::new("climb"))?
            .is_none(),
        "this host has no climb(1)"
    );
    assert!(
        fixture
            .index
            .get_section(&SectionRequest::new("rsync").in_environment("host-b"))?
            .is_none()
    );

    // Run again and it is a no-op, the folded file included: its fingerprint
    // was recorded even though it got no page of its own, which is what
    // stops the next pass from reading and hashing it to reach the same
    // conclusion.
    let again = fixture.reindex_with(ReindexRequest::new().in_environment("host-b"))?;
    assert_eq!(
        (again.indexed, again.updated, again.folded, again.skipped),
        (0, 0, 0, 2),
        "{again:?}"
    );

    // And a full pass afterwards agrees with all of it, rather than
    // discovering that the scoped pass had left the corpus in a state only
    // a scoped pass could read.
    let full = fixture.reindex(false)?;
    assert_eq!(
        (full.indexed, full.updated, full.removed),
        (0, 0, 0),
        "{full:?}"
    );
    assert_eq!(fixture.index.stats()?.pages, 3);
    assert!(
        fixture
            .index
            .get_section(&SectionRequest::new("climb").in_environment("host-b"))?
            .is_some()
    );
    Ok(())
}

/// A name appearing beside a page does not put the page through the model
/// again.
///
/// The claim digest moves whenever the set of names reaching a page moves —
/// a symlink appears, a `.so` stub folds in, an environment is registered
/// that can see it — and none of those touches a byte of the page. Every
/// `chunk_id` is a hash of that text, so the chunks and the vectors are
/// already correct; re-inserting the page would compute them again to get
/// the same answer. DESIGN.md §10.5 measured that at 2,509 pages and three
/// quarters of a quarter-hour.
#[test]
fn a_name_appearing_beside_a_page_does_not_re_embed_it() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("man");
    std::fs::create_dir_all(root.join("man1"))?;
    std::fs::write(root.join("man1").join("gzip.1"), GZIP)?;

    let counted = std::sync::Arc::new(Counted::default());
    let mut index = ManIndex::open(temp.path().join("index"))?
        .with_semantic(Box::new(SharedCounted(std::sync::Arc::clone(&counted))));
    let request = ReindexRequest::new().over(vec![root.clone()]);

    let first = index.reindex(
        &request,
        &mut |_| {},
        &manpage_index::cancel::Cancel::none(),
    )?;
    assert_eq!(first.indexed, 1);
    assert_eq!(counted.embedded(), 1, "the page had to be embedded once");

    // A second name for the same page, and nothing else.
    std::os::unix::fs::symlink(
        root.join("man1").join("gzip.1"),
        root.join("man1").join("gunzip.1"),
    )?;
    let second = index.reindex(
        &request,
        &mut |_| {},
        &manpage_index::cancel::Cancel::none(),
    )?;
    assert_eq!(
        (
            second.indexed,
            second.updated,
            second.skipped,
            second.folded
        ),
        (0, 0, 0, 1),
        "{second:?}"
    );
    assert_eq!(
        counted.embedded(),
        1,
        "the page's text did not change, so it must not have been embedded \
         again — and the vectors it already has are the right ones"
    );
    assert_eq!(
        counted.forgotten(),
        0,
        "nor may its chunks have been dropped and rebuilt on the way"
    );

    // And the name it was all for does resolve.
    let found = index
        .get_section(&SectionRequest::new("gunzip"))?
        .expect("the new name should reach the page");
    assert_eq!(found.page_name, "gzip");
    assert_eq!(index.stats()?.pages, 1);
    Ok(())
}

/// A retriever that counts what it was asked to embed and to forget.
#[derive(Default)]
struct Counted {
    embedded: std::sync::atomic::AtomicUsize,
    forgotten: std::sync::atomic::AtomicUsize,
}

impl Counted {
    fn embedded(&self) -> usize {
        self.embedded.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn forgotten(&self) -> usize {
        self.forgotten.load(std::sync::atomic::Ordering::SeqCst)
    }
}

struct SharedCounted(std::sync::Arc<Counted>);

impl manpage_index::semantic::SemanticIndex for SharedCounted {
    fn search(
        &self,
        _query: &str,
        _limit: usize,
        _confine: &manpage_index::semantic::Confinement<'_>,
    ) -> manpage_index::Result<Vec<manpage_index::semantic::SemanticHit>> {
        Ok(Vec::new())
    }

    fn index_pages(
        &mut self,
        pages: &[manpage_parser::ManPage],
        embedded: &mut dyn FnMut(usize, usize),
    ) -> manpage_index::Result<()> {
        self.0
            .embedded
            .fetch_add(pages.len(), std::sync::atomic::Ordering::SeqCst);
        // A stub embeds nothing, but it must still report, or a pass driven
        // by it would look as though its embed phase never happened. One
        // notional passage per page is the honest shape of that.
        embedded(pages.len(), 0);
        Ok(())
    }

    fn forget_chunks(&mut self, chunk_ids: &[String]) -> manpage_index::Result<()> {
        self.0
            .forgotten
            .fetch_add(chunk_ids.len(), std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }

    fn model_id(&self) -> Option<String> {
        Some("counted".to_string())
    }

    fn is_ready(&self) -> bool {
        true
    }
}

/// A retriever that reports a fixed recall, and counts how often it was
/// asked.
struct Measured {
    check: manpage_index::semantic::RecallCheck,
    asks: std::sync::atomic::AtomicUsize,
}

/// The index owns its retriever, so the test keeps a handle through this,
/// the way [`Shared`] does.
struct SharedMeasured(std::sync::Arc<Measured>);

impl manpage_index::semantic::SemanticIndex for SharedMeasured {
    fn search(
        &self,
        _query: &str,
        _limit: usize,
        _confine: &manpage_index::semantic::Confinement<'_>,
    ) -> manpage_index::Result<Vec<manpage_index::semantic::SemanticHit>> {
        Ok(Vec::new())
    }

    fn recall_check(
        &self,
        probes: usize,
        window: usize,
    ) -> manpage_index::Result<Option<manpage_index::semantic::RecallCheck>> {
        self.0
            .asks
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(Some(manpage_index::semantic::RecallCheck {
            probes,
            window,
            ..self.0.check
        }))
    }

    fn is_ready(&self) -> bool {
        true
    }
}

/// The recall check has to reach somewhere a reader can see it, which is the
/// whole point of it existing: DESIGN.md §10.5 is the account of an
/// approximate index degrading where only a labelled set could notice, and a
/// figure that stays inside `reindex` is no better than that.
///
/// It also must not run when nothing changed. `commit` rebuilds no trees
/// then, so the answer would be the previous one recomputed at the cost of a
/// pass over every vector — and a no-op reindex should stay a no-op.
#[test]
fn the_recall_check_is_reported_and_kept() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("man");
    std::fs::create_dir_all(root.join("man1"))?;
    std::fs::write(root.join("man1").join("tar.1"), TAR)?;

    let semantic = std::sync::Arc::new(Measured {
        check: manpage_index::semantic::RecallCheck {
            probes: 0,
            window: 0,
            mean: 0.9125,
            worst: 0.4,
        },
        asks: std::sync::atomic::AtomicUsize::new(0),
    });
    let mut index = ManIndex::open(temp.path().join("index"))?
        .with_semantic(Box::new(SharedMeasured(std::sync::Arc::clone(&semantic))));

    let roots = vec![root.clone()];
    let first = index.reindex(
        &ReindexRequest::new().over(roots.clone()),
        &mut |_| {},
        &manpage_index::cancel::Cancel::none(),
    )?;
    assert_eq!(first.indexed, 1);
    let check = first.semantic_recall.expect("a page was indexed");
    assert_eq!(check.mean, 0.9125);
    assert_eq!(check.worst, 0.4);
    assert!(check.probes > 0 && check.window > 0, "{check:?}");

    // Through SQLite and back, so a server that never reindexes can still
    // say what its retriever's recall was.
    let kept = index.stats()?.semantic_recall.expect("kept");
    assert_eq!(kept, check);

    // Nothing changed: not asked again, and the stored figure stands.
    let second = index.reindex(
        &ReindexRequest::new().over(roots.clone()),
        &mut |_| {},
        &manpage_index::cancel::Cancel::none(),
    )?;
    assert_eq!(second.skipped, 1);
    assert_eq!(second.semantic_recall, None, "no trees were rebuilt");
    assert_eq!(
        semantic.asks.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "one pass over every vector is not free"
    );
    assert_eq!(
        index.stats()?.semantic_recall,
        Some(check),
        "still readable"
    );
    Ok(())
}
// probe appended to the test file

/// A retriever that cannot confine itself must not be able to break the
/// caller's filter.
///
/// DESIGN.md §12.4: `sections` and `headings` were read in one place each,
/// inside the lexical retriever, and nowhere else. The semantic half ranked
/// over everything, its hits won fusion, and a search confined to sections 2
/// and 3 came back six-for-six in section 1. Confinement is what makes the
/// answer good; this is what makes it correct, for any retriever — including
/// one that ignores the confinement it is handed, which is exactly what
/// `Hostile` does.
#[test]
fn a_filter_holds_against_a_retriever_that_ignores_it() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    // Junk from the one page outside section 1, so a filter naming section 1
    // has something to exclude that the retriever is determined to serve.
    let junk = fixture.chunk_ids(SearchRequest::new("DBI").with_limit(4));
    assert!(!junk.is_empty(), "the fixture should have DBI chunks");

    let hostile = std::sync::Arc::new(Hostile::new(junk));
    let index = ManIndex::open(fixture.index_dir())?
        .with_semantic(Box::new(Shared(std::sync::Arc::clone(&hostile))));

    let request = SearchRequest::new("database handle")
        .in_sections([SectionFilter::from_str("1").expect("a section group")]);
    let hits = index.search(&request)?;
    assert!(
        hits.iter().all(|hit| hit.section.as_str() == "1"),
        "a search confined to section 1 returned something else: {:?}",
        hits.iter()
            .map(|hit| format!("{}({})", hit.page_name, hit.section))
            .collect::<Vec<_>>()
    );

    // And the retriever really was told, so a retriever that *can* confine
    // itself has what it needs. Both halves of §12.4's fix, in one test:
    // the telling and the guard.
    let confinements = hostile.confinements();
    assert_eq!(
        confinements,
        vec![(vec!["1".to_string()], Vec::new())],
        "the group should arrive expanded to the sections this index holds"
    );
    Ok(())
}

/// A filter naming a section this index does not have returns nothing.
///
/// The failure mode this guards is specific: a section group is expanded
/// against the index's own sections, and an empty expansion means "every
/// section" to a retriever. Were the guard reading that expansion rather
/// than the caller's own filter, `sections: ["9"]` would quietly widen into
/// an unfiltered search — the loudest possible version of §12.4's bug.
#[test]
fn a_section_this_host_lacks_returns_nothing_rather_than_everything() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let request = SearchRequest::new("extract an archive")
        .in_sections([SectionFilter::from_str("9").expect("a section group")]);
    let hits = fixture.index.search(&request)?;
    assert!(
        hits.is_empty(),
        "section 9 is not in this fixture, so nothing should match: {:?}",
        hits.iter()
            .map(|hit| format!("{}({})", hit.page_name, hit.section))
            .collect::<Vec<_>>()
    );
    // The same query unconfined does find something, so the emptiness above
    // is the filter and not the query.
    assert!(
        !fixture
            .index
            .search(&SearchRequest::new("extract an archive"))?
            .is_empty()
    );
    Ok(())
}

/// A heading filter is honoured too, in the caller's own spelling.
#[test]
fn a_heading_filter_holds_and_tolerates_the_callers_spelling() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let junk = fixture.chunk_ids(SearchRequest::new("DBI").with_limit(4));
    let hostile = std::sync::Arc::new(Hostile::new(junk));
    let index = ManIndex::open(fixture.index_dir())?
        .with_semantic(Box::new(Shared(std::sync::Arc::clone(&hostile))));

    // "exit codes" is not a heading any page here carries; `EXIT STATUS` is
    // what it canonicalizes to, and the filter has to be applied in that
    // spelling on both sides.
    let request = SearchRequest::new("what does it return").in_headings(["exit codes"]);
    let hits = index.search(&request)?;
    assert!(
        hits.iter().all(|hit| hit.heading == "EXIT STATUS"),
        "a search confined to EXIT STATUS returned another heading: {:?}",
        hits.iter()
            .map(|hit| format!("{}/{}", hit.page_name, hit.heading))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        hostile.confinements(),
        vec![(Vec::new(), vec!["EXIT STATUS".to_string()])],
        "the retriever should be told the canonical spelling, not the \
         caller's"
    );
    Ok(())
}

/// A reranker whose judgments are written by the test.
///
/// The real one is 87 MiB of weights and a measurement nobody has made yet
/// (DESIGN.md §22). What the wiring has to be right about is independent of
/// the model: that the window bounds what is offered, that a passage carries
/// its heading, that a judged candidate outranks an unjudged one, and that
/// declining a passage costs nothing. All four are properties of this side
/// of the boundary, so they are gated with a reranker that has no opinions
/// beyond the ones the test gives it — the same bargain [`Hostile`] strikes
/// for the embedder.
struct Judge {
    /// Relevance to return, per chunk id. An id absent from this map is
    /// declined: offered and not judged.
    verdicts: std::collections::HashMap<String, f32>,
    /// Judgments for ids that were never offered, to prove they are dropped.
    fabricated: Vec<(String, f32)>,
    window: usize,
    /// Every call's passages, in the order they were offered.
    seen: std::sync::Mutex<Vec<Vec<manpage_index::rerank::Passage>>>,
}

impl Judge {
    fn new(window: usize, verdicts: &[(&str, f32)]) -> Self {
        Self {
            verdicts: verdicts
                .iter()
                .map(|(id, score)| ((*id).to_string(), *score))
                .collect(),
            fabricated: Vec::new(),
            window,
            seen: std::sync::Mutex::new(Vec::new()),
        }
    }

    fn fabricating(mut self, chunk_id: &str, relevance: f32) -> Self {
        self.fabricated.push((chunk_id.to_string(), relevance));
        self
    }

    fn offered(&self) -> Vec<Vec<manpage_index::rerank::Passage>> {
        self.seen.lock().expect("not poisoned").clone()
    }
}

/// The index owns its reranker, so the test keeps a handle through this.
struct SharedJudge(std::sync::Arc<Judge>);

impl manpage_index::rerank::Reranker for SharedJudge {
    fn judge(
        &self,
        _query: &str,
        passages: &[manpage_index::rerank::Passage],
    ) -> manpage_index::Result<Vec<manpage_index::rerank::Judgment>> {
        self.0
            .seen
            .lock()
            .expect("not poisoned")
            .push(passages.to_vec());
        let mut judgments: Vec<manpage_index::rerank::Judgment> = passages
            .iter()
            .filter_map(|passage| {
                self.0.verdicts.get(&passage.chunk_id).map(|relevance| {
                    manpage_index::rerank::Judgment {
                        chunk_id: passage.chunk_id.clone(),
                        relevance: *relevance,
                    }
                })
            })
            .collect();
        judgments.extend(self.0.fabricated.iter().map(|(chunk_id, relevance)| {
            manpage_index::rerank::Judgment {
                chunk_id: chunk_id.clone(),
                relevance: *relevance,
            }
        }));
        Ok(judgments)
    }

    fn window(&self) -> usize {
        self.0.window
    }

    fn is_ready(&self) -> bool {
        true
    }

    fn model_id(&self) -> Option<String> {
        Some("test-judge".to_string())
    }
}

/// The hits of one query, as chunk ids, under whatever reranker is given.
fn reranked(
    dir: &Path,
    query: &str,
    reranker: Box<dyn manpage_index::rerank::Reranker>,
) -> anyhow::Result<Vec<String>> {
    let index = ManIndex::open(dir)?.with_reranker(reranker);
    Ok(index
        .search(&SearchRequest::new(query).with_limit(6))?
        .into_iter()
        .map(|hit| hit.chunk_id)
        .collect())
}

#[test]
fn a_judged_candidate_outranks_the_fused_order_and_the_rest_survive() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let query = "verbose output file name";
    let baseline = fixture.chunk_ids(SearchRequest::new(query).with_limit(6));
    assert!(
        baseline.len() >= 3,
        "need a window to reorder: {baseline:?}"
    );

    // Judge exactly one candidate — the one the fused order put last — and
    // decline every other. Declining is the interesting half: the reranker
    // is the only thing in the pipeline allowed to say nothing about a
    // passage, and saying nothing must not remove it.
    let last = baseline.last().expect("non-empty").clone();
    let judge = std::sync::Arc::new(Judge::new(usize::MAX, &[(last.as_str(), 0.9)]));
    let hits = reranked(
        &fixture.index_dir(),
        query,
        Box::new(SharedJudge(std::sync::Arc::clone(&judge))),
    )?;

    assert_eq!(
        hits.first(),
        Some(&last),
        "the judged candidate should lead: {hits:?}"
    );
    let mut before: Vec<&String> = baseline.iter().collect();
    before.sort();
    let mut after: Vec<&String> = hits.iter().collect();
    after.sort();
    assert_eq!(before, after, "declining a passage must lose no hits");
    // The unjudged ones keep their fused order among themselves, below the
    // judged one. Nothing reorders a tier internally.
    let unjudged: Vec<&String> = hits.iter().filter(|id| **id != last).collect();
    let fused: Vec<&String> = baseline.iter().filter(|id| **id != last).collect();
    assert_eq!(unjudged, fused, "the unjudged tier should be untouched");

    // And the passage it judged led with its heading, not with the body.
    let offered = judge.offered();
    assert_eq!(offered.len(), 1, "one query, one call");
    let passage = offered[0]
        .iter()
        .find(|passage| passage.chunk_id == last)
        .expect("the judged candidate was offered");
    let heading = passage
        .text
        .split('\n')
        .next()
        .expect("a first line")
        .to_string();
    assert!(
        heading.chars().all(|c| !c.is_lowercase()),
        "a heading, not a body line: {heading:?}"
    );
    Ok(())
}

#[test]
fn the_window_bounds_what_is_offered() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let query = "verbose output file name";
    let baseline = fixture.chunk_ids(SearchRequest::new(query).with_limit(6));

    let judge = std::sync::Arc::new(Judge::new(2, &[]));
    reranked(
        &fixture.index_dir(),
        query,
        Box::new(SharedJudge(std::sync::Arc::clone(&judge))),
    )?;
    let offered = judge.offered();
    assert_eq!(offered[0].len(), 2, "window 2 should offer 2 passages");
    assert_eq!(
        offered[0][0].chunk_id, baseline[0],
        "and offer the head of the fused order, not an arbitrary pair"
    );

    // A candidate outside the window cannot be promoted, because it is
    // never seen. That is the cost the window buys latency with, and it is
    // worth gating: a reranker that silently judged the whole fused list
    // would make `window()` a lie and the latency curve unmeasurable.
    let outside = baseline.last().expect("non-empty").clone();
    let judge = std::sync::Arc::new(Judge::new(2, &[(outside.as_str(), 1.0)]));
    let hits = reranked(
        &fixture.index_dir(),
        query,
        Box::new(SharedJudge(std::sync::Arc::clone(&judge))),
    )?;
    assert_eq!(hits, baseline, "nothing outside the window moved: {hits:?}");
    Ok(())
}

#[test]
fn a_judgment_for_a_passage_that_was_never_offered_is_dropped() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let query = "verbose output file name";
    let baseline = fixture.chunk_ids(SearchRequest::new(query).with_limit(6));

    let judge = Judge::new(usize::MAX, &[]).fabricating("no-such-chunk", 1.0);
    let hits = reranked(
        &fixture.index_dir(),
        query,
        Box::new(SharedJudge(std::sync::Arc::new(judge))),
    )?;
    assert_eq!(
        hits, baseline,
        "an id nobody offered must not enter the ranking: {hits:?}"
    );
    Ok(())
}

#[test]
fn without_a_reranker_search_is_untouched() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    for query in [
        "verbose output file name",
        "--strip-components",
        "copy a directory to another machine",
    ] {
        let baseline = fixture.chunk_ids(SearchRequest::new(query).with_limit(6));
        let hits = reranked(
            &fixture.index_dir(),
            query,
            Box::new(manpage_index::rerank::NoReranking),
        )?;
        assert_eq!(hits, baseline, "{query}: {hits:?}");
    }
    Ok(())
}

/// A tree of `pages` numbered fixture pages, and a bare index over nothing.
///
/// Separate from `Fixture` because every test above wants a corpus already
/// indexed and these want the pass itself to be the subject.
fn unindexed(pages: usize) -> anyhow::Result<(tempfile::TempDir, PathBuf, ManIndex)> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("man");
    std::fs::create_dir_all(root.join("man1"))?;
    for n in 0..pages {
        std::fs::write(
            root.join("man1").join(format!("page{n}.1")),
            format!(
                ".Dd January 1, 2026\n.Dt page{n} 1\n.Os\n.Sh NAME\n\
                 .Nm page{n}\n.Nd page number {n} of the fixture\n\
                 .Sh DESCRIPTION\nA page that exists so a pass has something \
                 to walk.\n"
            ),
        )?;
    }
    let index = ManIndex::open(temp.path().join("index"))?;
    Ok((temp, root, index))
}

/// Cancels once `after` pages have been counted.
fn withdraw_after(after: usize) -> impl Fn() -> bool {
    let seen = std::sync::atomic::AtomicUsize::new(0);
    move || seen.fetch_add(1, std::sync::atomic::Ordering::Relaxed) >= after
}

/// DESIGN.md §51.3. Before this the answer was "it does not": a pass held
/// the one mutex for 7,447 seconds whatever the caller did.
#[test]
fn a_withdrawn_pass_stops_early_and_says_so() -> anyhow::Result<()> {
    let (_temp, root, mut index) = unindexed(40)?;
    let withdrawn = withdraw_after(3);
    let report = index.reindex(
        &ReindexRequest::new().over(vec![root]),
        &mut |_| {},
        &manpage_index::cancel::Cancel::when(&withdrawn),
    )?;

    assert!(report.cancelled, "a withdrawn pass must say so: {report:?}");
    assert!(
        report.indexed < 40,
        "a pass that ran to the end is not a pass that stopped: {report:?}"
    );
    assert!(
        report.indexed > 0,
        "the check is after the page is written, so the first pages land: {report:?}"
    );
    Ok(())
}

/// The property that makes stopping safe rather than merely possible: what
/// landed is real, and what did not is still on the list. §51.3.
#[test]
fn a_withdrawn_pass_leaves_an_index_the_next_pass_finishes() -> anyhow::Result<()> {
    let (_temp, root, mut index) = unindexed(40)?;
    let withdrawn = withdraw_after(3);
    let first = index.reindex(
        &ReindexRequest::new().over(vec![root.clone()]),
        &mut |_| {},
        &manpage_index::cancel::Cancel::when(&withdrawn),
    )?;
    assert!(first.cancelled);

    // Searchable now, not after the pass that was abandoned would have
    // ended: the pages it wrote are committed and their documents are in
    // tantivy.
    let indexed_now = index.stats()?.pages;
    assert_eq!(
        indexed_now, first.indexed,
        "every page the pass reported is a page the index holds"
    );

    // And the rest are picked up, on their fingerprints, by an ordinary
    // incremental pass — which is the whole argument that a stopped pass is
    // not a new state to reason about.
    let second = index.reindex(
        &ReindexRequest::new().over(vec![root]),
        &mut |_| {},
        &manpage_index::cancel::Cancel::none(),
    )?;
    assert!(!second.cancelled, "{second:?}");
    assert_eq!(
        index.stats()?.pages,
        40,
        "the second pass finished what the first was told to drop: {second:?}"
    );
    assert_eq!(
        second.skipped, first.indexed,
        "what the first pass wrote, the second skipped on its fingerprint: {second:?}"
    );
    Ok(())
}

/// §51.4. `semantic_recall` is read as a property of the corpus — §9's proxy
/// was trusted for twenty sections on that reading — so a pass that walked
/// a prefix of it must not leave a figure behind.
#[test]
fn a_withdrawn_pass_records_no_recall_check() -> anyhow::Result<()> {
    let (_temp, root, mut index) = unindexed(40)?;
    let withdrawn = withdraw_after(3);
    let report = index.reindex(
        &ReindexRequest::new().over(vec![root]),
        &mut |_| {},
        &manpage_index::cancel::Cancel::when(&withdrawn),
    )?;
    assert!(report.cancelled);
    assert!(
        report.semantic_recall.is_none(),
        "a figure measured over half a corpus describes nothing: {report:?}"
    );
    Ok(())
}

/// A pass nobody withdraws is the pass every test above runs, and it must be
/// bit-for-bit the old one: same counts, and `cancelled` false.
#[test]
fn an_uncancelled_pass_is_unchanged() -> anyhow::Result<()> {
    let (_temp, root, mut index) = unindexed(12)?;
    let report = index.reindex(
        &ReindexRequest::new().over(vec![root]),
        &mut |_| {},
        &manpage_index::cancel::Cancel::none(),
    )?;
    assert!(!report.cancelled, "{report:?}");
    assert_eq!(report.indexed, 12, "{report:?}");
    assert_eq!(index.stats()?.pages, 12);
    Ok(())
}
