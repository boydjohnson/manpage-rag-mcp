//! What environments this host's `manpath` comes to.
//!
//!     cargo run -p man-parser --example envs

fn main() {
    let roots = man_parser::man_roots(&[]);
    let envs = man_parser::environments(&roots);
    println!("{} roots -> {} environments\n", roots.len(), envs.len());
    for env in &envs {
        let extends = env.extends.as_deref().unwrap_or("-");
        println!(
            "{:<18} extends {:<8} {} root(s){}",
            env.name,
            extends,
            env.roots.len(),
            if env.name == man_parser::HOST {
                "   (default)"
            } else {
                ""
            }
        );
        if env.name != man_parser::HOST {
            for root in &env.roots {
                println!("    {}", root.display());
            }
        }
    }
}
