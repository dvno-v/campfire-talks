fn main() {
    let shared = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../ui");
    let config = slint_build::CompilerConfiguration::new()
        .with_style("material-dark".into())
        .with_include_paths(vec![shared]);
    slint_build::compile_with_config("ui/host.slint", config).expect("Slint UI compiles");
}
