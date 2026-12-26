//! URL extraction, validation, shortcut/playlist parsing, and stream resolution for the media player.
use crate::backend::open::{FileKind, file_kind};
use ureq::ResponseExt;
use std::{
    io::Read,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

const MAX_SHORTCUT_BYTES: u64 = 64 * 1024;
const MAX_PLAYLIST_BYTES: u64 = 1024 * 1024;
const MAX_HTML_BYTES: u64 = 512 * 1024;
const MAX_YTDLP_BYTES: u64 = 4 * 1024 * 1024;
const YTDLP_TIMEOUT: Duration = Duration::from_secs(25);
const HTTP_TIMEOUT: Duration = Duration::from_secs(12);
const MAX_PLAYLIST_ITEMS: usize = 250;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct UrlCandidate {
    pub url: String,
    pub title: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum UrlKind {
    DirectVideo,
    DirectAudio,
    Playlist,
    WebPage,
    StreamProtocol,
    UnknownHttp,
}

#[derive(Clone, Debug)]
pub(super) struct ResolvedStream {
    pub stream_url: String,
    pub title: Option<String>,
    pub audio_only: bool,
    pub headers: Vec<(String, String)>,
    pub extra_entries: Vec<UrlCandidate>,
}

/// Validates and normalizes a single URL string entered by the user.
pub(super) fn parse_single_url(raw: &str) -> Option<String> {
    let trimmed = strip_wrappers(raw.trim());
    if trimmed.is_empty()
        || trimmed.len() > 8192
        || trimmed.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return None;
    }
    let (scheme, rest) = trimmed.split_once("://")?;
    let scheme_lower = scheme.to_ascii_lowercase();
    match scheme_lower.as_str() {
        "http" | "https" | "rtsp" | "rtmp" | "mms" => {
            let host = rest.split(['/', '?', '#']).next().unwrap_or("");
            if host.is_empty() || host.starts_with('.') || host.starts_with(':') {
                return None;
            }
            Some(format!("{scheme_lower}://{rest}"))
        }
        "file" => {
            if rest.is_empty() {
                return None;
            }
            Some(format!("file://{rest}"))
        }
        _ => None,
    }
}

fn strip_wrappers(mut s: &str) -> &str {
    loop {
        let next = s
            .strip_prefix('<')
            .and_then(|v| v.strip_suffix('>'))
            .or_else(|| s.strip_prefix('"').and_then(|v| v.strip_suffix('"')))
            .or_else(|| s.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')))
            .or_else(|| s.strip_prefix('(').and_then(|v| v.strip_suffix(')')))
            .map(str::trim);
        match next {
            Some(v) if v.len() < s.len() => s = v,
            _ => return s,
        }
    }
}

/// Extracts one or more URLs from pasted or dragged plain text.
///
/// Accepts:
/// - A single URL (with optional surrounding quotes/brackets/whitespace)
/// - A browser drag carrying `url\ntitle` (two lines where line 1 is a URL and line 2 is a label)
/// - A newline-separated list where every non-empty, non-comment line is a URL
///
/// Rejects arbitrary multi-word prose so normal text pastes never hijack the UI.
pub(super) fn extract_urls_from_text(input: &str) -> Vec<UrlCandidate> {
    let lines: Vec<&str> = input
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    if lines.is_empty() {
        return Vec::new();
    }
    if lines.len() == 1 {
        return parse_single_url(lines[0])
            .map(|url| vec![UrlCandidate { url, title: None }])
            .unwrap_or_default();
    }
    // Browsers often drag links as two lines: URL on line 1, link title on line 2.
    if lines.len() == 2
        && let Some(url) = parse_single_url(lines[0])
        && parse_single_url(lines[1]).is_none()
        && !lines[1].contains("://")
        && lines[1].len() <= 240
    {
        return vec![UrlCandidate {
            url,
            title: Some(lines[1].to_owned()),
        }];
    }
    // Check for an M3U playlist pasted as text.
    if lines[0].starts_with("#EXTM3U") {
        return parse_m3u(input, None);
    }
    // Otherwise accept only if every non-comment line is a valid URL.
    let mut urls = Vec::new();
    for line in &lines {
        if line.starts_with('#') {
            continue;
        }
        let Some(url) = parse_single_url(line) else {
            return Vec::new();
        };
        urls.push(UrlCandidate { url, title: None });
        if urls.len() >= MAX_PLAYLIST_ITEMS {
            break;
        }
    }
    urls
}

/// Extracts a media URL from clipboard HTML if the clipboard held a single `<a href="...">` link
/// pointing to a direct media file or known video host.
pub(super) fn extract_url_from_html(html: &str, plain: &str) -> Option<UrlCandidate> {
    // Only consider short single-line plain text (a copied link label), never multi-line articles.
    let label = plain.trim();
    if label.contains('\n') || label.len() > 240 {
        return None;
    }
    let mut found: Option<String> = None;
    let lower = html.to_ascii_lowercase();
    let mut cursor = 0usize;
    while let Some(pos) = lower[cursor..].find("href=") {
        let start = cursor + pos + 5;
        let rest = &html[start..];
        let (raw_url, consumed) = if let Some(after) = rest.strip_prefix('"') {
            let end = after.find('"')?;
            (&after[..end], end + 2)
        } else if let Some(after) = rest.strip_prefix('\'') {
            let end = after.find('\'')?;
            (&after[..end], end + 2)
        } else {
            cursor = start;
            continue;
        };
        cursor = start + consumed;
        let unescaped = unescape_html_attr(raw_url);
        if let Some(url) = parse_single_url(&unescaped)
            && is_http_url(&url)
        {
            if found.is_some() {
                // Multiple links in HTML snippet — ambiguous, skip.
                return None;
            }
            found = Some(url);
        }
    }
    let url = found?;
    match classify(&url) {
        UrlKind::DirectVideo | UrlKind::DirectAudio | UrlKind::Playlist | UrlKind::WebPage => {
            Some(UrlCandidate {
                url,
                title: (!label.is_empty()).then(|| label.to_owned()),
            })
        }
        _ => None,
    }
}

pub(super) fn is_http_url(url: &str) -> bool {
    url.starts_with("http://") || url.starts_with("https://")
}

pub(super) fn is_file_url(url: &str) -> bool {
    url.starts_with("file://")
}

/// Parses a `file://` URL into a local filesystem path, refusing remote hosts.
pub(super) fn parse_local_file_url(url: &str) -> Option<PathBuf> {
    let rest = url.strip_prefix("file://")?;
    let path_part = if let Some(s) = rest.strip_prefix('/') {
        s
    } else if rest
        .get(..10)
        .is_some_and(|p| p.eq_ignore_ascii_case("localhost/"))
    {
        &rest[10..]
    } else {
        return None;
    };
    if path_part.contains(['?', '#']) {
        return None;
    }
    let decoded = percent_decode(path_part)?;
    #[cfg(windows)]
    {
        if decoded.starts_with(['/', '\\']) {
            return None;
        }
        let path = PathBuf::from(decoded.replace('/', "\\"));
        path.is_absolute().then_some(path)
    }
    #[cfg(not(windows))]
    {
        let path = PathBuf::from(format!("/{decoded}"));
        path.is_absolute().then_some(path)
    }
}

/// Checks if a dropped file is a URL shortcut or playlist file we can extract URLs from.
pub(super) fn is_url_container_file(path: &Path) -> bool {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    matches!(
        ext.as_deref(),
        Some("url" | "webloc" | "m3u" | "m3u8" | "pls")
    )
}

pub(super) fn is_subtitle_file(path: &Path) -> bool {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    matches!(ext.as_deref(), Some("srt" | "vtt"))
}

pub(super) fn is_local_media_file(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    matches!(file_kind(name), FileKind::Video | FileKind::Audio)
}

/// Extracts URLs from a dropped `.url`, `.webloc`, `.m3u`, `.m3u8`, or `.pls` file.
pub(super) fn extract_urls_from_file(path: &Path) -> Result<Vec<UrlCandidate>, String> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    let limit = if matches!(ext.as_str(), "url" | "webloc") {
        MAX_SHORTCUT_BYTES
    } else {
        MAX_PLAYLIST_BYTES
    };
    let file = std::fs::File::open(path).map_err(|e| format!("Cannot open file: {e}"))?;
    let mut bytes = Vec::new();
    file.take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("Cannot read file: {e}"))?;
    if bytes.len() as u64 > limit {
        return Err("File is too large".into());
    }
    let content = String::from_utf8_lossy(&bytes);
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned);
    match ext.as_str() {
        "url" => parse_internet_shortcut(&content, stem)
            .map(|c| vec![c])
            .ok_or_else(|| "No URL found in shortcut file".into()),
        "webloc" => parse_webloc(&content, stem)
            .map(|c| vec![c])
            .ok_or_else(|| "No URL found in webloc file".into()),
        "m3u" | "m3u8" => {
            let entries = parse_m3u(&content, None);
            if entries.is_empty() {
                Err("No playable URLs found in playlist".into())
            } else {
                Ok(entries)
            }
        }
        "pls" => {
            let entries = parse_pls(&content);
            if entries.is_empty() {
                Err("No playable URLs found in PLS playlist".into())
            } else {
                Ok(entries)
            }
        }
        _ => Err("Unsupported URL file type".into()),
    }
}

