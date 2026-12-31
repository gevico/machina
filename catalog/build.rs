#![forbid(unsafe_code)]

//! Rebuilds `machina-catalog` when any embedded board, SoC, binding,
//! snippet, or firmware file changes.

fn main() {
    for dir in ["boards", "socs", "include", "snippets", "firmware"] {
        println!("cargo:rerun-if-changed={dir}");
    }
}
