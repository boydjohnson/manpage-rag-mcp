//! The structured records every other crate in the workspace consumes.

use std::fmt;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// A manual section as it appears on disk.
///
/// Deliberately *not* a `u8`: real hosts carry `3pm` (perl), `3tcl`, `3x`,
/// `1m` and `n` alongside the classic `1`..`9`. Numeric filters use
/// [`Section::group`].
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Section(String);

impl Section {
    pub fn new(raw: impl Into<String>) -> Self {
        Self(raw.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Leading numeric component, so `3pm` filters alongside `3`.
    ///
    /// Returns `None` for purely alphabetic sections such as `n`.
    pub fn group(&self) -> Option<u8> {
        let digits: String = self.0.chars().take_while(char::is_ascii_digit).collect();
        digits.parse().ok()
    }

    /// Trailing qualifier, e.g. `pm` for `3pm`; empty for plain `3`.
    pub fn suffix(&self) -> &str {
        let n = self
            .0
            .chars()
            .take_while(char::is_ascii_digit)
            .map(char::len_utf8)
            .sum();
        &self.0[n..]
    }

    /// Whether this section satisfies a caller's numeric filter.
    pub fn matches_group(&self, want: u8) -> bool {
        self.group() == Some(want)
    }
}

impl fmt::Display for Section {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<&str> for Section {
    fn from(value: &str) -> Self {
        Self::new(value)
    }
}

/// Identity of one man page on this host.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ManPageId {
    pub name: String,
    pub section: Section,
    /// Absolute path the page was read from. Two pages may share
    /// `(name, section)` across manual roots, so the path disambiguates.
    pub path: PathBuf,
    /// The page's content hash, which every chunk and entry id is built from.
    ///
    /// Carried on the id rather than passed alongside it because it is part
    /// of *which page this is*: `(name, section)` no longer identifies one,
    /// now that resolution happens per environment (DESIGN.md §10.5).
    pub content: String,
}

impl ManPageId {
    /// Canonical `man://{section}/{name}` resource URI.
    ///
    /// The name goes through [`crate::uri::encode_name`] rather than into
    /// the string raw: eleven of this host's pages have a space in their
    /// name, and a URI with a space in it is not a URI (DESIGN.md §29).
    pub fn uri(&self) -> String {
        format!(
            "man://{}/{}",
            self.section,
            crate::uri::encode_name(&self.name)
        )
    }
}

impl fmt::Display for ManPageId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}({})", self.name, self.section)
    }
}

/// A `SEE ALSO` style cross reference.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ManRef {
    pub name: String,
    pub section: Section,
}

impl fmt::Display for ManRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}({})", self.name, self.section)
    }
}

/// Which macro package the source used. Mirrors `libmandoc_rs::MacroSet` but
/// keeps this crate's public model independent of the parser backend.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MacroSet {
    Mdoc,
    Man,
    Unknown,
}

/// One flag (or symbol) and the prose that documents it.
///
/// Produced from mdoc `Bl`/`It` tag lists, man(7) `.TP` / `.IP`, and the
/// docbook "term line followed by an indented block" shape. This is what
/// `lookup_flag` answers from.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlagEntry {
    pub entry_id: String,
    /// Every flag spelling this entry documents, e.g. `["-a", "--auto-compress"]`.
    pub flags: Vec<String>,
    /// The term line as written, escapes already decoded.
    pub term: String,
    pub body: String,
}

/// One retrievable chunk: a single heading of a single page.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManSectionChunk {
    /// Deterministic hash of `(name, section, heading, anchor)`.
    pub chunk_id: String,
    pub page_name: String,
    pub section: Section,
    /// Canonical heading: `NAME`, `SYNOPSIS`, `DESCRIPTION`, `OPTIONS`,
    /// `EXIT STATUS`, `ENVIRONMENT`, `FILES`, `EXAMPLES`, `SEE ALSO`, ...
    pub heading: String,
    /// Heading exactly as the page spelled it, when it differs.
    pub heading_raw: String,
    /// Every flag token mentioned anywhere in this chunk, for exact matching.
    pub flags: Vec<String>,
    pub flag_entries: Vec<FlagEntry>,
    pub body: String,
    pub see_also: Vec<ManRef>,
}

impl ManSectionChunk {
    /// Canonical `man://{section}/{name}/{heading}` resource URI.
    ///
    /// Both variable segments are encoded by [`crate::uri`], which is the
    /// only place the scheme is spelled. This method used to spell its own
    /// half — `heading.replace(' ', "_")` — and so did `manpage-index`'s
    /// `chunk_uri` and `manpage-mcp-server`'s parser, each independently, which
    /// is how §26.9 came to exist.
    pub fn uri(&self) -> String {
        format!(
            "man://{}/{}/{}",
            self.section,
            crate::uri::encode_name(&self.page_name),
            crate::uri::encode_heading(&self.heading)
        )
    }
}

