use std::{
    io::Read,
    path::Path,
    process::{Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

// Exclude playlist and manifest demuxers, which can open additional files or URLs.
const FORMATS: &str = "mov,matroska,avi,mpegts,mpeg,flv,ogg,asf,webm";
const TIMEOUT: Duration = Duration::from_secs(15);
const PROBE_LIMIT: u64 = 1024 * 1024;
const SUBTITLE_LIMIT: u64 = 8 * 1024 * 1024;

#[derive(Default)]
pub(super) struct Tracks {
    pub chapters: Vec<(f64, String)>,
    pub subtitles: Vec<(u32, String)>,
    pub audio: Vec<(u32, String)>,
}

pub(super) fn probe(path: &Path, cancel: &AtomicBool) -> Result<Tracks, String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("Media operation cancelled".into());
    }
    let path = local_path(path)?;
    let mut cmd = command("ffprobe")?;
    cmd.args(["-v", "error", "-protocol_whitelist", "file,pipe", "-format_whitelist", FORMATS,
        "-show_entries", "stream=index,codec_name,codec_type:stream_tags=language,title:chapter=start_time:chapter_tags=title",
        "-of", "json", "-i"]).arg(path);
    let bytes = run(cmd, PROBE_LIMIT, Some(cancel))?;
    let json = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    Ok(parse_probe(&json))
}

pub(super) fn extract(
    path: &Path,
    index: u32,
    cancel: &AtomicBool,
) -> Result<super::captions::Captions, String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("Media operation cancelled".into());
    }
    let path = local_path(path)?;
    let mut cmd = command("ffmpeg")?;
    cmd.args([
        "-nostdin",
        "-v",
        "error",
        "-protocol_whitelist",
        "file,pipe",
        "-format_whitelist",
        FORMATS,
        "-i",
    ])
    .arg(path)
    .args(["-map", &format!("0:{index}"), "-f", "srt", "pipe:1"]);
    let bytes = run(cmd, SUBTITLE_LIMIT, Some(cancel))?;
    let text = std::str::from_utf8(&bytes).map_err(|_| "Extracted captions are not UTF-8")?;
    super::captions::parse(text)
}

fn local_path(path: &Path) -> Result<std::path::PathBuf, String> {
    #[cfg(windows)]
    check_local_windows(&std::path::absolute(path).map_err(|e| e.to_string())?)?;
    let path = path
        .canonicalize()
        .map_err(|e| format!("Cannot open local media: {e}"))?;
    if !path.is_file() {
        return Err("Media path is not a file".into());
    }
    #[cfg(windows)]
    check_local_windows(&path)?;
    Ok(path)
}

#[cfg(windows)]
fn check_local_windows(path: &Path) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetDriveTypeW(root: *const u16) -> u32;
    }
    let path_text = path.to_string_lossy();
    if path_text.starts_with(r"\\?\UNC\")
        || path_text.starts_with(r"\\") && !path_text.starts_with(r"\\?\")
    {
        return Err("Remote media is not supported".into());
    }
    let drive_path = path_text.strip_prefix(r"\\?\").unwrap_or(&path_text);
    if drive_path.as_bytes().get(1) == Some(&b':') {
        let root = format!("{}\\", &drive_path[..2]);
        let wide: Vec<u16> = std::ffi::OsStr::new(&root)
            .encode_wide()
            .chain(Some(0))
            .collect();
        if unsafe { GetDriveTypeW(wide.as_ptr()) } == 4 {
            return Err("Remote media is not supported".into());
        }
    }
    Ok(())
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

fn command(program: &str) -> Result<Command, String> {
    // Command::new with a bare executable name searches the current directory on
    // Windows. Resolve only absolute PATH entries before starting the process.
    #[cfg(windows)]
    let executable = format!("{program}.exe");
    #[cfg(not(windows))]
    let executable = program.to_owned();
    #[allow(unused_mut)]
    let mut dirs: Vec<std::path::PathBuf> = std::env::var_os("PATH")
        .map(|paths| {
            std::env::split_paths(&paths)
                .filter(|dir| dir.is_absolute())
                .collect()
        })
        .unwrap_or_default();
    #[cfg(target_os = "macos")]
    for fallback in ["/opt/homebrew/bin", "/usr/local/bin"] {
        let dir = std::path::PathBuf::from(fallback);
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
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }
    Ok(cmd)
}

fn run(mut cmd: Command, limit: u64, cancel: Option<&AtomicBool>) -> Result<Vec<u8>, String> {
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Cannot start media tool: {e}"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or("Cannot capture media tool output")?;
    let reader = thread::spawn(move || {
        let mut data = Vec::new();
        stdout.take(limit + 1).read_to_end(&mut data).map(|_| data)
    });
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) => {
                break Err("Media operation cancelled".to_owned());
            }
            Ok(None) if started.elapsed() < TIMEOUT => thread::sleep(Duration::from_millis(25)),
            Ok(None) => break Err("Media tool timed out".to_owned()),
            Err(e) => break Err(format!("Cannot wait for media tool: {e}")),
        }
    };
    if status.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    let bytes = reader
        .join()
        .map_err(|_| "Cannot read media tool output")?
        .map_err(|e| format!("Cannot read media tool output: {e}"))?;
    let status = status?;
    if bytes.len() as u64 > limit {
        return Err("Media tool output is too large".into());
    }
    if !status.success() {
        return Err("Media tool could not read this track".into());
    }
    Ok(bytes)
}

