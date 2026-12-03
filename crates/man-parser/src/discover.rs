//! Finding the man pages on a host.
//!
//! Section numbers come from the filename, not from a fixed `1..=8` list: a
//! real host carries `3pm`, `3tcl`, `3x`, `1m` and `n` as well, and about half
//! its pages live outside `/usr/share/man` (Homebrew, the Xcode SDK, language
//! toolchains).

use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};

use crate::model::Section;

/// One discovered page file, before parsing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManFile {
    pub path: PathBuf,
    /// The manual root this page was found under.
    pub root: PathBuf,
    pub name: String,
    pub section: Section,
    pub size: u64,
    /// Seconds since the Unix epoch, for incremental reindexing.
    pub mtime: i64,
}

impl ManFile {
    /// Content hash, for the case where mtime moved but bytes did not.
    pub fn content_hash(&self) -> std::io::Result<String> {
        let bytes = std::fs::read(&self.path)?;
        Ok(blake3::hash(&bytes).to_hex()[..24].to_string())
    }

    /// Cheap staleness check against a previously indexed `(size, mtime)`.
    pub fn looks_unchanged(&self, size: u64, mtime: i64) -> bool {
        self.size == size && self.mtime == mtime
    }
}

/// Manual roots to index, in priority order.
///
/// `explicit` wins; otherwise `MANPATH`, then whatever `manpath(1)` reports,
/// then platform defaults. Only existing directories are returned.
pub fn man_roots(explicit: &[PathBuf]) -> Vec<PathBuf> {
    let candidates: Vec<PathBuf> = if !explicit.is_empty() {
        explicit.to_vec()
    } else if let Some(from_env) = env_manpath() {
        from_env
    } else if let Some(from_cmd) = manpath_command() {
        from_cmd
    } else {
        default_roots()
    };

    let mut seen = Vec::new();
    for path in candidates {
        let resolved = path.canonicalize().unwrap_or(path);
        if resolved.is_dir() && !seen.contains(&resolved) {
            seen.push(resolved);
        }
    }
    seen
}

fn env_manpath() -> Option<Vec<PathBuf>> {
    let raw = std::env::var_os("MANPATH")?;
    let parsed = split_paths(&raw.to_string_lossy());
    (!parsed.is_empty()).then_some(parsed)
}

fn manpath_command() -> Option<Vec<PathBuf>> {
    let out = Command::new("manpath").output().ok()?;
    if !out.status.success() {
        return None;
    }
    let parsed = split_paths(&String::from_utf8_lossy(&out.stdout));
    (!parsed.is_empty()).then_some(parsed)
}

fn split_paths(raw: &str) -> Vec<PathBuf> {
    raw.trim()
        .split(':')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .collect()
}

fn default_roots() -> Vec<PathBuf> {
    [
        "/usr/share/man",
        "/usr/local/share/man",
        "/opt/homebrew/share/man",
    ]
    .iter()
    .map(PathBuf::from)
    .collect()
}

/// Walk every root and return the page files found under it.
///
/// Symlinks are followed, because Homebrew publishes pages as symlinks into
/// the Cellar.
///
/// A file is returned once per `(name, section)` it is published under, not
/// once per file. The manual has always used links to give one page several
/// names — `slogin.1 -> ssh.1`, `tar.1 -> bsdtar.1`, `ldapadd.1 ->
/// ldapmodify.1`, `nano.1 -> pico.1` — and `man ssh` and `man slogin` are
/// both expected to work, so both are pages.
///
/// Keying this on the real path alone, as it was, kept exactly one arbitrary
/// name per file: whichever `readdir` happened to return first. This host
/// ended up with `slogin(1)` and no `ssh(1)`, `pico(1)` and no `nano(1)`,
/// `bsdtar(1)` and no `tar(1)`, and no `bzip2(1)` at all — fifteen missing
/// names in `/usr/share/man/man1` alone, and the loss was silent because
/// nothing failed to parse. See DESIGN.md §3.6.
pub fn discover(roots: &[PathBuf]) -> Vec<ManFile> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();

    for root in roots {
        for entry in walkdir::WalkDir::new(root)
            .follow_links(true)
            .max_depth(3)
            .into_iter()
            .filter_map(Result::ok)
        {
            if !entry.file_type().is_file() {
                continue;
            }
            let path = entry.path();
            let Some(file_name) = path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            let Some((name, section)) = parse_file_name(file_name) else {
                continue;
            };
            // The same bytes reached twice under the same name is one page;
            // reached under two names it is two, which is the point above.
            let real = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
            if !seen.insert((name.clone(), section.as_str().to_string(), real)) {
                continue;
            }
            let Ok(meta) = entry.metadata() else { continue };
            out.push(ManFile {
                path: path.to_path_buf(),
                root: root.clone(),
                name,
                section,
                size: meta.len(),
                mtime: mtime_secs(&meta),
            });
        }
    }
    out
}

