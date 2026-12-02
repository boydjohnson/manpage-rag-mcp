//! Lowering the libmandoc syntax tree into [`ManPage`] / [`ManSectionChunk`].

use std::collections::BTreeSet;

use libmandoc_rs::{
    Document, MacroSet as RawMacroSet, MacroToken, ManMacro, MdocMacro, Node, NodeKind, RoffMacro,
};

use crate::flags;
use crate::headings;
use crate::model::{
    FlagEntry, MacroSet, ManPage, ManPageId, ManRef, ManSectionChunk, Section, chunk_id,
};
use crate::roff;

/// Lower one parsed document into the structured page record.
pub fn lower(document: &Document, id: ManPageId, diagnostic_count: usize) -> ManPage {
    let meta = &document.metadata;
    let mut chunks = Vec::new();

    // Headings repeat: a page carrying both `OPTIONS` and `COMMAND LINE
    // OPTIONS` canonicalizes them to one heading, and some pages simply have
    // two `NOTES`. Counting occurrences keeps every chunk's id unique, so a
    // store keyed on chunk_id cannot silently drop the second one.
    let mut heading_counts: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();

    for block in section_blocks(&document.root) {
        if let Some(chunk) = lower_section(block, &id, &mut heading_counts) {
            chunks.push(chunk);
        }
    }

    let mut see_also: Vec<ManRef> = chunks.iter().flat_map(|c| c.see_also.clone()).collect();
    see_also.sort();
    see_also.dedup();

    let headings = chunks.iter().map(|c| c.heading.clone()).collect();
    let summary = chunks
        .iter()
        .find(|c| c.heading == "NAME")
        .and_then(|c| summary_from_name(&c.body));

    ManPage {
        id,
        title: meta.title.as_deref().map(roff::decode),
        summary,
        os: meta.os.as_deref().map(roff::decode),
        date: meta.date.as_deref().map(roff::decode),
        macro_set: match document.macro_set {
            RawMacroSet::Mdoc => MacroSet::Mdoc,
            RawMacroSet::Man => MacroSet::Man,
            RawMacroSet::None => MacroSet::Unknown,
        },
        headings,
        chunks,
        see_also,
        alias_target: meta.alias_target.as_deref().map(roff::decode),
        diagnostic_count,
    }
}

/// Collect `Sh` / `SH` blocks without descending into one we already found.
fn section_blocks(root: &Node) -> Vec<&Node> {
    let mut out = Vec::new();
    collect_sections(root, &mut out);
    out
}

fn collect_sections<'a>(node: &'a Node, out: &mut Vec<&'a Node>) {
    for child in &node.children {
        if is_macro(child, MdocMacro::Sh, ManMacro::Sh) && child.kind == NodeKind::Block {
            out.push(child);
        } else {
            collect_sections(child, out);
        }
    }
}

fn lower_section(
    block: &Node,
    id: &ManPageId,
    heading_counts: &mut std::collections::HashMap<String, usize>,
) -> Option<ManSectionChunk> {
    let head = block.children.iter().find(|n| n.kind == NodeKind::Head);
    let body = block.children.iter().find(|n| n.kind == NodeKind::Body);

    let heading_raw = head.map(|h| render(h).text).unwrap_or_default();
    let heading = headings::canonicalize(&heading_raw, block.section);
    if heading.is_empty() {
        return None;
    }

    // Nth time this canonical heading appears on the page. The first keeps
    // the bare anchor, so ids already in an index stay as they were.
    let occurrence = heading_counts
        .entry(heading.clone())
        .and_modify(|count| *count += 1)
        .or_insert(1);
    let anchor = if *occurrence == 1 {
        String::new()
    } else {
        format!("#{occurrence}")
    };

    let rendered = body.map(render).unwrap_or_default();
    let mut flag_set: BTreeSet<String> = rendered.flags.into_iter().collect();
    for entry in &rendered.flag_entries {
        flag_set.extend(entry.flags.iter().cloned());
    }

    // Terms repeat within a section too, so the same discipline applies: two
    // entries documenting `-v` in one `OPTIONS` must not share an id.
    let mut term_counts: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    let flag_entries = rendered
        .flag_entries
        .into_iter()
        .map(|mut entry| {
            let seen = term_counts
                .entry(entry.term.clone())
                .and_modify(|count| *count += 1)
                .or_insert(1);
            let suffix = if *seen == 1 {
                String::new()
            } else {
                format!("#{seen}")
            };
            entry.entry_id = chunk_id(
                &id.name,
                &id.section,
                &heading,
                &format!("{anchor}{}{suffix}", entry.term),
            );
            entry
        })
        .collect();

    Some(ManSectionChunk {
        chunk_id: chunk_id(&id.name, &id.section, &heading, &anchor),
        page_name: id.name.clone(),
        section: id.section.clone(),
        heading_raw: if heading_raw == heading {
            heading.clone()
        } else {
            heading_raw
        },
        heading,
        flags: flag_set.into_iter().collect(),
        flag_entries,
        body: rendered.text,
        see_also: rendered.see_also,
    })
}

