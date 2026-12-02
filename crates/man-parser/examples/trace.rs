//! Why a page the host has is or is not in the corpus.
//!
//!     cargo run -p man-parser --example trace -- ssh 1
fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        let roots = man_parser::man_roots(&[]);
        let found = man_parser::discover(&roots);
        let discovered = found.len();
        let kept = man_parser::resolve(found);
        println!("discovered {discovered}, after resolve {}", kept.len());
        let mut by_section: std::collections::BTreeMap<String, usize> = Default::default();
        for file in &kept {
            *by_section.entry(file.section.as_str().to_string()).or_default() += 1;
        }
        let mut top: Vec<_> = by_section.into_iter().collect();
        top.sort_by_key(|(_, count)| std::cmp::Reverse(*count));
        for (section, count) in top.iter().take(8) {
            println!("  {section:<6} {count}");
        }
        return;
    }
    let (want, section) = (args[0].as_str(), args[1].as_str());
    let roots = man_parser::man_roots(&[]);
    let found = man_parser::discover(&roots);
    let matching: Vec<_> = found
        .iter()
        .filter(|f| f.name == want && f.section.as_str() == section)
        .collect();
    println!("roots: {}", roots.len());
    println!("discovered {} files, {} named {want}({section})", found.len(), matching.len());
    for f in &matching {
        println!("  {}", f.path.display());
    }
    let kept = man_parser::resolve(found);
    let after: Vec<_> = kept
        .iter()
        .filter(|f| f.name == want && f.section.as_str() == section)
        .collect();
    println!("after resolve: {} named {want}({section})", after.len());
    for f in &after {
        println!("  {}", f.path.display());
    }
}