/// One page of the manual, and every name it answers to.
///
/// A manual has two independent notions of "the same page", and conflating
/// them is how `ssh(1)` went missing (§3.6):
///
/// - **Aliases.** One file published under several names, by symlink:
///   `slogin.1 -> ssh.1`, `tar.1 -> bsdtar.1`. `man ssh` and `man slogin`
///   must both work, and both are this page.
/// - **Shadowing.** Several files published under one name, one per toolchain
///   on the `MANPATH`: eight copies of `node(1)`. `man node` shows exactly
///   one, so the index holds exactly one.
///
/// A group is the first sense; [`resolve`] applies the second between groups.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PageGroup {
    /// The file to parse. One per group, because the names share bytes —
    /// which is also why this is cheaper than parsing every name.
    pub file: ManFile,
    /// Every `(name, section)` this page answers to, in manpath order,
    /// `file`'s own included. Never empty.
    pub names: Vec<(String, Section)>,
}

impl PageGroup {
    /// The name this page calls itself, given the title it declares.
    ///
    /// A page states its own name in `.Dt`/`.TH`, which is the only
    /// authority worth trusting: `slogin.1` and `ssh.1` both declare
    /// `SSH`, and `tar.1` and `bsdtar.1` both declare `TAR`. Matching is
    /// case-insensitive because the declaration is conventionally upper
    /// case (`SSH`) and the filename is not (`ssh.1`) — but the *filename's*
    /// case is what is returned, so `DBI(3pm)` stays `DBI` and does not
    /// become `dbi`.
    ///
    /// Falls back to the first name in manpath order when the page declares
    /// no title, or declares one that is none of its own names.
    pub fn canonical(&self, title: Option<&str>) -> (String, Section) {
        if let Some(title) = title {
            let declared = title.trim();
            if let Some(found) = self
                .names
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case(declared))
            {
                return found.clone();
            }
        }
        self.names
            .first()
            .cloned()
            .unwrap_or_else(|| (self.file.name.clone(), self.file.section.clone()))
    }
}

/// Group discovered files into pages: aliases together, shadowed copies out.
///
/// Walks in manpath order, so the first file to claim a `(name, section)`
/// keeps it and later copies are shadowed, exactly as `man(1)` resolves them.
pub fn resolve(files: Vec<ManFile>) -> Vec<PageGroup> {
    let mut claimed: std::collections::HashSet<(String, String)> =
        std::collections::HashSet::with_capacity(files.len());
    let mut by_file: std::collections::HashMap<PathBuf, usize> =
        std::collections::HashMap::with_capacity(files.len());
    let mut groups: Vec<PageGroup> = Vec::new();

    for file in files {
        // Shadowing: a name belongs to the first root that supplies it.
        if !claimed.insert((file.name.clone(), file.section.as_str().to_string())) {
            continue;
        }
        let real = file
            .path
            .canonicalize()
            .unwrap_or_else(|_| file.path.clone());
        let name = (file.name.clone(), file.section.clone());
        match by_file.entry(real) {
            std::collections::hash_map::Entry::Occupied(slot) => {
                groups[*slot.get()].names.push(name);
            }
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert(groups.len());
                groups.push(PageGroup {
                    file,
                    names: vec![name],
                });
            }
        }
    }
    groups
}

fn mtime_secs(meta: &std::fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or_default()
}

/// Compression suffixes a manual tree may use. libmandoc decodes these itself,
/// so they only need stripping to recover the section.
const COMPRESSION_SUFFIXES: &[&str] = &[".gz", ".zst", ".bz2", ".xz", ".lzma", ".Z"];