fn parse_internet_shortcut(content: &str, fallback_title: Option<String>) -> Option<UrlCandidate> {
    for line in content.lines() {
        let trimmed = line.trim();
        if let Some((key, val)) = trimmed.split_once('=')
            && key.trim().eq_ignore_ascii_case("url")
            && let Some(url) = parse_single_url(val)
        {
            return Some(UrlCandidate {
                url,
                title: fallback_title,
            });
        }
    }
    None
}

fn parse_webloc(content: &str, fallback_title: Option<String>) -> Option<UrlCandidate> {
    let doc = roxmltree::Document::parse(content).ok()?;
    let mut expect_url = false;
    for node in doc.descendants().filter(|n| n.is_element()) {
        if node.has_tag_name("key") {
            expect_url = node.text().is_some_and(|t| t.trim() == "URL");
        } else if expect_url && node.has_tag_name("string") {
            if let Some(text) = node.text()
                && let Some(url) = parse_single_url(text)
            {
                return Some(UrlCandidate {
                    url,
                    title: fallback_title,
                });
            }
            expect_url = false;
        }
    }
    None
}

/// Extracts path extension from an HTTP(S) URL, ignoring query strings and fragments.
pub(super) fn url_extension(url: &str) -> Option<String> {
    let without_query = url.split(['?', '#']).next().unwrap_or(url);
    let after_scheme = without_query.split_once("://").map_or(without_query, |(_, r)| r);
    let path = after_scheme.split_once('/').map_or("", |(_, p)| p);
    let last_segment = path.rsplit('/').next().unwrap_or("");
    let (_, ext) = last_segment.rsplit_once('.')?;
    if ext.is_empty() || ext.len() > 11 || !ext.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return None;
    }
    Some(ext.to_ascii_lowercase())
}

