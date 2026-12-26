fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    // Where FreeBSD packages put libxcb, xkbcommon and fontconfig.
    println!("cargo:rustc-link-search=native=/usr/local/lib");
}
