//! Port of hosttrust.go. A server's host key is checked against the keys the user chose to
//! always trust, which the app keeps in known_hosts form beside its settings, and against
//! the user's own `~/.ssh/known_hosts`, so servers already reached with ssh connect without
//! asking. Only the app's file is ever written, and its host names are hashed as
//! `ssh-keygen -H` does. Keys the user trusted once are kept in memory for this run.
//!
//! The known_hosts reading follows Go's `x/crypto/ssh/knownhosts`: plain, wildcard, negated
//! and hashed (`|1|salt|hmac`) host patterns, `[host]:port` entries, and `@revoked` keys,
//! which are never trusted. Unlike Go, a line that cannot be parsed (for example a key type
//! this app does not know) is skipped rather than making the whole file unreadable.

use data_encoding::{BASE64, BASE64_NOPAD};
use ring::hmac;
use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

/// Whether a server's host key is trusted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trust {
    /// A trusted key for this server matches; connect without asking.
    Known,
    /// No key is trusted for this server yet.
    New,
    /// A different key is trusted for this server, or this key is revoked.
    Changed,
}

impl Trust {
    /// The Go app's names: "known", "new", "changed".
    pub fn as_str(self) -> &'static str {
        match self {
            Trust::Known => "known",
            Trust::New => "new",
            Trust::Changed => "changed",
        }
    }
}

/// The key a server presented and whether it is trusted. Pass it back to
/// [`super::trust_host_key`] when the user trusts it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostKeyCheck {
    /// The `host:port` the key was checked for (see [`super::endpoint`]).
    pub hostname: String,
    /// The key algorithm, such as `ssh-ed25519`.
    pub key_type: String,
    /// `SHA256:` and the unpadded base64 SHA-256 of the key, as OpenSSH shows it.
    pub fingerprint: String,
    pub trust: Trust,
    /// The key in SSH wire format.
    pub(crate) key: Vec<u8>,
}

impl HostKeyCheck {
    pub(crate) fn new(hostname: &str, key: Vec<u8>, trust: Trust) -> HostKeyCheck {
        HostKeyCheck {
            hostname: hostname.to_string(),
            key_type: key_type(&key).unwrap_or_default(),
            fingerprint: fingerprint_sha256(&key),
            trust,
            key,
        }
    }

    /// A check with the given fingerprint and no key, for the UI's demo scenes. It cannot
    /// be trusted ([`super::trust_host_key`] refuses a check without a key).
    pub fn demo(hostname: &str, key_type: &str, fingerprint: &str, trust: Trust) -> HostKeyCheck {
        HostKeyCheck {
            hostname: hostname.to_string(),
            key_type: key_type.to_string(),
            fingerprint: fingerprint.to_string(),
            trust,
            key: Vec::new(),
        }
    }
}

/// The SHA256 fingerprint of a wire-format key, as ssh-keygen -l prints it.
pub(crate) fn fingerprint_sha256(key: &[u8]) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, key);
    format!("SHA256:{}", BASE64_NOPAD.encode(digest.as_ref()))
}

/// The algorithm name at the start of a wire-format key.
fn key_type(key: &[u8]) -> Option<String> {
    let len = u32::from_be_bytes(key.get(..4)?.try_into().ok()?) as usize;
    let name = key.get(4..4 + len)?;
    String::from_utf8(name.to_vec()).ok()
}

/// The app's own known_hosts file, beside the settings.
pub fn trusted_hosts_path() -> PathBuf {
    crate::settings::settings_dir().join("known_hosts")
}

/// The known_hosts files to check, the app's first, and the one that is written.
#[derive(Debug, Clone)]
pub(crate) struct TrustFiles {
    pub app: PathBuf,
    pub others: Vec<PathBuf>,
}

