fn main() {
    if let Ok(bundled) = std::env::var("CODOXA_BUNDLE") {
        println!("cargo:rustc-env=CODOXA_BUNDLE={}", bundled);
    }
}
