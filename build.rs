/// Icon of the Windows programs. GPUI uses resource number 1 for its windows.
fn main() {
    println!("cargo:rerun-if-changed=icon/copydb.rc");
    println!("cargo:rerun-if-changed=icon/copydb.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        embed_resource::compile("icon/copydb.rc", embed_resource::NONE).manifest_required().unwrap();
    }
}