/// A fully parsed page.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManPage {
    pub id: ManPageId,
    pub title: Option<String>,
    /// One-line summary from `NAME`, i.e. the text after the dash.
    pub summary: Option<String>,
    pub os: Option<String>,
    pub date: Option<String>,
    pub macro_set: MacroSet,
    /// Canonical headings in source order.
    pub headings: Vec<String>,
    pub chunks: Vec<ManSectionChunk>,
    /// Union of every chunk's cross references.
    pub see_also: Vec<ManRef>,
    /// Set when the file is only a `.so` alias for another page.
    pub alias_target: Option<String>,
    /// Non-fatal parser findings, kept for index diagnostics.
    pub diagnostic_count: usize,
}

impl ManPage {
    pub fn chunk(&self, heading: &str) -> Option<&ManSectionChunk> {
        self.chunks
            .iter()
            .find(|c| c.heading.eq_ignore_ascii_case(heading))
    }

    pub fn flags(&self) -> Vec<&str> {
        let mut out: Vec<&str> = self
            .chunks
            .iter()
            .flat_map(|c| c.flags.iter().map(String::as_str))
            .collect();
        out.sort_unstable();
        out.dedup();
        out
    }
}

/// Chunk identity: which bytes this chunk came from, and where in them.
///
/// `content` is the page's content hash ([`crate::PageGroup::content`]), not
/// its name. Hashing the name was safe only while `resolve` discarded
/// duplicate `(name, section)` pairs before indexing — DESIGN.md §3.4's
/// "honest ids" — and it stopped discarding them, because which of seven
/// `node(1)`s wins is a question only an environment can answer (§10.5).
/// Seven pages named `node(1)` would otherwise hash to one id and silently
/// overwrite each other.
///
/// Two consequences worth stating, because they are the reverse of what the
/// name-derived id gave. Editing a page's prose now *does* change its id,
/// which is correct — the passage is different and its embedding must be —
/// and the stale id is collected by the same `forget_chunks` path that
/// handles a deleted page. And a page that moves without changing, which
/// happens every time Homebrew bumps a version directory, keeps its ids and
/// its vectors.
pub fn chunk_id(content: &str, heading: &str, anchor: &str) -> String {
    let mut hasher = blake3::Hasher::new();
    for part in [content, heading, anchor] {
        hasher.update(part.as_bytes());
        hasher.update(&[0x1f]);
    }
    hasher.finalize().to_hex()[..24].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn section_groups_and_suffixes() {
        assert_eq!(Section::new("3pm").group(), Some(3));
        assert_eq!(Section::new("3pm").suffix(), "pm");
        assert_eq!(Section::new("8").group(), Some(8));
        assert_eq!(Section::new("8").suffix(), "");
        assert_eq!(Section::new("n").group(), None);
        assert_eq!(Section::new("n").suffix(), "n");
        assert!(Section::new("1m").matches_group(1));
        assert!(!Section::new("1m").matches_group(8));
    }

    #[test]
    fn chunk_ids_are_deterministic_and_field_sensitive() {
        let a = chunk_id("content-of-tar", "OPTIONS", "--strip-components");
        assert_eq!(
            a,
            chunk_id("content-of-tar", "OPTIONS", "--strip-components")
        );
        assert_ne!(a, chunk_id("content-of-tar", "OPTIONS", "--format"));
        assert_ne!(
            a,
            chunk_id("content-of-tar", "DESCRIPTION", "--strip-components")
        );
        // Field boundaries are separated, so concatenation cannot collide.
        assert_ne!(chunk_id("ab", "C", ""), chunk_id("a", "bC", ""));
    }

    #[test]
    fn two_pages_of_one_name_but_different_bytes_get_different_ids() {
        // Seven of this host's `node(1)`s differ, and `resolve` no longer
        // discards six of them (DESIGN.md §10.5). An id hashing the name
        // would give all seven the same one, which is the silent overwrite
        // §3.4 describes.
        let v18 = chunk_id("bytes-of-node-18", "OPTIONS", "--experimental-vm-modules");
        let v26 = chunk_id("bytes-of-node-26", "OPTIONS", "--experimental-vm-modules");
        assert_ne!(v18, v26);
    }

    #[test]
    fn one_page_in_two_places_gets_one_id() {
        // The same bytes under a path that moved -- which is every Homebrew
        // version bump. The id, and so the vector, survives it.
        assert_eq!(
            chunk_id("same-bytes", "DESCRIPTION", ""),
            chunk_id("same-bytes", "DESCRIPTION", "")
        );
    }

    #[test]
    fn uris_are_stable() {
        let s = Section::new("8");
        let id = ManPageId {
            name: "mount".into(),
            section: s.clone(),
            path: "/usr/share/man/man8/mount.8".into(),
            content: "bytes-of-mount".into(),
        };
        assert_eq!(id.uri(), "man://8/mount");
        let chunk = ManSectionChunk {
            chunk_id: chunk_id("bytes-of-mount", "EXIT STATUS", ""),
            page_name: "mount".into(),
            section: s,
            heading: "EXIT STATUS".into(),
            heading_raw: "EXIT STATUS".into(),
            flags: vec![],
            flag_entries: vec![],
            body: String::new(),
            see_also: vec![],
        };
        assert_eq!(chunk.uri(), "man://8/mount/EXIT_STATUS");
    }
}
