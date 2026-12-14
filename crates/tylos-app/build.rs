fn main() {
    #[cfg(target_os = "windows")]
    {
        println!("cargo:rerun-if-changed=assets/tylos.rc");
        println!("cargo:rerun-if-changed=assets/tylos.ico");
        embed_resource::compile("assets/tylos.rc", embed_resource::NONE)
            .manifest_optional()
            .expect("failed to compile Windows icon resource");
    }
}
