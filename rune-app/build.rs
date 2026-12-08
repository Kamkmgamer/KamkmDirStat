//! Embeds the icon, version information and manifest in the Windows executable, from the same
//! files the Go app used (winres/). KAMKM_VERSION (a tag such as v1.2.3) sets the version.
//!
//! Embeds the native server scanner builds from ../helperbin when they are there (they are
//! made by `go run ./tools/buildhelper` and not committed). Without them the app scans
//! servers with its Python report instead, as the Go app does.

fn main() {
    embed_helpers();
    embed_windows_resources();
}

fn embed_helpers() {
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

fn embed_windows_resources() {
    println!("cargo:rerun-if-changed=../winres/icon.ico");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=KAMKM_VERSION");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let version = std::env::var("KAMKM_VERSION").unwrap_or_default();
    let version = version.trim_start_matches('v');
    let mut parts: Vec<u64> = version
        .split(|c: char| !c.is_ascii_digit())
        .take_while(|p| !p.is_empty())
        .take(4)
        .filter_map(|p| p.parse().ok())
        .collect();
    if parts.is_empty() {
        parts = env!("CARGO_PKG_VERSION").split('.').filter_map(|p| p.parse().ok()).collect();
    }
    parts.resize(4, 0);
    let packed = (parts[0] << 48) | (parts[1] << 32) | (parts[2] << 16) | parts[3];
    let text = format!("{}.{}.{}.{}", parts[0], parts[1], parts[2], parts[3]);

    let mut res = winresource::WindowsResource::new();
    res.set_icon("../winres/icon.ico")
        .set("FileDescription", "KamkmDirStat")
        .set("ProductName", "KamkmDirStat")
        .set("InternalName", "KamkmDirStat")
        .set("OriginalFilename", "KamkmDirStat.exe")
        .set("FileVersion", &text)
        .set("ProductVersion", &text)
        .set_version_info(winresource::VersionInfo::FILEVERSION, packed)
        .set_version_info(winresource::VersionInfo::PRODUCTVERSION, packed)
        .set_manifest(
            r#"<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <trustInfo xmlns="urn:schemas-microsoft-com:asm.v3">
    <security><requestedPrivileges><requestedExecutionLevel level="asInvoker" uiAccess="false"/></requestedPrivileges></security>
  </trustInfo>
  <application xmlns="urn:schemas-microsoft-com:asm.v3">
    <windowsSettings>
      <dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">true/pm</dpiAware>
      <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">permonitorv2,permonitor</dpiAwareness>
      <longPathAware xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">true</longPathAware>
    </windowsSettings>
  </application>
  <dependency><dependentAssembly>
    <assemblyIdentity type="win32" name="Microsoft.Windows.Common-Controls" version="6.0.0.0" processorArchitecture="*" publicKeyToken="6595b64144ccf1df" language="*"/>
  </dependentAssembly></dependency>
</assembly>"#,
        );
    if let Err(e) = res.compile() {
        // A missing resource compiler shouldn't stop development builds.
        println!("cargo:warning=Windows resources were not embedded: {e}");
    }
}
