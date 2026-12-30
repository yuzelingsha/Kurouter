//! Optional plug-in support that stays on one machine. `plugins` at the root of the
//! repository is ignored by git, a checkout without it builds the plain module instead.
#[path = "src/vocabulary.rs"]
mod vocabulary;

fn main() {
    println!("cargo:rustc-check-cfg=cfg(local_plugins)");
    println!("cargo:rerun-if-changed=src/plugins");
    let support = "../../plugins/mod.rs";
    if std::path::Path::new(support).is_file() {
        println!("cargo:rerun-if-changed={support}");
        println!("cargo:rustc-cfg=local_plugins");
    }

    println!("cargo:rerun-if-changed=src/vocabulary.rs");
    let tokenizer = tiktoken_rs::o200k_base().expect("vocabulary");
    let words: Vec<_> = (0..).map_while(|rank| tokenizer.decode_bytes(&[rank]).ok()).collect();
    let out = std::path::Path::new(&std::env::var("OUT_DIR").unwrap()).join("o200k_base.bin");
    std::fs::write(out, vocabulary::lay_out(&words)).expect("vocabulary file");
}
