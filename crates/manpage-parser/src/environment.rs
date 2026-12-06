//! Environments: one corpus, many resolutions.
//!
//! Everything else in this crate indexes *a* manual — whichever page won a
//! `manpath` race on the machine that ran the indexer. [`discover`] walks the
//! roots in order and [`resolve`] keeps the first of eight `node(1)`s, which
//! is exactly the page `man node` would show and exactly the wrong answer for
//! a repo pinned to a different node.
//!
//! An environment is a name, an ordered list of roots, and optionally another
//! environment searched after its own. DESIGN.md §10.5 measures why: 98.9% of
//! this host's `(name, section)` pairs have one content and need none of this,
//! while 285 are a *different page wearing the same name* and are unreachable
//! by any query however phrased — 193 of them Apple's `git` against
//! Homebrew's, and six of this host's seven `node(1)`s.
//!
//! ## Why discovery is a table and not a rule
//!
//! Naming an environment from a path is guesswork, and the functions below do
//! not pretend otherwise. Each rule names the root on this host that motivates
//! it, the rules are tried in order, and the fallback is deliberately dull.
//! Guesswork is acceptable here only because it is overridable: a *registered*
//! environment with the same name replaces a discovered one, so a wrong guess
//! costs one `register_environment` call and never a reindex.
//!
//! [`discover`]: crate::discover
//! [`resolve`]: crate::resolve

use std::path::{Component, Path, PathBuf};

/// The environment every discovered environment extends: the base OS manual.
pub const SYSTEM: &str = "system";

/// The environment that reproduces the host's whole `manpath`, in order.
///
/// This is what the index held before environments existed, so it is the
/// default: a caller that names no environment sees exactly the old
/// behaviour, including the old arbitrariness.
pub const HOST: &str = "host";

/// Where an environment's definition came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Origin {
    /// Guessed from the host's `manpath` by [`environments`].
    Discovered,
    /// Declared by a caller, which is what makes a wrong guess cheap.
    Registered,
}

/// A named set of manual roots.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Environment {
    pub name: String,
    /// Resolution order: the first root that supplies a `(name, section)`
    /// owns it, which is [`resolve`]'s rule applied inside one environment.
    ///
    /// [`resolve`]: crate::resolve
    pub roots: Vec<PathBuf>,
    /// An environment whose roots are searched after this one's own.
    ///
    /// `Some(SYSTEM)` for a discovered environment, because a shell with
    /// Homebrew on its `PATH` sees Homebrew's pages *and* the system's.
    /// `None` for a tree copied from another host, where inheriting this
    /// machine's `/usr/share/man` would answer questions about that host's
    /// `bash(1)` out of this host's manual — silently, and plausibly.
    pub extends: Option<String>,
    /// Whether this is the host's own manual tree.
    ///
    /// Decides the include policy: an untrusted tree confines `.so` includes
    /// to the page's own root and refuses to traverse symlinks out of it. See
    /// [`ManParser::untrusted`]. Trust follows provenance, so anything
    /// registered is untrusted unless the caller says otherwise.
    ///
    /// [`ManParser::untrusted`]: crate::ManParser::untrusted
    pub trusted: bool,
    pub origin: Origin,
}

impl Environment {
    /// A registered environment: foreign roots, inheriting nothing.
    pub fn registered(name: impl Into<String>, roots: Vec<PathBuf>) -> Self {
        Self {
            name: name.into(),
            roots,
            extends: None,
            trusted: false,
            origin: Origin::Registered,
        }
    }

    /// Declare the tree the host's own, restoring the permissive `.so` policy.
    pub fn trust(mut self) -> Self {
        self.trusted = true;
        self
    }

    /// Search `name`'s roots after this environment's own.
    pub fn extending(mut self, name: impl Into<String>) -> Self {
        self.extends = Some(name.into());
        self
    }

    /// This environment's roots followed by those it extends, transitively.
    ///
    /// Duplicates are dropped, keeping the first occurrence, so a root that
    /// appears in both an environment and its parent is searched at the
    /// earlier position rather than twice.
    pub fn search_path(&self, among: &[Environment]) -> Vec<PathBuf> {
        let mut out: Vec<PathBuf> = Vec::new();
        let mut at = Some(self);
        // A malformed `extends` chain must not hang a reindex, and the only
        // bound that does not depend on the chain being acyclic is the number
        // of environments there are.
        for _ in 0..=among.len() {
            let Some(env) = at else { break };
            for root in &env.roots {
                if !out.contains(root) {
                    out.push(root.clone());
                }
            }
            at = env
                .extends
                .as_deref()
                .and_then(|next| among.iter().find(|e| e.name == next));
        }
        out
    }
}

