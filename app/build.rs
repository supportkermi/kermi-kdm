fn main() {
    let _ = embed_resource::compile("app.rc", embed_resource::NONE);
    println!("cargo:rerun-if-changed=app.rc");
    println!("cargo:rerun-if-changed=assets/kdm.ico");
    println!("cargo:rerun-if-changed=../extension");
    println!("cargo::rustc-check-cfg=cfg(kdm_bundle)");
    // Embed the native-messaging host when a release build of it exists (build nmhost first).
    let host = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../target/release/kdm-nmhost.exe");
    println!("cargo:rerun-if-changed={}", host.display());
    if host.exists() {
        println!("cargo:rustc-cfg=kdm_bundle");
        println!("cargo:rustc-env=KDM_NMHOST_PATH={}", host.canonicalize().unwrap().display());
    }
}