impl TrustFiles {
    pub fn default_files() -> TrustFiles {
        TrustFiles {
            app: trusted_hosts_path(),
            others: dirs::home_dir()
                .map(|h| vec![h.join(".ssh").join("known_hosts")])
                .unwrap_or_default(),
        }
    }

    fn all(&self) -> Vec<PathBuf> {
        let mut files = vec![self.app.clone()];
        files.extend(self.others.iter().cloned());
        files
    }
}

/// Serializes reads and writes of the app's file.
static FILE_LOCK: Mutex<()> = Mutex::new(());

/// Keys trusted once, as (normalized host, key), for the rest of this run.
fn trusted_once() -> &'static Mutex<HashSet<(String, Vec<u8>)>> {
    static ONCE: OnceLock<Mutex<HashSet<(String, Vec<u8>)>>> = OnceLock::new();
    ONCE.get_or_init(|| Mutex::new(HashSet::new()))
}

fn is_trusted_once(hostname: &str, key: &[u8]) -> bool {
    trusted_once()
        .lock()
        .map(|set| set.contains(&(normalize(hostname), key.to_vec())))
        .unwrap_or(false)
}

/// Whether `key` is trusted for `hostname` (`host:port`): in a file, or once this run.
pub(crate) fn check_trust(hostname: &str, key: &[u8], files: &TrustFiles) -> Trust {
    match check_host_key(hostname, key, &files.all()) {
        Trust::Known => Trust::Known,
        _ if is_trusted_once(hostname, key) => Trust::Known,
        other => other,
    }
}