/// Group `roots` into environments, `manpath` order preserved throughout.
///
/// Always returns [`HOST`] first — every root in the order given, which is
/// the pre-environment corpus and the default — then [`SYSTEM`], then one
/// environment per group [`classify`] finds.
pub fn environments(roots: &[PathBuf]) -> Vec<Environment> {
    let mut out = vec![Environment {
        name: HOST.to_string(),
        roots: roots.to_vec(),
        extends: None,
        trusted: true,
        origin: Origin::Discovered,
    }];

    // `Vec` rather than a map: the order environments are reported in is the
    // order their first root appeared on the manpath, which is the only
    // ordering a reader can check against `manpath` output.
    let mut grouped: Vec<(String, Vec<PathBuf>)> = Vec::new();
    for root in roots {
        let name = classify(root);
        match grouped.iter_mut().find(|(seen, _)| *seen == name) {
            Some((_, paths)) => paths.push(root.clone()),
            None => grouped.push((name, vec![root.clone()])),
        }
    }

    // `system` first among the groups, and it extends nothing: it is what
    // everything else extends.
    if let Some(at) = grouped.iter().position(|(name, _)| name == SYSTEM) {
        let (name, roots) = grouped.remove(at);
        out.push(Environment {
            name,
            roots,
            extends: None,
            trusted: true,
            origin: Origin::Discovered,
        });
    }
    for (name, roots) in grouped {
        out.push(Environment {
            name,
            roots,
            extends: Some(SYSTEM.to_string()),
            trusted: true,
            origin: Origin::Discovered,
        });
    }
    out
}

/// Apply registered environments over discovered ones.
///
/// A registered environment replaces a discovered one of the same name and is
/// otherwise appended. This is the whole of "overridable": a bad guess by
/// [`classify`] is corrected by declaring the environment, with no second
/// configuration format to learn and nothing to merge.
pub fn with_registered(
    discovered: Vec<Environment>,
    registered: &[Environment],
) -> Vec<Environment> {
    let mut out = discovered;
    for env in registered {
        match out.iter().position(|seen| seen.name == env.name) {
            Some(at) => out[at] = env.clone(),
            None => out.push(env.clone()),
        }
    }
    out
}

