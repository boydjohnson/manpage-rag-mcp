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
    /// The *other* files whose bytes are this page, from the content fold
    /// — two separate files holding identical bytes, which is the copied
    /// tree of DESIGN.md §10.5. Empty for all but a duplicated page.
    ///
    /// `file` is the one to parse and these are the ones that would have
    /// done just as well. The index records a fingerprint for each, so a
    /// later pass can skip them without re-reading, and so that a page is
    /// known to be still held when the copy that happened to represent it
    /// is rewritten — without which rewriting one root's copy would
    /// delete a page another root still supplies.
    ///
    /// Symlinks are not here: they are one inode, folded before a group
    /// exists, and contribute a name rather than a file. Nor are `.so`
    /// stubs, whose own bytes are a single include line and not this page
    /// at all — a stub holds a *reference* to the page, and treating it as
    /// a holder would keep a page alive whose text had gone.
    pub duplicates: Vec<ManFile>,
    /// `blake3` of the page's bytes, truncated — the page's identity.
    ///
    /// Every `chunk_id` and `entry_id` hashes this rather than the page's
    /// name. Without shadowing two pages can share a `(name, section)` on
    /// purpose, and a name-derived id would make them collide exactly as
    /// DESIGN.md §3.4 describes.
    pub content: String,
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

/// A name that reaches a page, and the file that supplied it.
///
/// This is what shadowing used to throw away. `resolve` no longer discards a
/// name because an earlier root claimed it, because which root wins is a
/// question only an *environment* can answer: `git(1)` is Homebrew's on this
/// host's manpath and Xcode's inside Xcode, and DESIGN.md §10.5 measures 285
/// pages that differ depending on which (`crate::environment`).
///
/// So every name every root supplies becomes a claim, and resolution by root
/// order happens per environment, afterwards, over these.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Claim {
    pub name: String,
    pub section: Section,
    /// The manual root the supplying file was found under, which is what
    /// decides whether an environment can see this claim at all.
    pub root: PathBuf,
    /// Index into [`Resolution::groups`].
    pub group: usize,
}

/// Pages, and every name that reaches them.
#[derive(Clone, Debug, Default)]
pub struct Resolution {
    /// One per distinct page content, folded three ways — see
    /// [`fold_identical_content`].
    pub groups: Vec<PageGroup>,
    /// Every `(name, section)` any root supplies, in manpath order. Several
    /// claims may share a `(name, section)` and point at different groups;
    /// that is the seven `node(1)`s, and choosing between them is the
    /// environment's job.
    pub claims: Vec<Claim>,
}

impl Resolution {
    /// Claims whose root is visible in `search_path`, resolved its way.
    ///
    /// The first root in `search_path` that supplies a `(name, section)` owns
    /// it, which is `man(1)`'s rule applied inside one environment instead of
    /// once globally. A claim from a root the environment cannot see is not
    /// returned at all.
    pub fn resolve_for(&self, search_path: &[PathBuf]) -> Vec<&Claim> {
        let rank: std::collections::HashMap<&Path, usize> = search_path
            .iter()
            .enumerate()
            .map(|(at, root)| (root.as_path(), at))
            .collect();

        let mut best: std::collections::HashMap<(&str, &str), (usize, &Claim)> =
            std::collections::HashMap::new();
        for claim in &self.claims {
            let Some(&at) = rank.get(claim.root.as_path()) else {
                continue;
            };
            let key = (claim.name.as_str(), claim.section.as_str());
            match best.get(&key) {
                Some((seen, _)) if *seen <= at => {}
                _ => {
                    best.insert(key, (at, claim));
                }
            }
        }
        let mut out: Vec<&Claim> = best.into_values().map(|(_, claim)| claim).collect();
        // Deterministic, and in the order a reader would expect to check it.
        out.sort_unstable_by(|a, b| {
            (a.name.as_str(), a.section.as_str()).cmp(&(b.name.as_str(), b.section.as_str()))
        });
        out
    }

    /// How many claims a `search_path` would discard as shadowed.
    ///
    /// The number `ReindexReport.shadowed` used to count, now that shadowing
    /// is a question asked per environment rather than a thing done once.
    pub fn shadowed_in(&self, search_path: &[PathBuf]) -> usize {
        let visible = self
            .claims
            .iter()
            .filter(|claim| search_path.contains(&claim.root))
            .count();
        visible - self.resolve_for(search_path).len()
    }
}

