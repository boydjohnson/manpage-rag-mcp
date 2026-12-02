//! Heading canonicalization.
//!
//! Two reasons this is not just `NormalizedSection`:
//!
//! 1. libmandoc only normalizes sections for `mdoc(7)`. For `man(7)` the
//!    section is always `None` and the heading is plain text in the `Sh` head.
//! 2. `NormalizedSection` has no `OPTIONS` variant, because mdoc convention
//!    documents options inside `DESCRIPTION`. Pages that do carry an `OPTIONS`
//!    heading come back as `Custom`, which is precisely the heading agents ask
//!    for most.
//!
//! So the raw heading text decides, and the normalized section is the fallback.

use libmandoc_rs::NormalizedSection;

/// Headings an agent may filter on. Anything else passes through uppercased.
pub const CANONICAL: &[&str] = &[
    "NAME",
    "LIBRARY",
    "SYNOPSIS",
    "DESCRIPTION",
    "OPTIONS",
    "RETURN VALUES",
    "ENVIRONMENT",
    "FILES",
    "EXIT STATUS",
    "EXAMPLES",
    "DIAGNOSTICS",
    "ERRORS",
    "COMPATIBILITY",
    "SEE ALSO",
    "STANDARDS",
    "HISTORY",
    "AUTHORS",
    "CAVEATS",
    "BUGS",
    "SECURITY",
    "IMPLEMENTATION NOTES",
    "CONTEXT",
];

/// Canonical heading for raw heading text, falling back to the parser's
/// normalized section when the text is unusable.
pub fn canonicalize(raw: &str, normalized: NormalizedSection) -> String {
    let squashed = squash(raw);
    if !squashed.is_empty() {
        return alias(&squashed);
    }
    from_normalized(normalized).unwrap_or_default().to_string()
}

/// Uppercase, collapse whitespace, drop decorative punctuation.
fn squash(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut pending_space = false;
    for ch in raw.chars() {
        if ch.is_whitespace() {
            pending_space = !out.is_empty();
            continue;
        }
        if pending_space {
            out.push(' ');
            pending_space = false;
        }
        out.extend(ch.to_uppercase());
    }
    while out.ends_with([':', '.', ',', ';']) {
        out.pop();
    }
    out.trim().to_string()
}

/// Fold the spellings that mean the same thing onto one heading.
fn alias(squashed: &str) -> String {
    let folded = match squashed {
        "OPTION" | "OPTIONS AND ARGUMENTS" | "COMMAND LINE OPTIONS" | "COMMAND-LINE OPTIONS" => {
            "OPTIONS"
        }
        "RETURN VALUE" | "RETURN" => "RETURN VALUES",
        "EXIT CODE" | "EXIT CODES" | "EXIT VALUES" | "RETURN CODES" => "EXIT STATUS",
        "EXAMPLE" => "EXAMPLES",
        "AUTHOR" => "AUTHORS",
        "BUG" | "KNOWN BUGS" | "BUGS AND LIMITATIONS" => "BUGS",
        "CAVEAT" | "NOTES" | "NOTE" => squashed, // genuinely distinct from CAVEATS
        "ENVIRONMENT VARIABLES" => "ENVIRONMENT",
        "SEEALSO" | "SEE ALSO" => "SEE ALSO",
        "FILE" => "FILES",
        other => other,
    };
    folded.to_string()
}

fn from_normalized(normalized: NormalizedSection) -> Option<&'static str> {
    Some(match normalized {
        NormalizedSection::Name => "NAME",
        NormalizedSection::Library => "LIBRARY",
        NormalizedSection::Synopsis => "SYNOPSIS",
        NormalizedSection::Description => "DESCRIPTION",
        NormalizedSection::Context => "CONTEXT",
        NormalizedSection::Implementation => "IMPLEMENTATION NOTES",
        NormalizedSection::ReturnValues => "RETURN VALUES",
        NormalizedSection::Environment => "ENVIRONMENT",
        NormalizedSection::Files => "FILES",
        NormalizedSection::ExitStatus => "EXIT STATUS",
        NormalizedSection::Examples => "EXAMPLES",
        NormalizedSection::Diagnostics => "DIAGNOSTICS",
        NormalizedSection::Compatibility => "COMPATIBILITY",
        NormalizedSection::Errors => "ERRORS",
        NormalizedSection::SeeAlso => "SEE ALSO",
        NormalizedSection::Standards => "STANDARDS",
        NormalizedSection::History => "HISTORY",
        NormalizedSection::Authors => "AUTHORS",
        NormalizedSection::Caveats => "CAVEATS",
        NormalizedSection::Bugs => "BUGS",
        NormalizedSection::Security => "SECURITY",
        NormalizedSection::None | NormalizedSection::Custom => return None,
    })
}

/// Canonical heading for a caller's own spelling, with no parser context.
///
/// Used by callers filtering on headings: `exit codes` becomes `EXIT STATUS`,
/// so an agent need not know the page's exact wording.
pub fn canonicalize_query(raw: &str) -> String {
    alias(&squash(raw))
}

/// Whether `heading` is one an agent may have meant by `want`.
pub fn matches(heading: &str, want: &str) -> bool {
    heading == canonicalize_query(want)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_text_wins_over_normalized_section() {
        // mdoc marks an OPTIONS heading Custom; the text must still win.
        assert_eq!(
            canonicalize("OPTIONS", NormalizedSection::Custom),
            "OPTIONS"
        );
        // man(7) gives Normalized::None and relies entirely on the text.
        assert_eq!(
            canonicalize("EXIT STATUS", NormalizedSection::None),
            "EXIT STATUS"
        );
    }

    #[test]
    fn falls_back_to_normalized_when_text_is_empty() {
        assert_eq!(canonicalize("", NormalizedSection::SeeAlso), "SEE ALSO");
        assert_eq!(canonicalize("   ", NormalizedSection::Name), "NAME");
        assert_eq!(canonicalize("", NormalizedSection::None), "");
    }

    #[test]
    fn squashes_spelling_noise() {
        assert_eq!(
            canonicalize("see also", NormalizedSection::None),
            "SEE ALSO"
        );
        assert_eq!(
            canonicalize("Exit  Status:", NormalizedSection::None),
            "EXIT STATUS"
        );
        assert_eq!(
            canonicalize("Return Value", NormalizedSection::None),
            "RETURN VALUES"
        );
    }

    #[test]
    fn keeps_custom_headings() {
        assert_eq!(
            canonicalize("GIT COMMANDS", NormalizedSection::Custom),
            "GIT COMMANDS"
        );
    }

    #[test]
    fn caller_filters_tolerate_spelling() {
        assert!(matches("SEE ALSO", "see also"));
        assert!(matches("EXIT STATUS", "exit codes"));
        assert!(matches("OPTIONS", "option"));
        assert!(!matches("OPTIONS", "examples"));
    }
}
