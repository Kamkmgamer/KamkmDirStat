use super::super::{
    duplicates,
    snapshots::{Reader, Snapshot, cancelled},
};
use crate::format::format_bytes;
use regex::{Regex, RegexBuilder};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs::File,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::atomic::AtomicBool,
    time::{Duration, SystemTime},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Task {
    Find,
    Allocation,
    Projects,
    Applications,
    Similar,
    Tags,
}
#[derive(Clone, Default, Debug)]
pub(super) struct Row {
    pub path: String,
    pub detail: String,
    pub bytes: u64,
    pub file: bool,
}
#[derive(Default)]
pub(super) struct Report {
    pub rows: Vec<Row>,
    pub description: String,
}

struct Search {
    name: Vec<Regex>,
    path: Vec<String>,
    content: Vec<String>,
    tags: Vec<String>,
    sizes: Vec<(char, u64)>,
    ages: Vec<(char, u64)>,
}

fn number(s: &str, age: bool) -> io::Result<(char, u64)> {
    let op = s.chars().next().filter(|c| matches!(c, '>' | '<' | '=')).unwrap_or('=');
    let value = s.trim_start_matches(['>', '<', '=']);
    let i = value
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(value.len());
    let n = value[..i]
        .parse::<f64>()
        .map_err(|_| io::Error::other("Expected a positive number."))?;
    let unit = value[i..].to_lowercase();
    let scale: u64 = match (age, unit.as_str()) {
        (true, "" | "d") => 86400,
        (true, "h") => 3600,
        (true, "w") => 604800,
        (false, "" | "b") => 1,
        (false, "k" | "kb" | "kib") => 1 << 10,
        (false, "m" | "mb" | "mib") => 1 << 20,
        (false, "g" | "gb" | "gib") => 1 << 30,
        (false, "t" | "tb" | "tib") => 1 << 40,
        _ => return Err(io::Error::other("Use KB, MB, GB, TB for sizes and h, d, w for age.")),
    };
    Ok((op, (n * scale as f64) as u64))
}

fn matches_bound(v: u64, (op, n): (char, u64)) -> bool {
    match op {
        '>' => v > n,
        '<' => v < n,
        _ => v == n,
    }
}
impl Search {
    fn parse(q: &str) -> io::Result<Self> {
        let mut search = Self {
            name: vec![],
            path: vec![],
            sizes: vec![],
            ages: vec![],
            content: vec![],
            tags: vec![],
        };
        let mut words = Vec::new();
        let mut token = String::new();
        let mut quoted = false;
        for c in q.chars().chain([' ']) {
            if c == '"' {
                quoted = !quoted;
            } else if c.is_whitespace() && !quoted {
                if !token.is_empty() {
                    words.push(std::mem::take(&mut token));
                }
            } else {
                token.push(c);
            }
        }
        if quoted {
            return Err(io::Error::other("Unclosed quote."));
        }
        for word in words {
            let (key, val) = word.split_once(':').unwrap_or(("", &word));
            if val.is_empty() {
                return Err(io::Error::other("Enter a value after the filter."));
            }
            let re = match key {
                "size" => {
                    search.sizes.push(number(val, false)?);
                    continue;
                }
                "modified" | "age" => {
                    search.ages.push(number(val, true)?);
                    continue;
                }
                "path" => {
                    search.path.push(val.to_lowercase());
                    continue;
                }
                "tag" => {
                    search.tags.push(val.to_lowercase());
                    continue;
                }
                "content" => {
                    search.content.push(val.to_lowercase());
                    continue;
                }
                "regex" => val.to_string(),
                "ext" => format!(r"\.{}$", regex::escape(val.trim_start_matches('.'))),
                _ if word.contains(['*', '?']) => {
                    format!("^{}$", regex::escape(&word).replace(r"\*", ".*").replace(r"\?", "."))
                }
                _ => regex::escape(&word),
            };
            search.name.push(
                RegexBuilder::new(&re)
                    .case_insensitive(true)
                    .size_limit(1 << 20)
                    .build()
                    .map_err(io::Error::other)?,
            );
        }
        Ok(search)
    }
    fn matches_index(&self, path: &str, bytes: u64, tag: &str) -> bool {
        if !self.sizes.iter().all(|&b| matches_bound(bytes, b)) {
            return false;
        }
        let name = Path::new(path).file_name().unwrap_or_default().to_string_lossy();
        if !self.name.iter().all(|r| r.is_match(&name))
            || !self.path.iter().all(|q| path.to_lowercase().contains(q))
            || !self.tags.iter().all(|q| tag.to_lowercase() == *q)
        {
            return false;
        }
        true
    }