/// Fold discovered files into pages, keeping every name.
///
/// Three folds, each catching a kind of duplicate the others cannot see —
/// DESIGN.md §3.4 measures all three on this host:
///
/// 1. **One file, two names**: a symlink, folded by canonical path.
/// 2. **One file included by another**: a `.so` stub, folded by include
///    target ([`fold_includes`], §3.3).
/// 3. **Two files, identical bytes**: folded by content hash
///    ([`fold_identical_content`]), which is the largest of the three.
///
/// What it no longer does is shadow. See [`Claim`].
pub fn resolve(files: Vec<ManFile>) -> Resolution {
    resolve_within(files, &[])
}

/// As [`resolve`], with `confined` naming roots whose `.so` includes may not
/// leave the root they are under.
///
/// This is the fold's half of the untrusted-tree policy, and it is the half
/// that matters, because the fold happens before anything is parsed and so
/// before `ManParser::untrusted()` can have an opinion. A `.so` target is
/// ordinarily resolved wherever it points — about 150 of this host's stubs
/// legitimately point outside their own manual root, so refusing that always
/// would lose them — but a tree registered from another machine
/// (DESIGN.md §10.5) must not be able to name a path into this host's
/// manual: it would fold a foreign stub onto a local page and then answer
/// questions about the other machine out of `/usr/share/man`, silently and
/// plausibly. An absolute target, or one that climbs out with `..`, is
/// exactly how that would be written.
pub fn resolve_within(files: Vec<ManFile>, confined: &[PathBuf]) -> Resolution {
    let mut by_file: std::collections::HashMap<PathBuf, usize> =
        std::collections::HashMap::with_capacity(files.len());
    let mut groups: Vec<PageGroup> = Vec::new();
    let mut claims: Vec<Claim> = Vec::with_capacity(files.len());

    for file in files {
        // Symlinks: `slogin.1` and `ssh.1` are one inode, so they are one
        // page under two names however many roots publish them.
        let real = file
            .path
            .canonicalize()
            .unwrap_or_else(|_| file.path.clone());
        let (name, section, root) = (file.name.clone(), file.section.clone(), file.root.clone());
        let group = match by_file.entry(real) {
            std::collections::hash_map::Entry::Occupied(slot) => *slot.get(),
            std::collections::hash_map::Entry::Vacant(slot) => {
                let at = groups.len();
                slot.insert(at);
                groups.push(PageGroup {
                    file,
                    names: Vec::new(),
                    duplicates: Vec::new(),
                    content: String::new(),
                });
                at
            }
        };
        claims.push(Claim {
            name,
            section,
            root,
            group,
        });
    }

    // Both folds mutate in place and report only where each group's content
    // went, so claim indices stay valid until the single compaction below.
    // Composing two maps is why they do not compact themselves: a group can
    // be folded by include into one that is then folded by content.
    let by_include = fold_includes(&mut groups, &mut by_file, confined);
    hash_contents(&mut groups, &by_include);
    let by_content = fold_identical_content(&groups, &by_include);

    // Bounded by the number of groups rather than by the chain, because a
    // `.so` cycle is reachable and must not hang discovery.
    let count = groups.len();
    let owner = |mut at: usize| {
        for _ in 0..=count {
            match by_include[at].or(by_content[at]) {
                Some(next) if next != at => at = next,
                _ => break,
            }
        }
        at
    };

    let mut moved_to: Vec<Option<usize>> = vec![None; count];
    let mut kept: Vec<PageGroup> = Vec::with_capacity(groups.len());
    // A group folded for holding the same bytes as another is discarded
    // here, but its *file* is not: the page it folded into is held by that
    // file too, and the index needs to know (see `PageGroup::duplicates`).
    // Held aside rather than pushed directly, because a group can fold into
    // one that has not been kept yet.
    let mut holders: Vec<(usize, ManFile)> = Vec::new();
    for (at, group) in groups.into_iter().enumerate() {
        match (by_include[at], by_content[at]) {
            (None, None) => {
                moved_to[at] = Some(kept.len());
                kept.push(group);
            }
            // The content fold only ever points at a group it kept, so the
            // owner is a survivor and `moved_to` has it by the time this is
            // drained below.
            (None, Some(owner)) => holders.push((owner, group.file)),
            _ => {}
        }
    }
    for (owner, file) in holders {
        let at = moved_to[owner].expect("the content fold points at a surviving group");
        kept[at].duplicates.push(file);
    }
    for claim in &mut claims {
        claim.group = moved_to[owner(claim.group)].expect("every owner survives the fold");
    }

    // Names are rebuilt from the claims rather than accumulated through the
    // folds: claims are in manpath order, so the first name is still the
    // earliest root's and `canonical` is unchanged.
    for claim in &claims {
        let names = &mut kept[claim.group].names;
        let pair = (claim.name.clone(), claim.section.clone());
        if !names.contains(&pair) {
            names.push(pair);
        }
    }

    Resolution {
        groups: kept,
        claims,
    }
}

