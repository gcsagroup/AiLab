fn main() {
    let icon = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap()).join("ailab.ico");
    std::fs::copy("icons/icon.ico", &icon).unwrap();
    println!("cargo:rerun-if-changed=icons/icon.ico");
    let windows = tauri_build::WindowsAttributes::new().window_icon_path(icon);
    tauri_build::try_build(tauri_build::Attributes::new().windows_attributes(windows)).unwrap();
}