/// `NAME` reads `tar - manipulate tape archives`; keep the part after the dash.
///
/// The separator is written every way roff allows: `\-`, `\(em`, `\(en`, a
/// doubled dash, and sometimes with the summary on the following line.
const SUMMARY_SEPARATORS: &[&str] = &[
    " - ",
    " -- ",
    " \u{2013} ",
    " \u{2014} ",
    " \u{2012} ",
    " \u{2010} ",
];

fn summary_from_name(body: &str) -> Option<String> {
    // A wrapped NAME section puts the summary on later lines, so consider the
    // whole chunk as one line rather than only the first.
    let joined = body.split_whitespace().collect::<Vec<_>>().join(" ");
    let (_, rest) = SUMMARY_SEPARATORS
        .iter()
        .filter_map(|sep| joined.split_once(sep).map(|(head, tail)| (sep, head, tail)))
        // Prefer the earliest separator, so a dash inside the summary itself
        // does not win over the real one.
        .min_by_key(|(_, head, _)| head.len())
        .map(|(_, head, tail)| (head, tail))?;
    let rest = rest.trim();
    (!rest.is_empty()).then(|| rest.to_string())
}

#[derive(Default)]
struct Rendered {
    text: String,
    flags: Vec<String>,
    flag_entries: Vec<FlagEntry>,
    see_also: Vec<ManRef>,
}

/// Render one subtree to text while harvesting flags, flag entries and refs.
fn render(node: &Node) -> Rendered {
    let mut writer = Writer::default();
    let mut out = Rendered::default();
    walk(node, &mut writer, &mut out);
    out.text = writer.finish();

    // Free-text flags, for man(7) pages, which have no `Fl` macro at all.
    out.flags.extend(flags::scan(&out.text));
    out.flags.sort();
    out.flags.dedup();

    // man(7) likewise has no `Xr`, so its cross references exist only as
    // `name(section)` prose. mdoc renders `Xr` without parentheses, so the two
    // paths cannot double-count.
    out.see_also.extend(flags::scan_refs(&out.text));
    out.see_also.sort();
    out.see_also.dedup();
    out
}

fn walk(node: &Node, writer: &mut Writer, out: &mut Rendered) {
    for (index, child) in node.children.iter().enumerate() {
        if child.kind == NodeKind::Comment || child.flags.no_print {
            continue;
        }

        // Definition-list entries: the flag/description pairs `lookup_flag`
        // answers from. mdoc `It`, man(7) `TP`/`TQ`/`IP`.
        if child.kind == NodeKind::Block && is_definition_item(child) {
            if let Some(entry) = definition_entry(child) {
                out.flag_entries.push(entry);
            }
            writer.blank_line();
            walk_item(child, writer, out);
            continue;
        }

        // The docbook shape: a term line followed by an indented `RS` block
        // holding its description. git(1) and anything else generated from
        // asciidoc is built this way, with no `TP` in sight.
        if let Some(next) = node.children.get(index + 1)
            && next.kind == NodeKind::Block
            && is_man_macro(next, ManMacro::Rs)
            && let Some(term) = pending_term(child)
            && flags::looks_like_term(&term)
        {
            out.flag_entries.push(FlagEntry {
                entry_id: String::new(),
                flags: flags::scan_term(&term),
                body: render(next).text,
                term,
            });
        }

        visit(child, writer, out);
    }
}

