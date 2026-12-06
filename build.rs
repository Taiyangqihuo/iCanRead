fn main() {
    if cfg!(target_os = "windows") {
        embed_resource::compile("resources/windows/app.rc", embed_resource::NONE)
            .manifest_optional()
            .unwrap();
    }
}
