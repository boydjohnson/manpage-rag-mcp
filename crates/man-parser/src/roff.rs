//! Roff escape decoding.
//!
//! libmandoc processes escapes for `mdoc(7)` during parsing, but `man(7)` text
//! nodes still carry them: git(1) says `git \- the stupid content tracker` and
//! `[\-v | \-\-version]`. Indexing that text verbatim is the single most
//! effective way to make `lookup_flag("--version")` miss, so every text node
//! goes through here before anything else looks at it.
//!
//! This is deliberately a *text* decoder: font escapes are dropped rather than
//! turned into markup, because the index wants plain tokens.

use libmandoc_rs::{SpecialCharacter, special_character};

/// Decode roff escapes in one text node into plain UTF-8.
///
/// Idempotent on text that holds no escapes, so it is safe to run over mdoc
/// nodes that libmandoc already decoded.
pub fn decode(input: &str) -> String {
    if !input.contains('\\') {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();

    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        let Some(next) = chars.next() else {
            // Trailing backslash: keep it rather than silently eating input.
            out.push('\\');
            break;
        };
        match next {
            // Dashes and literal punctuation: the important cases.
            '-' => out.push('-'),
            '_' => out.push('_'),
            '.' => out.push('.'),
            '\\' => out.push('\\'),
            '\'' => out.push('\u{2019}'),
            '`' => out.push('\u{2018}'),
            // Zero-width / no-op escapes.
            '&' | '%' | ':' | 'c' | 'p' | '{' | '}' | '\n' => {}
            // Unpaddable and non-breaking spaces.
            ' ' | '~' | '0' | '|' | '^' => out.push(' '),
            'e' => out.push('\\'),
            't' => out.push('\t'),
            // Font selection: `\fB`, `\fI`, `\fR`, `\fP`, `\f(BI`, `\f[CR]`.
            'f' | 'F' => consume_font(&mut chars),
            // Size, colour, and other one-argument escapes we drop.
            's' => consume_size(&mut chars),
            'm' | 'M' | 'n' | 'g' | 'k' | 'Y' => {
                consume_arg(&mut chars);
            }
            // Named special characters: `\(aq`, `\[u2014]`, `\C'...'`.
            '(' => {
                let name: String = chars.by_ref().take(2).collect();
                push_special(&mut out, &name);
            }
            '[' => {
                let name: String = take_until(&mut chars, ']');
                push_special(&mut out, &name);
            }
            'C' => {
                if let Some(delim) = chars.next() {
                    let name = take_until(&mut chars, delim);
                    push_special(&mut out, &name);
                }
            }
            // String interpolation `\*(Aq`, `\*[name]`, `\*x`: the definition
            // lives in the page preamble, which the parser already applied
            // where it could. Drop the reference rather than emit noise.
            '*' => {
                consume_arg(&mut chars);
            }
            // Anything else: emit the character itself. `\w`, `\h` and friends
            // are rare in prose and their arguments are consumed below.
            'w' | 'h' | 'v' | 'l' | 'L' | 'b' | 'o' | 'z' | 'X' | 'A' | 'B' | 'D' | 'R' | 'Z' => {
                consume_arg(&mut chars);
            }
            other => out.push(other),
        }
    }
    out
}

fn push_special(out: &mut String, name: &str) {
    match special_character(name) {
        Some(SpecialCharacter::Visible(ch)) => out.push(ch),
        Some(_) => {}
        // Unknown name: `u2014`-style Unicode escapes are not in the catalog.
        None => {
            if let Some(hex) = name.strip_prefix('u')
                && let Ok(cp) = u32::from_str_radix(hex, 16)
                && let Some(ch) = char::from_u32(cp)
            {
                out.push(ch);
                return;
            }
            // Fall back to the name so no text is silently lost.
            out.push_str(name);
        }
    }
}

/// `\fB` / `\f(BI` / `\f[CR]` — consume exactly the font argument.
fn consume_font(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    match chars.peek() {
        Some('(') => {
            chars.next();
            let _: String = chars.take(2).collect();
        }
        Some('[') => {
            chars.next();
            let _ = take_until(chars, ']');
        }
        Some(_) => {
            chars.next();
        }
        None => {}
    }
}

/// `\s+2`, `\s-1`, `\s0`, `\s[+10]`, `\s'12'`.
fn consume_size(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    match chars.peek() {
        Some('[') => {
            chars.next();
            let _ = take_until(chars, ']');
        }
        Some('\'') => {
            chars.next();
            let _ = take_until(chars, '\'');
        }
        _ => {
            if matches!(chars.peek(), Some('+' | '-')) {
                chars.next();
            }
            while matches!(chars.peek(), Some(c) if c.is_ascii_digit()) {
                chars.next();
            }
        }
    }
}

/// Consume a bracketed, quoted, or single-character escape argument.
fn consume_arg(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> String {
    match chars.peek() {
        Some('(') => {
            chars.next();
            chars.take(2).collect()
        }
        Some('[') => {
            chars.next();
            take_until(chars, ']')
        }
        Some('\'') => {
            chars.next();
            take_until(chars, '\'')
        }
        Some(_) => chars.next().map(String::from).unwrap_or_default(),
        None => String::new(),
    }
}

fn take_until(chars: &mut std::iter::Peekable<std::str::Chars<'_>>, end: char) -> String {
    let mut out = String::new();
    for ch in chars.by_ref() {
        if ch == end {
            break;
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::decode;

    #[test]
    fn decodes_the_flag_hazard() {
        // The exact text libmandoc hands us for git(1).
        assert_eq!(
            decode(r"\fIgit\fR [\-v | \-\-version] [\-C <path>]"),
            "git [-v | --version] [-C <path>]"
        );
        assert_eq!(
            decode(r"git \- the stupid content tracker"),
            "git - the stupid content tracker"
        );
        assert_eq!(decode(r"\-\-strip\-components"), "--strip-components");
    }

    #[test]
    fn is_idempotent_on_clean_text() {
        for s in ["tar", "--format pax", "", "a - b (c)"] {
            assert_eq!(decode(s), s);
            assert_eq!(decode(&decode(s)), decode(s));
        }
    }

    #[test]
    fn handles_fonts_sizes_and_zero_width() {
        assert_eq!(decode(r"\f(BIbold\fP plain"), "bold plain");
        assert_eq!(decode(r"\f[CR]code\fR"), "code");
        assert_eq!(decode(r"\s-1small\s0"), "small");
        assert_eq!(decode(r"a\&b"), "ab");
        assert_eq!(decode(r"no\%break"), "nobreak");
    }

    #[test]
    fn resolves_special_characters() {
        // Catalog-backed names.
        assert_eq!(decode(r"\(aq"), "'");
        assert_eq!(decode(r"\(em"), "\u{2014}");
        // Unicode escapes are not in the catalog; decode them ourselves.
        assert_eq!(decode(r"\[u2014]"), "\u{2014}");
        // Unknown names fall back to their spelling rather than vanishing.
        assert_eq!(decode(r"\[zzzz]"), "zzzz");
    }

    #[test]
    fn never_panics_on_truncated_escapes() {
        for s in [r"\", r"\f", r"\f(", r"\(", r"\[unterminated", r"\C", r"\s["] {
            let _ = decode(s);
        }
    }
}
