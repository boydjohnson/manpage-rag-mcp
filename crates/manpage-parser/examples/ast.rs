//! Print the libmandoc syntax tree for a snippet of roff, for development.
//!
//! ```text
//! cargo run -p manpage-parser --example ast -- '.Sh NAME' '.Nm tar'
//! ```

use libmandoc_rs::{IncludePolicy, Node, NodeKind, ParseOptions, Parser};

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let parser = Parser::new(ParseOptions {
        includes: IncludePolicy::Deny,
        ..Default::default()
    });

    // A single existing path is parsed as a file; anything else is treated as
    // roff source lines.
    let report = if args.len() == 1 && std::path::Path::new(&args[0]).is_file() {
        parser.parse_file(&args[0])?
    } else {
        let source = format!(".Dd today\n.Dt T 1\n.Os\n{}\n", args.join("\n"));
        parser.parse_bytes("t.1", source.as_bytes())?
    };
    walk(&report.document.root, 0);
    Ok(())
}

fn walk(node: &Node, depth: usize) {
    if node.kind != NodeKind::Comment {
        println!(
            "{:indent$}{:?} {:?} text={:?}{}",
            "",
            node.kind,
            node.macro_token,
            node.text,
            if node.flags.no_print { " NOPRINT" } else { "" },
            indent = depth * 2
        );
    }
    for child in &node.children {
        walk(child, depth + 1);
    }
}
