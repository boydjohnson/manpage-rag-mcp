//! End-to-end parsing tests over the page shapes real manual trees contain.
//!
//! The synthetic sources here are reduced from pages on a live host: an mdoc
//! tag list (`tar(1)`), a man(7) `TP` list (most of `/usr/share/man`), the
//! docbook term-then-`RS` shape (`git(1)`, anything from asciidoc), and a
//! pod2man `IP` list (the 5700 `3pm` pages).

use manpage_parser::{ManPage, ManParser};

fn parse(name: &str, section: &str, source: &str) -> ManPage {
    ManParser::new()
        .parse_source(name, section, source)
        .expect("source parses")
}

fn flags_of(page: &ManPage, heading: &str) -> Vec<String> {
    page.chunk(heading)
        .unwrap_or_else(|| panic!("page has no {heading} chunk: {:?}", page.headings))
        .flags
        .clone()
}

fn entry<'a>(page: &'a ManPage, heading: &str, flag: &str) -> &'a manpage_parser::FlagEntry {
    page.chunk(heading)
        .expect("heading present")
        .flag_entries
        .iter()
        .find(|e| e.flags.iter().any(|f| f == flag))
        .unwrap_or_else(|| {
            panic!(
                "no entry for {flag}; entries: {:?}",
                page.chunk(heading)
                    .unwrap()
                    .flag_entries
                    .iter()
                    .map(|e| e.flags.clone())
                    .collect::<Vec<_>>()
            )
        })
}

const MDOC: &str = r#".Dd April 23, 2024
.Dt TAR 1
.Os
.Sh NAME
.Nm tar
.Nd manipulate tape archives
.Sh SYNOPSIS
.Nm
.Op Fl cx
.Ar file
.Sh OPTIONS
.Bl -tag -width indent
.It Fl a , Fl Fl auto-compress
Use the archive suffix to decide the format.
.It Fl Fl strip-components Ar count
Remove the specified number of leading path elements.
.It Fl C Ar directory
Change to
.Ar directory .
.El
.Sh EXIT STATUS
.Ex -std
.Sh SEE ALSO
.Xr cpio 1 ,
.Xr pax 1 ,
.Xr libarchive 3
"#;

#[test]
fn mdoc_page_is_fully_structured() {
    let page = parse("tar", "1", MDOC);

    assert_eq!(page.summary.as_deref(), Some("manipulate tape archives"));
    assert_eq!(page.macro_set, manpage_parser::MacroSet::Mdoc);
    assert_eq!(
        page.headings,
        ["NAME", "SYNOPSIS", "OPTIONS", "EXIT STATUS", "SEE ALSO"]
    );
    assert_eq!(
        page.chunk("NAME").unwrap().body,
        "tar - manipulate tape archives"
    );
}

#[test]
fn mdoc_long_options_keep_both_dashes() {
    // `.Fl Fl auto-compress` is the long-option idiom: libmandoc collapses it
    // to one `Fl` whose argument already carries a dash, and the macro adds
    // the second. Getting this wrong indexes every long option as `-auto-...`.
    let page = parse("tar", "1", MDOC);
    let flags = flags_of(&page, "OPTIONS");

    assert!(flags.contains(&"--auto-compress".to_string()), "{flags:?}");
    assert!(
        flags.contains(&"--strip-components".to_string()),
        "{flags:?}"
    );
    assert!(flags.contains(&"-a".to_string()), "{flags:?}");
    assert!(flags.contains(&"-C".to_string()), "{flags:?}");
    assert!(
        !flags.iter().any(|f| f == "-auto-compress"),
        "single-dash spelling leaked: {flags:?}"
    );
}

#[test]
fn mdoc_tag_list_becomes_flag_entries() {
    let page = parse("tar", "1", MDOC);

    let combined = entry(&page, "OPTIONS", "--auto-compress");
    assert_eq!(combined.flags, ["--auto-compress", "-a"]);
    assert!(
        combined.body.contains("archive suffix"),
        "{:?}",
        combined.body
    );

    // The argument belongs to the term, not to the flag list.
    let strip = entry(&page, "OPTIONS", "--strip-components");
    assert_eq!(strip.flags, ["--strip-components"]);
    assert!(strip.term.contains("count"), "{:?}", strip.term);
}

#[test]
fn mdoc_cross_references_are_typed() {
    let page = parse("tar", "1", MDOC);
    let shown: Vec<String> = page.see_also.iter().map(ToString::to_string).collect();
    assert_eq!(shown, ["cpio(1)", "libarchive(3)", "pax(1)"]);
}

