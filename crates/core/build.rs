//! Optional plug-in support that stays on one machine. `plugins` at the root of the
//! repository is ignored by git, a checkout without it builds the plain module instead.
fn main() {
    println!("cargo:rustc-check-cfg=cfg(local_plugins)");
    println!("cargo:rerun-if-changed=src/plugins");
    let support = "../../plugins/mod.rs";
    if std::path::Path::new(support).is_file() {
        println!("cargo:rerun-if-changed={support}");
        println!("cargo:rustc-cfg=local_plugins");
    }
}
