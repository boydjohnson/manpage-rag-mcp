//! What gets a vector, and what each vector carries with it.
//!
//! A chunk is the wrong unit to embed. `tar(1)`'s `OPTIONS` is 25 KB and names
//! 127 flags; one vector for all of it answers no question well. So the
//! granularity is finer than a chunk, and every passage records the chunk it
//! came from, because that is the id space fusion compares — and, where it
//! was built from one flag, the entry it came from, because that is the
//! question the vector actually answers (DESIGN.md §52).

use manpage_parser::ManPage;

/// How much of a chunk body one vector covers.
///
/// The median chunk body on this host is 147 characters and the 99th
/// percentile is 11,059, so this matters only for the tail — but the tail is
/// `DESCRIPTION` sections, which is where prose answers live.
const WINDOW: usize = 900;

/// How much of a `.TP` term to keep.
///
/// A term is normally a flag and its argument. `ktrace(1)` writes whole
/// command synopses into one — the longest on this host is 3 KB — and that is
/// a usage line, not prose: the subcommand name and its first few flags are
/// what make it findable, and the rest would crowd out the description that
/// follows it.
const LABEL: usize = 200;

/// The longest passage this module will emit, which is what
/// [`crate::bge`]'s token budget is sized against. Context and term are
/// capped and the body is windowed, so nothing is truncated silently later.
pub const MAX_PASSAGE: usize = 1_400;

/// How much consecutive windows share.
///
/// Without overlap a sentence that straddles a boundary is in neither window,
/// and the one place a boundary is most likely to fall is between a statement
/// and the explanation that follows it.
const OVERLAP: usize = 150;

/// Headings whose text answers no question.
///
/// Embedding a copyright notice costs exactly as much as embedding an answer,
/// and 33% of this corpus's chunks are these.
const SKIP: &[&str] = &[
    "AUTHORS",
    "AUTHOR",
    "COPYRIGHT",
    "HISTORY",
    "SEE ALSO",
    "STANDARDS",
    "COLOPHON",
    "REPORTING BUGS",
    "SUPPORT",
];

/// One unit of text to embed, and the chunk it belongs to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Passage {
    /// The chunk a hit on this passage resolves to.
    pub chunk_id: String,
    /// The flag entry this passage covers, for the passages that cover one.
    ///
    /// Recorded beside the chunk and not in place of it: the chunk is still
    /// what a hit resolves to. This says which of a chunk's 127 entries the
    /// vector was built from, which is a thing the store can hand back and
    /// could not before.
    ///
    /// `None` for a window over prose. A window belongs to no entry — that
    /// is what makes it a window — and claiming the nearest one would be a
    /// guess dressed as an attribution.
    pub entry_id: Option<String>,
    pub text: String,
}

/// Every passage of `page`, in a stable order.
///
/// No passage exceeds [`MAX_PASSAGE`], which is what lets the encoder's token
/// budget be chosen rather than guessed.
pub fn passages(page: &ManPage) -> Vec<Passage> {
    let mut out = Vec::new();
    for chunk in &page.chunks {
        if SKIP.contains(&chunk.heading.as_str()) {
            continue;
        }
        let context = format!(
            "{}({}) — {}: ",
            clamp(&chunk.page_name, LABEL),
            chunk.section.as_str(),
            clamp(&chunk.heading, LABEL)
        );

        if chunk.flag_entries.is_empty() {
            // Prose. Window it, because a 25 KB section is not one idea.
            for window in windows(&chunk.body) {
                out.push(Passage {
                    chunk_id: chunk.chunk_id.clone(),
                    entry_id: None,
                    text: format!("{context}{window}"),
                });
            }
        } else {
            // A list of flags. One vector per flag, because "how do I limit
            // the rate" is a question about one of them, not about the
            // section that happens to contain it.
            //
            // The section's own prose is not embedded separately: it is
            // mostly a preamble, and windowing it as well would embed every
            // entry twice over at twice the cost.
            for entry in &chunk.flag_entries {
                let term = clamp(&entry.term, LABEL);
                // A flag's description is usually a sentence, but curl(1) and
                // rclone(1) write essays under a single `.TP`: the longest on
                // this host runs to 28 KB. Windowing them too, rather than
                // letting the tokenizer drop everything past 256 tokens,
                // because silent truncation of the *answer* is the worst
                // place to economize. The term rides on every window so each
                // one stays findable by the flag it documents.
                for window in windows(&entry.body) {
                    out.push(Passage {
                        chunk_id: chunk.chunk_id.clone(),
                        entry_id: Some(entry.entry_id.clone()),
                        text: format!("{context}{term} — {window}"),
                    });
                }
                if entry.body.trim().is_empty() {
                    // A flag with no prose is still worth finding by name.
                    out.push(Passage {
                        chunk_id: chunk.chunk_id.clone(),
                        entry_id: Some(entry.entry_id.clone()),
                        text: format!("{context}{term}"),
                    });
                }
            }
        }
    }
    debug_assert!(
        out.iter().all(|p| p.text.len() <= MAX_PASSAGE),
        "a passage exceeded MAX_PASSAGE, so the encoder will truncate it"
    );
    out
}

