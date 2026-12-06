//! Snippet extraction.
//!
//! Written here rather than taken from tantivy's `SnippetGenerator`, which
//! needs the body text *stored* in the index. Keeping prose in SQLite only
//! avoids a second copy of the corpus, so snippets are cut from the text the
//! metadata store hands back.

/// Characters a snippet may span.
pub const DEFAULT_WIDTH: usize = 220;

/// Cut a snippet from `body` around the densest cluster of `terms`.
///
/// Falls back to the opening of the text when nothing matches, which is the
/// useful answer for a hit that matched on page name or flags rather than
/// prose.
pub fn extract(body: &str, terms: &[String], width: usize) -> String {
    let body = body.trim();
    if body.is_empty() {
        return String::new();
    }
    let width = width.max(40);

    // Character indices, so slicing can never split a UTF-8 sequence.
    let chars: Vec<char> = body.chars().collect();
    if chars.len() <= width {
        return collapse(body);
    }

    // Lowercased character by character, so `lowered[i]` is always the same
    // character as `chars[i]`.
    //
    // `body.to_lowercase()` is the correct Unicode lowering and the wrong
    // thing here: it is not length-preserving — `İ` (U+0130, two bytes)
    // lowers to two characters and three bytes — so a match position found
    // in the lowered copy does not address the same place in the original.
    // Mixing the two panicked on any page carrying such a character as soon
    // as a term matched past it: "byte index N is not a char boundary".
    let lowered: Vec<char> = chars
        .iter()
        .map(|character| character.to_lowercase().next().unwrap_or(*character))
        .collect();
    let needles: Vec<Vec<char>> = terms
        .iter()
        .map(|term| {
            term.trim()
                .to_lowercase()
                .chars()
                .flat_map(|c| c.to_lowercase().next())
                .collect::<Vec<char>>()
        })
        .filter(|term| term.len() >= 2)
        .collect();

    let Some(centre) = best_centre(&lowered, &needles, width) else {
        return format!("{}…", collapse(&take(&chars, 0, width)));
    };

    let start = centre.saturating_sub(width / 2);
    let start = snap_to_word(&chars, start.min(chars.len().saturating_sub(width)));
    let end = (start + width).min(chars.len());

    let mut out = String::new();
    if start > 0 {
        out.push('…');
    }
    out.push_str(&collapse(&take(&chars, start, end - start)));
    if end < chars.len() {
        out.push('…');
    }
    out
}

/// Character offset of the window containing the most distinct terms.
///
/// Everything here is in characters: `lowered` is aligned with the caller's
/// character vector, so no byte index is ever formed.
fn best_centre(lowered: &[char], needles: &[Vec<char>], width: usize) -> Option<usize> {
    if needles.is_empty() {
        return None;
    }
    let mut hits: Vec<(usize, usize)> = Vec::new();
    for (index, needle) in needles.iter().enumerate() {
        let mut from = 0;
        while let Some(found) = find(&lowered[from..], needle) {
            let at = from + found;
            hits.push((at, index));
            from = at + needle.len().max(1);
            if hits.len() > 512 {
                break;
            }
        }
    }
    if hits.is_empty() {
        return None;
    }
    hits.sort_unstable();

    // Slide a window over the hits and keep the one covering most distinct
    // terms; ties go to the earliest, which reads better.
    let mut best = (0usize, 0usize);
    for (position, _) in &hits {
        let mut seen = vec![false; needles.len()];
        let mut count = 0;
        for (other, term) in &hits {
            if *other >= *position && *other < position + width && !seen[*term] {
                seen[*term] = true;
                count += 1;
            }
        }
        if count > best.0 {
            best = (count, *position);
        }
    }
    Some(best.1)
}