const MAN_TP: &str = r#".TH RSYNC 1 "2024-01-01" "rsync 3.2"
.SH NAME
rsync \- a fast, versatile file-copying tool
.SH SYNOPSIS
rsync [\fIOPTION\fR]... SRC DEST
.SH OPTIONS
.TP
.B \-v, \-\-verbose
increase verbosity
.TP
.BR \-\-exclude = \fIPATTERN\fR
exclude files matching PATTERN
.TP
.B \-z
compress file data during the transfer
.SH EXIT STATUS
.TP
.B 0
Success
.SH SEE ALSO
.BR rsyncd.conf (5),
.BR ssh (1)
"#;

#[test]
fn man7_escapes_are_decoded_before_indexing() {
    let page = parse("rsync", "1", MAN_TP);

    assert_eq!(page.macro_set, manpage_parser::MacroSet::Man);
    assert_eq!(
        page.summary.as_deref(),
        Some("a fast, versatile file-copying tool")
    );
    let name = &page.chunk("NAME").unwrap().body;
    assert!(
        !name.contains('\\'),
        "roff escapes survived into the body: {name:?}"
    );
}

#[test]
fn man7_tp_list_becomes_flag_entries() {
    let page = parse("rsync", "1", MAN_TP);
    let flags = flags_of(&page, "OPTIONS");

    for want in ["-v", "--verbose", "--exclude", "-z"] {
        assert!(
            flags.contains(&want.to_string()),
            "missing {want}: {flags:?}"
        );
    }

    let verbose = entry(&page, "OPTIONS", "--verbose");
    assert!(verbose.body.contains("verbosity"), "{:?}", verbose.body);

    // `--exclude=PATTERN` is an occurrence of `--exclude`, not of a flag whose
    // name includes the value.
    assert!(
        !flags.iter().any(|f| f.contains('=')),
        "a value leaked into a flag name: {flags:?}"
    );
}

#[test]
fn man7_cross_references_come_from_prose() {
    let page = parse("rsync", "1", MAN_TP);
    let shown: Vec<String> = page.see_also.iter().map(ToString::to_string).collect();
    assert!(shown.contains(&"rsyncd.conf(5)".to_string()), "{shown:?}");
    assert!(shown.contains(&"ssh(1)".to_string()), "{shown:?}");
}

const MAN_DOCBOOK: &str = r#".TH GIT 1 "2025-11-17" "Git 2.52.0" "Git Manual"
.SH NAME
git \- the stupid content tracker
.SH OPTIONS
\-v, \-\-version
.RS 4
Prints the Git suite version\&.
.RE
.PP
\-h, \-\-help
.RS 4
Prints the synopsis\&. See \fBgit\-help\fR(1)\&.
.RE
.PP
\-C <path>
.RS 4
Run as if git was started in <path>\&.
.RE
"#;

#[test]
fn docbook_term_then_rs_blocks_all_pair_up() {
    // Only the first term is a bare sibling of its `RS` block; every later one
    // is wrapped in a `PP`. Handling just the first finds one option per page.
    let page = parse("git", "1", MAN_DOCBOOK);
    let options = page.chunk("OPTIONS").expect("OPTIONS chunk");

    assert_eq!(
        options.flag_entries.len(),
        3,
        "entries: {:?}",
        options
            .flag_entries
            .iter()
            .map(|e| e.term.clone())
            .collect::<Vec<_>>()
    );
    assert!(entry(&page, "OPTIONS", "--help").body.contains("synopsis"));
    assert!(entry(&page, "OPTIONS", "-C").body.contains("started in"));
}

#[test]
fn docbook_rs_indent_argument_is_not_content() {
    // `.RS 4` carries an indent amount in its head; rendering it drops a bare
    // "4" into the prose.
    let page = parse("git", "1", MAN_DOCBOOK);
    let body = &page.chunk("OPTIONS").unwrap().body;
    assert!(
        !body.split_whitespace().any(|word| word == "4"),
        "indent argument leaked into the body: {body:?}"
    );
}

const POD: &str = r#".TH DBI 3pm "2026-10-04" "perl v5.34.0" "User Contributed Perl Documentation"
.SH "NAME"
DBI \- Database independent interface for Perl
.SH "METHODS"
.IP "\fBconnect\fR" 4
.IX Item "connect"
Establishes a database connection\&.
.IP "\fB\-\-trace\fR" 4
Enables tracing\&.
"#;