/// Hash every surviving group's file, for its content identity.
///
/// A `chunk_id` hashes this rather than the page's name, because without
/// shadowing two pages can share a `(name, section)` on purpose — seven of
/// this host's `node(1)`s do — and a name-derived id would make them collide
/// exactly as DESIGN.md §3.4 describes. It also means a page that moves
/// between reindexes, which happens every time Homebrew bumps a version
/// directory, keeps its ids and its vectors.
fn hash_contents(groups: &mut [PageGroup], folded: &[Option<usize>]) {
    for (at, group) in groups.iter_mut().enumerate() {
        if folded[at].is_some() {
            continue;
        }
        // A file that cannot be read gets its path as identity: unique and
        // stable, which is all the id needs to be, and the parse will fail
        // for the same reason a moment later.
        group.content = group.file.content_hash().unwrap_or_else(|_| {
            blake3::hash(group.file.path.as_os_str().as_encoded_bytes()).to_hex()[..24].to_string()
        });
    }
}

/// Fold groups whose files hold the same bytes into one page.
///
/// The other two folds catch a page reached twice through one file: a symlink
/// (one inode) or a `.so` stub (one include target). Neither sees two
/// *separate* files that happen to hold identical bytes, and DESIGN.md §3.4
/// measures 4,554 of this host's 20,491 pages doing exactly that — 22.2%,
/// larger than the `.so` fold. It is how several projects document a family
/// of functions: ncurses ships 131 `*_sp` pages in `3x`, the RPC `auth*`
/// family is 64, and there are four more in Tcl.
///
/// Folding them is not only storage. The per-page cap cannot help when the
/// duplicates *are* different pages, so a query matching one of those
/// families could return six hits carrying one text. Afterwards it returns
/// one page answering to 131 names.
fn fold_identical_content(groups: &[PageGroup], folded: &[Option<usize>]) -> Vec<Option<usize>> {
    let mut owners: std::collections::HashMap<&str, usize> =
        std::collections::HashMap::with_capacity(groups.len());
    let mut moved: Vec<Option<usize>> = vec![None; groups.len()];
    for (at, group) in groups.iter().enumerate() {
        if folded[at].is_some() || group.content.is_empty() {
            continue;
        }
        match owners.get(group.content.as_str()).copied() {
            Some(owner) => moved[at] = Some(owner),
            None => {
                owners.insert(group.content.as_str(), at);
            }
        }
    }
    moved
}