/// Split a page filename into `(name, section)`.
///
/// `ssh.1` → `("ssh", 1)`, `ssh_config.5.gz` → `("ssh_config", 5)`,
/// `dbiprof5.34.1` → `("dbiprof5.34", 1)`, `Tcl.n` → `("Tcl", n)`.
/// Returns `None` for index files and anything without a section suffix.
pub fn parse_file_name(file_name: &str) -> Option<(String, Section)> {
    let mut stem = file_name;
    for suffix in COMPRESSION_SUFFIXES {
        if let Some(stripped) = stem.strip_suffix(suffix) {
            stem = stripped;
            break;
        }
    }
    let (name, section) = stem.rsplit_once('.')?;
    if name.is_empty() || !is_section(section) {
        return None;
    }
    Some((name.to_string(), Section::new(section)))
}

/// A section suffix is a digit followed by an optional qualifier (`3pm`,
/// `1m`), or one of the traditional alphabetic sections.
fn is_section(candidate: &str) -> bool {
    if candidate.is_empty() || candidate.len() > 6 {
        return false;
    }
    let mut chars = candidate.chars();
    let first = chars.next().unwrap();
    if first.is_ascii_digit() {
        return chars.all(|c| c.is_ascii_alphanumeric());
    }
    matches!(candidate, "n" | "l" | "o" | "p")
}

/// Whether a path sits under one of `roots`, for `.so` include containment.
pub fn is_within(path: &Path, roots: &[PathBuf]) -> bool {
    roots.iter().any(|root| path.starts_with(root))
}

#[cfg(test)]
mod tests {

    #[test]
    fn a_page_published_under_several_names_is_several_pages() {
        // `slogin.1 -> ssh.1` is how the manual has always given one page two
        // names, and `man slogin` and `man ssh` both work. Keying the walk on
        // the real path alone kept whichever name readdir returned first, so
        // this host had slogin(1) and no ssh(1) at all.
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().join("man");
        let man1 = root.join("man1");
        std::fs::create_dir_all(&man1).expect("mkdir");
        std::fs::write(man1.join("ssh.1"), ".Dd now\n.Dt SSH 1\n").expect("write");
        std::os::unix::fs::symlink("ssh.1", man1.join("slogin.1")).expect("symlink");

        let found = super::discover(std::slice::from_ref(&root));
        let mut names: Vec<&str> = found.iter().map(|file| file.name.as_str()).collect();
        names.sort_unstable();
        assert_eq!(names, ["slogin", "ssh"], "{found:?}");

        // And the same file reached twice under the *same* name is still one
        // page, which is what the dedupe is for: Homebrew publishes every
        // page as a symlink into the Cellar, reachable from two roots.
        let second = temp.path().join("also");
        std::fs::create_dir_all(second.join("man1")).expect("mkdir");
        std::os::unix::fs::symlink(man1.join("ssh.1"), second.join("man1/ssh.1")).expect("symlink");
        let found = super::discover(&[root, second]);
        let sshs = found.iter().filter(|file| file.name == "ssh").count();
        assert_eq!(sshs, 1, "one name, one real file, one page: {found:?}");
    }

    #[test]
    fn resolving_keeps_the_first_copy_in_manpath_order() {
        let files = vec![
            file("/opt/homebrew/share/man", "node", "1"),
            file("/usr/share/man", "node", "1"),
            file("/usr/share/man", "node", "3"),
            file("/usr/local/share/man", "node", "1"),
        ];
        let kept = super::resolve(files);
        // One node(1) — Homebrew's, because it came first — and node(3),
        // which is a different page, not a duplicate.
        assert_eq!(kept.len(), 2, "{kept:?}");
        assert_eq!(kept[0].file.root, PathBuf::from("/opt/homebrew/share/man"));
        assert_eq!(kept[1].file.section.as_str(), "3");
        assert_eq!(kept[0].names.len(), 1, "shadowed copies are not aliases");
    }

    #[test]
    fn aliases_group_into_one_page_and_shadowed_copies_do_not() {
        let temp = tempfile::tempdir().expect("tempdir");
        let first = temp.path().join("first/man1");
        let second = temp.path().join("second/man1");
        std::fs::create_dir_all(&first).expect("mkdir");
        std::fs::create_dir_all(&second).expect("mkdir");
        // One file, three names: the manual's own way of aliasing.
        std::fs::write(first.join("ssh.1"), ".Dt SSH 1\n").expect("write");
        std::os::unix::fs::symlink("ssh.1", first.join("slogin.1")).expect("symlink");
        std::os::unix::fs::symlink("ssh.1", first.join("slogin2.1")).expect("symlink");
        // A second, unrelated ssh(1) further down the manpath: shadowed.
        std::fs::write(second.join("ssh.1"), ".Dt SSH 1\nother\n").expect("write");

        let roots = vec![temp.path().join("first"), temp.path().join("second")];
        let groups = super::resolve(super::discover(&roots));
        assert_eq!(
            groups.len(),
            1,
            "one page, not three and not four: {groups:?}"
        );
        let mut names: Vec<&str> = groups[0]
            .names
            .iter()
            .map(|(name, _)| name.as_str())
            .collect();
        names.sort_unstable();
        assert_eq!(names, ["slogin", "slogin2", "ssh"]);
    }

