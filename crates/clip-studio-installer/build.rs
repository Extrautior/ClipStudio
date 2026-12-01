#[path = "../../scripts/windows-resource.rs"]
mod windows_resource;

fn main() {
    println!("cargo:rerun-if-env-changed=CLIP_STUDIO_INSTALLER_PAYLOAD");
    if std::env::var_os("CARGO_FEATURE_PACKAGED").is_some() {
        if let Some(payload) = std::env::var_os("CLIP_STUDIO_INSTALLER_PAYLOAD") {
            println!(
                "cargo:rerun-if-changed={}",
                std::path::Path::new(&payload).display()
            );
        }
        windows_resource::embed_icon("../../assets/installer/noisetoggle.ico", "ClipStudioSetup");
    }
}
