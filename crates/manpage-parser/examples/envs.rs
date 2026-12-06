//! What environments this host's `manpath` comes to.
//!
//!     cargo run -p manpage-parser --example envs

fn main() {
    let roots = manpage_parser::man_roots(&[]);
    let envs = manpage_parser::environments(&roots);
    println!("{} roots -> {} environments\n", roots.len(), envs.len());
    for env in &envs {
        let extends = env.extends.as_deref().unwrap_or("-");
        println!(
            "{:<18} extends {:<8} {} root(s){}",
            env.name,
            extends,
            env.roots.len(),
            if env.name == manpage_parser::HOST {
                "   (default)"
            } else {
                ""
            }
        );
        if env.name != manpage_parser::HOST {
            for root in &env.roots {
                println!("    {}", root.display());
            }
        }
    }
}
