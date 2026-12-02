fn main() {
    // SQLx embeds the directory at compile time, including newly added migrations.
    println!("cargo:rerun-if-changed=migrations");
    tauri_build::build()
}
