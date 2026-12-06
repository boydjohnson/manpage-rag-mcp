//! Show the structured record for one or more man pages.
//!
//! ```text
//! cargo run -p manpage-parser --example show -- /usr/share/man/man1/tar.1
//! cargo run -p manpage-parser --example show -- --json /usr/share/man/man1/ssh.1
//! ```

fn main() -> anyhow::Result<()> {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let json = args.iter().any(|a| a == "--json");
    args.retain(|a| a != "--json");

    let parser = manpage_parser::ManParser::new();
    for path in &args {
        let page = parser.parse_path(path)?;
        if json {
            println!("{}", serde_json::to_string_pretty(&page)?);
            continue;
        }
        println!("=== {} [{:?}]", page.id, page.macro_set);
        println!("summary : {:?}", page.summary);
        println!("date    : {:?}  os: {:?}", page.date, page.os);
        println!("headings: {}", page.headings.join(", "));
        println!("see also: {}", render_refs(&page.see_also));
        for chunk in &page.chunks {
            println!(
                "\n-- {} ({} chars, {} flags, {} entries)  {}",
                chunk.heading,
                chunk.body.len(),
                chunk.flags.len(),
                chunk.flag_entries.len(),
                chunk.uri()
            );
            if !chunk.flags.is_empty() {
                println!("   flags: {}", preview_list(&chunk.flags));
            }
            for entry in chunk.flag_entries.iter().take(3) {
                println!(
                    "   [{}] {} => {}",
                    entry.flags.join(" "),
                    entry.term,
                    first_line(&entry.body, 70)
                );
            }
            println!("   body: {}", first_line(&chunk.body, 100));
        }
    }
    Ok(())
}

fn render_refs(refs: &[manpage_parser::ManRef]) -> String {
    let shown: Vec<String> = refs.iter().take(8).map(ToString::to_string).collect();
    format!("{} ({} total)", shown.join(", "), refs.len())
}

fn preview_list(items: &[String]) -> String {
    let shown: Vec<&str> = items.iter().take(12).map(String::as_str).collect();
    format!("{} ... ({})", shown.join(" "), items.len())
}

fn first_line(text: &str, width: usize) -> String {
    let line = text.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
    if line.chars().count() > width {
        let cut: String = line.chars().take(width).collect();
        format!("{cut}...")
    } else {
        line.to_string()
    }
}