#[test]
fn pod2man_pages_parse() {
    // 5700 pages on this host are `3pm`, all generated by pod2man, which emits
    // a long preamble of its own macros before `.TH`.
    let page = parse("DBI", "3pm", POD);

    assert_eq!(page.id.section.as_str(), "3pm");
    assert_eq!(page.id.section.group(), Some(3));
    assert_eq!(
        page.summary.as_deref(),
        Some("Database independent interface for Perl")
    );
    // Quoted headings must not keep their quotes.
    assert!(page.chunk("METHODS").is_some(), "{:?}", page.headings);
    let flags = flags_of(&page, "METHODS");
    assert!(flags.contains(&"--trace".to_string()), "{flags:?}");
}

#[test]
fn headings_are_canonicalized_across_macro_sets() {
    let mdoc = parse("tar", "1", MDOC);
    let man = parse("rsync", "1", MAN_TP);
    for page in [&mdoc, &man] {
        assert!(page.chunk("EXIT STATUS").is_some(), "{:?}", page.headings);
        assert!(page.chunk("SEE ALSO").is_some(), "{:?}", page.headings);
        // Lookups tolerate the spelling an agent might use.
        assert!(page.chunk("exit status").is_some());
    }
}

#[test]
fn chunk_ids_and_uris_are_stable_across_parses() {
    let first = parse("tar", "1", MDOC);
    let second = parse("tar", "1", MDOC);
    let ids = |page: &ManPage| -> Vec<String> {
        page.chunks.iter().map(|c| c.chunk_id.clone()).collect()
    };
    assert_eq!(ids(&first), ids(&second));

    let options = first.chunk("OPTIONS").unwrap();
    assert_eq!(options.uri(), "man://1/tar/OPTIONS");
    // Entries inside one chunk get distinct ids.
    let entry_ids: std::collections::HashSet<&str> = options
        .flag_entries
        .iter()
        .map(|e| e.entry_id.as_str())
        .collect();
    assert_eq!(entry_ids.len(), options.flag_entries.len());
}

#[test]
fn repeated_headings_keep_distinct_chunk_ids() {
    // Both headings canonicalize to OPTIONS. If they shared a chunk id, any
    // store keyed on it would keep one and silently drop the other.
    let page = parse(
        "dup",
        "1",
        ".TH DUP 1\n\
         .SH NAME\n\
         dup \\- a page with two option sections\n\
         .SH OPTIONS\n\
         .TP\n\
         .B \\-a\n\
         first\n\
         .SH \"COMMAND LINE OPTIONS\"\n\
         .TP\n\
         .B \\-b\n\
         second\n",
    );

    let options: Vec<&manpage_parser::ManSectionChunk> = page
        .chunks
        .iter()
        .filter(|c| c.heading == "OPTIONS")
        .collect();
    assert_eq!(options.len(), 2, "{:?}", page.headings);
    assert_ne!(
        options[0].chunk_id, options[1].chunk_id,
        "repeated headings collided"
    );
    // The page's own spelling is preserved so the duplication is explicable.
    assert_eq!(options[1].heading_raw, "COMMAND LINE OPTIONS");

    // Entry ids inside them must differ too.
    let ids: std::collections::HashSet<&str> = page
        .chunks
        .iter()
        .flat_map(|c| c.flag_entries.iter())
        .map(|e| e.entry_id.as_str())
        .collect();
    let total: usize = page.chunks.iter().map(|c| c.flag_entries.len()).sum();
    assert_eq!(ids.len(), total, "entry ids collided");
}

#[test]
fn repeated_terms_in_one_section_keep_distinct_entry_ids() {
    let page = parse(
        "twice",
        "1",
        ".TH TWICE 1\n\
         .SH OPTIONS\n\
         .TP\n\
         .B \\-v\n\
         first meaning\n\
         .TP\n\
         .B \\-v\n\
         second meaning\n",
    );
    let entries = &page.chunk("OPTIONS").expect("OPTIONS").flag_entries;
    assert_eq!(entries.len(), 2, "{entries:?}");
    assert_ne!(entries[0].entry_id, entries[1].entry_id);
}

#[test]
fn empty_and_malformed_sources_do_not_panic() {
    let parser = ManParser::new();
    for source in [
        "",
        ".TH\n",
        ".Dd\n.Dt\n",
        ".SH NAME\n",
        "plain text\n",
        ".so\n",
    ] {
        let _ = parser.parse_source("x", "1", source);
    }
}