pub(crate) fn trust_host_key_in(check: &HostKeyCheck, always: bool, files: &TrustFiles) -> Result<(), String> {
    if check.key.is_empty() || check.fingerprint.is_empty() {
        return Err("Connect again to trust this server.".into());
    }
    if let Ok(mut set) = trusted_once().lock() {
        set.insert((normalize(&check.hostname), check.key.clone()));
    }
    if always {
        remember_host_key(&files.app, &check.hostname, &check.key).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// One parsed known_hosts line.
struct Line {
    marker: Marker,
    hosts: String,
    key_type: String,
    key: Vec<u8>,
}

#[derive(PartialEq)]
enum Marker {
    None,
    Revoked,
    CertAuthority,
}

fn parse_line(line: &str) -> Option<Line> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let mut fields = line.split_whitespace();
    let mut first = fields.next()?;
    let marker = match first {
        "@revoked" => Marker::Revoked,
        "@cert-authority" => Marker::CertAuthority,
        m if m.starts_with('@') => return None,
        _ => Marker::None,
    };
    if marker != Marker::None {
        first = fields.next()?;
    }
    let _algorithm = fields.next()?;
    let key = BASE64.decode(fields.next()?.as_bytes()).ok()?;
    let key_type = key_type(&key)?;
    Some(Line { marker, hosts: first.to_string(), key_type, key })
}

/// Tells whether `key` is trusted for `hostname` (`host:port`) in any of `files`. Files that
/// are missing or cannot be read are skipped, so the user is asked instead.
pub(crate) fn check_host_key(hostname: &str, key: &[u8], files: &[PathBuf]) -> Trust {
    let _guard = FILE_LOCK.lock();
    let (host, port) = split_host_port(hostname).unwrap_or_else(|| (hostname.to_string(), "22".into()));
    let Some(remote_type) = key_type(key) else {
        return Trust::Changed;
    };
    let mut result = Trust::New;
    for file in files {
        let Ok(text) = std::fs::read(file) else {
            continue;
        };
        let text = String::from_utf8_lossy(&text);
        let lines: Vec<Line> = text.lines().filter_map(parse_line).collect();
        if lines.iter().any(|l| l.marker == Marker::Revoked && l.key == key) {
            return Trust::Changed;
        }
        // As Go's knownhosts: the first matching key of each type is the one trusted.
        let mut known: Vec<(&str, &[u8])> = Vec::new();
        for l in &lines {
            if l.marker == Marker::None
                && hosts_match(&l.hosts, &host, &port)
                && !known.iter().any(|(t, _)| *t == l.key_type)
            {
                known.push((&l.key_type, &l.key));
            }
        }
        if known.is_empty() {
            continue;
        }
        match known.iter().find(|(t, _)| *t == remote_type) {
            Some((_, k)) if *k == key => return Trust::Known,
            _ => result = Trust::Changed,
        }
    }
    result
}

/// Whether the host field of a known_hosts line names `host` on `port`.
fn hosts_match(field: &str, host: &str, port: &str) -> bool {
    if field.starts_with('|') {
        return hashed_matches(field, &normalize(&super::config::join_host_port(host, port)));
    }
    let mut matched = false;
    for pattern in field.split(',') {
        let (negate, pattern) = match pattern.strip_prefix('!') {
            Some(p) => (true, p),
            None => (false, pattern),
        };
        let (p_host, p_port) = parse_pattern_addr(pattern);
        if wildcard_match(p_host.as_bytes(), host.as_bytes()) && p_port == port {
            if negate {
                return false;
            }
            matched = true;
        }
    }
    matched
}

/// `[host]:port` or `host` (port 22), as Go's knownhosts parses a pattern.
fn parse_pattern_addr(p: &str) -> (String, String) {
    if let Some(rest) = p.strip_prefix('[')
        && let Some(end) = rest.find(']')
    {
        let host = &rest[..end];
        if let Some(port) = rest[end + 1..].strip_prefix(':') {
            return (host.to_string(), port.to_string());
        }
    }
    (p.to_string(), "22".to_string())
}

/// `*` and `?` matching, as in OpenSSH host patterns.
fn wildcard_match(pat: &[u8], s: &[u8]) -> bool {
    match pat.first() {
        None => s.is_empty(),
        Some(b'*') => (0..=s.len()).any(|i| wildcard_match(&pat[1..], &s[i..])),
        Some(b'?') => !s.is_empty() && wildcard_match(&pat[1..], &s[1..]),
        Some(&c) => s.first() == Some(&c) && wildcard_match(&pat[1..], &s[1..]),
    }
}

/// Whether a `|1|salt|hash` entry is the hash of `host` (normalized).
fn hashed_matches(entry: &str, host: &str) -> bool {
    let Some(rest) = entry.strip_prefix("|1|") else {
        return false;
    };
    let parts: Vec<&str> = rest.split('|').collect();
    if parts.len() != 2 {
        return false;
    }
    let (Ok(salt), Ok(want)) = (BASE64.decode(parts[0].as_bytes()), BASE64.decode(parts[1].as_bytes())) else {
        return false;
    };
    let key = hmac::Key::new(hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, &salt);
    hmac::verify(&key, host.as_bytes(), &want).is_ok()
}

/// Hashes a normalized host name as `ssh-keygen -H` does: `|1|base64(salt)|base64(hmac)`.
pub(crate) fn hash_hostname(host: &str) -> String {
    use ring::rand::SecureRandom;
    let mut salt = [0u8; 20];
    ring::rand::SystemRandom::new()
        .fill(&mut salt)
        .expect("system random number generator");
    let key = hmac::Key::new(hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, &salt);
    let tag = hmac::sign(&key, host.as_bytes());
    format!("|1|{}|{}", BASE64.encode(&salt), BASE64.encode(tag.as_ref()))
}

/// Go's net.SplitHostPort for `host:port` and `[host]:port`.
pub(crate) fn split_host_port(addr: &str) -> Option<(String, String)> {
    if let Some(rest) = addr.strip_prefix('[') {
        let end = rest.find(']')?;
        let port = rest[end + 1..].strip_prefix(':')?;
        if port.contains(':') {
            return None;
        }
        return Some((rest[..end].to_string(), port.to_string()));
    }
    let i = addr.rfind(':')?;
    let (host, port) = (&addr[..i], &addr[i + 1..]);
    if host.contains(':') || host.contains('[') || host.contains(']') {
        return None;
    }
    Some((host.to_string(), port.to_string()))
}

/// Go's knownhosts.Normalize: `host` for port 22, `[host]:port` otherwise.
pub(crate) fn normalize(address: &str) -> String {
    let (host, port) = split_host_port(address).unwrap_or_else(|| (address.to_string(), "22".into()));
    if port != "22" {
        format!("[{host}]:{port}")
    } else if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host
    }
}