/// First character offset at which `needle` occurs in `haystack`.
fn find(haystack: &[char], needle: &[char]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn take(chars: &[char], start: usize, len: usize) -> String {
    chars.iter().skip(start).take(len).collect()
}

/// Move back to a word boundary so a snippet does not start mid-word.
fn snap_to_word(chars: &[char], start: usize) -> usize {
    if start == 0 {
        return 0;
    }
    let limit = start.saturating_sub(24);
    let mut index = start;
    while index > limit {
        if chars[index - 1].is_whitespace() {
            return index;
        }
        index -= 1;
    }
    start
}

/// Man page prose is full of hard line breaks; a snippet reads better as one
/// line.
fn collapse(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_character_whose_lowercase_is_longer_does_not_panic() {
        // The regression. `İ` is two bytes and lowers to three, so a byte
        // offset found in `body.to_lowercase()` ran ahead of the same place
        // in `body`; far enough in, it landed inside a multi-byte character
        // and the slice panicked. The bullet is the character it landed
        // inside on this host's manual.
        let mut body = String::new();
        for _ in 0..200 {
            body.push_str("İstanbul • ");
        }
        body.push_str("the needle is here, well past the drift");
        let snippet = extract(&body, &["needle".to_string()], 120);
        assert!(snippet.contains("needle"), "{snippet}");
    }

    #[test]
    fn a_term_is_found_regardless_of_either_sides_case() {
        let body = format!(
            "{}SIGTERM terminates it{}",
            "x ".repeat(200),
            " y".repeat(200)
        );
        let snippet = extract(&body, &["sigterm".to_string()], 80);
        assert!(snippet.contains("SIGTERM"), "{snippet}");
    }

    fn terms(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn short_bodies_are_returned_whole() {
        let snippet = extract("Create a new archive.", &terms(&["archive"]), DEFAULT_WIDTH);
        assert_eq!(snippet, "Create a new archive.");
    }

    #[test]
    fn line_breaks_collapse() {
        let snippet = extract("one\ntwo   three\n\nfour", &terms(&["two"]), DEFAULT_WIDTH);
        assert_eq!(snippet, "one two three four");
    }

    #[test]
    fn the_window_lands_on_the_match() {
        let body = format!("{} needle {}", "filler ".repeat(80), "tail ".repeat(80));
        let snippet = extract(&body, &terms(&["needle"]), 80);
        assert!(snippet.contains("needle"), "{snippet}");
        assert!(snippet.starts_with('…'), "{snippet}");
        assert!(snippet.ends_with('…'), "{snippet}");
    }

    #[test]
    fn prefers_the_window_covering_most_terms() {
        let body = format!(
            "alpha {} alpha beta {}",
            "pad ".repeat(60),
            "pad ".repeat(60)
        );
        let snippet = extract(&body, &terms(&["alpha", "beta"]), 60);
        assert!(snippet.contains("alpha"), "{snippet}");
        assert!(snippet.contains("beta"), "{snippet}");
    }

    #[test]
    fn falls_back_to_the_opening_when_nothing_matches() {
        let body = "Unless specifically stated otherwise, options are applicable in all operating modes of this command and more text follows here.";
        let snippet = extract(body, &terms(&["zzzz"]), 60);
        assert!(snippet.starts_with("Unless specifically"), "{snippet}");
        assert!(snippet.ends_with('…'), "{snippet}");
    }

    #[test]
    fn empty_input_is_handled() {
        assert_eq!(extract("", &terms(&["a"]), DEFAULT_WIDTH), "");
        assert_eq!(extract("   ", &terms(&["a"]), DEFAULT_WIDTH), "");
        assert!(!extract("some text here", &[], DEFAULT_WIDTH).is_empty());
    }

    #[test]
    fn multibyte_text_is_never_split_mid_character() {
        // Slicing by byte offset on this would panic.
        let body = "— ".repeat(400);
        for width in [40, 61, 200] {
            let snippet = extract(&body, &terms(&["—"]), width);
            assert!(snippet.contains('—'), "{snippet}");
        }
    }

    #[test]
    fn single_character_terms_are_ignored() {
        // Matching every "a" in a page would centre the window arbitrarily.
        let body = format!("{} target", "a b ".repeat(100));
        let snippet = extract(&body, &terms(&["a"]), 60);
        assert!(!snippet.is_empty());
    }
}
