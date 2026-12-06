//! Flag, symbol and cross-reference token scanning.
//!
//! mdoc pages mark flags semantically with `.Fl`, so they need no scanning.
//! man(7) pages have no such macro — git(1) writes its options as plain text —
//! so the tokens have to be recovered from prose. Everything here runs on text
//! that [`crate::roff::decode`] has already processed.

use std::sync::LazyLock;

use regex::Regex;

use crate::model::{ManRef, Section};

/// A dash flag preceded by a word boundary roff actually produces.
static FLAG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:^|[\s,|\[(/={])(--?[A-Za-z0-9][A-Za-z0-9._+-]*)").expect("valid flag regex")
});

/// `name(section)` cross references, including `3pm` and `n` sections.
static REFERENCE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"([A-Za-z0-9][A-Za-z0-9_.+:@-]*)\((\d[A-Za-z0-9]*|[nlop])\)")
        .expect("valid reference regex")
});

/// An all-caps identifier: the section 2/3 equivalent of a flag.
static SYMBOL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Z][A-Z0-9_]{2,}$").expect("valid symbol regex"));

/// Whether `token` is already spelled as a flag.
pub fn is_flag_token(token: &str) -> bool {
    let rest = token.trim_start_matches('-');
    token.starts_with('-')
        && rest.len() < token.len()
        && rest.starts_with(|c: char| c.is_ascii_alphanumeric())
}

/// Whether `token` is a symbol worth indexing, e.g. `O_CLOEXEC`, `EINVAL`.
pub fn is_symbol_token(token: &str) -> bool {
    SYMBOL.is_match(token)
}

/// Every flag token mentioned in `text`.
pub fn scan(text: &str) -> Vec<String> {
    let mut out: Vec<String> = FLAG
        .captures_iter(text)
        .filter_map(|caps| caps.get(1))
        .map(|m| trim_token(m.as_str()))
        .filter(|t| is_flag_token(t))
        .collect();
    out.sort();
    out.dedup();
    out
}

/// Flags and symbols named by one definition-list term.
///
/// A term carries its arguments too — `--strip-components count` — and only
/// the option spellings belong in the index.
pub fn scan_term(term: &str) -> Vec<String> {
    let mut out = scan(term);
    out.extend(
        term.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .filter(|t| is_symbol_token(t))
            .map(str::to_string),
    );
    out.sort();
    out.dedup();
    out
}

/// Whether a bare text line reads as a definition term rather than prose.
///
/// Used for the docbook shape, where the term is a loose line followed by an
/// indented `RS` block.
pub fn looks_like_term(line: &str) -> bool {
    let line = line.trim();
    if line.is_empty() || line.len() > 160 || line.ends_with('.') {
        return false;
    }
    let first_word = line.split_whitespace().next().unwrap_or_default();
    (is_flag_token(first_word) || is_symbol_token(first_word)) && !scan_term(line).is_empty()
}

/// Every `name(section)` reference in `text`.
pub fn scan_refs(text: &str) -> Vec<ManRef> {
    let mut out: Vec<ManRef> = REFERENCE
        .captures_iter(text)
        .filter_map(|caps| {
            let name = caps.get(1)?.as_str();
            let section = caps.get(2)?.as_str();
            Some(ManRef {
                name: name.to_string(),
                section: Section::new(section),
            })
        })
        .collect();
    out.sort();
    out.dedup();
    out
}

/// Drop punctuation roff leaves attached to a token, and any attached value:
/// `--format=mtree` is an occurrence of `--format`.
fn trim_token(token: &str) -> String {
    let token = token.split_once('=').map_or(token, |(flag, _)| flag);
    token
        .trim_end_matches(['.', ',', ';', ':', ')', ']', '-'])
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_flag_tokens() {
        for good in ["-v", "--version", "--strip-components", "-1", "--no-pager"] {
            assert!(is_flag_token(good), "{good}");
        }
        for bad in ["-", "--", "version", "", "- v", "---"] {
            assert!(!is_flag_token(bad), "{bad}");
        }
    }

    #[test]
    fn scans_flags_out_of_man7_prose() {
        let text = "git [-v | --version] [-h | --help] [-C <path>] [--exec-path[=<path>]]";
        let found = scan(text);
        for want in ["-C", "-h", "-v", "--exec-path", "--help", "--version"] {
            assert!(
                found.contains(&want.to_string()),
                "missing {want} in {found:?}"
            );
        }
    }

    #[test]
    fn does_not_invent_flags_from_hyphenated_prose() {
        let found = scan("a well-known read-only value, 5-10 of them, x - y");
        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn scans_terms_with_arguments_and_symbols() {
        assert_eq!(
            scan_term("--strip-components count"),
            vec!["--strip-components".to_string()]
        );
        assert_eq!(
            scan_term("-a, --auto-compress"),
            vec!["--auto-compress", "-a"]
        );
        assert_eq!(scan_term("O_CLOEXEC"), vec!["O_CLOEXEC".to_string()]);
    }

    #[test]
    fn distinguishes_terms_from_prose() {
        assert!(looks_like_term("-v, --version"));
        assert!(looks_like_term("--exec-path[=<path>]"));
        assert!(looks_like_term("O_CLOEXEC"));
        assert!(!looks_like_term("This option prints the version."));
        assert!(!looks_like_term(""));
        assert!(!looks_like_term("Git is a fast, scalable system"));
    }

    #[test]
    fn scans_cross_references() {
        let refs = scan_refs("See scp(1), ssh_config(5), DBI(3pm) and Tcl(n).");
        let shown: Vec<String> = refs.iter().map(ManRef::to_string).collect();
        assert_eq!(shown, vec!["DBI(3pm)", "Tcl(n)", "scp(1)", "ssh_config(5)"]);
    }

    #[test]
    fn ignores_parenthetical_prose() {
        assert!(scan_refs("a value (1 of many) and (yes)").is_empty());
    }
}