pub(super) fn url_host(url: &str) -> String {
    let after_scheme = url.split_once("://").map_or(url, |(_, r)| r);
    let authority = after_scheme.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let host = if host_port.starts_with('[') {
        host_port
            .split(']')
            .next()
            .unwrap_or(host_port)
            .trim_start_matches('[')
    } else {
        host_port.split(':').next().unwrap_or(host_port)
    };
    host.strip_prefix("www.").unwrap_or(host).to_ascii_lowercase()
}

/// Human-friendly display title derived from a URL.
pub(super) fn display_title(url: &str) -> String {
    let without_query = url.split(['?', '#']).next().unwrap_or(url);
    let after_scheme = without_query.split_once("://").map_or(without_query, |(_, r)| r);
    if let Some((_, path)) = after_scheme.split_once('/') {
        let segment = path.trim_end_matches('/').rsplit('/').next().unwrap_or("");
        if !segment.is_empty()
            && !matches!(
                segment.to_ascii_lowercase().as_str(),
                "watch" | "embed" | "video" | "videos" | "stream" | "live" | "play" | "index.html"
            )
        {
            let decoded = percent_decode(segment).unwrap_or_else(|| segment.to_owned());
            if !decoded.trim().is_empty() {
                return decoded;
            }
        }
    }
    let host = url_host(url);
    if !host.is_empty() {
        host
    } else {
        url.to_owned()
    }
}

/// Classifies a URL to decide whether it can play immediately or needs background resolution.
pub(super) fn classify(url: &str) -> UrlKind {
    if url.starts_with("rtsp://") || url.starts_with("rtmp://") || url.starts_with("mms://") {
        return UrlKind::StreamProtocol;
    }
    if let Some(ext) = url_extension(url) {
        match ext.as_str() {
            "mp3" | "m4a" | "aac" | "wav" | "flac" | "ogg" | "oga" | "opus" | "wma" | "aif"
            | "aiff" | "weba" | "mka" | "mpa" | "ac3" | "ec3" | "amr" => {
                return UrlKind::DirectAudio;
            }
            "mp4" | "m4v" | "mp4v" | "mov" | "webm" | "mkv" | "avi" | "wmv" | "flv" | "mpg"
            | "mpeg" | "m2ts" | "mts" | "3gp" | "3g2" | "ogv" | "vob" => {
                return UrlKind::DirectVideo;
            }
            "m3u8" if cfg!(target_os = "macos") => return UrlKind::DirectVideo,
            "m3u" | "m3u8" | "pls" => return UrlKind::Playlist,
            _ => {}
        }
    }
    let host = url_host(url);
    if is_known_media_page_host(&host) {
        return UrlKind::WebPage;
    }
    UrlKind::UnknownHttp
}

fn is_known_media_page_host(host: &str) -> bool {
    const HOSTS: &[&str] = &[
        "youtube.com",
        "youtu.be",
        "m.youtube.com",
        "music.youtube.com",
        "vimeo.com",
        "player.vimeo.com",
        "twitch.tv",
        "clips.twitch.tv",
        "dailymotion.com",
        "dai.ly",
        "tiktok.com",
        "vm.tiktok.com",
        "x.com",
        "twitter.com",
        "reddit.com",
        "old.reddit.com",
        "v.redd.it",
        "soundcloud.com",
        "bilibili.com",
        "b23.tv",
        "rumble.com",
        "odysee.com",
        "streamable.com",
        "kick.com",
        "instagram.com",
        "facebook.com",
        "fb.watch",
        "bandcamp.com",
        "mixcloud.com",
    ];
    HOSTS
        .iter()
        .any(|&h| host == h || host.ends_with(&format!(".{h}")))
}

/// Resolves a URL on a background thread into a playable direct media stream.
pub(super) fn resolve(url: &str, cancel: &AtomicBool) -> Result<ResolvedStream, String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("Cancelled".into());
    }
    match classify(url) {
        UrlKind::DirectVideo => Ok(ResolvedStream {
            stream_url: url.to_owned(),
            title: None,
            audio_only: false,
            headers: Vec::new(),
            extra_entries: Vec::new(),
        }),
        UrlKind::DirectAudio => Ok(ResolvedStream {
            stream_url: url.to_owned(),
            title: None,
            audio_only: true,
            headers: Vec::new(),
            extra_entries: Vec::new(),
        }),
        UrlKind::StreamProtocol => Err(
            "Native playback supports HTTP and HTTPS streams. Open this URL in an external player such as VLC."
                .into(),
        ),
        UrlKind::Playlist => resolve_playlist(url, cancel),
        UrlKind::WebPage => resolve_webpage(url, cancel),
        UrlKind::UnknownHttp => resolve_unknown_http(url, cancel),
    }
}