    #[test]
    fn a_page_is_canonically_the_name_it_declares() {
        let group = super::PageGroup {
            file: file("/usr/share/man", "slogin", "1"),
            names: vec![
                ("slogin".to_string(), crate::Section::new("1")),
                ("ssh".to_string(), crate::Section::new("1")),
            ],
        };
        // `slogin.1` is a symlink to `ssh.1`, which declares `.Dt SSH 1`, so
        // the page is ssh(1) however the walk happened to reach it.
        assert_eq!(group.canonical(Some("SSH")).0, "ssh");
        // The filename's case wins, so DBI(3pm) does not become dbi(3pm).
        let dbi = super::PageGroup {
            file: file("/usr/share/man", "DBI", "3pm"),
            names: vec![("DBI".to_string(), crate::Section::new("3pm"))],
        };
        assert_eq!(dbi.canonical(Some("DBI")).0, "DBI");
        // No title, or a title that is none of its names: first wins.
        assert_eq!(group.canonical(None).0, "slogin");
        assert_eq!(group.canonical(Some("SOMETHING ELSE")).0, "slogin");
    }

    #[test]
    fn resolving_a_corpus_with_no_duplicates_changes_nothing() {
        let files = vec![
            file("/usr/share/man", "tar", "1"),
            file("/usr/share/man", "gzip", "1"),
        ];
        let kept = super::resolve(files.clone());
        assert_eq!(kept.len(), files.len());
    }

    fn file(root: &str, name: &str, section: &str) -> super::ManFile {
        super::ManFile {
            path: PathBuf::from(root).join(format!("man{section}/{name}.{section}")),
            root: PathBuf::from(root),
            name: name.to_string(),
            section: crate::Section::new(section),
            size: 0,
            mtime: 0,
        }
    }
    use super::*;

    #[test]
    fn parses_ordinary_names() {
        assert_eq!(
            parse_file_name("ssh.1"),
            Some(("ssh".into(), Section::new("1")))
        );
        assert_eq!(
            parse_file_name("ssh_config.5"),
            Some(("ssh_config".into(), Section::new("5")))
        );
        assert_eq!(
            parse_file_name("mount.8.gz"),
            Some(("mount".into(), Section::new("8")))
        );
    }

    #[test]
    fn parses_qualified_and_alphabetic_sections() {
        assert_eq!(
            parse_file_name("DBI.3pm"),
            Some(("DBI".into(), Section::new("3pm")))
        );
        assert_eq!(
            parse_file_name("Tcl.n"),
            Some(("Tcl".into(), Section::new("n")))
        );
        assert_eq!(
            parse_file_name("sccs.1m"),
            Some(("sccs".into(), Section::new("1m")))
        );
    }

    #[test]
    fn keeps_dots_inside_the_page_name() {
        // Perl ships versioned pages; the version is part of the name.
        assert_eq!(
            parse_file_name("dbiprof5.34.1"),
            Some(("dbiprof5.34".into(), Section::new("1")))
        );
        assert_eq!(
            parse_file_name("systemd.unit.5"),
            Some(("systemd.unit".into(), Section::new("5")))
        );
    }

    #[test]
    fn rejects_non_pages() {
        for bad in [
            "whatis",
            "mandoc.db",
            ".DS_Store",
            "index.cache",
            "README.md",
            "foo.",
            ".1",
        ] {
            assert_eq!(parse_file_name(bad), None, "{bad} should not parse");
        }
    }

    #[test]
    fn man_roots_prefers_explicit_paths() {
        let explicit = vec![PathBuf::from("/usr/share/man")];
        let roots = man_roots(&explicit);
        assert_eq!(roots.len(), 1);
        assert!(roots[0].ends_with("man"));
    }
}