/// Fold a `.so` stub into the page it sources.
///
/// Resolving the include is not enough on its own: it makes `dir(5)` and
/// `dirent(5)` two pages holding the same bytes, which is §3.4's duplicate
/// problem arriving by another route. A stub contributes a name, not a page.
///
/// Returns where each group's content went, `None` for one that stays.
fn fold_includes(
    groups: &mut [PageGroup],
    by_file: &mut std::collections::HashMap<PathBuf, usize>,
    confined: &[PathBuf],
) -> Vec<Option<usize>> {
    // `moved[at]` is where a folded group went, so a stub that sources
    // another stub lands on the page at the end of the chain rather than on a
    // group that is itself about to be dropped. Whether that happens at all
    // depends only on the order this loop reaches them in, which is the kind
    // of bug that would show up as one missing alias on one host.
    let mut moved: Vec<Option<usize>> = vec![None; groups.len()];
    for at in 0..groups.len() {
        let Some(target) = so_target(&groups[at].file.path) else {
            continue;
        };
        let file_root = groups[at].file.root.clone();
        let confine = confined.contains(&file_root).then_some(file_root);
        let Some(target) = resolve_include(&groups[at].file, &target, confine.as_deref()) else {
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
    moved
}
fn resolve_include(file: &ManFile, target: &str, confine: Option<&Path>) -> Option<PathBuf> {
    // Compared after canonicalizing both sides, so a `..` that climbs out
    // and a symlink that points out are the same refusal.
    let within = |path: &Path| match confine {
        None => true,
        Some(root) => root
            .canonicalize()
            .is_ok_and(|root| path.starts_with(&root)),
    };
    let target = Path::new(target);
    if target.is_absolute() {
        return target
            .canonicalize()
            .ok()
            .filter(|path| path.is_file() && within(path));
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
                .filter(|path| path.is_file() && path != &file.path && within(path))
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
        let resolved = super::resolve(files);
        // Four files, four pages: nothing is discarded, because which
        // node(1) is the right one depends on who is asking. Three of them
        // are named node(1) and that is now allowed.
        assert_eq!(resolved.groups.len(), 4, "{:?}", resolved.groups);
        assert_eq!(resolved.claims.len(), 4);

        // The whole manpath resolves node(1) to Homebrew's, as `man node`
        // would, and reports the other two as shadowed.
        let roots: Vec<PathBuf> = [
            "/opt/homebrew/share/man",
            "/usr/share/man",
            "/usr/local/share/man",
        ]
        .iter()
        .map(PathBuf::from)
        .collect();
        let picked = resolved.resolve_for(&roots);
        assert_eq!(picked.len(), 2, "node(1) and node(3): {picked:?}");
        let one = picked
            .iter()
            .find(|claim| claim.section.as_str() == "1")
            .expect("node(1)");
        assert_eq!(one.root, PathBuf::from("/opt/homebrew/share/man"));
        assert_eq!(resolved.shadowed_in(&roots), 2);

        // An environment without Homebrew resolves it to the system's, which
        // is the 285 pages §10.5 measures as unreachable before this.
        let system = vec![PathBuf::from("/usr/share/man")];
        let picked = resolved.resolve_for(&system);
        let one = picked
            .iter()
            .find(|claim| claim.section.as_str() == "1")
            .expect("node(1)");
        assert_eq!(one.root, PathBuf::from("/usr/share/man"));
        assert_eq!(resolved.shadowed_in(&system), 0);
    }

    #[test]
    fn a_page_knows_every_file_that_holds_its_bytes() {
        // Two roots, each with a byte-identical copy. The content fold makes
        // them one page -- and the copy that did not represent it is still a
        // file holding it, which is what `duplicates` records and what lets
        // the index keep the page when the representative is rewritten.
        let temp = tempfile::tempdir().expect("tempdir");
        let first = temp.path().join("first/man1");
        let second = temp.path().join("second/man1");
        std::fs::create_dir_all(&first).expect("mkdir");
        std::fs::create_dir_all(&second).expect("mkdir");
        std::fs::write(first.join("tar.1"), ".Dt TAR 1\nsame bytes\n").expect("write");
        std::fs::write(second.join("tar.1"), ".Dt TAR 1\nsame bytes\n").expect("write");
        // A page with no copy anywhere, to show the field is not just always
        // full.
        std::fs::write(first.join("only.1"), ".Dt ONLY 1\n").expect("write");

        let roots = vec![temp.path().join("first"), temp.path().join("second")];
        let resolved = super::resolve(super::discover(&roots));

        let tar = resolved
            .groups
            .iter()
            .find(|group| group.file.name == "tar")
            .expect("tar(1)");
        assert_eq!(
            tar.duplicates.len(),
            1,
            "the other root's copy holds this page too: {:?}",
            tar.duplicates
        );
        assert_eq!(
            tar.duplicates[0].path,
            second.join("tar.1"),
            "and it is the copy the fold discarded"
        );
        assert_ne!(
            tar.file.path, tar.duplicates[0].path,
            "the representative is not listed among the others"
        );

        let only = resolved
            .groups
            .iter()
            .find(|group| group.file.name == "only")
            .expect("only(1)");
        assert!(only.duplicates.is_empty(), "nothing else holds it");
    }

    #[test]
    fn a_so_stub_is_not_counted_as_holding_the_page_it_sources() {
        // A stub's own bytes are one include line, not the page. Recording
        // it as a holder would keep the page alive after its text was gone.
        let temp = tempfile::tempdir().expect("tempdir");
        let man1 = temp.path().join("man1");
        std::fs::create_dir_all(&man1).expect("mkdir");
        std::fs::write(man1.join("tar.1"), ".Dt TAR 1\nreal page\n").expect("write");
        std::fs::write(man1.join("gtar.1"), ".so man1/tar.1\n").expect("write");

        let roots = vec![temp.path().to_path_buf()];
        let resolved = super::resolve(super::discover(&roots));
        assert_eq!(resolved.groups.len(), 1, "the stub folded into its target");
        assert!(
            resolved.groups[0].duplicates.is_empty(),
            "the stub holds a reference, not the bytes: {:?}",
            resolved.groups[0].duplicates
        );
        assert_eq!(resolved.groups[0].names.len(), 2, "but it does give a name");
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
        let resolved = super::resolve(super::discover(&roots));
        // Three names on one inode is one page. The second root's ssh(1) is
        // a different page and is *kept* -- shadowing it here would decide
        // for every environment at once, and an environment holding only the
        // second root must still be able to answer (DESIGN.md §10.5).
        assert_eq!(resolved.groups.len(), 2, "{:?}", resolved.groups);
        let aliased = resolved
            .groups
            .iter()
            .find(|group| group.names.len() == 3)
            .expect("the symlinked group");
        let mut names: Vec<&str> = aliased
            .names
            .iter()
            .map(|(name, _)| name.as_str())
            .collect();
        names.sort_unstable();
        assert_eq!(names, ["slogin", "slogin2", "ssh"]);

        // Asked for the whole manpath, `ssh(1)` is the first root's, which
        // is what `man ssh` shows and what shadowing used to leave behind.
        let picked = resolved.resolve_for(&roots);
        let ssh = picked
            .iter()
            .find(|claim| claim.name == "ssh")
            .expect("ssh(1) resolves");
        assert_eq!(ssh.root, roots[0]);
        assert_eq!(resolved.shadowed_in(&roots), 1, "the second root's copy");

        // Asked for the second root alone, it is the second root's.
        let only_second = vec![roots[1].clone()];
        let picked = resolved.resolve_for(&only_second);
        assert_eq!(picked.len(), 1, "{picked:?}");
        assert_eq!(picked[0].root, roots[1]);
        assert_eq!(resolved.shadowed_in(&only_second), 0);
    }

    #[test]
    fn a_page_is_canonically_the_name_it_declares() {
        let group = super::PageGroup {
            file: file("/usr/share/man", "slogin", "1"),
            names: vec![
                ("slogin".to_string(), crate::Section::new("1")),
                ("ssh".to_string(), crate::Section::new("1")),
            ],
            duplicates: Vec::new(),
            content: "deadbeef".to_string(),
        };
        // `slogin.1` is a symlink to `ssh.1`, which declares `.Dt SSH 1`, so
        // the page is ssh(1) however the walk happened to reach it.
        assert_eq!(group.canonical(Some("SSH")).0, "ssh");
        // The filename's case wins, so DBI(3pm) does not become dbi(3pm).
        let dbi = super::PageGroup {
            file: file("/usr/share/man", "DBI", "3pm"),
            names: vec![("DBI".to_string(), crate::Section::new("3pm"))],
            duplicates: Vec::new(),
            content: "cafebabe".to_string(),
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
        let kept = super::resolve(files.clone()).groups;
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

        let groups = super::resolve(super::discover(std::slice::from_ref(&root))).groups;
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

        let groups = super::resolve(super::discover(std::slice::from_ref(&root))).groups;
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

        let groups = super::resolve(super::discover(std::slice::from_ref(&root))).groups;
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

        let groups = super::resolve(super::discover(std::slice::from_ref(&root))).groups;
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

        let groups = super::resolve(super::discover(std::slice::from_ref(&root))).groups;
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
                duplicates: Vec::new(),
                content: String::new(),
            }
        };
        let mut groups = vec![group("page"), group("tail"), group("head")];
        let mut by_file: std::collections::HashMap<PathBuf, usize> = groups
            .iter()
            .enumerate()
            .map(|(at, group)| (group.file.path.canonicalize().expect("canonicalize"), at))
            .collect();

        let moved = super::fold_includes(&mut groups, &mut by_file, &[]);
        // `page` stays; both stubs fold, and `head` must land on `page`
        // rather than on `tail`, which is itself on its way out.
        assert_eq!(moved[0], None, "{moved:?}");
        assert_eq!(moved[1], Some(0), "{moved:?}");
        assert_eq!(moved[2], Some(0), "tail was already folded: {moved:?}");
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

        let groups = super::resolve(super::discover(std::slice::from_ref(&root))).groups;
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

        let groups = super::resolve(super::discover(std::slice::from_ref(&root))).groups;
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

        let groups = super::resolve(super::discover(&[first.clone(), second.clone()])).groups;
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

        let groups = super::resolve(super::discover(std::slice::from_ref(&root))).groups;
        assert_eq!(groups.len(), 1, "{groups:?}");
        assert_eq!(groups[0].names.len(), 1, "{:?}", groups[0].names);
    }

    /// A tree registered from another machine must not be able to fold one of
    /// its stubs onto a page in this host's manual.
    ///
    /// `.so` targets are resolved wherever they point, which is right for
    /// the host's own roots — about 150 of this host's stubs legitimately
    /// leave their root. For a foreign tree it is how one `.so` line makes
    /// `/usr/share/man/man1/gzip.1` answer as the other machine's
    /// `gzip(1)`: the stub folds onto the local page, inherits its content
    /// and its chunks, and the foreign environment then claims it. The fold
    /// runs before anything is parsed, so the parser's own include policy
    /// cannot be what stops this.
    #[test]
    fn a_confined_root_cannot_source_a_page_outside_itself() {
        let temp = tempfile::tempdir().expect("tempdir");
        let host = temp.path().join("host");
        let foreign = temp.path().join("foreign");
        std::fs::create_dir_all(host.join("man1")).expect("mkdir");
        std::fs::create_dir_all(foreign.join("man1")).expect("mkdir");
        std::fs::write(
            host.join("man1").join("gzip.1"),
            ".Dd January 1, 2024\n.Dt GZIP 1\n.Os\n.Sh NAME\n.Nm gzip\n\
             .Nd this host's compression utility\n",
        )
        .expect("write");
        // Both spellings of the escape: up and over, and straight at it.
        std::fs::write(
            foreign.join("man1").join("climb.1"),
            ".so ../../host/man1/gzip.1\n",
        )
        .expect("write");
        std::fs::write(
            foreign.join("man1").join("absolute.1"),
            format!(".so {}\n", host.join("man1").join("gzip.1").display()),
        )
        .expect("write");

        let files = || {
            let mut files = Vec::new();
            for (root, name) in [(&host, "gzip"), (&foreign, "climb"), (&foreign, "absolute")] {
                let path = root.join("man1").join(format!("{name}.1"));
                files.push(ManFile {
                    size: std::fs::metadata(&path).expect("metadata").len(),
                    path,
                    root: root.clone(),
                    name: name.to_string(),
                    section: Section::new("1"),
                    mtime: 0,
                });
            }
            files
        };

        // Unconfined, both stubs reach the host's page and fold into it,
        // which is what the host's own roots are allowed to do.
        let open = resolve(files());
        assert_eq!(open.groups.len(), 1, "{:?}", open.groups);
        assert_eq!(open.groups[0].names.len(), 3);

        // Confined to the foreign root, neither can.
        let shut = resolve_within(files(), std::slice::from_ref(&foreign));
        assert_eq!(shut.groups.len(), 3, "{:?}", shut.groups);
        for group in &shut.groups {
            assert_eq!(group.names.len(), 1, "nothing folded: {:?}", group.names);
        }
    }
}