fn http_client() -> ureq::Agent {
    let tls = ureq::tls::TlsConfig::builder()
        .provider(ureq::tls::TlsProvider::NativeTls)
        .root_certs(ureq::tls::RootCerts::PlatformVerifier)
        .build();
    ureq::Agent::config_builder()
        .tls_config(tls)
        .user_agent("KamkmDirStat-MediaPlayer/1.0")
        .timeout_global(Some(HTTP_TIMEOUT))
        .http_status_as_error(false)
        .build()
        .into()
}

fn resolve_playlist(url: &str, cancel: &AtomicBool) -> Result<ResolvedStream, String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("Cancelled".into());
    }
    let ext = url_extension(url).unwrap_or_default();
    let agent = http_client();
    let response = agent
        .get(url)
        .call()
        .map_err(|e| format!("Could not fetch playlist: {e}"))?;
    let status = response.status().as_u16();
    if status >= 400 {
        return Err(format!("Server returned HTTP {status} for this playlist."));
    }
    let final_url = response.get_uri().to_string();
    let mut bytes = Vec::new();
    response
        .into_body()
        .into_reader()
        .take(MAX_PLAYLIST_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("Could not read playlist: {e}"))?;
    if cancel.load(Ordering::Relaxed) {
        return Err("Cancelled".into());
    }
    let body = String::from_utf8_lossy(&bytes);
    if ext == "pls" || body.trim_start().starts_with("[playlist]") {
        let mut entries = parse_pls(&body);
        if entries.is_empty() {
            return Err("No playable stream URLs were found in this PLS playlist.".into());
        }
        let first = entries.remove(0);
        return Ok(ResolvedStream {
            audio_only: classify(&first.url) == UrlKind::DirectAudio,
            stream_url: first.url,
            title: first.title,
            headers: Vec::new(),
            extra_entries: entries,
        });
    }
    // Check if this is an HLS segmented stream (#EXT-X-TARGETDURATION / #EXT-X-STREAM-INF).
    let is_hls = body.contains("#EXT-X-TARGETDURATION") || body.contains("#EXT-X-STREAM-INF");
    if is_hls {
        if let Ok(resolved) = resolve_via_ytdlp(&final_url, cancel)
            && !resolved.stream_url.ends_with(".m3u8")
        {
            return Ok(resolved);
        }
        // Let the native backend attempt HLS directly (works natively on macOS and on Windows with HLS support).
        return Ok(ResolvedStream {
            stream_url: final_url,
            title: None,
            audio_only: false,
            headers: Vec::new(),
            extra_entries: Vec::new(),
        });
    }
    let mut entries = parse_m3u(&body, Some(&final_url));
    if entries.is_empty() {
        return Err("No playable stream URLs were found in this M3U playlist.".into());
    }
    let first = entries.remove(0);
    Ok(ResolvedStream {
        audio_only: classify(&first.url) == UrlKind::DirectAudio,
        stream_url: first.url,
        title: first.title,
        headers: Vec::new(),
        extra_entries: entries,
    })
}

fn resolve_webpage(url: &str, cancel: &AtomicBool) -> Result<ResolvedStream, String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("Cancelled".into());
    }
    match resolve_via_ytdlp(url, cancel) {
        Ok(resolved) => return Ok(resolved),
        Err(err) if err == "Cancelled" => return Err(err),
        Err(ytdlp_err) => {
            // If yt-dlp wasn't found, fall back to inspecting HTML metadata for a direct media tag.
            if let Ok(Some(resolved)) = scrape_html_media(url, cancel) {
                return Ok(resolved);
            }
            if ytdlp_err.contains("not found on PATH") {
                return Err(
                    "This link points to a web page rather than a direct video file. Install yt-dlp on PATH to play links from YouTube, Vimeo, Twitch, and other sites — or open it in your browser."
                        .into(),
                );
            }
            return Err(ytdlp_err);
        }
    }
}