/// Render one node and harvest whatever it carries.
fn visit(node: &Node, writer: &mut Writer, out: &mut Rendered) {
    match node.kind {
        NodeKind::Text => {
            let decoded = roff::decode(node.text.as_deref().unwrap_or_default());
            if decoded.is_empty() {
                return;
            }
            if node.flags.no_fill && node.flags.line_start {
                writer.newline();
            }
            writer.word(
                &decoded,
                node.flags.delimiter_close,
                node.flags.delimiter_open,
            );
        }
        // Tables and equations carry their own models; their text is still
        // worth indexing, so fall through to the children.
        NodeKind::Equation | NodeKind::Table => walk(node, writer, out),
        _ => {
            match &node.macro_token {
                Some(MacroToken::Mdoc(MdocMacro::Pp | MdocMacro::Lp))
                | Some(MacroToken::Man(ManMacro::Pp | ManMacro::P | ManMacro::Lp))
                | Some(MacroToken::Roff(RoffMacro::Sp)) => writer.blank_line(),
                // `.RS 4` / `.IP "" 4`: the head holds an indent amount, not
                // content. Rendering it drops stray numbers into the prose.
                Some(MacroToken::Man(ManMacro::Rs | ManMacro::Hp))
                    if node.kind == NodeKind::Head =>
                {
                    return;
                }
                // man(7) font alternation concatenates its arguments with no
                // separator: `.BR rsyncd.conf (5),` is `rsyncd.conf(5),` and
                // `.BR \-\-exclude = PATTERN` is `--exclude=PATTERN`. Joining
                // them with spaces instead costs every man(7) cross reference,
                // since they are written this way and nothing else marks them.
                Some(MacroToken::Man(
                    ManMacro::B
                    | ManMacro::I
                    | ManMacro::Br
                    | ManMacro::Rb
                    | ManMacro::Ir
                    | ManMacro::Ri
                    | ManMacro::Bi
                    | ManMacro::Ib
                    | ManMacro::Sb
                    | ManMacro::Sm,
                )) if node.kind == NodeKind::Element => {
                    write_joined(node, writer, out);
                    return;
                }
                Some(MacroToken::Mdoc(MdocMacro::Ss)) | Some(MacroToken::Man(ManMacro::Ss))
                    if node.kind == NodeKind::Block =>
                {
                    writer.blank_line();
                    if let Some(head) = node.children.iter().find(|n| n.kind == NodeKind::Head) {
                        let title = render(head).text;
                        if !title.is_empty() {
                            writer.line(&format!("## {title}"));
                        }
                    }
                    if let Some(body) = node.children.iter().find(|n| n.kind == NodeKind::Body) {
                        walk(body, writer, out);
                    }
                    return;
                }
                Some(MacroToken::Mdoc(MdocMacro::Xr)) => {
                    if let Some(reference) = cross_reference(node) {
                        out.see_also.push(reference);
                    }
                }
                Some(MacroToken::Mdoc(MdocMacro::Fl)) => {
                    out.flags.extend(flag_from_fl(node));
                    write_flag(node, writer, out);
                    return;
                }
                // `.Nd` is the summary half of NAME. libmandoc leaves the
                // separator to the formatter, so supply it here: without it
                // NAME reads "tar manipulate tape archives" and the one-line
                // summary cannot be recovered. `Nd` is a block whose head and
                // body carry the same token, so only the block writes a dash.
                Some(MacroToken::Mdoc(MdocMacro::Nd)) if node.kind == NodeKind::Block => {
                    writer.word("-", false, false);
                    walk(node, writer, out);
                    return;
                }
                Some(MacroToken::Mdoc(MdocMacro::Dv | MdocMacro::Er | MdocMacro::Ev)) => {
                    out.flags.extend(symbols(node));
                }
                _ => {}
            }
            walk(node, writer, out);
        }
    }
}

