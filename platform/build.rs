//! Rebuilds the crate when an embedded catalog file changes.

fn main() {
    for dir in ["boards", "soc", "dts", "snippets"] {
        println!("cargo:rerun-if-changed={dir}");
    }
}
