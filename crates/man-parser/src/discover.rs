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
    fold_identical_content(fold_includes(groups, by_file))
}

/// Fold groups whose files hold the same bytes into one page with every name.
///
/// The two folds above catch a page reached twice through one file: a symlink
/// (one inode) or a `.so` stub (one include target). Neither sees two
/// *separate* files that happen to hold identical bytes, and DESIGN.md §10.5
/// measures 4,554 of this host's 20,491 pages doing exactly that — 22.2%,
/// larger than the `.so` fold. It is how several projects document a family
/// of functions: ncurses ships 117 `*_sp` pages in `3x`, the RPC `auth*`
/// family is 64, and there are four more in Tcl.
///
/// Folding them is not only storage. The per-page cap cannot help when the
/// duplicates *are* different pages, so a query matching one of those
/// families could return six hits carrying one text. Afterwards it returns
/// one page answering to 117 names.
///
/// This also restores what §3.4 relies on. A `chunk_id` hashes
/// `(name, section, heading, anchor)` and no path, so two pages with the same
/// content under the same name produce identical ids and silently overwrite
/// each other. Resolving duplicates first is what makes that safe, and
/// "duplicate" now means what it says rather than "reached through one file".
fn fold_identical_content(groups: Vec<PageGroup>) -> Vec<PageGroup> {
    // Size first, and hash only where a size repeats. Most files have a size
    // nothing else shares, so this reads a fraction of the corpus rather than
    // all of it — discovery is not the place to add a full read pass.
    let mut by_size: std::collections::HashMap<u64, Vec<usize>> = std::collections::HashMap::new();
    for (at, group) in groups.iter().enumerate() {
        by_size.entry(group.file.size).or_default().push(at);
    }

    let mut moved: Vec<Option<usize>> = vec![None; groups.len()];
    for (_, candidates) in by_size {
        if candidates.len() < 2 {
            continue;
        }
        let mut owners: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
        for at in candidates {
            let Ok(hash) = groups[at].file.content_hash() else {
                continue;
            };
            match owners.get(&hash).copied() {
                Some(owner) => moved[at] = Some(owner),
                None => {
                    owners.insert(hash, at);
                }
            }
        }
    }

    // Names move in group order, which is manpath order, so the surviving
    // group's own name stays first and `canonical` still picks the page the
    // document declares.
    let mut folded = groups;
    for at in 0..folded.len() {
        let Some(owner) = moved[at] else { continue };
        let names = std::mem::take(&mut folded[at].names);
        folded[owner].names.extend(names);
    }
    folded
        .into_iter()
        .zip(moved)
        .filter_map(|(group, moved)| moved.is_none().then_some(group))
        .collect()
}