fn resolve_unknown_http(url: &str, cancel: &AtomicBool) -> Result<ResolvedStream, String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("Cancelled".into());
    }
    let agent = http_client();
    let response = match agent.get(url).header("Range", "bytes=0-65535").call() {
        Ok(r) => r,
        Err(_) => {
            // Fall back to handing the original URL directly to the native media backend.
            return Ok(ResolvedStream {
                stream_url: url.to_owned(),
                title: None,
                audio_only: false,
                headers: Vec::new(),
                extra_entries: Vec::new(),
            });
        }
    };
    if cancel.load(Ordering::Relaxed) {
        return Err("Cancelled".into());
    }
    let status = response.status().as_u16();
    let final_url = response.get_uri().to_string();
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if status >= 400 {
        // Some servers reject Range requests or custom User-Agents; still let native player try on 403/405/416.
        if matches!(status, 403 | 405 | 416) {
            return Ok(ResolvedStream {
                stream_url: final_url,
                title: None,
                audio_only: false,
                headers: Vec::new(),
                extra_entries: Vec::new(),
            });
        }
        return Err(format!("Server returned HTTP {status} for this URL."));
    }
    if content_type.starts_with("video/") || content_type == "application/octet-stream" {
        return Ok(ResolvedStream {
            stream_url: final_url,
            title: None,
            audio_only: false,
            headers: Vec::new(),
            extra_entries: Vec::new(),
        });
    }
    if content_type == "audio/x-mpegurl"
        || content_type == "application/vnd.apple.mpegurl"
        || content_type == "application/x-mpegurl"
        || content_type == "audio/x-scpls"
    {
        return resolve_playlist(&final_url, cancel);
    }
    if content_type.starts_with("audio/") {
        return Ok(ResolvedStream {
            stream_url: final_url,
            title: None,
            audio_only: true,
            headers: Vec::new(),
            extra_entries: Vec::new(),
        });
    }
    if content_type.contains("html") || content_type == "application/xhtml+xml" {
        let mut bytes = Vec::new();
        let _ = response
            .into_body()
            .into_reader()
            .take(MAX_HTML_BYTES)
            .read_to_end(&mut bytes);
        if cancel.load(Ordering::Relaxed) {
            return Err("Cancelled".into());
        }
        // Try yt-dlp first for HTML pages, then fall back to inspecting the HTML we already fetched.
        match resolve_via_ytdlp(&final_url, cancel) {
            Ok(resolved) => return Ok(resolved),
            Err(err) if err == "Cancelled" => return Err(err),
            Err(ytdlp_err) => {
                let html = String::from_utf8_lossy(&bytes);
                if let Some(resolved) = extract_media_from_html_doc(&html, &final_url) {
                    return Ok(resolved);
                }
                if ytdlp_err.contains("not found on PATH") {
                    return Err(
                        "This URL returned a web page with no direct video stream. Paste a direct media URL (.mp4, .mov, .mp3, etc.) or install yt-dlp on PATH."
                            .into(),
                    );
                }
                return Err(ytdlp_err);
            }
        }
    }
    // Unknown content type — try playing the final redirected URL directly.
    Ok(ResolvedStream {
        stream_url: final_url,
        title: None,
        audio_only: false,
        headers: Vec::new(),
        extra_entries: Vec::new(),
    })
}

fn scrape_html_media(url: &str, cancel: &AtomicBool) -> Result<Option<ResolvedStream>, String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("Cancelled".into());
    }
    let agent = http_client();
    let response = agent.get(url).call().map_err(|e| e.to_string())?;
    let final_url = response.get_uri().to_string();
    let mut bytes = Vec::new();
    response
        .into_body()
        .into_reader()
        .take(MAX_HTML_BYTES)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if cancel.load(Ordering::Relaxed) {
        return Err("Cancelled".into());
    }
    let html = String::from_utf8_lossy(&bytes);
    Ok(extract_media_from_html_doc(&html, &final_url))
}

fn extract_media_from_html_doc(html: &str, base_url: &str) -> Option<ResolvedStream> {
    let title = extract_meta_content(html, "og:title")
        .or_else(|| extract_html_title(html))
        .filter(|t| !t.trim().is_empty());
    for prop in ["og:video:secure_url", "og:video:url", "og:video"] {
        if let Some(raw) = extract_meta_content(html, prop)
            && let Some(resolved) = resolve_relative_url(base_url, &raw)
            && matches!(classify(&resolved), UrlKind::DirectVideo | UrlKind::DirectAudio)
        {
            return Some(ResolvedStream {
                audio_only: classify(&resolved) == UrlKind::DirectAudio,
                stream_url: resolved,
                title,
                headers: Vec::new(),
                extra_entries: Vec::new(),
            });
        }
    }
    if let Some(raw) = extract_meta_content(html, "og:audio")
        && let Some(resolved) = resolve_relative_url(base_url, &raw)
        && matches!(classify(&resolved), UrlKind::DirectAudio | UrlKind::DirectVideo)
    {
        return Some(ResolvedStream {
            stream_url: resolved,
            title,
            audio_only: true,
            headers: Vec::new(),
            extra_entries: Vec::new(),
        });
    }
    // Look for <video ... src="..."> or <source ... src="..."> with direct media extensions.
    for tag in ["<video", "<source", "<audio"] {
        let lower = html.to_ascii_lowercase();
        let mut pos = 0;
        while let Some(idx) = lower[pos..].find(tag) {
            let start = pos + idx;
            let Some(end_rel) = html[start..].find('>') else {
                break;
            };
            let snippet = &html[start..start + end_rel + 1];
            if let Some(src) = extract_attr(snippet, "src")
                && let Some(resolved) = resolve_relative_url(base_url, &src)
                && matches!(classify(&resolved), UrlKind::DirectVideo | UrlKind::DirectAudio)
            {
                return Some(ResolvedStream {
                    audio_only: tag == "<audio" || classify(&resolved) == UrlKind::DirectAudio,
                    stream_url: resolved,
                    title,
                    headers: Vec::new(),
                    extra_entries: Vec::new(),
                });
            }
            pos = start + end_rel + 1;
        }
    }
    None
}

fn extract_meta_content(html: &str, property: &str) -> Option<String> {
    let lower = html.to_ascii_lowercase();
    let needle = property.to_ascii_lowercase();
    let mut pos = 0;
    while let Some(idx) = lower[pos..].find("<meta") {
        let start = pos + idx;
        let Some(end_rel) = html[start..].find('>') else {
            break;
        };
        let snippet = &html[start..start + end_rel + 1];
        let prop_val = extract_attr(snippet, "property").or_else(|| extract_attr(snippet, "name"));
        if prop_val.is_some_and(|v| v.eq_ignore_ascii_case(&needle))
            && let Some(content) = extract_attr(snippet, "content")
        {
            return Some(content);
        }
        pos = start + end_rel + 1;
    }
    None
}

