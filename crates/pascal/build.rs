fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=grammar/src");

    #[cfg(feature = "load-grammars")]
    compile_grammar();
}

#[cfg(feature = "load-grammars")]
fn compile_grammar() {
    let source = std::path::Path::new("grammar/src");
    let mut build = cc::Build::new();
    build
        .std("c11")
        .include(source)
        .file(source.join("parser.c"))
        .file(source.join("scanner.c"))
        .warnings(false)
        // Debug builds of Zed would parse the units of a project too slowly otherwise.
        .opt_level(2);
    if build.get_compiler().is_like_msvc() {
        build.flag("-utf-8");
    }
    build.compile("tree-sitter-pascal");
}