pub(super) fn remux(
    path: &Path,
    index: u32,
    cancel: &AtomicBool,
) -> Result<tempfile::TempDir, String> {
    const INPUT_LIMIT: u64 = 8 * 1024 * 1024 * 1024;
    const OUTPUT_LIMIT: u64 = 10 * 1024 * 1024 * 1024;
    const REMUX_TIMEOUT: Duration = Duration::from_secs(30 * 60);
    if cancel.load(Ordering::Relaxed) {
        return Err("Media operation cancelled".into());
    }
    let path = local_path(path)?;
    if std::fs::metadata(&path).map_err(|e| e.to_string())?.len() > INPUT_LIMIT {
        return Err("Media file is too large".into());
    }
    // Validate the global stream index before mapping it, with cancellation
    // available during the probe as well as during the conversion.
    let mut probe = command("ffprobe")?;
    probe
        .args([
            "-v",
            "error",
            "-protocol_whitelist",
            "file,pipe",
            "-format_whitelist",
            FORMATS,
            "-show_entries",
            "stream=index,codec_type",
            "-of",
            "json",
            "-i",
        ])
        .arg(&path);
    let bytes = run(probe, PROBE_LIMIT, Some(cancel))?;
    let json =
        serde_json::from_slice(&bytes).map_err(|e| format!("Invalid media metadata: {e}"))?;
    if !parse_probe(&json)
        .audio
        .iter()
        .any(|(stream, _)| *stream == index)
    {
        return Err("Audio track is unavailable".into());
    }
    if cancel.load(Ordering::Relaxed) {
        return Err("Media operation cancelled".into());
    }
    let dir = tempfile::tempdir().map_err(|e| format!("Cannot create temporary directory: {e}"))?;
    let output = dir.path().join("track.mp4");
    let mut cmd = command("ffmpeg")?;
    cmd.args([
        "-nostdin",
        "-v",
        "error",
        "-protocol_whitelist",
        "file,pipe",
        "-format_whitelist",
        FORMATS,
        "-i",
    ])
    .arg(&path)
    .args([
        "-map",
        "0:v:0",
        "-map",
        &format!("0:{index}"),
        "-c:v",
        "copy",
        "-c:a",
        "aac",
        "-fs",
        "10737418240",
        "-f",
        "mp4",
        "-y",
    ])
    .arg(&output)
    .stdout(Stdio::null());
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Cannot start media tool: {e}"))?;
    let started = Instant::now();
    let result = loop {
        if cancel.load(Ordering::Relaxed) {
            break Err("Media operation cancelled".to_owned());
        }
        if started.elapsed() >= REMUX_TIMEOUT {
            break Err("Media operation timed out".to_owned());
        }
        if std::fs::metadata(&output).is_ok_and(|m| m.len() >= OUTPUT_LIMIT) {
            break Err("Converted media is too large".to_owned());
        }
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break Ok(()),
            Ok(Some(_)) => break Err("Media tool could not convert this track".to_owned()),
            Ok(None) => thread::sleep(Duration::from_millis(100)),
            Err(e) => break Err(format!("Cannot wait for media tool: {e}")),
        }
    };
    if result.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    result?;
    if cancel.load(Ordering::Relaxed) {
        return Err("Media operation cancelled".into());
    }
    // FFmpeg may return success after -fs stops before the next packet; treat
    // output near the limit as incomplete rather than presenting a cut video.
    if !output.is_file()
        || std::fs::metadata(&output).map_err(|e| e.to_string())?.len()
            >= OUTPUT_LIMIT - 16 * 1024 * 1024
    {
        return Err("Converted media is missing or too large".into());
    }
    Ok(dir)
}