fn extract_html_title(html: &str) -> Option<String> {
    let lower = html.to_ascii_lowercase();
    let start = lower.find("<title")?;
    let open_end = html[start..].find('>')? + start + 1;
    let close = lower[open_end..].find("</title>")? + open_end;
    let raw = html[open_end..close].trim();
    if raw.is_empty() || raw.len() > 240 {
        return None;
    }
    Some(unescape_html_attr(raw))
}

fn extract_attr(tag: &str, attr: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let needle = format!("{}=", attr.to_ascii_lowercase());
    let mut pos = 0;
    while let Some(idx) = lower[pos..].find(&needle) {
        let start = pos + idx;
        // Ensure attribute boundary before attr name.
        if start > 0 && !lower.as_bytes()[start - 1].is_ascii_whitespace() {
            pos = start + needle.len();
            continue;
        }
        let rest = tag[start + needle.len()..].trim_start();
        let value = if let Some(after) = rest.strip_prefix('"') {
            after.split('"').next()?
        } else if let Some(after) = rest.strip_prefix('\'') {
            after.split('\'').next()?
        } else {
            rest.split(|c: char| c.is_ascii_whitespace() || c == '>' || c == '/')
                .next()?
        };
        return Some(unescape_html_attr(value.trim()));
    }
    None
}

fn unescape_html_attr(input: &str) -> String {
    input
        .replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
}

fn resolve_relative_url(base_url: &str, candidate: &str) -> Option<String> {
    if let Some(full) = parse_single_url(candidate) {
        return is_http_url(&full).then_some(full);
    }
    let (scheme, rest) = base_url.split_once("://")?;
    if let Some(schemeless) = candidate.strip_prefix("//") {
        return parse_single_url(&format!("{scheme}://{schemeless}"));
    }
    let authority = rest.split(['/', '?', '#']).next()?;
    if candidate.starts_with('/') {
        return parse_single_url(&format!("{scheme}://{authority}{candidate}"));
    }
    let base_path = rest
        .split(['?', '#'])
        .next()
        .unwrap_or(rest)
        .rsplit_once('/')
        .map_or("", |(dir, _)| dir);
    if base_path.is_empty() || base_path == authority {
        parse_single_url(&format!("{scheme}://{authority}/{candidate}"))
    } else {
        parse_single_url(&format!("{scheme}://{base_path}/{candidate}"))
    }
}

fn resolve_via_ytdlp(url: &str, cancel: &AtomicBool) -> Result<ResolvedStream, String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("Cancelled".into());
    }
    let mut cmd = find_executable("yt-dlp")?;
    // Prefer a progressive single-file HTTP(S) MP4 with both video and audio so Media Foundation
    // and AVFoundation can stream it natively without merging separate tracks.
    let format = if cfg!(target_os = "macos") {
        "best[ext=mp4][vcodec!=none][acodec!=none]/best[vcodec!=none][acodec!=none]/best[protocol^=http]/best"
    } else {
        "best[ext=mp4][vcodec!=none][acodec!=none][protocol^=http][protocol!*=m3u8]/best[vcodec!=none][acodec!=none][protocol^=http][protocol!*=m3u8]/best[protocol^=http]/best"
    };
    cmd.args([
        "--no-playlist",
        "--no-warnings",
        "--skip-download",
        "-j",
        "-f",
        format,
        "--",
        url,
    ]);
    let bytes = run_cancellable(cmd, MAX_YTDLP_BYTES, YTDLP_TIMEOUT, cancel)?;
    let json: serde_json::Value =
        serde_json::from_slice(&bytes).map_err(|_| "yt-dlp returned invalid metadata".to_owned())?;
    parse_ytdlp_json(&json)
}

fn parse_ytdlp_json(json: &serde_json::Value) -> Result<ResolvedStream, String> {
    let title = json
        .get("title")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned);
    let stream_url = json
        .get("url")
        .and_then(|v| v.as_str())
        .and_then(parse_single_url)
        .filter(|u| is_http_url(u))
        .ok_or_else(|| "yt-dlp did not return a direct HTTP stream URL for this link.".to_owned())?;
    let vcodec = json.get("vcodec").and_then(|v| v.as_str()).unwrap_or("");
    let audio_only = vcodec == "none" || classify(&stream_url) == UrlKind::DirectAudio;
    // Windows Media Foundation rejects custom request headers on Player::request; keep headers for macOS only.
    #[allow(unused_mut)]
    let mut headers = Vec::new();
    #[cfg(target_os = "macos")]
    if let Some(map) = json.get("http_headers").and_then(|v| v.as_object()) {
        for (k, v) in map {
            if let Some(val) = v.as_str() {
                headers.push((k.clone(), val.to_owned()));
            }
        }
    }
    Ok(ResolvedStream {
        stream_url,
        title,
        audio_only,
        headers,
        extra_entries: Vec::new(),
    })
}