/// An item's own content, with its term line kept in the prose too.
fn walk_item(block: &Node, writer: &mut Writer, out: &mut Rendered) {
    if let Some(head) = block.children.iter().find(|n| n.kind == NodeKind::Head) {
        let term = render(head).text;
        if !term.is_empty() {
            writer.line(&term);
        }
    }
    if let Some(body) = block.children.iter().find(|n| n.kind == NodeKind::Body) {
        walk(body, writer, out);
    }
}

/// The term an `RS` block documents, for the docbook shape.
///
/// Only the first term is a bare text sibling of its `RS` block. Every
/// later one is wrapped in a `PP` block, so the term is that block's last
/// line and the `RS` block is the *parent's* next sibling. Matching only the
/// bare-sibling case finds exactly one option per page and silently drops the
/// rest.
fn pending_term(node: &Node) -> Option<String> {
    match node.kind {
        NodeKind::Text => Some(roff::decode(node.text.as_deref()?)),
        NodeKind::Block
            if is_man_macro(node, ManMacro::Pp)
                || is_man_macro(node, ManMacro::P)
                || is_man_macro(node, ManMacro::Lp) =>
        {
            render(node)
                .text
                .lines()
                .rev()
                .find(|line| !line.trim().is_empty())
                .map(|line| line.trim().to_string())
        }
        _ => None,
    }
}

fn is_definition_item(node: &Node) -> bool {
    matches!(
        node.macro_token,
        Some(MacroToken::Mdoc(MdocMacro::It))
            | Some(MacroToken::Man(ManMacro::Tp | ManMacro::Tq | ManMacro::Ip))
    )
}

fn definition_entry(block: &Node) -> Option<FlagEntry> {
    let head = block.children.iter().find(|n| n.kind == NodeKind::Head)?;
    let term = render(head).text;
    if term.is_empty() {
        return None;
    }
    let found = flags::scan_term(&term);
    if found.is_empty() {
        return None;
    }
    let body = block
        .children
        .iter()
        .find(|n| n.kind == NodeKind::Body)
        .map(|b| render(b).text)
        .unwrap_or_default();
    Some(FlagEntry {
        entry_id: String::new(),
        flags: found,
        term,
        body,
    })
}

/// `.Xr ssh_config 5` → `ssh_config(5)`.
fn cross_reference(node: &Node) -> Option<ManRef> {
    let mut texts = node
        .children
        .iter()
        .filter(|n| n.kind == NodeKind::Text)
        .filter_map(|n| n.text.as_deref())
        .map(roff::decode);
    let name = texts.next()?;
    let section = texts.next().unwrap_or_else(|| "1".to_string());
    (!name.is_empty()).then(|| ManRef {
        name,
        section: Section::new(section),
    })
}

/// `.Fl` supplies exactly one leading dash, and no more.
///
/// The long-option idiom is `.Fl Fl auto-compress`, which libmandoc collapses
/// into a single `Fl` whose argument text is `\-auto-compress`. Decoding that
/// gives `-auto-compress`, and the macro's own dash makes it
/// `--auto-compress`. Prepending conditionally — only when the text has no
/// dash yet — is what silently turns every long option in the index into a
/// single-dash spelling no agent will ever match.
fn flag_from_fl(node: &Node) -> Vec<String> {
    node.children
        .iter()
        .filter(|c| c.kind == NodeKind::Text && !c.flags.no_print)
        .filter_map(fl_spelling)
        .collect()
}

fn fl_spelling(text_node: &Node) -> Option<String> {
    let decoded = roff::decode(text_node.text.as_deref().unwrap_or_default());
    let trimmed = decoded.trim();
    // `.Fl | Ar x` uses a bare pipe as an alternation delimiter.
    if trimmed.is_empty() || trimmed.starts_with('|') {
        return None;
    }
    Some(format!("-{trimmed}"))
}

