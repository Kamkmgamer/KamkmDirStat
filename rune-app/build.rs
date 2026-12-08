// Embeds the native server scanner builds from ../helperbin when they are there (they are
// made by `go run ./tools/buildhelper` and not committed). Without them the app scans
// servers with its Python report instead, as the Go app does.
fn main() {
    println!("cargo::rustc-check-cfg=cfg(kds_helper_amd64)");
    println!("cargo::rustc-check-cfg=cfg(kds_helper_arm64)");
    println!("cargo::rerun-if-changed=../helperbin");
    for arch in ["amd64", "arm64"] {
        let file = format!("../helperbin/kamkm-helper-linux-{arch}.gz");
        println!("cargo::rerun-if-changed={file}");
        if std::path::Path::new(&file).is_file() {
            println!("cargo::rustc-cfg=kds_helper_{arch}");
        }
    }
}
