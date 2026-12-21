//! Only tagged builds may replace themselves. Use the release workflow's exact
//! asset names and the digest returned by GitHub, never a URL from release notes.
use semver::Version;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::time::Duration;

pub const RELEASES: &str = "https://github.com/Kamkmgamer/KamkmDirStat/releases";
const LATEST: &str = "https://api.github.com/repos/Kamkmgamer/KamkmDirStat/releases/latest";
pub const CURRENT: Option<&str> = option_env!("KAMKM_VERSION");
const LIMIT: u64 = 160 << 20;

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    assets: Vec<Asset>,
}

#[derive(Clone, Deserialize)]
struct Asset {
    name: String,
    size: u64,
    digest: Option<String>,
}

#[derive(Clone)]
pub struct Update {
    pub tag: String,
    asset: Option<Asset>,
}

impl Update {
    pub fn installable(&self) -> bool {
        CURRENT.is_some() && self.asset.is_some() && supported()
    }
}

fn asset_name() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => Some("KamkmDirStat-windows-x64-portable.exe"),
        ("linux", "x86_64") => Some("KamkmDirStat-linux-x64.tar.gz"),
        ("linux", "aarch64") => Some("KamkmDirStat-linux-arm64.tar.gz"),
        _ => None,
    }
}

fn dir_writable(dir: &std::path::Path) -> bool {
    tempfile::Builder::new()
        .prefix(".kamkm-update-check-")
        .tempfile_in(dir)
        .is_ok()
}

pub fn supported() -> bool {
    static SUPPORTED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *SUPPORTED.get_or_init(|| {
        // Leave system packages, Inno Setup installs and signed app bundles to their installers.
        if asset_name().is_none() {
            return false;
        }
        let Ok(path) = std::env::current_exe() else {
            return false;
        };
        if cfg!(target_os = "linux")
            && ["/usr", "/bin", "/sbin", "/opt", "/snap", "/nix", "/app", "/var/lib/flatpak"]
                .iter()
                .any(|p| path.starts_with(p))
        {
            return false;
        }
        let Some(dir) = path.parent() else {
            return false;
        };
        if cfg!(windows) && dir.join("unins000.exe").exists() {
            return false;
        }
        dir_writable(dir)
    })
}

fn version(tag: &str) -> Result<Version, String> {
    Version::parse(tag.strip_prefix('v').unwrap_or(tag)).map_err(|_| "Invalid release version.".into())
}

fn select(release: Release, current: Option<&str>) -> Result<Option<Update>, String> {
    let v = version(&release.tag_name)?;
    if release.draft || release.prerelease || !v.pre.is_empty() || !v.build.is_empty() {
        return Ok(None);
    }
    if let Some(tag) = current
        && v.cmp_precedence(&version(tag)?).is_le()
    {
        return Ok(None);
    }
    let asset = release
        .assets
        .into_iter()
        .find(|a| Some(a.name.as_str()) == asset_name() && (1..=LIMIT).contains(&a.size) && digest(a).is_some());
    Ok(Some(Update {
        tag: release.tag_name,
        asset,
    }))
}

fn digest(asset: &Asset) -> Option<&str> {
    asset
        .digest
        .as_deref()?
        .strip_prefix("sha256:")
        .filter(|s| s.len() == 64 && s.bytes().all(|c| c.is_ascii_hexdigit()))
}

fn client(timeout: u64) -> ureq::Agent {
    let tls = ureq::tls::TlsConfig::builder()
        .provider(ureq::tls::TlsProvider::NativeTls)
        .root_certs(ureq::tls::RootCerts::PlatformVerifier)
        .build();
    ureq::Agent::config_builder()
        .tls_config(tls)
        .user_agent("KamkmDirStat-updater")
        .https_only(true)
        .timeout_global(Some(Duration::from_secs(timeout)))
        .build()
        .into()
}

pub fn check() -> Result<Option<Update>, String> {
    let mut response = client(20).get(LATEST).call().map_err(|e| e.to_string())?;
    let data = response
        .body_mut()
        .with_config()
        .limit(2 << 20)
        .read_to_vec()
        .map_err(|e| e.to_string())?;
    let release = serde_json::from_slice(&data).map_err(|e| e.to_string())?;
    select(release, CURRENT)
}

fn verified_copy(asset: &Asset, mut input: impl Read, mut output: impl Write) -> Result<(), String> {
    let mut hash = Sha256::new();
    let mut bytes = 0;
    let mut buf = [0; 65536];
    loop {
        let len = input.read(&mut buf).map_err(|e| e.to_string())?;
        if len == 0 {
            break;
        }
        bytes += len as u64;
        if bytes > asset.size || bytes > LIMIT {
            return Err("Download exceeded its published size.".into());
        }
        output.write_all(&buf[..len]).map_err(|e| e.to_string())?;
        hash.update(&buf[..len]);
    }
    let actual = data_encoding::HEXLOWER.encode(&hash.finalize());
    if bytes != asset.size || !digest(asset).is_some_and(|d| d.eq_ignore_ascii_case(&actual)) {
        return Err("Download failed verification. The application was left unchanged.".into());
    }
    output.flush().map_err(|e| e.to_string())
}

