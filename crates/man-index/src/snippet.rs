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

    let lowered: String = body.to_lowercase();
    let needles: Vec<String> = terms
        .iter()
        .map(|term| term.trim().to_lowercase())
        .filter(|term| term.len() >= 2)
        .collect();

    let Some(centre) = best_centre(&lowered, &needles, body, width) else {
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
fn best_centre(lowered: &str, needles: &[String], body: &str, width: usize) -> Option<usize> {
    if needles.is_empty() {
        return None;
    }
    // Byte positions of every match, mapped to character offsets.
    let mut hits: Vec<(usize, usize)> = Vec::new();
    for (index, needle) in needles.iter().enumerate() {
        let mut from = 0;
        while let Some(found) = lowered[from..].find(needle.as_str()) {
            let byte = from + found;
            hits.push((char_offset(body, byte), index));
            from = byte + needle.len().max(1);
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

fn char_offset(text: &str, byte: usize) -> usize {
    text[..byte].chars().count()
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
