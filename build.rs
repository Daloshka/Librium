fn main() {
    #[cfg(windows)]
    {
        println!("cargo:rerun-if-changed=assets/librium.rc");
        println!("cargo:rerun-if-changed=assets/icon.ico");
        embed_resource::compile("assets/librium.rc", embed_resource::NONE)
            .manifest_required()
            .expect("compile Librium application icon");
    }
}
