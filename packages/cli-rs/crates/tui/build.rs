// The upstream Rust sources still distinguish the two optional carriers.
// Neither is a Cargo feature in this fork, including under --all-features.
fn main() {
    println!("cargo::rustc-check-cfg=cfg(script)");
    println!("cargo::rustc-check-cfg=cfg(feature, values(\"ts\", \"script\"))");
}
