//! The `man://` resource URI's path segments, encoded and decoded in one
//! place (DESIGN.md §7, §29).
//!
//! §26.9 found the server emitting URIs it then refused to read. The two
//! halves of the round trip lived in different crates — `manpage-index` built a
//! search hit's `chunk_uri`, `manpage-mcp-server` parsed it back — and the
//! encoding they shared was `heading.replace(' ', "_")` against
//! `raw.replace('_', " ")`. That pair is not a round trip. It is a round
//! trip only for headings with no literal underscore in them, which is 5,743
//! of the live index's 6,693 distinct headings and not the other 950.
//!
//! So this module exists to be the only place either direction is spelled,
//! and it lives in `manpage-parser` because that is the crate both of the others
//! depend on and because [`crate::ManSectionChunk::uri`] — a third copy of
//! the same encoding, which also disagreed — is already here.
//!
//! ## The scheme
//!
//! `_` for a space is kept, because it is what makes a URI readable in the
//! place these are most often read: a search hit a model is about to quote
//! back. What it lacked was an escape, so one is added, and it is the
//! percent-escape a URI already has:
//!
//! | in a heading        | in the URI |
//! |---------------------|------------|
//! | `' '`               | `_`        |
//! | `'_'`               | `%5F`      |
//! | `'%'`               | `%25`      |
//! | `'?'`               | `%3F`      |
//! | `'#'`               | `%23`      |
//! | `'/'`               | `%2F`      |
//!
//! That is injective, which the pair it replaces was not: `_` in the encoded
//! form means a space and nothing else, `%` always begins an escape, and
//! every other byte stands for itself. [`decode_heading`] is its exact
//! inverse, so a URI this crate writes reads back the heading it was built
//! from — which is the whole of the promise §7 makes and §26.9 found broken.
//!
//! `?`, `#` and `/` are escaped because they are not the heading's to spend.
//! `?` is taken as the start of `?max_chars=` before the path is split at
//! all; `#` is the fragment delimiter, which a conformant client may strip
//! before the URI ever arrives; and `/` separates the segments, so a heading
//! carrying one produces a URI with a fourth segment that the published
//! three-segment template cannot describe. 189 live chunks carry a `?`,
//! three a `#`, and 309 a `/`.
//!
//! ## Why the name segment is encoded differently
//!
//! A page name is *not* spaced-to-underscored, and the reason is a
//! measurement. 6,497 of the live index's 15,746 distinct page names carry a
//! literal `_` (`pthread_create`, `zip_file_set_comment`) and 11 carry a
//! space (`Keychain Circle Notification(8)`, and nine
//! `MPSCNNConvolutionDataSource -p(3)`). Reading `_` as a space in a name
//! would therefore escape 6,497 names to buy readability in 11, which is the
//! trade backwards. So in a name a space is `%20`, a `_` passes through, and
//! the eleven names that need escaping are the ones that get it.
//!
//! The asymmetry is deliberate and is the only thing the two codecs disagree
//! about. Both are percent-escapes over the same escape character; one
//! additionally reads `_` as a space.

/// Encode a heading for the `{heading}` segment.
pub fn encode_heading(heading: &str) -> String {
    encode(heading, true)
}

/// Decode the `{heading}` segment. The exact inverse of [`encode_heading`].
pub fn decode_heading(segment: &str) -> String {
    decode(segment, true)
}

/// Encode a page name for the `{name}` segment.
pub fn encode_name(name: &str) -> String {
    encode(name, false)
}

/// Decode the `{name}` segment. The exact inverse of [`encode_name`].
pub fn decode_name(segment: &str) -> String {
    decode(segment, false)
}

/// Characters that must not reach a URI path segment literally, whatever the
/// segment is: the escape character, the query delimiter, the fragment
/// delimiter, and the separator between segments.
///
/// `/` is in this list on the second attempt. It was left out at first, on
/// the argument that the parser splits with `splitn(3, '/')` so everything
/// after the page name is the heading however many slashes it holds, and
/// that escaping it would change 309 live URIs for no reachable defect. The
/// round-trip example (DESIGN.md §29.4) found the defect within a minute of
/// being pointed at `/usr/share/man`: `zshmodules(1)`'s `THE ZSH/STAT
/// MODULE`, and 36 siblings of it, produced URIs with four path segments,
/// which do not match the
/// three-segment template this server publishes, so anything that reads the
/// URI *by segment* — rather than handing it straight back — gets a page
/// name and a heading that are not the ones in it. That the server itself
/// happened to split it correctly proved only that the two halves agreed.
///
/// Escaping it costs nothing on the way in: `splitn(3, '/')` still hands the
/// decoder `EXAMPLES/USAGE` from a URI written down under the old spelling,
/// and the decoder leaves a raw `/` alone, so both spellings read back to
/// the same heading.
const ALWAYS_ESCAPED: [char; 4] = ['%', '?', '#', '/'];

