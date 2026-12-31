fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    // `rust-embed` only notices changes to the files that it already embeds, but every build of the
    // client has new file names.
    if std::env::var_os("CARGO_FEATURE_EMBED_WEB").is_some() {
        println!("cargo:rerun-if-changed=../../web/dist");
    }
}
