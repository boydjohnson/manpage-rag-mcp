//! Parse every man page on the host and report coverage.
//!
//! This is the crate's acceptance check: a parser that works on `tar(1)` and
//! falls over on half the corpus is not useful to an index.
//!
//! ```text
//! cargo run --release -p manpage-parser --example sweep
//! cargo run --release -p manpage-parser --example sweep -- --failures
//! ```

use std::collections::BTreeMap;
use std::time::Instant;

use manpage_parser::{MacroSet, ManParser, man_roots};

fn main() -> anyhow::Result<()> {
    let show_failures = std::env::args().any(|a| a == "--failures");
    let roots = man_roots(&[]);
    eprintln!("roots: {}", roots.len());

    let started = Instant::now();
    let found = manpage_parser::discover(&roots);
    let discovered = found.len();
    // Fold duplicates the way an index does, so the counts below describe
    // the same population it ends up holding. Shadowing is no longer part of
    // that: it is asked per environment now, so it is reported against this
    // host's own manpath rather than applied once (DESIGN.md §10.5).
    let resolved = manpage_parser::resolve(found);
    let groups = &resolved.groups;
    let named: usize = groups.iter().map(|group| group.names.len()).sum();
    eprintln!(
        "discovered {discovered} files -> {} pages answering to {named} names \
         ({} aliases, {} shadowed on this manpath) in {:?}",
        groups.len(),
        named - groups.len(),
        resolved.shadowed_in(&roots),
        started.elapsed()
    );

    let parser = ManParser::new().with_include_roots(roots.clone());
    let started = Instant::now();

    let mut stats = Stats::default();
    for group in groups {
        match parser.parse_group(group) {
            Ok(page) => stats.record(&page, show_failures),
            Err(error) => {
                stats.failed += 1;
                *stats.errors.entry(error_kind(&error)).or_default() += 1;
                if show_failures && stats.failed <= 20 {
                    eprintln!("FAIL {}: {error}", group.file.path.display());
                }
            }
        }
    }
    stats.report(groups.len(), started.elapsed());
    Ok(())
}

fn error_kind(error: &manpage_parser::Error) -> String {
    match error {
        manpage_parser::Error::Parse(e) => format!("parse/{:?}", e.kind),
        manpage_parser::Error::Io { .. } => "io".to_string(),
        manpage_parser::Error::NotAManPage(_) => "not-a-man-page".to_string(),
    }
}

#[derive(Default)]
struct Stats {
    failed: usize,
    parsed: usize,
    mdoc: usize,
    man: usize,
    unknown_macro_set: usize,
    aliases: usize,
    no_chunks: usize,
    no_name: usize,
    no_summary: usize,
    no_summary_with_name: usize,
    with_flag_entries: usize,
    flag_entries: usize,
    flags: usize,
    see_also: usize,
    errors: BTreeMap<String, usize>,
    sections: BTreeMap<String, usize>,
    headings: BTreeMap<String, usize>,
}

impl Stats {
    fn record(&mut self, page: &manpage_parser::ManPage, verbose: bool) {
        self.parsed += 1;
        match page.macro_set {
            MacroSet::Mdoc => self.mdoc += 1,
            MacroSet::Man => self.man += 1,
            MacroSet::Unknown => self.unknown_macro_set += 1,
        }
        if page.alias_target.is_some() {
            self.aliases += 1;
        }
        if page.chunks.is_empty() {
            self.no_chunks += 1;
            if verbose && self.no_chunks <= 400 {
                eprintln!(
                    "NO CHUNKS {} ({:?}) {}",
                    page.id,
                    page.macro_set,
                    page.id.path.display()
                );
            }
        }
        if page.chunk("NAME").is_none() {
            self.no_name += 1;
        }
        if page.summary.is_none() {
            self.no_summary += 1;
            // Only interesting when the page *has* a NAME we failed to split;
            // aliases legitimately have none and would fill the sample.
            if verbose && let Some(name) = page.chunk("NAME") {
                self.no_summary_with_name += 1;
                if self.no_summary_with_name <= 12 {
                    eprintln!("NO SUMMARY {} :: {:?}", page.id, name.body);
                }
            }
        }
        let entries: usize = page.chunks.iter().map(|c| c.flag_entries.len()).sum();
        self.flag_entries += entries;
        if entries > 0 {
            self.with_flag_entries += 1;
        }
        self.flags += page.flags().len();
        self.see_also += page.see_also.len();
        *self
            .sections
            .entry(page.id.section.to_string())
            .or_default() += 1;
        for heading in &page.headings {
            *self.headings.entry(heading.clone()).or_default() += 1;
        }
    }

    fn report(&self, total: usize, elapsed: std::time::Duration) {
        let pct = |n: usize| {
            if total == 0 {
                0.0
            } else {
                n as f64 * 100.0 / total as f64
            }
        };
        println!("\n=== {total} pages in {elapsed:?}");
        println!(
            "  {:>6} us/page",
            elapsed.as_micros() as usize / total.max(1)
        );
        println!(
            "parsed          {:>6} ({:.1}%)",
            self.parsed,
            pct(self.parsed)
        );
        println!(
            "failed          {:>6} ({:.1}%)",
            self.failed,
            pct(self.failed)
        );
        for (kind, count) in &self.errors {
            println!("    {kind:<24} {count:>6}");
        }
        println!("mdoc(7)         {:>6} ({:.1}%)", self.mdoc, pct(self.mdoc));
        println!("man(7)          {:>6} ({:.1}%)", self.man, pct(self.man));
        println!("no macro set    {:>6}", self.unknown_macro_set);
        println!(".so aliases     {:>6}", self.aliases);
        println!(
            "no chunks       {:>6} ({:.1}%)",
            self.no_chunks,
            pct(self.no_chunks)
        );
        println!(
            "no NAME chunk   {:>6} ({:.1}%)",
            self.no_name,
            pct(self.no_name)
        );
        println!(
            "no summary      {:>6} ({:.1}%)",
            self.no_summary,
            pct(self.no_summary)
        );
        println!(
            "pages w/ flag entries {:>6} ({:.1}%)",
            self.with_flag_entries,
            pct(self.with_flag_entries)
        );
        println!("flag entries    {:>6}", self.flag_entries);
        println!("flag tokens     {:>6}", self.flags);
        println!("see-also edges  {:>6}", self.see_also);

        println!("\ntop sections:");
        for (section, count) in top(&self.sections, 12) {
            println!("  {section:<8} {count:>6}");
        }
        println!("\ntop headings:");
        for (heading, count) in top(&self.headings, 16) {
            println!("  {heading:<28} {count:>6}");
        }
    }
}

fn top(map: &BTreeMap<String, usize>, n: usize) -> Vec<(String, usize)> {
    let mut items: Vec<(String, usize)> = map.iter().map(|(k, v)| (k.clone(), *v)).collect();
    items.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    items.truncate(n);
    items
}