fn find_executable(program: &str) -> Result<Command, String> {
    #[cfg(windows)]
    let executable = format!("{program}.exe");
    #[cfg(not(windows))]
    let executable = program.to_owned();
    #[allow(unused_mut)]
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|paths| {
            std::env::split_paths(&paths)
                .filter(|dir| dir.is_absolute())
                .collect()
        })
        .unwrap_or_default();
    #[cfg(target_os = "macos")]
    for fallback in ["/opt/homebrew/bin", "/usr/local/bin"] {
        let dir = PathBuf::from(fallback);
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    let path = dirs
        .into_iter()
        .map(|dir| dir.join(&executable))
        .find(|candidate| is_executable_file(candidate))
        .ok_or_else(|| format!("{program} was not found on PATH"))?;
    let mut cmd = Command::new(path);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }
    Ok(cmd)
}

fn is_executable_file(candidate: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(candidate) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn run_cancellable(
    mut cmd: Command,
    limit: u64,
    timeout: Duration,
    cancel: &AtomicBool,
) -> Result<Vec<u8>, String> {
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Cannot start stream resolver: {e}"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or("Cannot capture stream resolver output")?;
    let stderr = child.stderr.take();
    let out_reader = thread::spawn(move || {
        let mut data = Vec::new();
        stdout.take(limit + 1).read_to_end(&mut data).map(|_| data)
    });
    let err_reader = stderr.map(|err| {
        thread::spawn(move || {
            let mut data = Vec::new();
            let _ = err.take(4096).read_to_end(&mut data);
            String::from_utf8_lossy(&data).trim().to_owned()
        })
    });
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) if cancel.load(Ordering::Relaxed) => break Err("Cancelled".to_owned()),
            Ok(None) if started.elapsed() < timeout => thread::sleep(Duration::from_millis(40)),
            Ok(None) => break Err("Stream resolver timed out".to_owned()),
            Err(e) => break Err(format!("Cannot wait for stream resolver: {e}")),
        }
    };
    if status.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    let bytes = out_reader
        .join()
        .map_err(|_| "Cannot read stream resolver output")?
        .map_err(|e| format!("Cannot read stream resolver output: {e}"))?;
    let err_msg = err_reader
        .and_then(|r| r.join().ok())
        .unwrap_or_default();
    let status = status?;
    if bytes.len() as u64 > limit {
        return Err("Stream resolver output is too large".into());
    }
    if !status.success() {
        let detail = err_msg
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("Could not resolve a playable stream from this URL.");
        return Err(detail.to_owned());
    }
    Ok(bytes)
}

pub(super) fn parse_m3u(content: &str, base_url: Option<&str>) -> Vec<UrlCandidate> {
    let mut entries = Vec::new();
    let mut pending_title: Option<String> = None;
    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXTINF:") {
            if let Some((_, title)) = rest.split_once(',') {
                let title = title.trim();
                if !title.is_empty() {
                    pending_title = Some(title.to_owned());
                }
            }
            continue;
        }
        if line.starts_with('#') {
            continue;
        }
        let resolved = parse_single_url(line)
            .filter(|u| is_http_url(u))
            .or_else(|| base_url.and_then(|base| resolve_relative_url(base, line)));
        if let Some(url) = resolved {
            entries.push(UrlCandidate {
                url,
                title: pending_title.take(),
            });
            if entries.len() >= MAX_PLAYLIST_ITEMS {
                break;
            }
        } else {
            pending_title = None;
        }
    }
    entries
}