/// Fold `.so` stub pages into the page they include.
///
/// A stub is a page whose whole content is `.so man5/passwd.5`, and it is the
/// other way the manual aliases a page — the first being a symlink, which
/// §3.7 already folds by inode. Left alone, the two mechanisms behave
/// completely differently: a symlinked name costs nothing, while a `.so`
/// name is parsed as a page of its own and comes out holding a **copy** of
/// its target's text. On this host that was 3,665 pages, 26,870 chunks and
/// 8,120 flag entries — 15.8% of the corpus — and `dirent(5)` carried
/// `dir(5)`'s five chunks byte for byte, under a different name, where they
/// compete with the original for the same query.
///
/// Two shapes come out of it:
///
/// - the target is a page this walk already found, so the stub's name joins
///   that group and the stub stops being a page;
/// - the target is a real file *outside* every manual root — 79 pages on this
///   host point into `/System/Library/Filesystems/acfs.fs/...` with four
///   `..` — so the group keeps the stub's name and parses the target instead.
///   Those pages were empty before, and they are 19 KB each.
///
/// A stub whose target cannot be found is left exactly as it was, to be
/// recorded as an [`crate::ManPage::alias_target`] edge.
fn fold_includes(
    mut groups: Vec<PageGroup>,
    mut by_file: std::collections::HashMap<PathBuf, usize>,
) -> Vec<PageGroup> {
    // Resolve first and mutate after, because a stub may point at a group
    // this loop has not reached and `by_file` grows as out-of-tree targets
    // are adopted.
    // `moved[at]` is where a folded group's names went, so a stub that
    // sources another stub lands on the page at the end of the chain rather
    // than on a group that is itself about to be dropped. Whether that
    // happens at all depends only on the order this loop reaches them in,
    // which is the kind of bug that would show up as one missing alias on
    // one host.
    let mut moved: Vec<Option<usize>> = vec![None; groups.len()];
    for at in 0..groups.len() {
        let Some(target) = so_target(&groups[at].file.path) else {
            continue;
        };
        let Some(target) = resolve_include(&groups[at].file, &target) else {
            continue;
        };
        match by_file.get(&target).copied() {
            Some(owner) if owner == at => {}
            Some(owner) => {
                let mut owner = owner;
                while let Some(next) = moved[owner] {
                    owner = next;
                }
                if owner == at {
                    // A cycle of stubs. Nothing sources a page here, so
                    // leave this one as the page the cycle resolves to.
                    continue;
                }
                // The names move; the stub's own group goes away. Taking the
                // names rather than cloning keeps manpath order and leaves
                // nothing behind to index twice.
                let names = std::mem::take(&mut groups[at].names);
                groups[owner].names.extend(names);
                moved[at] = Some(owner);
            }
            None => {
                // Out of tree. Parse the target under the stub's names, and
                // claim it, so a second stub pointing at the same file joins
                // this group rather than parsing it again.
                if let Ok(meta) = std::fs::metadata(&target) {
                    groups[at].file.size = meta.len();
                    groups[at].file.mtime = mtime_secs(&meta);
                    groups[at].file.path = target.clone();
                    by_file.insert(target, at);
                }
            }
        }
    }

    let mut kept = Vec::with_capacity(groups.len());
    for (group, moved) in groups.into_iter().zip(moved) {
        if moved.is_none() {
            kept.push(group);
        }
    }
    kept
}

/// Where a `.so` argument points, or `None` when nothing is there.
///
/// `man(1)` runs with the manual root as its working directory, so a `.so`
/// path is written relative to that root — `man5/passwd.5`. The root is tried
/// first for that reason, and the page's own directory second, because the
/// stubs that point outside the tree count their `..` from where the stub
/// sits.
fn resolve_include(file: &ManFile, target: &str) -> Option<PathBuf> {
    let target = Path::new(target);
    if target.is_absolute() {
        return target.canonicalize().ok().filter(|path| path.is_file());
    }
    let dir = file.path.parent();
    [Some(file.root.as_path()), dir]
        .into_iter()
        .flatten()
        .map(|base| base.join(target))
        .find_map(|candidate| {
            candidate
                .canonicalize()
                .ok()
                .filter(|path| path.is_file() && path != &file.path)
        })
}

/// Whether a roff line is a comment.
///
/// The syntax is `.\"` — a control character, an escaped quote — and `'\"`
/// in its apostrophe form. Matching on `."` instead quietly misses the 88
/// pages here that carry an SPDX header above their `.so` line, every one of
/// them a stub that would then have been indexed as an empty page.
fn is_comment(line: &str) -> bool {
    let Some(rest) = line.strip_prefix(['.', '\'']) else {
        return false;
    };
    rest.starts_with("\\\"") || rest.starts_with('"')
}