fn download(update: &Update) -> Result<tempfile::NamedTempFile, String> {
    let asset = update.asset.as_ref().ok_or("No matching download.")?;
    let url = format!("{RELEASES}/download/{}/{}", update.tag, asset.name);
    let mut response = client(240).get(&url).call().map_err(|e| e.to_string())?;
    let mut file = tempfile::NamedTempFile::new().map_err(|e| e.to_string())?;
    verified_copy(asset, response.body_mut().as_reader(), &mut file)?;
    Ok(file)
}

#[cfg(target_os = "linux")]
fn binary(archive: tempfile::NamedTempFile) -> std::io::Result<tempfile::NamedTempFile> {
    use std::io::{Error, Seek};
    let mut archive = archive;
    archive.rewind()?;
    let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(archive));
    let folder = asset_name().unwrap().trim_end_matches(".tar.gz");
    let wanted = std::path::Path::new(folder).join("kamkmdirstat");
    for entry in tar.entries()? {
        let entry = entry?;
        if entry.path()?.as_ref() == wanted && entry.header().entry_type().is_file() {
            let mut file = tempfile::NamedTempFile::new()?;
            let size = std::io::copy(&mut entry.take(LIMIT + 1), &mut file)?;
            if (1..=LIMIT).contains(&size) {
                return Ok(file);
            }
        }
    }
    Err(Error::other("The Linux package did not contain the expected program."))
}

pub fn install(update: &Update) -> Result<std::path::PathBuf, String> {
    if !update.installable() {
        return Err("Use the installer on the releases page.".into());
    }
    // Linux current_exe() may refer to the unlinked image after replacement.
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let file = download(update)?;
    #[cfg(target_os = "linux")]
    let file = binary(file).map_err(|e| e.to_string())?;
    let path = file.into_temp_path();
    #[cfg(windows)]
    let result = with_rollback(&exe, || self_replace::self_replace(&path));
    #[cfg(not(windows))]
    let result = self_replace::self_replace(&path);
    result
        .map(|_| exe)
        .map_err(|e| format!("Could not replace the application. {e}"))
}

// On Windows self-replace relocates the running image before copying the new one.
// Keep a recoverable copy on the same volume until the replacement succeeds.
#[cfg(any(windows, test))]
fn with_rollback(exe: &std::path::Path, replace: impl FnOnce() -> std::io::Result<()>) -> std::io::Result<()> {
    use std::io::Error;
    let parent = exe.parent().ok_or_else(|| Error::other("No application folder."))?;
    let mut backup = tempfile::NamedTempFile::new_in(parent)?;
    std::io::copy(&mut std::fs::File::open(exe)?, &mut backup)?;
    backup.as_file().sync_all()?;
    if let Err(error) = replace() {
        if !exe.exists() {
            backup.persist_noclobber(exe).map_err(|e| {
                let reason = e.error;
                let copy = e.file.into_temp_path();
                let path = copy.to_path_buf();
                let _ = copy.keep();
                Error::other(format!("{error}. Recovery failed ({reason}). Backup at {}", path.display()))
            })?;
        }
        return Err(error);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Asset {
        Asset {
            name: asset_name().unwrap_or("unavailable").into(),
            size: 3,
            digest: Some("sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad".into()),
        }
    }

    #[test]
    fn releases_are_stable_and_strictly_newer() {
        let release = |tag: &str| Release {
            tag_name: tag.into(),
            draft: false,
            prerelease: false,
            assets: vec![sample()],
        };
        for old in ["v0.8.0", "v0.9.0", "v0.10.0-rc.1"] {
            assert!(select(release(old), Some("v0.9.0")).unwrap().is_none());
        }
        let newer = select(release("v0.10.0"), Some("v0.9.0")).unwrap().unwrap();
        assert_eq!(newer.asset.is_some(), asset_name().is_some());
        assert!(select(release("../other"), None).is_err());
        let mut draft = release("v1.0.0");
        draft.draft = true;
        assert!(select(draft, None).unwrap().is_none());
    }

    #[test]
    fn failed_replacement_restores_the_original_program() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("sample.exe");
        std::fs::write(&exe, b"working copy").unwrap();
        let result = with_rollback(&exe, || {
            std::fs::remove_file(&exe)?;
            Err(std::io::Error::other("simulated copy failure"))
        });
        assert!(result.is_err());
        assert_eq!(std::fs::read(exe).unwrap(), b"working copy");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn reject_truncated_oversize_and_corrupt_downloads() {
        let asset = sample();
        assert!(verified_copy(&asset, &b"abc"[..], Vec::new()).is_ok());
        for data in ["ab", "abcd", "abc ", "bad"] {
            assert!(verified_copy(&asset, data.as_bytes(), Vec::new()).is_err());
        }
    }

    #[test]
    #[ignore = "downloads the current public release without installing it"]
    fn verify_published_download() {
        let update = check().unwrap().unwrap();
        let file = download(&update).unwrap();
        assert_eq!(file.as_file().metadata().unwrap().len(), update.asset.unwrap().size);
    }
}