    fn matches_file(&self, path: &str, bytes: u64, now: SystemTime) -> io::Result<bool> {
        if !self.ages.is_empty() {
            let age = now
                .duration_since(std::fs::symlink_metadata(path)?.modified()?)
                .unwrap_or(Duration::ZERO)
                .as_secs();
            if !self.ages.iter().all(|&b| matches_bound(age, b)) {
                return Ok(false);
            }
        }
        if !self.content.is_empty() {
            let text = super::documents::read(path, bytes, false)?;
            let lower = text.to_lowercase();
            return Ok(self.content.iter().all(|s| lower.contains(s)));
        }
        Ok(true)
    }
}

#[cfg(unix)]
fn allocation(file: &File) -> io::Result<u64> {
    use std::os::unix::fs::MetadataExt;
    Ok(file.metadata()?.blocks().saturating_mul(512))
}
#[cfg(windows)]
fn allocation(file: &File) -> io::Result<u64> {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::{Foundation::HANDLE, Storage::FileSystem::*};
    let mut info = FILE_STANDARD_INFO::default();
    unsafe {
        GetFileInformationByHandleEx(
            HANDLE(file.as_raw_handle()),
            FileStandardInfo,
            std::ptr::from_mut(&mut info).cast(),
            std::mem::size_of_val(&info) as u32,
        )
    }
    .map_err(io::Error::other)?;
    Ok(info.AllocationSize.max(0) as u64)
}

pub(super) fn footprint(path: &str, task: Task) -> Option<String> {
    let path = Path::new(path);
    for parent in path.ancestors().skip(1) {
        let Some(name) = parent.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if task == Task::Projects
            && matches!(
                name,
                "node_modules"
                    | "target"
                    | ".next"
                    | ".nuxt"
                    | ".gradle"
                    | ".venv"
                    | "venv"
                    | "__pycache__"
                    | ".cache"
                    | ".turbo"
                    | ".parcel-cache"
                    | "build"
                    | "dist"
                    | ".git"
            )
        {
            // Use the outer project for nested dependency trees.
            if parent
                .ancestors()
                .skip(1)
                .any(|p| p.file_name().is_some_and(|v| v == "node_modules" || v == ".venv"))
            {
                continue;
            }
            return Some(parent.parent()?.to_string_lossy().into_owned());
        }
        if task == Task::Applications {
            let base = parent.parent()?.file_name()?.to_str()?.to_ascii_lowercase();
            if matches!(
                base.as_str(),
                "program files"
                    | "program files (x86)"
                    | "programdata"
                    | "applications"
                    | "application support"
                    | "roaming"
                    | "local"
                    | "locallow"
                    | "caches"
                    | "logs"
                    | ".config"
                    | ".cache"
                    | "share"
                    | "opt"
                    | "programs"
            ) {
                return Some(name.trim_end_matches(".app").to_lowercase());
            }
        }
    }
    None
}

fn dhash(path: &str, bytes: u64) -> io::Result<u64> {
    let (f, _) = duplicates::open(path, bytes)?;
    let mut reader = image::ImageReader::new(io::BufReader::new(f)).with_guessed_format()?;
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(128 << 20);
    limits.max_image_height = Some(12000);
    limits.max_image_width = Some(12000);
    reader.limits(limits);
    let image = reader
        .decode()
        .map_err(io::Error::other)?
        .resize_exact(9, 8, image::imageops::FilterType::Triangle)
        .into_luma8();
    let mut hash = 0u64;
    for row in image.as_raw().chunks_exact(9) {
        for pair in row.windows(2) {
            hash = (hash << 1) | u64::from(pair[0] > pair[1]);
        }
    }
    Ok(hash)
}

