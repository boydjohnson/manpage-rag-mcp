//! Parse roff / mdoc man pages into structured, chunked records.
//!
//! The roff work itself is delegated to [`libmandoc_rs`], a safe boundary
//! around a pinned copy of libmandoc: it handles both macro packages, `tbl`,
//! `eqn`, page-defined macros, gzip and zstd. This crate owns everything above
//! that — section canonicalization, roff escape decoding for `man(7)`, flag
//! and cross-reference extraction, and the chunk model the index stores.
//!
//! ```no_run
//! let roots = man_parser::man_roots(&[]);
//! let parser = man_parser::ManParser::new();
//! for file in man_parser::discover(&roots) {
//!     if let Ok(page) = parser.parse(&file) {
//!         println!("{} -> {:?}", page.id, page.headings);
//!     }
//! }
//! ```

pub mod discover;
pub mod flags;
pub mod headings;
pub mod model;
pub mod page;
pub mod roff;

pub use discover::{ManFile, PageGroup, discover, man_roots, parse_file_name, resolve};
pub use model::{
    FlagEntry, MacroSet, ManPage, ManPageId, ManRef, ManSectionChunk, Section, chunk_id,
};

use std::path::{Path, PathBuf};

use libmandoc_rs::{IncludePolicy, ParseOptions, Parser};

/// What went wrong reading or parsing one page.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Parse(#[from] libmandoc_rs::ParseError),
    #[error("{path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("{0}: filename carries no manual section")]
    NotAManPage(PathBuf),
}

/// Parses pages into [`ManPage`] records.
#[derive(Debug, Clone)]
pub struct ManParser {
    /// Roots that `.so` includes may resolve within. Empty means includes are
    /// resolved relative to the including file's own manual root.
    include_roots: Vec<PathBuf>,
    /// Whether the manual tree is the host's own.
    trusted_tree: bool,
}

impl Default for ManParser {
    fn default() -> Self {
        Self {
            include_roots: Vec::new(),
            trusted_tree: true,
        }
    }
}

impl ManParser {
    pub fn new() -> Self {
        Self::default()
    }

    /// Restrict `.so` include resolution to these roots.
    pub fn with_include_roots(mut self, roots: Vec<PathBuf>) -> Self {
        self.include_roots = roots;
        self
    }

    /// Treat the manual tree as untrusted input.
    ///
    /// `.so` includes are then confined to the page's own manual root and may
    /// not traverse symlinks out of it. That is the right policy for a tree
    /// from elsewhere — a container image, an uploaded tarball — and the wrong
    /// one for the host's own manual pages, where roughly a thousand pages are
    /// `.so` aliases and Homebrew publishes every page as a symlink.
    pub fn untrusted(mut self) -> Self {
        self.trusted_tree = false;
        self
    }

    /// Parse a discovered page file.
    ///
    /// `.so` alias pages — `umask.1` is one line pointing at `builtin.1` —
    /// resolve the way `man(1)` resolves them. About 1000 of this host's pages
    /// are aliases, 150 of them pointing outside their own manual root, so an
    /// alias that cannot be resolved is still recorded as an alias edge rather
    /// than returned as an empty page.
    pub fn parse(&self, file: &ManFile) -> Result<ManPage, Error> {
        self.parse_as(file, None)
    }

    /// Parse an alias group as one page, under the name the page declares.
    ///
    /// `slogin.1` is a symlink to `ssh.1`, and whichever of the two the walk
    /// reached first is an accident of `readdir`. The page itself is not
    /// ambiguous: it declares `.Dt SSH 1`, so it is ssh(1), and the other
    /// names are aliases of it.
    ///
    /// The name has to be settled here rather than corrected afterwards,
    /// because every `chunk_id` and `entry_id` hashes it. Renaming a page
    /// after lowering would mean recomputing ids from anchors the chunks no
    /// longer carry — so the title is read off the parsed document before
    /// anything is lowered, and nothing is parsed or lowered twice.
    pub fn parse_group(&self, group: &PageGroup) -> Result<ManPage, Error> {
        self.parse_as(&group.file, Some(group))
    }

    fn parse_as(&self, file: &ManFile, group: Option<&PageGroup>) -> Result<ManPage, Error> {
        let root = self
            .include_roots
            .iter()
            .find(|r| file.path.starts_with(r))
            .cloned()
            .unwrap_or_else(|| file.root.clone());

        let parser = Parser::new(ParseOptions {
            includes: if self.trusted_tree {
                IncludePolicy::SourceTree
            } else {
                IncludePolicy::Root(root)
            },
            ..Default::default()
        });
        let report = parser.parse_file(&file.path)?;
        let (name, section) = match group {
            Some(group) => {
                let declared = report.document.metadata.title.as_deref().map(roff::decode);
                group.canonical(declared.as_deref())
            }
            None => (file.name.clone(), file.section.clone()),
        };
        let id = ManPageId {
            name,
            section,
            path: file.path.clone(),
        };
        let mut page = page::lower(&report.document, id, report.diagnostics.len());

        if page.chunks.is_empty() && page.alias_target.is_none() {
            page.alias_target = alias_target(&file.path);
        }
        Ok(page)
    }

    /// Parse a page by path, taking its name and section from the filename.
    pub fn parse_path(&self, path: impl AsRef<Path>) -> Result<ManPage, Error> {
        let path = path.as_ref();
        let file_name = path
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| Error::NotAManPage(path.to_path_buf()))?;
        let (name, section) =
            parse_file_name(file_name).ok_or_else(|| Error::NotAManPage(path.to_path_buf()))?;
        let meta = std::fs::metadata(path).map_err(|source| Error::Io {
            path: path.to_path_buf(),
            source,
        })?;
        let root = path
            .parent()
            .and_then(Path::parent)
            .unwrap_or(path)
            .to_path_buf();
        self.parse(&ManFile {
            path: path.to_path_buf(),
            root,
            name,
            section,
            size: meta.len(),
            mtime: 0,
        })
    }

    /// Parse roff source held in memory, for tests and for callers that own
    /// their own transport.
    pub fn parse_source(&self, name: &str, section: &str, source: &str) -> Result<ManPage, Error> {
        let logical = PathBuf::from(format!("{name}.{section}"));
        let parser = Parser::new(ParseOptions {
            includes: IncludePolicy::Deny,
            ..Default::default()
        });
        let report = parser.parse_bytes(&logical, source.as_bytes())?;
        let id = ManPageId {
            name: name.to_string(),
            section: Section::new(section),
            path: logical,
        };
        Ok(page::lower(&report.document, id, report.diagnostics.len()))
    }
}

/// Read the `.so` target out of an alias page.
///
/// Used only when a page produced nothing, so the cost falls on the handful of
/// aliases whose target could not be resolved rather than on every page.
fn alias_target(path: &Path) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    // Aliases are a line or two; anything larger is a page that is empty for
    // some other reason, and reading it would be wasted work.
    if bytes.len() > 4096 {
        return None;
    }
    let text = std::str::from_utf8(&bytes).ok()?;
    text.lines()
        .map(str::trim)
        .rfind(|line| !line.is_empty() && !line.starts_with(r#".\""#))
        .and_then(|line| line.strip_prefix(".so "))
        .map(|target| target.trim().to_string())
}