/// Render a man(7) font-alternation element, whose arguments butt together.
fn write_joined(node: &Node, writer: &mut Writer, out: &mut Rendered) {
    let mut first = true;
    for child in &node.children {
        if child.flags.no_print || child.kind == NodeKind::Comment {
            continue;
        }
        match child.kind {
            NodeKind::Text => {
                let decoded = roff::decode(child.text.as_deref().unwrap_or_default());
                let decoded = decoded.trim();
                if decoded.is_empty() {
                    continue;
                }
                if first {
                    writer.word(decoded, child.flags.delimiter_close, false);
                    first = false;
                } else {
                    writer.append(decoded);
                }
            }
            _ => visit(child, writer, out),
        }
    }
}

/// Render an `Fl` element with the dash the formatter would have added, so the
/// prose text agrees with the harvested flag tokens.
fn write_flag(node: &Node, writer: &mut Writer, out: &mut Rendered) {
    for child in &node.children {
        if child.flags.no_print || child.kind == NodeKind::Comment {
            continue;
        }
        match child.kind {
            NodeKind::Text => {
                if let Some(spelling) = fl_spelling(child) {
                    writer.word(&spelling, child.flags.delimiter_close, false);
                } else {
                    let decoded = roff::decode(child.text.as_deref().unwrap_or_default());
                    writer.word(decoded.trim(), child.flags.delimiter_close, false);
                }
            }
            _ => visit(child, writer, out),
        }
    }
}

/// `.Dv O_CLOEXEC`, `.Er EINVAL`, `.Ev PATH` — the section 2/3 equivalent of a
/// flag, which `lookup_flag` must also find.
fn symbols(node: &Node) -> Vec<String> {
    node.children
        .iter()
        .filter(|n| n.kind == NodeKind::Text)
        .filter_map(|n| n.text.as_deref())
        .map(roff::decode)
        .filter(|t| flags::is_symbol_token(t.trim()))
        .map(|t| t.trim().to_string())
        .collect()
}

fn is_macro(node: &Node, mdoc: MdocMacro, man: ManMacro) -> bool {
    match &node.macro_token {
        Some(MacroToken::Mdoc(found)) => *found == mdoc,
        Some(MacroToken::Man(found)) => *found == man,
        _ => false,
    }
}

fn is_man_macro(node: &Node, man: ManMacro) -> bool {
    matches!(&node.macro_token, Some(MacroToken::Man(found)) if *found == man)
}

/// Assembles text with roff's spacing rules: a space between words, except
/// around the punctuation libmandoc marked as a delimiter.
#[derive(Default)]
struct Writer {
    out: String,
    suppress_next_space: bool,
}

impl Writer {
    fn word(&mut self, text: &str, no_space_before: bool, open_delimiter: bool) {
        let needs_space = !self.out.is_empty()
            && !self.out.ends_with(['\n', ' '])
            && !no_space_before
            && !self.suppress_next_space;
        if needs_space {
            self.out.push(' ');
        }
        self.out.push_str(text.trim_end());
        self.suppress_next_space = open_delimiter;
    }

    /// Append with no separator, for arguments that butt together.
    fn append(&mut self, text: &str) {
        self.out.push_str(text);
        self.suppress_next_space = false;
    }

    fn newline(&mut self) {
        while self.out.ends_with(' ') {
            self.out.pop();
        }
        if !self.out.is_empty() && !self.out.ends_with('\n') {
            self.out.push('\n');
        }
        self.suppress_next_space = false;
    }

    fn blank_line(&mut self) {
        self.newline();
        if !self.out.is_empty() && !self.out.ends_with("\n\n") {
            self.out.push('\n');
        }
    }

    fn line(&mut self, text: &str) {
        self.newline();
        self.out.push_str(text);
        self.out.push('\n');
    }

    fn finish(mut self) -> String {
        while self.out.ends_with(['\n', ' ']) {
            self.out.pop();
        }
        self.out
    }
}