pub(super) fn analyze(
    scan: &Snapshot,
    roots: &[String],
    task: Task,
    q: &str,
    tags: &BTreeMap<String, String>,
    cancel: &AtomicBool,
) -> io::Result<Report> {
    let search = Search::parse(if task == Task::Find { q } else { "" })?;
    let now = SystemTime::now();
    let mut grouped = HashMap::<String, u64>::new();
    let mut images = HashMap::<(u8, u16), Vec<(u64, String)>>::new();
    let mut seen = HashSet::new();
    let mut verified_dirs = HashSet::new();
    let reads_files = matches!(task, Task::Allocation | Task::Similar)
        || (task == Task::Find && (!search.content.is_empty() || !search.ages.is_empty()));
    let mut scan = Reader::open(&scan.path)?;
    let mut out = Report::default();
    let (mut skipped, mut total, mut count) = (0, 0u64, 0);
    while let Some(item) = scan.next()? {
        cancelled(cancel)?;
        let mut row = Row {
            path: item.path,
            bytes: item.bytes,
            file: true,
            ..Default::default()
        };
        let path = &row.path;
        let tag = if tags.is_empty() || !matches!(task, Task::Find | Task::Tags) {
            ""
        } else {
            tags.get(&crate::ui::explorer::tag_key(path))
                .map(String::as_str)
                .unwrap_or("")
        };
        // Avoid touching the filesystem for rows already eliminated by the snapshot.
        if task == Task::Find && !search.matches_index(path, item.bytes, tag) {
            continue;
        }
        if task == Task::Similar
            && !matches!(
                Path::new(path)
                    .extension()
                    .and_then(|v| v.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase()
                    .as_str(),
                "jpg" | "jpeg" | "png" | "bmp" | "webp" | "gif"
            )
        {
            continue;
        }
        if verified_dirs.len() > 4096 {
            verified_dirs.clear();
        }
        if reads_files
            && crate::backend::cleanup::check_removable_path_cached(roots, path, Some(&mut verified_dirs)).is_err()
        {
            skipped += 1;
            continue;
        }
        match task {
            Task::Find | Task::Tags => {
                if task == Task::Tags && tag.is_empty() {
                    continue;
                }
                match search.matches_file(path, item.bytes, now) {
                    Ok(true) => row.detail = tag.to_owned(),
                    Ok(false) => continue,
                    Err(_) => {
                        skipped += 1;
                        continue;
                    }
                }
            }
            Task::Allocation => {
                let Ok((file, stamp)) = duplicates::open(path, item.bytes) else {
                    skipped += 1;
                    continue;
                };
                if stamp.links > 1 && !seen.insert(stamp.id) {
                    continue;
                }
                let Ok(bytes) = allocation(&file) else {
                    skipped += 1;
                    continue;
                };
                row.detail = format!("{} logical · {} links", format_bytes(item.bytes), stamp.links);
                row.bytes = bytes;
            }
            Task::Applications | Task::Projects => {
                if let Some(name) = footprint(path, task) {
                    *grouped.entry(name).or_default() += item.bytes;
                }
                continue;
            }
            Task::Similar => {
                let Ok(hash) = dhash(path, item.bytes) else {
                    skipped += 1;
                    continue;
                };
                // At distance <= 3 one of the four 16-bit bands must match.
                let key = |i: u8| (i, (hash >> (16 * i)) as u16);
                let best = (0..4)
                    .filter_map(|i| images.get(&key(i)))
                    .flatten()
                    .map(|(h, p)| ((hash ^ h).count_ones(), p))
                    .find(|(d, _)| *d <= 3);
                if let Some((d, related)) = best {
                    row.detail = format!("{d} bits apart · {related}");
                } else {
                    for i in 0..4 {
                        images.entry(key(i)).or_default().push((hash, path.clone()));
                    }
                    continue;
                }
            }
        }
        count += 1;
        total = total.saturating_add(row.bytes);
        out.rows.push(row);
        if out.rows.len() == 2000 {
            out.rows.sort_unstable_by_key(|v| std::cmp::Reverse(v.bytes));
            out.rows.truncate(1000);
        }
    }
    for (path, bytes) in grouped {
        total = total.saturating_add(bytes);
        count += 1;
        out.rows.push(Row {
            path,
            bytes,
            ..Default::default()
        });
    }
    out.rows.sort_unstable_by_key(|v| std::cmp::Reverse(v.bytes));
    out.rows.truncate(1000);
    let label = match task {
        Task::Applications => "Estimated by matching application and data folder names",
        Task::Projects => "Common dependencies, caches and build outputs by project",
        Task::Similar => "Visual candidates only · compare before deciding",
        Task::Allocation => "Allocated bytes · hard links counted once",
        Task::Find | Task::Tags => "Matching files",
    };
    out.description = format!(
        "{label} · {count} results · {} · {skipped} skipped{}",
        format_bytes(total),
        if count > 1000 { " · largest 1,000 shown" } else { "" }
    );
    Ok(out)
}

fn csv_field(s: &str) -> String {
    // An app group may be named like a formula. A quoted field alone would still execute in a spreadsheet.
    let prefix = if s.trim_start().starts_with(['=', '+', '-', '@']) {
        "'"
    } else {
        ""
    };
    format!("\"{prefix}{}\"", s.replace('"', "\"\""))
}

pub(super) fn export_changes(
    baseline: &super::snapshots::Header,
    current: &super::snapshots::Header,
    changes: &super::snapshots::Comparison,
    path: PathBuf,
    format: &str,
    cancel: &AtomicBool,
) -> io::Result<()> {
    use super::snapshots::CHANGE_LIMIT;
    cancelled(cancel)?;
    let mut tmp =
        tempfile::NamedTempFile::new_in(path.parent().ok_or_else(|| io::Error::other("Invalid destination"))?)?;
    {
        let mut w = io::BufWriter::new(tmp.as_file_mut());
        let categories = [
            ("Folders", &changes.folders),
            ("Apps", &changes.applications),
            ("Added", &changes.added),
            ("Removed", &changes.removed),
            ("Resized", &changes.changed),
            ("Growth", &changes.growth),
        ];
        let note = "Folder and app values include changed files only. Subtract before from after for net growth. Categories overlap.";
        match format {
            "json" => {
                let data = serde_json::json!({
                    "baseline": baseline, "current": current, "changes": changes,
                    "note": note, "limit_per_category": CHANGE_LIMIT,
                });
                serde_json::to_writer(&mut w, &data)?;
            }
            "html" => {
                writeln!(
                    w,
                    "<!doctype html><meta charset=utf-8><title>Storage changes</title><style>body{{font:14px system-ui;margin:3em}}td,th{{padding:.4em;text-align:left}}tr:nth-child(even){{background:#eef2f6}}</style><h1>Storage changes</h1>"
                )?;
                writeln!(
                    w,
                    "<p>{} → {} · {} → {} bytes</p>",
                    super::date_time_label(baseline.at),
                    super::date_time_label(current.at),
                    baseline.bytes,
                    current.bytes
                )?;
                if baseline.incomplete || current.incomplete {
                    writeln!(w, "<p>Incomplete scan. Changes may include unreadable paths.</p>")?;
                }
                writeln!(w, "<p>Up to {CHANGE_LIMIT} results per category. {note}</p>")?;
            }
            "csv" => writeln!(
                w,
                "BaselineUnixMs,CurrentUnixMs,Incomplete,Category,TotalInCategory,PathOrGroup,ChangedBytesBefore,ChangedBytesAfter,DeltaBytes"
            )?,
            _ => return Err(io::Error::other("Unknown report format.")),
        }
        if format != "json" {
            for (label, list) in categories {
                if format == "html" {
                    writeln!(
                        w,
                        "<h2>{label} ({})</h2><table><tr><th>Path or group</th><th>Before</th><th>After</th><th>Delta in bytes</th></tr>",
                        list.count
                    )?;
                }
                for row in &list.rows {
                    cancelled(cancel)?;
                    let before = row.before.map(|n| n.to_string()).unwrap_or_default();
                    let after = row.after.map(|n| n.to_string()).unwrap_or_default();
                    if format == "html" {
                        writeln!(
                            w,
                            "<tr><td>{}</td><td>{before}</td><td>{after}</td><td>{:+}</td></tr>",
                            escape(&row.path),
                            row.delta()
                        )?;
                    } else {
                        writeln!(
                            w,
                            "{},{},{},{label},{},{},{before},{after},{}",
                            baseline.at,
                            current.at,
                            baseline.incomplete || current.incomplete,
                            list.count,
                            csv_field(&row.path),
                            row.delta()
                        )?;
                    }
                }
                if format == "html" {
                    writeln!(w, "</table>")?;
                }
            }
        }
        w.flush()?;
    }
    cancelled(cancel)?;
    tmp.persist_noclobber(path).map_err(|e| e.error)?;
    Ok(())
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}
pub(super) fn export(snapshot: &Snapshot, path: PathBuf, format: &str, cancel: &AtomicBool) -> io::Result<()> {
    let mut reader = Reader::open(&snapshot.path)?;
    let mut tmp =
        tempfile::NamedTempFile::new_in(path.parent().ok_or_else(|| io::Error::other("Invalid destination"))?)?;
    {
        let mut w = io::BufWriter::new(tmp.as_file_mut());
        match format {
            "csv" => writeln!(w, "Path,Bytes")?,
            "html" => writeln!(
                w,
                "<!doctype html><meta charset=utf-8><title>Storage scan</title><style>body{{font:14px system-ui;margin:3em}}td,th{{padding:.4em;text-align:left}}tr:nth-child(even){{background:#eef2f6}}</style><h1>Storage scan</h1><p>{} files · {} bytes</p><table><tr><th>Path</th><th>Bytes</th></tr>",
                snapshot.header.files, snapshot.header.bytes
            )?,
            _ => write!(w, "[")?,
        }
        let mut first = true;
        while let Some(r) = reader.next()? {
            cancelled(cancel)?;
            match format {
                "csv" => writeln!(w, "\"{}\",{}", r.path.replace('"', "\"\""), r.bytes)?,
                "html" => writeln!(w, "<tr><td>{}</td><td>{}</td></tr>", escape(&r.path), r.bytes)?,
                _ => {
                    if !first {
                        w.write_all(b",\n")?;
                    }
                    serde_json::to_writer(&mut w, &r)?;
                }
            }
            first = false;
        }
        match format {
            "csv" => (),
            "html" => writeln!(w, "</table>")?,
            _ => writeln!(w, "]")?,
        }
        w.flush()?;
    }
    cancelled(cancel)?;
    tmp.persist_noclobber(path).map_err(|e| e.error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::scanner::{ScanProgress, scan_local};
    use crate::ui::storage::snapshots;
    use std::fs;

    #[test]
    fn search_compiles_combined_queries_and_rejects_invalid_filters() {
        let q = Search::parse(r#"*.txt size:>1KB size:<2MB regex:^Log path:"a folder" tag:Blue"#).unwrap();
        assert!(q.matches_index("a folder/Log1.TXT", 2000, "blue"));
        assert!(!q.matches_index("a folder/Log1.txt", 100, "blue"));
        assert!(!q.matches_index("a folder/other.txt", 2000, "blue"));
        for bad in ["regex:[", "size:abcd", "modified:1xyz", "content:", "\"broken"] {
            assert!(Search::parse(bad).is_err());
        }
    }
    #[test]
    fn scans_skip_excluded_directories_and_support_content_search_and_reports() {
        let root = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let path = root.path();
        fs::create_dir_all(path.join("nested/node_modules")).unwrap();
        fs::write(path.join("nested/node_modules/ignore.txt"), "abcd").unwrap();
        fs::write(path.join("nested/ignore.tmp"), "abcd").unwrap();
        fs::write(path.join("nested/a & b.txt"), "hello world").unwrap();
        let p = ScanProgress::filtered("node_modules;*.tmp").unwrap();
        let scan = scan_local(&[path], &p).unwrap();
        assert_eq!(scan.files, 1);
        let stop = AtomicBool::new(false);
        let snap = snapshots::record(cache.path(), &scan.roots, &scan.tree, 0, &stop).unwrap();
        let run = |task, q| analyze(&snap, &scan.roots, task, q, &Default::default(), &stop).unwrap();
        let matches = run(Task::Find, r#"ext:txt modified:<1d content:"hello world""#);
        assert_eq!(matches.rows.len(), 1);
        assert_eq!(matches.rows[0].bytes, 11);
        assert_eq!(run(Task::Allocation, "").rows.len(), 1);
        for ext in ["csv", "json", "html"] {
            let dest = cache.path().join(format!("export.{ext}"));
            export(&snap, dest.clone(), ext, &stop).unwrap();
            let text = fs::read_to_string(&dest).unwrap();
            match ext {
                "json" => assert_eq!(
                    serde_json::from_str::<serde_json::Value>(&text).unwrap()[0]["bytes"],
                    11
                ),
                "html" => assert!(text.contains("a &amp; b.txt")),
                _ => assert!(text.contains("\",11")),
            }
            assert!(export(&snap, dest, ext, &stop).is_err());
        }
        assert!(
            analyze(
                &snap,
                &scan.roots,
                Task::Find,
                "",
                &Default::default(),
                &AtomicBool::new(true)
            )
            .is_err()
        );
    }
    #[test]
    fn growth_counts_small_changes_before_limiting_and_refresh_only_visits_target() {
        use crate::backend::tree_store::TreeStore;
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        let cache = tempfile::tempdir().unwrap();
        let sub = dir.join("refresh");
        fs::create_dir(&sub).unwrap();
        fs::write(dir.join("other"), "A").unwrap();
        let first = scan_local(&[dir], &ScanProgress::default()).unwrap();
        let stop = AtomicBool::new(false);
        let old = snapshots::record(cache.path(), &first.roots, &first.tree, 0, &stop).unwrap();
        let store = TreeStore::from_tree_in(&first.tree, cache.path()).unwrap();
        let id = store
            .view(0)
            .unwrap()
            .entries
            .into_iter()
            .find(|e| e.directory)
            .unwrap()
            .id;
        fs::write(dir.join("other"), "invisible until next full scan").unwrap();
        let mut fresh = scan_local(&[&sub], &ScanProgress::default()).unwrap();
        for i in 0..510 {
            fresh.tree.add_node_str(0, &i.to_string(), "", 1, false, false);
        }
        fresh.tree.finalize();
        let tree = store.splice(id, &fresh.tree, &stop).unwrap();
        assert_eq!(tree.size(tree.root), 511);
        let new = snapshots::record(cache.path(), &first.roots, &tree, 0, &stop).unwrap();
        let diff = snapshots::compare(&old, &new, &stop).unwrap();
        assert_eq!(diff.growth.rows.len(), 500);
        assert!(diff.folders.rows.iter().all(|f| Path::new(&f.path).starts_with(dir)));
        assert_eq!(
            diff.folders
                .rows
                .iter()
                .find(|f| Path::new(&f.path) == sub)
                .unwrap()
                .delta(),
            510
        );
    }
    #[test]
    fn app_growth_combines_installs_and_data_and_exports_each_report_format() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        let cache = tempfile::tempdir().unwrap();
        let stop = AtomicBool::new(false);
        let snapshot = || {
            let scan = scan_local(&[dir], &ScanProgress::default()).unwrap();
            snapshots::record(cache.path(), &scan.roots, &scan.tree, 0, &stop).unwrap()
        };
        fs::create_dir_all(dir.join("Program Files/One")).unwrap();
        fs::write(dir.join("Program Files/One/example"), b"old").unwrap();
        let old = snapshot();
        fs::create_dir_all(dir.join("AppData/Local/One")).unwrap();
        fs::write(dir.join("Program Files/One/example"), b"larger").unwrap();
        fs::write(dir.join("AppData/Local/One/a & b"), b"config").unwrap();
        let new = snapshot();
        let diff = snapshots::compare(&old, &new, &stop).unwrap();
        assert_eq!(diff.applications.rows.len(), 1);
        assert_eq!(diff.applications.rows[0].path, "one");
        assert_eq!(diff.applications.rows[0].delta(), 9);
        for ext in ["csv", "html", "json"] {
            let path = cache.path().join(format!("report.{ext}"));
            let save = || export_changes(&old.header, &new.header, &diff, path.clone(), ext, &stop);
            save().unwrap();
            let data = fs::read_to_string(&path).unwrap();
            match ext {
                "html" => assert!(data.contains("a &amp; b")),
                "json" => assert_eq!(
                    serde_json::from_str::<serde_json::Value>(&data).unwrap()["changes"]["applications"]["count"],
                    1
                ),
                _ => assert!(data.contains("Apps,1,\"one\",3,12,9")),
            }
            assert!(save().is_err());
        }
        assert_eq!(csv_field("=1"), "\"'=1\"");
    }

    #[test]
    fn images_with_equal_edges_are_grouped_and_project_roots_are_detected() {
        let root = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let path = root.path().join("project/node_modules");
        fs::create_dir_all(&path).unwrap();
        for size in [15, 30] {
            image::GrayImage::from_fn(size, size, |x, _| image::Luma([(x * 5) as u8]))
                .save(path.join(format!("{size}.png")))
                .unwrap();
        }
        let scan = scan_local(&[root.path()], &ScanProgress::default()).unwrap();
        let stop = AtomicBool::new(false);
        let snap = snapshots::record(cache.path(), &scan.roots, &scan.tree, 0, &stop).unwrap();
        for task in [Task::Similar, Task::Projects] {
            let out = analyze(&snap, &scan.roots, task, "", &Default::default(), &stop).unwrap();
            assert_eq!(out.rows.len(), 1, "{task:?}");
        }
    }
}