pub(super) fn parse_pls(content: &str) -> Vec<UrlCandidate> {
    let mut files: Vec<(usize, String)> = Vec::new();
    let mut titles: std::collections::HashMap<usize, String> = std::collections::HashMap::new();
    for raw_line in content.lines() {
        let line = raw_line.trim();
        let Some((key, val)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let val = val.trim();
        if key.len() > 4 && key[..4].eq_ignore_ascii_case("file") {
            if let Ok(idx) = key[4..].parse::<usize>()
                && let Some(url) = parse_single_url(val)
                && is_http_url(&url)
            {
                files.push((idx, url));
            }
        } else if key.len() > 5 && key[..5].eq_ignore_ascii_case("title") {
            if let Ok(idx) = key[5..].parse::<usize>()
                && !val.is_empty()
            {
                titles.insert(idx, val.to_owned());
            }
        }
    }
    files.sort_by_key(|(idx, _)| *idx);
    files
        .into_iter()
        .take(MAX_PLAYLIST_ITEMS)
        .map(|(idx, url)| UrlCandidate {
            url,
            title: titles.remove(&idx),
        })
        .collect()
}

fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hi = (*bytes.get(i + 1)? as char).to_digit(16)? as u8;
            let lo = (*bytes.get(i + 2)? as char).to_digit(16)? as u8;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_single_wrapped_and_multi_line_urls() {
        assert_eq!(
            extract_urls_from_text("  <https://example.com/clip.mp4?token=1>  "),
            vec![UrlCandidate {
                url: "https://example.com/clip.mp4?token=1".into(),
                title: None,
            }]
        );
        assert_eq!(
            extract_urls_from_text("https://example.com/a.mp4\nMy Cool Video"),
            vec![UrlCandidate {
                url: "https://example.com/a.mp4".into(),
                title: Some("My Cool Video".into()),
            }]
        );
        assert_eq!(
            extract_urls_from_text("https://example.com/1.mp4\nhttps://example.com/2.mp3"),
            vec![
                UrlCandidate {
                    url: "https://example.com/1.mp4".into(),
                    title: None,
                },
                UrlCandidate {
                    url: "https://example.com/2.mp3".into(),
                    title: None,
                }
            ]
        );
        assert!(extract_urls_from_text("check out https://example.com/clip.mp4 please").is_empty());
        assert!(extract_urls_from_text("not a url at all").is_empty());
    }

    #[test]
    fn classifies_urls_and_builds_titles() {
        assert_eq!(
            classify("https://cdn.example.com/videos/Big%20Buck%20Bunny.mp4?sig=abc"),
            UrlKind::DirectVideo
        );
        assert_eq!(
            display_title("https://cdn.example.com/videos/Big%20Buck%20Bunny.mp4?sig=abc"),
            "Big Buck Bunny.mp4"
        );
        assert_eq!(
            classify("https://cdn.example.com/audio/song.mp3"),
            UrlKind::DirectAudio
        );
        assert_eq!(
            classify("https://www.youtube.com/watch?v=dQw4w9WgXcQ"),
            UrlKind::WebPage
        );
        assert_eq!(
            display_title("https://www.youtube.com/watch?v=dQw4w9WgXcQ"),
            "youtube.com"
        );
        assert_eq!(
            classify("https://radio.example.com/live.pls"),
            UrlKind::Playlist
        );
        assert_eq!(
            classify("rtsp://192.168.1.5:554/stream"),
            UrlKind::StreamProtocol
        );
    }

    #[test]
    fn parses_url_shortcuts_webloc_m3u_and_pls() {
        let dir = tempfile::tempdir().unwrap();
        let url_file = dir.path().join("Trailer.url");
        std::fs::write(
            &url_file,
            "[InternetShortcut]\r\nURL=https://example.com/trailer.mp4\r\n",
        )
        .unwrap();
        assert_eq!(
            extract_urls_from_file(&url_file).unwrap(),
            vec![UrlCandidate {
                url: "https://example.com/trailer.mp4".into(),
                title: Some("Trailer".into()),
            }]
        );

        let webloc = dir.path().join("Clip.webloc");
        std::fs::write(
            &webloc,
            r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict><key>URL</key><string>https://example.com/clip.mov</string></dict></plist>"#,
        )
        .unwrap();
        assert_eq!(
            extract_urls_from_file(&webloc).unwrap(),
            vec![UrlCandidate {
                url: "https://example.com/clip.mov".into(),
                title: Some("Clip".into()),
            }]
        );

        let m3u = parse_m3u(
            "#EXTM3U\n#EXTINF:123,Episode 1\nhttps://example.com/ep1.mp4\n#EXTINF:456,Episode 2\n/ep2.mp4\n",
            Some("https://example.com/list.m3u"),
        );
        assert_eq!(
            m3u,
            vec![
                UrlCandidate {
                    url: "https://example.com/ep1.mp4".into(),
                    title: Some("Episode 1".into()),
                },
                UrlCandidate {
                    url: "https://example.com/ep2.mp4".into(),
                    title: Some("Episode 2".into()),
                }
            ]
        );

        let pls = parse_pls("[playlist]\nFile2=https://example.com/b.mp3\nTitle2=Second\nFile1=https://example.com/a.mp3\nTitle1=First\n");
        assert_eq!(
            pls,
            vec![
                UrlCandidate {
                    url: "https://example.com/a.mp3".into(),
                    title: Some("First".into()),
                },
                UrlCandidate {
                    url: "https://example.com/b.mp3".into(),
                    title: Some("Second".into()),
                }
            ]
        );
    }

    #[test]
    fn extracts_og_video_and_html_link() {
        let html = r#"<html><head><meta property="og:title" content="Sample &amp; Clip"><meta property="og:video:secure_url" content="https://cdn.example.com/sample.mp4"></head></html>"#;
        let resolved = extract_media_from_html_doc(html, "https://example.com/watch/1").unwrap();
        assert_eq!(resolved.stream_url, "https://cdn.example.com/sample.mp4");
        assert_eq!(resolved.title.as_deref(), Some("Sample & Clip"));
        assert!(!resolved.audio_only);

        let link = extract_url_from_html(
            r#"<a href="https://cdn.example.com/movie.mp4?a=1&amp;b=2">Watch movie</a>"#,
            "Watch movie",
        )
        .unwrap();
        assert_eq!(link.url, "https://cdn.example.com/movie.mp4?a=1&b=2");
        assert_eq!(link.title.as_deref(), Some("Watch movie"));
    }

    #[test]
    fn resolves_local_http_playlist_and_direct_stream() {
        use std::io::Write;
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 1024];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                if req.starts_with("GET /list.m3u ") {
                    let body = "#EXTM3U\n#EXTINF:10,Demo Stream\nhttps://example.com/demo.mp4\n";
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: audio/x-mpegurl\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(resp.as_bytes());
                } else {
                    let resp = "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: 4\r\nConnection: close\r\n\r\ntest";
                    let _ = stream.write_all(resp.as_bytes());
                }
            }
        });

        let cancel = AtomicBool::new(false);
        let playlist = resolve(&format!("http://{addr}/list.m3u"), &cancel).unwrap();
        assert_eq!(playlist.stream_url, "https://example.com/demo.mp4");
        assert_eq!(playlist.title.as_deref(), Some("Demo Stream"));

        let unknown = resolve(&format!("http://{addr}/stream/42"), &cancel).unwrap();
        assert_eq!(unknown.stream_url, format!("http://{addr}/stream/42"));
        assert!(!unknown.audio_only);

        server.join().unwrap();
    }
}
