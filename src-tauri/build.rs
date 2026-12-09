fn main() {
    // Bake the build time into the binary (unix epoch seconds) for the
    // settings page's "构建时间" line. Rebuilds refresh it automatically.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system clock before 1970")
        .as_secs();
    println!("cargo:rustc-env=DEVTERM_BUILD_UNIX={now}");
    tauri_build::build()
}
