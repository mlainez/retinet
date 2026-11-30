// SPDX-License-Identifier: MIT
// libva bindings, generated from the system's headers. libva.so.2 and
// libva-drm.so.2 keep a stable ABI, so the binary runs on any distribution.
fn main() {
    println!("cargo:rustc-link-lib=va");
    println!("cargo:rustc-link-lib=va-drm");
    println!("cargo:rerun-if-changed=src/va.h");
    let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap());
    bindgen::Builder::default()
        .header("src/va.h")
        .allowlist_function("va.*")
        .allowlist_type("VA.*|_VA.*")
        .allowlist_var("VA_.*")
        .derive_default(true)
        .layout_tests(false)
        .generate()
        .expect("libva headers (libva-dev / libva-devel) are needed to build")
        .write_to_file(out.join("va.rs"))
        .unwrap();
}
