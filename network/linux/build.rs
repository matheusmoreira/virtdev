fn main() {
    if std::env::var_os("CARGO_FEATURE_RUNTIME").is_some() {
        // Only the freestanding binary omits the system C runtime. Test
        // harnesses and downstream library users keep their normal linker.
        for argument in ["-nostartfiles", "-static", "-no-pie"] {
            println!("cargo:rustc-link-arg-bin=virtdev-net={argument}");
        }
    }
    println!("cargo:rerun-if-changed=build.rs");
}