fn encode(text: &str, underscore_is_space: bool) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            ' ' if underscore_is_space => out.push('_'),
            '_' if underscore_is_space => out.push_str("%5F"),
            _ if ALWAYS_ESCAPED.contains(&ch) || ch == ' ' => {
                let mut buffer = [0u8; 4];
                for byte in ch.encode_utf8(&mut buffer).as_bytes() {
                    out.push('%');
                    out.push(HEX[(byte >> 4) as usize]);
                    out.push(HEX[(byte & 0xf) as usize]);
                }
            }
            _ => out.push(ch),
        }
    }
    out
}

const HEX: [char; 16] = [
    '0', '1', '2', '3', '4', '5', '6', '7', '8', '9', 'A', 'B', 'C', 'D', 'E', 'F',
];

/// Decode a segment, byte by byte so a multi-byte escape reassembles.
///
/// A `%` that is not followed by two hex digits stands for itself rather
/// than failing the read. That is deliberate: this direction also has to
/// take URIs this crate did not write — a caller's own `man://1/tar/100%_OK`
/// means what it looks like — and a malformed escape is not evidence about
/// which resource was meant. It costs nothing, because the inverse property
/// this module owes is `decode(encode(x)) == x`, and `encode` never emits a
/// malformed escape.
fn decode(segment: &str, underscore_is_space: bool) -> String {
    let bytes = segment.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        match bytes[at] {
            b'_' if underscore_is_space => {
                out.push(b' ');
                at += 1;
            }
            b'%' if at + 2 < bytes.len() => match (unhex(bytes[at + 1]), unhex(bytes[at + 2])) {
                (Some(high), Some(low)) => {
                    out.push(high << 4 | low);
                    at += 3;
                }
                _ => {
                    out.push(b'%');
                    at += 1;
                }
            },
            byte => {
                out.push(byte);
                at += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn unhex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The alphabet every collision in §26.9 is drawn from, plus one
    /// ordinary letter, one digit and one hex digit — the last because a
    /// decoder scanning for `%XX` has to tell `%5F` from `%5Z` and from
    /// `A5F`.
    const DANGEROUS: &[char] = &[' ', '_', '%', '?', '#', '/', 'A', '2', 'F'];

    /// Every string of one, two and three characters over [`DANGEROUS`]:
    /// 9 + 81 + 729 = 819 of them, each one a heading somebody could have
    /// written and nobody did.
    fn exhaustive() -> Vec<String> {
        let mut all: Vec<String> = DANGEROUS.iter().map(|ch| ch.to_string()).collect();
        for a in DANGEROUS {
            for b in DANGEROUS {
                all.push(format!("{a}{b}"));
                for c in DANGEROUS {
                    all.push(format!("{a}{b}{c}"));
                }
            }
        }
        all
    }

    /// The property the pair this replaces did not have.
    ///
    /// `replace(' ', "_")` against `replace('_', " ")` fails 235 of these
    /// 819 for the heading codec — every string with a literal `_` in it —
    /// which is the same defect §26.9 counted on the live index, asserted
    /// here without needing one.
    #[test]
    fn a_heading_survives_the_round_trip() {
        for original in exhaustive() {
            let encoded = encode_heading(&original);
            assert_eq!(
                decode_heading(&encoded),
                original,
                "heading {original:?} encoded to {encoded:?} and came back wrong"
            );
        }
    }

    #[test]
    fn a_name_survives_the_round_trip() {
        for original in exhaustive() {
            let encoded = encode_name(&original);
            assert_eq!(
                decode_name(&encoded),
                original,
                "name {original:?} encoded to {encoded:?} and came back wrong"
            );
        }
    }

    /// Injective, stated the other way round: no two distinct headings
    /// encode to the same URI segment. The round-trip test implies this, but
    /// it implies it by a step of reasoning, and a collision is the thing
    /// §26.9 actually was.
    #[test]
    fn distinct_headings_encode_distinctly() {
        let mut seen = std::collections::HashMap::new();
        for original in exhaustive() {
            let encoded = encode_heading(&original);
            if let Some(other) = seen.insert(encoded.clone(), original.clone()) {
                panic!("{other:?} and {original:?} both encode to {encoded:?}");
            }
        }
    }

    /// The headings §26.9 named, by name, with the URI each should produce.
    ///
    /// Taken from the live index rather than invented: `EXPORT_OK` and
    /// `%EXPORT_TAGS` are real `3pm` headings, `FURTHER QUESTIONS?` is
    /// `DBIx::Class::Manual::FAQ(3pm)`'s, and `UTS#18 EXTENDED CHARACTER
    /// CLASSES` is `pcre2pattern(3)`'s. The first two are the only reason
    /// this module exists.
    #[test]
    fn the_headings_that_were_unreachable() {
        for (heading, segment) in [
            ("EXIT STATUS", "EXIT_STATUS"),
            ("EXPORT_OK", "EXPORT%5FOK"),
            ("%EXPORT_TAGS", "%25EXPORT%5FTAGS"),
            ("FURTHER QUESTIONS?", "FURTHER_QUESTIONS%3F"),
            (
                "UTS#18 EXTENDED CHARACTER CLASSES",
                "UTS%2318_EXTENDED_CHARACTER_CLASSES",
            ),
            ("EXAMPLES/USAGE", "EXAMPLES%2FUSAGE"),
            ("THE ZSH/STAT MODULE", "THE_ZSH%2FSTAT_MODULE"),
        ] {
            assert_eq!(encode_heading(heading), segment, "encoding {heading:?}");
            assert_eq!(decode_heading(segment), heading, "decoding {segment:?}");
        }
    }

    /// A heading URI written down before `/` was escaped still reads back,
    /// because the parser hands the whole tail to the decoder and the
    /// decoder leaves a raw `/` alone. The old spelling is not *emitted* any
    /// more; it is still understood, which is the one bit of compatibility
    /// this change does not have to break.
    #[test]
    fn a_raw_slash_still_decodes() {
        assert_eq!(decode_heading("EXAMPLES/USAGE"), "EXAMPLES/USAGE");
        assert_eq!(decode_heading("THE_ZSH/STAT_MODULE"), "THE ZSH/STAT MODULE");
    }

    /// A page name keeps its underscore, which is the whole reason the two
    /// codecs differ: 6,497 live page names have one and 11 have a space.
    #[test]
    fn a_page_name_keeps_its_underscore_and_escapes_its_space() {
        assert_eq!(encode_name("pthread_create"), "pthread_create");
        assert_eq!(decode_name("pthread_create"), "pthread_create");
        assert_eq!(
            encode_name("Keychain Circle Notification"),
            "Keychain%20Circle%20Notification"
        );
        assert_eq!(
            decode_name("Keychain%20Circle%20Notification"),
            "Keychain Circle Notification"
        );
        assert_eq!(encode_name("MPSHandle -p"), "MPSHandle%20-p");
        // `::` is left alone: 3pm names are full of it and a colon is legal
        // in a path segment.
        assert_eq!(encode_name("NetAddr::IP::Lite"), "NetAddr::IP::Lite");
    }

    /// A `%` the encoder did not write stands for itself rather than
    /// failing the read, so a hand-typed URI means what it looks like.
    #[test]
    fn a_malformed_escape_is_taken_literally() {
        assert_eq!(decode_heading("100%_DONE"), "100% DONE");
        assert_eq!(decode_heading("%"), "%");
        assert_eq!(decode_heading("%5"), "%5");
        assert_eq!(decode_heading("%ZZ"), "%ZZ");
        // Lower case hex is a URI's business too, and `%20` is the spelling
        // a client is most likely to have produced on its own.
        assert_eq!(decode_heading("a%5fb"), "a_b");
        assert_eq!(decode_heading("A%20B"), "A B");
    }

    /// Multi-byte characters escape and reassemble per byte. No live heading
    /// needs this today; the decoder is byte-oriented and would silently
    /// mangle one if it were wrong.
    #[test]
    fn a_multi_byte_character_reassembles() {
        assert_eq!(encode_heading("CAFÉ_BAR"), "CAFÉ%5FBAR");
        assert_eq!(decode_heading("CAF%C3%89%5FBAR"), "CAFÉ_BAR");
    }
}
