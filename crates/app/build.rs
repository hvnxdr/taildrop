fn main() {
    // `daemon_backend`: desktop Unix, where the app can drive a running `taildrop daemon`
    // over its control socket. Android always runs its own node.
    println!("cargo::rustc-check-cfg=cfg(daemon_backend)");
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let family = std::env::var("CARGO_CFG_TARGET_FAMILY").unwrap_or_default();
    if family.split(',').any(|f| f == "unix") && os != "android" {
        println!("cargo::rustc-cfg=daemon_backend");
    }
}
