//! Optional ELF SONAME injection for packaged builds (`XUCHE_SONAME=libxuche_client.so.0`).
//!
//! Local development builds leave `XUCHE_SONAME` unset so GTK/Qt `test-local.sh`
//! continues linking directly against `target/{debug,release}/libxuche_client.so`.

fn main() {
    println!("cargo:rerun-if-env-changed=XUCHE_SONAME");

    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os == "linux" {
        if let Ok(soname) = std::env::var("XUCHE_SONAME") {
            let soname = soname.trim();
            if !soname.is_empty() {
                println!("cargo:rustc-cdylib-link-arg=-Wl,-soname,{soname}");
            }
        }
    }
}
