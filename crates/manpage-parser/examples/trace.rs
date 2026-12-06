//! Why a page the host has is or is not in the corpus, and what it answers to.
//!
//!     cargo run -p manpage-parser --example trace -- ssh 1
//!     cargo run -p manpage-parser --example trace          # corpus totals
fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let roots = manpage_parser::man_roots(&[]);
    let found = manpage_parser::discover(&roots);
    let discovered = found.len();
    let resolved = manpage_parser::resolve(found);
    let groups = &resolved.groups;
    let named: usize = groups.iter().map(|group| group.names.len()).sum();

    if args.is_empty() {
        println!(
            "{} roots, {discovered} files discovered\n\
             {} pages, {named} names ({} aliases), {} shadowed",
            roots.len(),
            groups.len(),
            named - groups.len(),
            resolved.shadowed_in(&roots)
        );
        let mut widest: Vec<_> = groups.iter().filter(|g| g.names.len() > 1).collect();
        widest.sort_by_key(|g| std::cmp::Reverse(g.names.len()));
        println!("\nwidest alias groups:");
        for group in widest.iter().take(8) {
            let names: Vec<&str> = group.names.iter().map(|(n, _)| n.as_str()).collect();
            println!("  {:>3}  {}", names.len(), names.join(" "));
        }
        return;
    }

    let (want, section) = (args[0].as_str(), args[1].as_str());
    let hit = groups.iter().find(|group| {
        group
            .names
            .iter()
            .any(|(name, sect)| name == want && sect.as_str() == section)
    });
    match hit {
        None => println!("{want}({section}) is not in the corpus"),
        Some(group) => {
            let names: Vec<&str> = group.names.iter().map(|(n, _)| n.as_str()).collect();
            println!("file     {}", group.file.path.display());
            println!("names    {}", names.join(" "));
            let parser = manpage_parser::ManParser::new().with_include_roots(roots.clone());
            match parser.parse_group(group) {
                Ok(page) => println!(
                    "declares {:?}  ->  canonical {}({})",
                    page.title.as_deref().unwrap_or("-"),
                    page.id.name,
                    page.id.section.as_str()
                ),
                Err(error) => println!("parse failed: {error}"),
            }
        }
    }
}