/// The `.so` target of a page that is nothing but a `.so` line.
///
/// Reads at most 4 KiB: a stub is a line or two, and anything larger is a
/// page that includes something as well as saying something, which is not an
/// alias and must not be folded into its target.
pub(crate) fn so_target(path: &Path) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    if meta.len() > 4096 {
        return None;
    }
    let text = std::fs::read_to_string(path).ok()?;
    let mut lines = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !is_comment(line));
    let target = lines.next()?.strip_prefix(".so ")?.trim().to_string();
    // Exactly one directive. A page with a `.so` and then its own prose is
    // not a stub, and folding it would lose whatever it says.
    lines.next().is_none().then_some(target)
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

    #[test]
    fn a_dot_so_stub_is_a_name_for_its_target_not_a_page() {
        // `dirent.5` is one line: `.so man5/dir.5`. Parsed as a page of its
        // own it comes out holding dir(5)'s text word for word, under another
        // name, competing with the original for every query that matches it.
        // 3,665 pages of this host were that, 15.8% of its chunks.
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().join("man");
        let man5 = root.join("man5");
        std::fs::create_dir_all(&man5).expect("mkdir");
        std::fs::write(
            man5.join("dir.5"),
            ".Dd now\n.Dt DIR 5\n.Sh NAME\n.Nm dir\n",
        )
        .expect("write");
        std::fs::write(man5.join("dirent.5"), ".so man5/dir.5\n").expect("write");

        let groups = super::resolve(super::discover(std::slice::from_ref(&root)));
        assert_eq!(groups.len(), 1, "one page, two names: {groups:?}");
        let mut names: Vec<&str> = groups[0].names.iter().map(|(n, _)| n.as_str()).collect();
        names.sort_unstable();
        assert_eq!(names, ["dir", "dirent"]);
        assert!(
            groups[0].file.path.ends_with("dir.5"),
            "the file parsed is the target: {:?}",
            groups[0].file.path
        );
    }

    #[test]
    fn a_stub_pointing_outside_every_root_is_parsed_from_where_it_points() {
        // 79 pages on this host are a `.so` into
        // `/System/Library/Filesystems/acfs.fs/...`, four `..` up and out of
        // the manual tree. The target is a real 19 KB page; the stub was
        // indexed as an empty one. Two stubs onto the same target must also
        // become one page, or the file would be parsed and stored twice.
        let temp = tempfile::tempdir().expect("tempdir");
        let elsewhere = temp.path().join("elsewhere");
        std::fs::create_dir_all(&elsewhere).expect("mkdir");
        std::fs::write(
            elsewhere.join("snfs.cfg.5"),
            ".Dd now\n.Dt SNFS.CFG 5\n.Sh NAME\n.Nm snfs.cfg\n",
        )
        .expect("write");

        let root = temp.path().join("man");
        let man5 = root.join("man5");
        std::fs::create_dir_all(&man5).expect("mkdir");
        std::fs::write(man5.join("snfs.cfg.5"), ".so ../elsewhere/snfs.cfg.5\n").expect("write");
        std::fs::write(man5.join("snfs_config.5"), ".so ../elsewhere/snfs.cfg.5\n").expect("write");

        let groups = super::resolve(super::discover(std::slice::from_ref(&root)));
        assert_eq!(groups.len(), 1, "{groups:?}");
        assert!(
            groups[0].file.path.ends_with("elsewhere/snfs.cfg.5"),
            "{:?}",
            groups[0].file.path
        );
        assert_eq!(groups[0].names.len(), 2, "{:?}", groups[0].names);
        // And the size is the target's, not the stub's, or the incremental
        // reindex would compare a fingerprint against the wrong file.
        assert!(groups[0].file.size > 20, "{:?}", groups[0].file);
    }

    #[test]
    fn a_page_that_includes_and_also_speaks_is_not_a_stub() {
        // `.so` is an include directive, not only an alias mechanism. A page
        // that pulls in a common section and then says something of its own
        // must stay its own page: folding it into the target would publish
        // the target under this page's name and lose every word it added.
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().join("man");
        let man1 = root.join("man1");
        std::fs::create_dir_all(&man1).expect("mkdir");
        std::fs::write(man1.join("common.1"), ".Dd now\n.Dt COMMON 1\n").expect("write");
        std::fs::write(
            man1.join("speaks.1"),
            ".so man1/common.1\n.Sh DESCRIPTION\nIts own words.\n",
        )
        .expect("write");

        let groups = super::resolve(super::discover(std::slice::from_ref(&root)));
        assert_eq!(groups.len(), 2, "{groups:?}");
    }

    #[test]
    fn a_stub_whose_target_is_missing_stays_a_page() {
        // Left as a page so that parsing records the dangling include as an
        // alias edge. Folding it into nothing would delete the only trace
        // that the manual claims this name exists.
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().join("man");
        let man1 = root.join("man1");
        std::fs::create_dir_all(&man1).expect("mkdir");
        std::fs::write(man1.join("gone.1"), ".so man1/nowhere.1\n").expect("write");

        let groups = super::resolve(super::discover(std::slice::from_ref(&root)));
        assert_eq!(groups.len(), 1, "{groups:?}");
        assert!(groups[0].file.path.ends_with("gone.1"));
    }

    #[test]
    fn a_stub_under_a_licence_header_is_still_a_stub() {
        // The 88 c-ares pages here are written this way, and a comment test
        // that matched `."` rather than roff's `.\"` read the SPDX line as
        // content and left every one of them in the index as an empty page.
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().join("man");
        let man3 = root.join("man3");
        std::fs::create_dir_all(&man3).expect("mkdir");
        std::fs::write(
            man3.join("ares_dns_rr.3"),
            ".TH ARES_DNS_RR 3\n.SH NAME\nares_dns_rr \\- resource records\n",
        )
        .expect("write");
        std::fs::write(
            man3.join("ares_dns_parse.3"),
            ".\\\" Copyright (C) 2023 The c-ares project\n\
             .\\\" SPDX-License-Identifier: MIT\n\
             .so man3/ares_dns_rr.3\n",
        )
        .expect("write");

        let groups = super::resolve(super::discover(std::slice::from_ref(&root)));
        assert_eq!(groups.len(), 1, "{groups:?}");
        let mut names: Vec<&str> = groups[0]
            .names
            .iter()
            .map(|(name, _)| name.as_str())
            .collect();
        names.sort_unstable();
        assert_eq!(names, ["ares_dns_parse", "ares_dns_rr"]);
    }

    #[test]
    fn a_chain_of_stubs_reaches_the_page_at_its_end() {
        // `head` sources `tail`, which sources the page. Whether folding
        // `head` lands on a group that has already moved depends on which of
        // the two the directory walk reached first — and that order is the
        // filesystem's, not something a test can arrange by creating the
        // files in a chosen order. So the groups are handed to the fold
        // directly, in the order that is hostile: `tail` has already folded
        // into the page by the time `head` is reached, and following the
        // chain is the only thing that keeps `head`'s name from landing on a
        // group that is about to be dropped.
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().join("man");
        let man1 = root.join("man1");
        std::fs::create_dir_all(&man1).expect("mkdir");
        std::fs::write(
            man1.join("page.1"),
            ".TH PAGE 1\n.SH NAME\npage \\- a page\n",
        )
        .expect("write");
        std::fs::write(man1.join("tail.1"), ".so man1/page.1\n").expect("write");
        std::fs::write(man1.join("head.1"), ".so man1/tail.1\n").expect("write");

        let group = |name: &str| {
            let path = man1.join(format!("{name}.1"));
            PageGroup {
                file: ManFile {
                    size: std::fs::metadata(&path).expect("metadata").len(),
                    path,
                    root: root.clone(),
                    name: name.to_string(),
                    section: Section::new("1"),
                    mtime: 0,
                },
                names: vec![(name.to_string(), Section::new("1"))],
            }
        };
        let groups = vec![group("page"), group("tail"), group("head")];
        let by_file = groups
            .iter()
            .enumerate()
            .map(|(at, group)| (group.file.path.canonicalize().expect("canonicalize"), at))
            .collect();

        let folded = super::fold_includes(groups, by_file);
        assert_eq!(folded.len(), 1, "{folded:?}");
        let mut names: Vec<&str> = folded[0]
            .names
            .iter()
            .map(|(name, _)| name.as_str())
            .collect();
        names.sort_unstable();
        assert_eq!(names, ["head", "page", "tail"], "{:?}", folded[0]);
    }

    #[test]
    fn two_separate_files_holding_one_page_are_one_page() {
        // ncurses ships 117 of these in `3x` and the RPC auth family is 64:
        // separate files, identical bytes, no symlink and no `.so` between
        // them. Both names must answer, and only one page may be indexed --
        // otherwise a query matching the family returns the same text twice.
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().join("man");
        let man3 = root.join("man3");
        std::fs::create_dir_all(&man3).expect("mkdir");
        let page = ".TH BEEP_SP 3X\n.SH NAME\nbeep_sp \\- curses screen functions\n";
        std::fs::write(man3.join("beep_sp.3x"), page).expect("write");
        std::fs::write(man3.join("flash_sp.3x"), page).expect("write");

        let groups = super::resolve(super::discover(std::slice::from_ref(&root)));
        assert_eq!(groups.len(), 1, "{groups:?}");
        let mut names: Vec<&str> = groups[0]
            .names
            .iter()
            .map(|(name, _)| name.as_str())
            .collect();
        names.sort_unstable();
        assert_eq!(names, ["beep_sp", "flash_sp"]);
    }

    #[test]
    fn pages_of_one_size_but_different_bytes_stay_apart() {
        // The fold hashes only within a size, so two pages of equal length
        // are the case where that shortcut could go wrong.
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().join("man");
        let man1 = root.join("man1");
        std::fs::create_dir_all(&man1).expect("mkdir");
        std::fs::write(man1.join("aa.1"), ".TH AA 1\n.SH NAME\naa \\- the first\n").expect("write");
        std::fs::write(man1.join("bb.1"), ".TH BB 1\n.SH NAME\nbb \\- the other\n").expect("write");
        assert_eq!(
            std::fs::metadata(man1.join("aa.1")).expect("meta").len(),
            std::fs::metadata(man1.join("bb.1")).expect("meta").len(),
            "the test needs these to be the same length to mean anything"
        );

        let groups = super::resolve(super::discover(std::slice::from_ref(&root)));
        assert_eq!(groups.len(), 2, "{groups:?}");
    }

    #[test]
    fn the_surviving_page_is_the_first_in_manpath_order() {
        // Which file is parsed decides the page's path, and the path decides
        // which root an include resolves against. Keeping the earlier root is
        // the same rule shadowing already follows.
        let temp = tempfile::tempdir().expect("tempdir");
        let first = temp.path().join("first");
        let second = temp.path().join("second");
        let page = ".TH DUP 1\n.SH NAME\ndup \\- a page\n";
        for (root, name) in [(&first, "early.1"), (&second, "late.1")] {
            std::fs::create_dir_all(root.join("man1")).expect("mkdir");
            std::fs::write(root.join("man1").join(name), page).expect("write");
        }

        let groups = super::resolve(super::discover(&[first.clone(), second.clone()]));
        assert_eq!(groups.len(), 1, "{groups:?}");
        assert!(
            groups[0].file.path.starts_with(&first),
            "{}",
            groups[0].file.path.display()
        );
        assert_eq!(
            groups[0].names.first().map(|(name, _)| name.as_str()),
            Some("early"),
            "the earlier root's name stays first, so `canonical` is unchanged"
        );
    }

    #[test]
    fn a_stub_that_points_at_itself_is_left_alone() {
        // Not hypothetical in a tree assembled by a package manager, and a
        // self-reference that folded a group into itself would take its own
        // names away and leave a page with none.
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().join("man");
        let man1 = root.join("man1");
        std::fs::create_dir_all(&man1).expect("mkdir");
        std::fs::write(man1.join("loop.1"), ".so man1/loop.1\n").expect("write");

        let groups = super::resolve(super::discover(std::slice::from_ref(&root)));
        assert_eq!(groups.len(), 1, "{groups:?}");
        assert_eq!(groups[0].names.len(), 1, "{:?}", groups[0].names);
    }
}