fn parse_probe(json: &serde_json::Value) -> Tracks {
    let mut tracks = Tracks::default();
    if let Some(chapters) = json.get("chapters").and_then(|v| v.as_array()) {
        for chapter in chapters {
            let Some(start) = chapter
                .get("start_time")
                .and_then(|v| v.as_str())
                .and_then(|v| v.parse::<f64>().ok())
            else {
                continue;
            };
            if !start.is_finite() || start < 0.0 {
                continue;
            }
            let title = chapter
                .pointer("/tags/title")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| format!("Chapter {}", tracks.chapters.len() + 1));
            tracks.chapters.push((start, title));
        }
        tracks.chapters.sort_by(|a, b| a.0.total_cmp(&b.0));
    }
    if let Some(streams) = json.get("streams").and_then(|v| v.as_array()) {
        for stream in streams {
            let kind = stream.get("codec_type").and_then(|v| v.as_str());
            if kind != Some("subtitle") && kind != Some("audio") {
                continue;
            }
            let Some(index) = stream
                .get("index")
                .and_then(|v| v.as_u64())
                .and_then(|v| u32::try_from(v).ok())
            else {
                continue;
            };
            let title = stream
                .pointer("/tags/title")
                .and_then(|v| v.as_str())
                .filter(|v| !v.trim().is_empty());
            let language = stream
                .pointer("/tags/language")
                .and_then(|v| v.as_str())
                .filter(|v| !v.trim().is_empty());
            let codec = stream
                .get("codec_name")
                .and_then(|v| v.as_str())
                .unwrap_or(kind.unwrap());
            let label = match (title, language) {
                (Some(title), Some(language)) => format!("{title} ({language}, {codec})"),
                (Some(title), None) => format!("{title} ({codec})"),
                (None, Some(language)) => format!("{language} ({codec})"),
                (None, None) => format!("Track {index} ({codec})"),
            };
            if kind == Some("audio") {
                tracks.audio.push((index, label));
            } else {
                tracks.subtitles.push((index, label));
            }
        }
    }
    tracks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_probe_and_skips_invalid_values() {
        let json = serde_json::json!({
            "chapters": [
                {"start_time": "24.5", "tags": {"title": "Second"}},
                {"start_time": "0.0"}, {"start_time": "NaN"}, {"start_time": "-1"}
            ],
            "streams": [
                {"index": 0, "codec_type": "video"},
                {"index": 2, "codec_type": "audio", "codec_name": "aac", "tags": {"language": "eng"}},
                {"index": 3, "codec_type": "subtitle", "codec_name": "subrip", "tags": {"title": "Dialogue", "language": "eng"}},
                {"index": 5, "codec_type": "subtitle"},
                {"index": 4294967296u64, "codec_type": "subtitle"}
            ]
        });
        let tracks = parse_probe(&json);
        assert_eq!(
            tracks.chapters,
            [(0.0, "Chapter 2".into()), (24.5, "Second".into())]
        );
        assert_eq!(
            tracks.subtitles,
            [
                (3, "Dialogue (eng, subrip)".into()),
                (5, "Track 5 (subtitle)".into())
            ]
        );
        assert_eq!(tracks.audio, [(2, "eng (aac)".into())]);
    }

    #[test]
    fn missing_and_malformed_fields_are_empty() {
        let tracks = parse_probe(
            &serde_json::json!({"chapters": {}, "streams": [{"codec_type": "subtitle"}]}),
        );
        assert!(tracks.chapters.is_empty());
        assert!(tracks.subtitles.is_empty());
        assert!(tracks.audio.is_empty());
    }

    #[test]
    #[ignore = "set KAMKM_MEDIA_FIXTURE to a local video with two audio tracks and embedded text subtitles"]
    fn real_media_tools_round_trip() {
        let path = std::path::PathBuf::from(std::env::var_os("KAMKM_MEDIA_FIXTURE").unwrap());
        let cancel = AtomicBool::new(false);
        let metadata = probe(&path, &cancel).unwrap();
        assert!(metadata.audio.len() >= 2);
        let captions = extract(&path, metadata.subtitles[0].0, &cancel).unwrap();
        assert!(captions.at(0.5).is_some());
        let dir = remux(&path, metadata.audio[1].0, &cancel).unwrap();
        let file = dir.path().join("track.mp4");
        assert_eq!(probe(&file, &cancel).unwrap().audio.len(), 1);
        drop(dir);
        assert!(!file.exists());
    }

    #[test]
    fn cancelled_remux_does_not_access_input() {
        let cancel = AtomicBool::new(true);
        assert!(
            remux(Path::new("missing-media"), 1, &cancel)
                .err()
                .unwrap()
                .contains("cancelled")
        );
    }
}