/// The environment name a single root belongs to.
///
/// Rules in order, each naming the root on this host that motivates it. Where
/// two rules could apply the earlier one wins, which is why the `.app` test
/// precedes everything path-shaped: Xcode's three roots sit under `usr` and
/// `Contents/Developer` and would otherwise classify three different ways.
pub fn classify(root: &Path) -> String {
    let prefix = install_prefix(root);
    let parts: Vec<&str> = prefix
        .components()
        .filter_map(|part| match part {
            Component::Normal(text) => text.to_str(),
            _ => None,
        })
        .collect();

    // `/Applications/Xcode.app/Contents/Developer/usr/share/man` and its two
    // siblings. A bundle is one installation however deep the root sits.
    if let Some(bundle) = parts.iter().find(|part| part.ends_with(".app")) {
        return slug(bundle.trim_end_matches(".app"));
    }

    // `/usr/share/man` and `/System/Cryptexes/App/usr/share/man`: the base OS.
    if prefix == Path::new("/usr") || parts.first() == Some(&"System") {
        return SYSTEM.to_string();
    }

    // A version manager keeps one tree per version under a directory saying
    // so: nvm's `~/.nvm/versions/node/v20.18.0`, sdkman's
    // `~/.sdkman/candidates/java/current`, pyenv's `~/.pyenv/versions/3.13.0`.
    // Seven node versions are on this host's manpath and they must not
    // collapse into one environment — that is the case §10.5 is about.
    for marker in ["versions", "candidates"] {
        if let Some(at) = parts.iter().position(|part| *part == marker) {
            let rest = &parts[at + 1..];
            return match rest {
                // `node/v20.18.0`: the tool names itself.
                [tool, version, ..] => format!("{}-{}", slug(tool), slug(version)),
                // `3.13.0` alone, so the tool's name comes from the directory
                // the manager owns — `.pyenv` above the `versions`.
                [version] => match parts[..at].iter().rfind(|part| part.starts_with('.')) {
                    Some(manager) => format!("{}-{}", slug(manager), slug(version)),
                    None => slug(version),
                },
                [] => slug(marker),
            };
        }
    }

    // `~/.opam/default/man`, `~/.local/share/man`: the dot-directory is the
    // installation. Taken from the left so `~/.opam/default` is opam and not
    // `default`.
    if let Some(dotdir) = parts.iter().find(|part| part.starts_with('.')) {
        return slug(dotdir);
    }

    // `/opt/homebrew/share/man` and `/opt/homebrew/opt/llvm/share/man`: the
    // first name under `/opt`, so a formula's own tree joins the package
    // manager that installed it rather than becoming an environment of one.
    if parts.first() == Some(&"opt")
        && let Some(name) = parts.get(1)
    {
        return slug(name);
    }

    // `/usr/local/share/man`. Not `local`, which `~/.local` already answers
    // to: two different places must not share a name.
    if parts.as_slice() == ["usr", "local"] {
        return "usr-local".to_string();
    }

    // `/Library/TeX/texbin/man`: the name under `Library`, not the binary
    // directory below it.
    if parts.first() == Some(&"Library")
        && let Some(name) = parts.get(1)
    {
        return slug(name);
    }

    // `/usr/local/texlive/2026/texmf-dist/doc/man`: a tree keyed by version
    // without a `versions` directory to say so. The component before the
    // version is the thing installed, and without this rule the dull
    // fallback below reaches `doc`, which names nothing.
    if let Some(at) = parts.iter().rposition(|part| looks_like_a_version(part))
        && let Some(before) = parts[..at].last().filter(|part| !GENERIC.contains(part))
    {
        return format!("{}-{}", slug(before), slug(parts[at]));
    }

    // Dull on purpose: the last component that says anything.
    if let Some(part) = parts.iter().rfind(|part| !GENERIC.contains(part)) {
        return slug(part);
    }
    // Nothing in the path says anything — `/share/man` and little else. The
    // whole root, slugged, is at least unique and traceable back to the
    // directory it names, which a generic placeholder would not be.
    slug(&root.to_string_lossy())
}

/// Whether a path component is a version rather than a name.
///
/// Deliberately narrow — a leading digit, or a leading `v` before one. A
/// looser test starts classifying names as versions, and the cost of missing
/// one is a duller environment name rather than a wrong grouping.
fn looks_like_a_version(part: &str) -> bool {
    let mut chars = part.chars();
    match chars.next() {
        Some(ch) if ch.is_ascii_digit() => true,
        Some('v') | Some('V') => chars.next().is_some_and(|ch| ch.is_ascii_digit()),
        _ => false,
    }
}

/// Path components that name no installation.
const GENERIC: &[&str] = &[
    "usr",
    "share",
    "man",
    "opt",
    "local",
    "Contents",
    "Developer",
    "current",
    "default",
];

/// The installation prefix a manual root belongs to.
///
/// `/opt/homebrew/share/man` → `/opt/homebrew`, `~/.opam/default/man` →
/// `~/.opam/default`. Both conventional layouts end in `man` and the
/// commoner one in `share/man`, so stripping those two is enough and
/// stripping more would start eating the name being looked for.
fn install_prefix(root: &Path) -> PathBuf {
    let mut prefix = root.to_path_buf();
    if prefix.file_name().and_then(|n| n.to_str()) == Some("man") {
        prefix.pop();
    }
    if prefix.file_name().and_then(|n| n.to_str()) == Some("share") {
        prefix.pop();
    }
    prefix
}