/// Makes `key` the only key the app trusts for `hostname` in `path`: older lines for the
/// host are dropped, and the file is replaced atomically.
pub(crate) fn remember_host_key(path: &Path, hostname: &str, key: &[u8]) -> std::io::Result<()> {
    let _guard = FILE_LOCK.lock();
    if let Some(dir) = path.parent() {
        create_private_dir(dir)?;
    }
    let old = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(e),
    };
    let host = normalize(hostname);
    let mut out = String::new();
    for line in String::from_utf8_lossy(&old).lines() {
        if !line_names_host(line, &host) {
            out.push_str(line);
            out.push('\n');
        }
    }
    let key_type = key_type(key).unwrap_or_default();
    out.push_str(&format!("{} {} {}\n", hash_hostname(&host), key_type, BASE64.encode(key)));
    let mut temp = path.as_os_str().to_owned();
    temp.push(".tmp");
    let temp = PathBuf::from(temp);
    {
        let mut f = create_private_file(&temp)?;
        f.write_all(out.as_bytes())?;
        f.sync_all()?;
    }
    std::fs::rename(&temp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&temp);
    })
}

#[cfg(unix)]
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)
}

#[cfg(not(unix))]
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)
}

fn create_private_file(path: &Path) -> std::io::Result<std::fs::File> {
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    o.open(path)
}