/// Split `body` into overlapping windows on word boundaries.
///
/// Returns one window for anything that already fits, which is most of this
/// corpus.
fn windows(body: &str) -> Vec<&str> {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    if trimmed.len() <= WINDOW {
        return vec![trimmed];
    }

    let mut out = Vec::new();
    let mut start = 0;
    while start < trimmed.len() {
        let end = break_before(trimmed, (start + WINDOW).min(trimmed.len()));
        out.push(trimmed[start..end].trim());
        if end == trimmed.len() {
            break;
        }
        // Step forward by at least one character, or a body of one enormous
        // word would loop here forever. One *character*, not one byte: the
        // index is about to be a slice bound.
        let back = break_before(trimmed, end.saturating_sub(OVERLAP));
        start = if back > start {
            back
        } else {
            ceil_boundary(trimmed, start + 1)
        };
    }
    out.retain(|window| !window.is_empty());
    out
}

/// The nearest character boundary at or before `at` that is also a word break.
fn break_before(text: &str, at: usize) -> usize {
    if at >= text.len() {
        return text.len();
    }
    // Never split a UTF-8 sequence, and prefer a space if one is close.
    //
    // *Both* ends of the search window need that care. The first version of
    // this floored the window at `index - 80` without checking, which held up
    // across every synthetic test and then panicked on the real corpus the
    // first time a `•` happened to straddle byte 666 of a page.
    let index = floor_boundary(text, at);
    let floor = floor_boundary(text, index.saturating_sub(LOOKBACK));
    // Step past the whitespace *character*, not past one byte of it. A
    // non-breaking space satisfies `char::is_whitespace` and occupies two
    // bytes, so `offset + 1` lands inside it — which is how this function
    // panicked on byte 6096 of a page that uses `\(ha` spacing.
    if let Some((offset, space)) = text[floor..index]
        .char_indices()
        .rev()
        .find(|(_, c)| c.is_whitespace())
    {
        return floor + offset + space.len_utf8();
    }
    index
}

/// How far back to look for a space rather than cut mid-word.
const LOOKBACK: usize = 80;

/// Truncate to at most `budget` bytes, on a character boundary.
fn clamp(text: &str, budget: usize) -> &str {
    let trimmed = text.trim();
    &trimmed[..floor_boundary(trimmed, budget)]
}

/// The nearest char boundary at or after `at`.
fn ceil_boundary(text: &str, at: usize) -> usize {
    let mut index = at.min(text.len());
    while index < text.len() && !text.is_char_boundary(index) {
        index += 1;
    }
    index
}