/// A path component as an environment name: lowercase, no leading dot, and
/// nothing in it that would need quoting in a tool argument.
///
/// Runs of replaced characters collapse and the ends are trimmed, so slugging
/// a whole path gives `share-man` rather than `-share-man`.
fn slug(part: &str) -> String {
    let trimmed = part.trim_start_matches('.');
    let mut out = String::with_capacity(trimmed.len());
    for ch in trimmed.chars() {
        match ch {
            'A'..='Z' => out.extend(ch.to_lowercase()),
            'a'..='z' | '0'..='9' | '.' | '-' | '_' => out.push(ch),
            _ if out.ends_with('-') => {}
            _ => out.push('-'),
        }
    }
    out.trim_matches('-').to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// This host's roots as [`man_roots`] yields them, which is where every
    /// rule in `classify` came from. Kept verbatim, and *canonicalized* —
    /// `man_roots` resolves symlinks, so the manpath says
    /// `/opt/homebrew/opt/llvm/share/man` and `classify` is handed
    /// `/opt/homebrew/Cellar/llvm/23.1.4/share/man`. Testing against the
    /// manpath spelling would be testing against an idealisation.
    ///
    /// [`man_roots`]: crate::man_roots
    const HOST_ROOTS: &[(&str, &str)] = &[
        ("/Users/me/.opam/default/man", "opam"),
        ("/Users/me/.local/share/man", "local"),
        (
            "/Users/me/.sdkman/candidates/java/25.0.5.0+8-tem/man",
            "java-25.0.5.0-8-tem",
        ),
        (
            "/Users/me/.nvm/versions/node/v20.18.0/share/man",
            "node-v20.18.0",
        ),
        ("/opt/homebrew/Cellar/llvm/23.1.4/share/man", "homebrew"),
        ("/usr/local/share/man", "usr-local"),
        (
            "/System/Volumes/Preboot/Cryptexes/App/usr/share/man",
            "system",
        ),
        ("/usr/share/man", "system"),
        ("/usr/local/texlive/2026/texmf-dist/doc/man", "texlive-2026"),
        ("/opt/homebrew/share/man", "homebrew"),
        (
            "/Users/me/.nvm/versions/node/v18.13.0/share/man",
            "node-v18.13.0",
        ),
        (
            "/Applications/Xcode.app/Contents/Developer/Platforms/MacOSX.platform/Developer/SDKs/MacOSX.sdk/usr/share/man",
            "xcode",
        ),
        (
            "/Applications/Xcode.app/Contents/Developer/usr/share/man",
            "xcode",
        ),
        (
            "/Applications/Xcode.app/Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/share/man",
            "xcode",
        ),
        ("/Users/me/.pyenv/versions/3.13.0/share/man", "pyenv-3.13.0"),
    ];

    #[test]
    fn every_root_on_this_host_classifies_as_intended() {
        for (root, expect) in HOST_ROOTS {
            assert_eq!(&classify(Path::new(root)), expect, "{root}");
        }
    }

    #[test]
    fn seven_node_versions_stay_seven_environments() {
        // The case §10.5 exists for. Collapsing these would index one
        // node(1) and answer every version's questions out of it.
        let roots: Vec<PathBuf> = [
            "/Users/me/.nvm/versions/node/v18.13.0/share/man",
            "/Users/me/.nvm/versions/node/v18.14.1/share/man",
            "/Users/me/.nvm/versions/node/v20.18.0/share/man",
            "/Users/me/.nvm/versions/node/v26.13.0/share/man",
        ]
        .iter()
        .map(PathBuf::from)
        .collect();
        let envs = environments(&roots);
        let mut names: Vec<&str> = envs
            .iter()
            .filter(|env| env.name != HOST)
            .map(|env| env.name.as_str())
            .collect();
        names.sort_unstable();
        assert_eq!(
            names,
            [
                "node-v18.13.0",
                "node-v18.14.1",
                "node-v20.18.0",
                "node-v26.13.0"
            ]
        );
    }

    #[test]
    fn the_host_environment_is_the_whole_manpath_in_order() {
        let roots: Vec<PathBuf> = HOST_ROOTS.iter().map(|(r, _)| PathBuf::from(r)).collect();
        let envs = environments(&roots);
        assert_eq!(envs[0].name, HOST);
        assert_eq!(envs[0].roots, roots, "order and membership must be exact");
        assert_eq!(envs[0].extends, None, "it already holds everything");
        // `system` is reported before the groups that extend it.
        assert_eq!(envs[1].name, SYSTEM);
        assert_eq!(envs[1].extends, None);
        assert!(
            envs[2..]
                .iter()
                .all(|env| env.extends.as_deref() == Some(SYSTEM)),
            "{:?}",
            envs.iter()
                .map(|e| (&e.name, &e.extends))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn two_roots_of_one_installation_make_one_environment() {
        let roots: Vec<PathBuf> = [
            "/opt/homebrew/share/man",
            "/opt/homebrew/opt/llvm/share/man",
        ]
        .iter()
        .map(PathBuf::from)
        .collect();
        let envs = environments(&roots);
        let brew = envs
            .iter()
            .find(|e| e.name == "homebrew")
            .expect("homebrew");
        assert_eq!(brew.roots.len(), 2, "{:?}", brew.roots);
        assert_eq!(brew.roots[0], roots[0], "manpath order is resolution order");
    }

    #[test]
    fn a_registered_environment_replaces_the_guess() {
        // The whole of "overridable". `classify` put llvm's tree under
        // homebrew, which is defensible and might be unwanted; saying so
        // costs one registration and no reindex of anything else.
        let discovered = environments(&[PathBuf::from("/opt/homebrew/opt/llvm/share/man")]);
        let mine = Environment::registered("homebrew", vec![PathBuf::from("/elsewhere/man")]);
        let merged = with_registered(discovered, std::slice::from_ref(&mine));
        let brew = merged
            .iter()
            .find(|e| e.name == "homebrew")
            .expect("homebrew");
        assert_eq!(brew.roots, vec![PathBuf::from("/elsewhere/man")]);
        assert_eq!(brew.origin, Origin::Registered);
        assert_eq!(
            merged.iter().filter(|e| e.name == "homebrew").count(),
            1,
            "replaced, not appended"
        );
    }

    #[test]
    fn a_registered_environment_inherits_nothing_and_is_untrusted() {
        // Another host's tree, copied in. Inheriting this machine's
        // /usr/share/man would answer questions about that host's bash(1)
        // out of this host's manual.
        let env = Environment::registered("web-01", vec![PathBuf::from("/tmp/web-01/man")]);
        assert_eq!(env.extends, None);
        assert!(!env.trusted);
        let envs = with_registered(
            environments(&[PathBuf::from("/usr/share/man")]),
            std::slice::from_ref(&env),
        );
        assert_eq!(
            env.search_path(&envs),
            vec![PathBuf::from("/tmp/web-01/man")],
            "the system's roots must not leak in"
        );
    }

    #[test]
    fn an_extending_environment_searches_its_own_roots_first() {
        let envs = environments(&[
            PathBuf::from("/opt/homebrew/share/man"),
            PathBuf::from("/usr/share/man"),
        ]);
        let brew = envs
            .iter()
            .find(|e| e.name == "homebrew")
            .expect("homebrew");
        assert_eq!(
            brew.search_path(&envs),
            vec![
                PathBuf::from("/opt/homebrew/share/man"),
                PathBuf::from("/usr/share/man"),
            ],
            "Homebrew's own page shadows the system's, not the reverse"
        );
    }

    #[test]
    fn a_root_in_both_an_environment_and_its_parent_is_searched_once() {
        let system = Environment {
            name: SYSTEM.to_string(),
            roots: vec![PathBuf::from("/usr/share/man")],
            extends: None,
            trusted: true,
            origin: Origin::Discovered,
        };
        let child = Environment::registered(
            "mine",
            vec![PathBuf::from("/mine/man"), PathBuf::from("/usr/share/man")],
        )
        .extending(SYSTEM);
        let envs = vec![system, child.clone()];
        assert_eq!(
            child.search_path(&envs),
            vec![PathBuf::from("/mine/man"), PathBuf::from("/usr/share/man")],
        );
    }

    #[test]
    fn a_cycle_in_extends_terminates() {
        // Reachable through registration, which takes any name including one
        // that points back. A reindex must not hang on it.
        let a = Environment::registered("a", vec![PathBuf::from("/a")]).extending("b");
        let b = Environment::registered("b", vec![PathBuf::from("/b")]).extending("a");
        let envs = vec![a.clone(), b];
        assert_eq!(
            a.search_path(&envs),
            vec![PathBuf::from("/a"), PathBuf::from("/b")]
        );
    }

    #[test]
    fn names_are_safe_to_pass_as_arguments() {
        assert_eq!(slug("Xcode"), "xcode");
        assert_eq!(slug(".nvm"), "nvm");
        assert_eq!(slug("v20.18.0"), "v20.18.0");
        assert_eq!(slug("my tree"), "my-tree");
        assert_eq!(slug("TeX"), "tex");
    }

    #[test]
    fn an_unrecognised_layout_gets_a_dull_name_rather_than_none() {
        assert_eq!(classify(Path::new("/srv/manuals/share/man")), "manuals");
        assert_eq!(classify(Path::new("/tmp/web-01/man")), "web-01");
        // Nothing in the path says anything, so the root itself has to do.
        // Ugly, but unique and traceable, which a placeholder would not be.
        assert_eq!(classify(Path::new("/share/man")), "share-man");
    }
}