/// Whether a known_hosts line is for `host`, given in normalized form. It reads the hashed
/// names the app writes and plain comma-separated names.
fn line_names_host(line: &str, host: &str) -> bool {
    let fields: Vec<&str> = line.split_whitespace().collect();
    if fields.len() < 2 || fields[0].starts_with('#') || fields[0].starts_with('@') {
        return false;
    }
    let names = fields[0];
    if names.starts_with("|1|") {
        return hashed_matches(names, host);
    }
    names.split(',').any(|n| n == host)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("sshc-trust-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// A random ed25519 public key in wire format.
    fn test_key() -> Vec<u8> {
        use ring::rand::SecureRandom;
        let mut k = [0u8; 32];
        ring::rand::SystemRandom::new().fill(&mut k).unwrap();
        let mut blob = Vec::new();
        blob.extend_from_slice(&11u32.to_be_bytes());
        blob.extend_from_slice(b"ssh-ed25519");
        blob.extend_from_slice(&32u32.to_be_bytes());
        blob.extend_from_slice(&k);
        blob
    }

    fn plain_line(host: &str, key: &[u8]) -> String {
        format!("{host} ssh-ed25519 {}", BASE64.encode(key))
    }

    /// Port of TestHostTrust.
    #[test]
    fn host_trust() {
        let dir = temp_dir("host");
        let app_file = dir.join("app").join("known_hosts");
        let files = vec![app_file.clone()];
        let (host, other) = ("buildbox:2222", "other:22");
        let (first, second) = (test_key(), test_key());

        assert_eq!(check_host_key(host, &first, &files), Trust::New);
        remember_host_key(&app_file, host, &first).unwrap();
        remember_host_key(&app_file, other, &second).unwrap();
        assert_eq!(check_host_key(host, &first, &files), Trust::Known);
        assert_eq!(check_host_key(host, &second, &files), Trust::Changed);
        let saved = std::fs::read_to_string(&app_file).unwrap();
        assert!(!saved.contains("buildbox"), "host names must be saved hashed");
        assert_eq!(saved.lines().count(), 2);
        assert!(saved.lines().all(|l| l.starts_with("|1|") && l.contains(" ssh-ed25519 AAAA")));

        // Trusting the new key replaces the old one for that server only.
        remember_host_key(&app_file, host, &second).unwrap();
        assert_eq!(check_host_key(host, &second, &files), Trust::Known);
        assert_eq!(check_host_key(host, &first, &files), Trust::Changed);
        assert_eq!(check_host_key(other, &second, &files), Trust::Known);
        assert_eq!(std::fs::read_to_string(&app_file).unwrap().lines().count(), 2);
        assert!(!dir.join("app").join("known_hosts.tmp").exists());

        // A key trusted in the user's own known_hosts needs no confirmation either, and a
        // revoked key is never trusted.
        let user_file = dir.join("user_known_hosts");
        let third = test_key();
        let text = format!(
            "# comment\n\n{}\n@revoked * ssh-ed25519 {}\n",
            plain_line("fresh", &third),
            BASE64.encode(&first)
        );
        std::fs::write(&user_file, text).unwrap();
        let both = vec![app_file.clone(), user_file.clone(), dir.join("missing")];
        assert_eq!(check_host_key("fresh:22", &third, &both), Trust::Known);
        assert_eq!(check_host_key("anything:22", &first, &both), Trust::Changed);
        assert_eq!(check_host_key("fresh:2222", &third, &both), Trust::New, "port must match");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hashed_names_match_ssh_keygen() {
        // Produced by `ssh-keygen -H` from "buildbox ..." and "[buildbox]:2222 ...".
        let h22 = "|1|Ruh9Rpf8cAa3HrFzcGb1qWtSFj4=|YPEPLYioPmF1ed5faDqmqjVKw6c=";
        let h2222 = "|1|rPrlut8soCCvzXMX7yp3k53t+U0=|uBp0QRMz9qxpDErsR+SBF60iE3k=";
        assert!(hashed_matches(h22, "buildbox"));
        assert!(!hashed_matches(h22, "buildbox2"));
        assert!(hashed_matches(h2222, "[buildbox]:2222"));
        assert!(hosts_match(h22, "buildbox", "22"));
        assert!(hosts_match(h2222, "buildbox", "2222"));
        assert!(!hosts_match(h2222, "buildbox", "22"));
        assert!(line_names_host(&format!("{h2222} ssh-ed25519 AAAA"), "[buildbox]:2222"));

        // A file written by ssh-keygen -H is read.
        let dir = temp_dir("keygen");
        let file = dir.join("known_hosts");
        let key = "AAAAC3NzaC1lZDI1NTE5AAAAIH+GY76UXGRQ5bgFKUaeEVnYwuBa1xDA1kRD1WbPgz+2";
        std::fs::write(&file, format!("{h22} ssh-ed25519 {key}\n{h2222} ssh-ed25519 {key}\n")).unwrap();
        let blob = BASE64.decode(key.as_bytes()).unwrap();
        assert_eq!(check_host_key("buildbox:22", &blob, std::slice::from_ref(&file)), Trust::Known);
        assert_eq!(check_host_key("buildbox:2222", &blob, std::slice::from_ref(&file)), Trust::Known);
        assert_eq!(check_host_key("other:22", &blob, std::slice::from_ref(&file)), Trust::New);

        // Our hashes verify the same way.
        let mine = hash_hostname("[buildbox]:2222");
        assert!(hashed_matches(&mine, "[buildbox]:2222"));
        assert_ne!(mine, hash_hostname("[buildbox]:2222"), "each hash has its own salt");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn plain_patterns() {
        assert!(hosts_match("a,b.example,c", "b.example", "22"));
        assert!(hosts_match("*.example", "b.example", "22"));
        assert!(hosts_match("host?", "host1", "22"));
        assert!(!hosts_match("host?", "host12", "22"));
        assert!(hosts_match("[b.example]:2200", "b.example", "2200"));
        assert!(!hosts_match("b.example", "b.example", "2200"));
        assert!(!hosts_match("*.example,!bad.example", "bad.example", "22"));
        assert!(hosts_match("*.example,!bad.example", "good.example", "22"));
        assert!(hosts_match("10.0.0.1", "10.0.0.1", "22"));
        assert!(hosts_match("[::1]:2222", "::1", "2222"));
    }

    #[test]
    fn normalizes_like_go() {
        assert_eq!(normalize("buildbox:22"), "buildbox");
        assert_eq!(normalize("buildbox:2222"), "[buildbox]:2222");
        assert_eq!(normalize("buildbox"), "buildbox");
        assert_eq!(normalize("[::1]:22"), "[::1]");
        assert_eq!(normalize("[::1]:2222"), "[::1]:2222");
        assert_eq!(normalize("[buildbox]:2222"), "[buildbox]:2222");
        assert_eq!(split_host_port("a:b:c"), None);
    }

    #[test]
    fn first_key_of_each_type_wins_and_types_differ() {
        let dir = temp_dir("types");
        let file = dir.join("kh");
        let (a, b) = (test_key(), test_key());
        std::fs::write(&file, format!("{}\n{}\n", plain_line("h", &a), plain_line("h", &b))).unwrap();
        let files = vec![file];
        assert_eq!(check_host_key("h:22", &a, &files), Trust::Known);
        assert_eq!(check_host_key("h:22", &b, &files), Trust::Changed);
        // A key of another type than the one trusted counts as changed.
        let mut rsa = Vec::new();
        rsa.extend_from_slice(&7u32.to_be_bytes());
        rsa.extend_from_slice(b"ssh-rsa");
        rsa.extend_from_slice(&[0, 0, 0, 1, 1]);
        assert_eq!(check_host_key("h:22", &rsa, &files), Trust::Changed);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fingerprints_like_openssh() {
        // ssh-keygen -lf on the key above prints this fingerprint.
        let key = BASE64
            .decode(b"AAAAC3NzaC1lZDI1NTE5AAAAIH+GY76UXGRQ5bgFKUaeEVnYwuBa1xDA1kRD1WbPgz+2")
            .unwrap();
        let check = HostKeyCheck::new("h:22", key.clone(), Trust::New);
        assert_eq!(check.key_type, "ssh-ed25519");
        assert!(check.fingerprint.starts_with("SHA256:"));
        assert_eq!(check.fingerprint.len(), 7 + 43);
        assert_eq!(check.fingerprint, fingerprint_sha256(&key));
    }

    #[test]
    fn trust_once_and_always() {
        let dir = temp_dir("once");
        let files = TrustFiles { app: dir.join("known_hosts"), others: vec![] };
        let key = test_key();
        let check = HostKeyCheck::new("once.example:2201", key.clone(), Trust::New);
        assert_eq!(check_trust("once.example:2201", &key, &files), Trust::New);
        trust_host_key_in(&check, false, &files).unwrap();
        assert_eq!(check_trust("once.example:2201", &key, &files), Trust::Known);
        assert!(!files.app.exists(), "trust once writes nothing");
        assert_eq!(check_host_key("once.example:2201", &key, &files.all()), Trust::New);

        let check = HostKeyCheck::new("always.example:22", key.clone(), Trust::New);
        trust_host_key_in(&check, true, &files).unwrap();
        assert_eq!(check_host_key("always.example:22", &key, &files.all()), Trust::Known);
        let saved = std::fs::read_to_string(&files.app).unwrap();
        assert!(!saved.contains("always"));
        let bad = HostKeyCheck { key: vec![], ..check };
        assert_eq!(trust_host_key_in(&bad, true, &files).unwrap_err(), "Connect again to trust this server.");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
