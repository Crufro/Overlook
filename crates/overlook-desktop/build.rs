fn main() {
    #[cfg(windows)]
    {
        let icon_path = std::path::Path::new("../../assets/icon.ico");
        if icon_path.exists() {
            println!("cargo:rerun-if-changed=../../assets/icon.ico");
            let mut res = winresource::WindowsResource::new();
            res.set_icon("../../assets/icon.ico");
            res.set("ProductName", "Overlook");
            res.set("FileDescription", "Overlook Native Rust NVR");
            let _ = res.compile();
        }
    }
}