/// The nearest char boundary at or before `at`.
fn floor_boundary(text: &str, at: usize) -> usize {
    let mut index = at.min(text.len());
    while index > 0 && !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

#[cfg(test)]
mod tests {
    use super::{OVERLAP, Passage, WINDOW, passages, windows};

    fn page(source: &str) -> manpage_parser::ManPage {
        manpage_parser::ManParser::new()
            .parse_source("probe", "1", source)
            .expect("parses")
    }

    #[test]
    fn short_prose_is_one_window() {
        assert_eq!(
            windows("limit the transfer rate"),
            ["limit the transfer rate"]
        );
    }

    #[test]
    fn long_prose_is_windowed_with_overlap_and_never_loses_text() {
        let body = "alpha bravo charlie delta ".repeat(200);
        let cut = windows(&body);
        assert!(cut.len() > 1, "{} windows", cut.len());
        for window in &cut {
            assert!(window.len() <= WINDOW, "{} bytes", window.len());
        }
        // Consecutive windows overlap, so nothing falls between two of them.
        let joined: String = cut.join(" ");
        assert!(joined.len() > body.trim().len(), "windows did not overlap");
    }

    #[test]
    fn a_body_of_one_enormous_word_terminates() {
        // No whitespace to break on anywhere: the loop has to advance anyway.
        let body = "x".repeat(WINDOW * 3 + OVERLAP);
        let cut = windows(&body);
        assert!(!cut.is_empty());
        assert!(cut.iter().all(|w| w.len() <= WINDOW));
    }

    #[test]
    fn a_multibyte_character_at_the_window_edge_does_not_panic() {
        // Walk a bullet across every byte offset near a window boundary, so
        // one of them lands inside the character. This is the shape of the
        // bug the real corpus found that the test below missed: it is the
        // *lookback* window's floor, not the split point, that was unchecked.
        for pad in 0..200 {
            let body = format!(
                "{}• {}",
                "word ".repeat(pad / 5 + WINDOW / 5),
                "more words ".repeat(100)
            );
            let cut = windows(&body);
            assert!(!cut.is_empty(), "pad {pad}");
        }
    }

    #[test]
    fn multibyte_whitespace_at_the_window_edge_does_not_panic() {
        // U+00A0 is whitespace by `char::is_whitespace` and two bytes wide,
        // so breaking "just past the space" is breaking inside a character.
        // Sliding it across the window boundary is what the real corpus did.
        for pad in 0..260 {
            let body = format!(
                "{}\u{a0}{}",
                "ab".repeat(WINDOW / 2 + pad),
                "tail ".repeat(400)
            );
            let cut = windows(&body);
            assert!(!cut.is_empty(), "pad {pad}");
        }
    }

    #[test]
    fn a_window_edge_with_no_nearby_space_is_still_a_character_boundary() {
        // No whitespace within the lookback, so the floor is what decides,
        // and it sits inside a multi-byte run.
        let body = format!("{} {}", "é".repeat(WINDOW), "tail words here");
        let cut = windows(&body);
        assert!(cut.iter().all(|w| !w.is_empty()), "{cut:?}");
    }

    #[test]
    fn windows_never_split_a_character() {
        // Multi-byte throughout, so a naive byte split would panic.
        let body = "ünïcödé wörds ".repeat(200);
        let cut = windows(&body);
        assert!(cut.len() > 1);
        assert!(cut.iter().all(|w| !w.is_empty()));
    }

    #[test]
    fn a_flag_passage_names_the_entry_it_was_built_from() {
        let page = page(
            ".TH PROBE 1\n.SH DESCRIPTION\nIt does a thing.\n.SH OPTIONS\n.TP\n.B \\-\\-bwlimit\nLimit socket I/O bandwidth.\n",
        );
        let found = passages(&page);
        let entries: Vec<&Passage> = found
            .iter()
            .filter(|passage| passage.entry_id.is_some())
            .collect();
        assert_eq!(entries.len(), 1, "{found:#?}");

        // The id is the entry's own, so a hit on this vector can be
        // attributed to the flag it documents rather than to the 8 KB
        // section the flag happens to live in.
        let chunk = page
            .chunk("OPTIONS")
            .expect("the page has an OPTIONS chunk");
        let entry = &chunk.flag_entries[0];
        assert_eq!(
            entries[0].entry_id.as_deref(),
            Some(entry.entry_id.as_str())
        );
        assert_eq!(entries[0].chunk_id, chunk.chunk_id);

        // A window over prose belongs to no entry, and says so.
        let prose = found
            .iter()
            .find(|passage| passage.text.contains("does a thing"))
            .expect("the DESCRIPTION window");
        assert_eq!(prose.entry_id, None);
    }

    #[test]
    fn a_flag_list_gives_one_passage_per_flag() {
        let page = page(
            ".TH PROBE 1\n.SH OPTIONS\n.TP\n.B \\-\\-bwlimit\nLimit socket I/O bandwidth.\n.TP\n.B \\-v\nBe verbose.\n",
        );
        let found = passages(&page);
        assert_eq!(found.len(), 2, "{found:#?}");
        assert!(found[0].text.contains("--bwlimit"), "{:?}", found[0].text);
        assert!(
            found[0].text.contains("bandwidth"),
            "the flag's own prose is what makes it findable: {:?}",
            found[0].text
        );
    }

    #[test]
    fn a_flag_with_an_essay_for_a_description_is_windowed() {
        let body = "It limits the rate. ".repeat(300);
        let page = page(&format!(
            ".TH PROBE 1\n.SH OPTIONS\n.TP\n.B \\-\\-limit-rate\n{body}\n"
        ));
        let found = passages(&page);
        assert!(
            found.len() > 1,
            "the essay was not windowed: {}",
            found.len()
        );
        for passage in &found {
            // Nothing may exceed the window, or the tokenizer silently drops
            // the tail of an answer.
            assert!(
                passage.text.len() <= super::MAX_PASSAGE,
                "{} chars",
                passage.text.len()
            );
            assert!(
                passage.text.contains("--limit-rate"),
                "a window lost the flag it documents: {:?}",
                passage.text
            );
        }
    }

    #[test]
    fn a_synopsis_for_a_term_is_clamped_not_carried_whole() {
        // ktrace(1)'s shape: a whole usage line under one `.TP`. Left alone
        // it was a 3 KB passage, most of it flags, pushing the description
        // past the token budget where it was dropped without a word.
        let term = "artrace ".to_string() + &"-x pid-or-process-name ".repeat(200);
        let page = page(&format!(
            ".TH PROBE 1\n.SH SUBCOMMANDS\n.TP\n.B {term}\nTrace all running processes.\n"
        ));
        for passage in passages(&page) {
            assert!(
                passage.text.len() <= super::MAX_PASSAGE,
                "{} chars: {:?}",
                passage.text.len(),
                &passage.text[..80.min(passage.text.len())]
            );
        }
    }

    #[test]
    fn a_flag_with_no_description_is_still_a_passage() {
        let page = page(".TH PROBE 1\n.SH OPTIONS\n.TP\n.B \\-q\n.TP\n.B \\-v\nBe verbose.\n");
        let terms: Vec<String> = passages(&page).into_iter().map(|p| p.text).collect();
        assert!(terms.iter().any(|t| t.contains("-q")), "{terms:?}");
    }

    #[test]
    fn every_passage_carries_its_page_and_heading() {
        let page = page(".TH PROBE 1\n.SH DESCRIPTION\nIt does a thing.\n");
        let found = passages(&page);
        assert_eq!(found.len(), 1, "{found:#?}");
        // A window torn out of a section has lost the one thing that says
        // what it is about. Putting it back is most of the context the model
        // gets.
        assert!(
            found[0].text.starts_with("probe(1) — DESCRIPTION: "),
            "{:?}",
            found[0].text
        );
    }

    #[test]
    fn boilerplate_headings_are_not_embedded() {
        let page = page(
            ".TH PROBE 1\n.SH DESCRIPTION\nIt does a thing.\n.SH AUTHORS\nWritten by somebody.\n.SH COPYRIGHT\nAll rights reserved.\n",
        );
        let found = passages(&page);
        let headings: Vec<&str> = found
            .iter()
            .map(|p: &Passage| {
                p.text
                    .split_once(": ")
                    .map_or("", |(head, _)| head)
                    .rsplit("— ")
                    .next()
                    .unwrap_or("")
            })
            .collect();
        assert_eq!(headings, ["DESCRIPTION"], "{headings:?}");
    }

    #[test]
    fn a_passage_knows_which_chunk_it_resolves_to() {
        let page = page(".TH PROBE 1\n.SH DESCRIPTION\nIt does a thing.\n");
        let found = passages(&page);
        let chunk = page.chunk("DESCRIPTION").expect("DESCRIPTION");
        assert_eq!(found[0].chunk_id, chunk.chunk_id);
    }
}
