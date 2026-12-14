fn main() {
    println!("cargo:rerun-if-changed=packaging/windows.rc");
    println!("cargo:rerun-if-changed=assets/icon.ico");
    embed_resource::compile("packaging/windows.rc", embed_resource::NONE)
        .manifest_optional()
        .unwrap();
}
