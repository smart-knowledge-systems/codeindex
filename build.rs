fn main() {
    if let Some(dir) = std::env::var_os("DEP_GEMLET_MLX_RUNTIME_DIR") {
        println!(
            "cargo::rustc-link-arg=-Wl,-rpath,{}",
            std::path::Path::new(&dir).display()
        );
    }
}
