#[path = "../../scripts/windows-resource.rs"]
mod windows_resource;

fn main() {
    windows_resource::embed_icon(
        "../../assets/installer/noisetoggle.ico",
        "NoiseToggleClipStudio",
    );
}
