fn main() {
    println!("cargo::rustc-check-cfg=cfg(script)");
    println!("cargo::rustc-check-cfg=cfg(feature, values(\"script\"))");
}
