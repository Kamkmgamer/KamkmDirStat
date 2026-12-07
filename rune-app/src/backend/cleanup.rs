//! Clean up analyzer and executor ported from `cleanup_rules.go`.
//! Finds dependency folders, build output, package/build/browser/AI model caches,
//! temp files, and old installers inside a finished local scan.

use crate::backend::delete::delete_permanently;
use crate::backend::tree::ScanTree;
use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, SystemTime};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum CleanGroup {
    Projects,
    Packages,
    Build,
    Browsers,
    Models,
    System,
}

impl CleanGroup {
    pub fn label(self) -> &'static str {
        match self {
            CleanGroup::Projects => "Project build & dependencies",
            CleanGroup::Packages => "Package caches",
            CleanGroup::Build => "Build & editor caches",
            CleanGroup::Browsers => "Browser & test caches",
            CleanGroup::Models => "Downloaded AI models",
            CleanGroup::System => "Temporary files & installers",
        }
    }
}

#[derive(Debug, Clone)]
pub struct CleanTarget {
    pub node_id: usize,
    pub path: String,
    pub size: u64,
    pub files: usize,
}

#[derive(Debug, Clone)]
pub struct CleanItem {
    pub id: String,
    pub group: CleanGroup,
    pub title: String,
    pub detail: String,
    pub warning: Option<String>,
    pub size: u64,
    pub files: usize,
    pub selected: bool,
    pub targets: Vec<CleanTarget>,
}

const PROJECT_DIRS: &[(&str, &str)] = &[
    ("node_modules", "Node.js dependencies (node_modules)"),
    ("target", "Rust build artifacts (target)"),
    (".next", "Next.js build cache (.next)"),
    (".nuxt", "Nuxt build cache (.nuxt)"),
    (".svelte-kit", "SvelteKit build cache (.svelte-kit)"),
    (".turbo", "Turborepo cache (.turbo)"),
    (".parcel-cache", "Parcel cache (.parcel-cache)"),
    (".angular", "Angular cache (.angular)"),
    (".venv", "Python virtual environments (.venv)"),
    ("venv", "Python virtual environments (venv)"),
    ("__pycache__", "Python bytecode (__pycache__)"),
];

const PACKAGE_CACHE_HINTS: &[(&str, &str)] = &[
    ("npm-cache", "npm cache"),
    ("pnpm-store", "pnpm store"),
    (".yarn", "Yarn cache"),
    (".bun", "Bun cache"),
    ("go-build", "Go build cache"),
    ("pkg\\mod", "Go module cache"),
    ("pkg/mod", "Go module cache"),
    (".cargo\\registry", "Cargo registry cache"),
    (".cargo/registry", "Cargo registry cache"),
    ("pip\\cache", "pip cache"),
    ("pip/cache", "pip cache"),
    ("uv\\cache", "uv cache"),
    ("uv/cache", "uv cache"),
    (".gradle\\caches", "Gradle caches"),
    (".gradle/caches", "Gradle caches"),
    (".m2\\repository", "Maven repository"),
    (".m2/repository", "Maven repository"),
    (".nuget\\packages", "NuGet packages"),
    (".nuget/packages", "NuGet packages"),
];

const MODEL_HINTS: &[(&str, &str)] = &[
    ("huggingface\\hub", "Hugging Face models"),
    ("huggingface/hub", "Hugging Face models"),
    (".ollama\\models", "Ollama models"),
    (".ollama/models", "Ollama models"),
    ("lm-studio\\models", "LM Studio models"),
    ("lm-studio/models", "LM Studio models"),
];

fn is_system_folder(path_lower: &str) -> bool {
    path_lower.contains("\\windows\\")
        || path_lower.contains("\\program files")
        || path_lower.starts_with("/usr/")
        || path_lower.starts_with("/System/")
}

pub fn analyze_cleanup(tree: &ScanTree) -> Vec<CleanItem> {
    let mut grouped: BTreeMap<(CleanGroup, String), CleanItem> = BTreeMap::new();
    let installer_cutoff = SystemTime::now() - Duration::from_secs(30 * 24 * 3600);

    for node in &tree.nodes {
        if node.deleted || node.size == 0 || node.id == tree.root {
            continue;
        }
        let lower_path = node.full_path.to_ascii_lowercase();
        if is_system_folder(&lower_path) {
            continue;
        }

        if node.is_dir {
            // Project dependency / build folders
            let lower_name = node.name.to_ascii_lowercase();
            if let Some((_, title)) = PROJECT_DIRS.iter().find(|(n, _)| *n == lower_name) {
                // Skip nested node_modules inside node_modules
                if lower_name == "node_modules" && lower_path.matches("node_modules").count() > 1 {
                    continue;
                }
                let key = (CleanGroup::Projects, (*title).to_string());
                let entry = grouped.entry(key).or_insert_with(|| CleanItem {
                    id: format!("proj-{lower_name}"),
                    group: CleanGroup::Projects,
                    title: (*title).to_string(),
                    detail: "Rebuilt by package manager or compiler".into(),
                    warning: None,
                    size: 0,
                    files: 0,
                    selected: false,
                    targets: Vec::new(),
                });
                entry.size = entry.size.saturating_add(node.size);
                entry.files = entry.files.saturating_add(node.files);
                entry.targets.push(CleanTarget {
                    node_id: node.id,
                    path: node.full_path.clone(),
                    size: node.size,
                    files: node.files,
                });
                continue;
            }

            // Package caches
            for &(hint, title) in PACKAGE_CACHE_HINTS {
                if lower_path.ends_with(hint) {
                    let key = (CleanGroup::Packages, title.to_string());
                    let entry = grouped.entry(key).or_insert_with(|| CleanItem {
                        id: format!("pkg-{}", title.replace(' ', "-").to_ascii_lowercase()),
                        group: CleanGroup::Packages,
                        title: title.to_string(),
                        detail: "Downloaded packages; re-fetched on demand".into(),
                        warning: None,
                        size: 0,
                        files: 0,
                        selected: false,
                        targets: Vec::new(),
                    });
                    entry.size = entry.size.saturating_add(node.size);
                    entry.files = entry.files.saturating_add(node.files);
                    entry.targets.push(CleanTarget {
                        node_id: node.id,
                        path: node.full_path.clone(),
                        size: node.size,
                        files: node.files,
                    });
                    break;
                }
            }

            // AI Models (with warning because re-downloading is slow)
            for &(hint, title) in MODEL_HINTS {
                if lower_path.ends_with(hint) {
                    let key = (CleanGroup::Models, title.to_string());
                    let entry = grouped.entry(key).or_insert_with(|| CleanItem {
                        id: format!("model-{}", title.replace(' ', "-").to_ascii_lowercase()),
                        group: CleanGroup::Models,
                        title: title.to_string(),
                        detail: "Large model weights; takes time to re-download".into(),
                        warning: Some("Large download".into()),
                        size: 0,
                        files: 0,
                        selected: false,
                        targets: Vec::new(),
                    });
                    entry.size = entry.size.saturating_add(node.size);
                    entry.files = entry.files.saturating_add(node.files);
                    entry.targets.push(CleanTarget {
                        node_id: node.id,
                        path: node.full_path.clone(),
                        size: node.size,
                        files: node.files,
                    });
                    break;
                }
            }

            // Temp folder
            if lower_path.ends_with("\\appdata\\local\\temp") || lower_path.ends_with("/tmp") {
                let key = (CleanGroup::System, "Temporary files".into());
                let entry = grouped.entry(key).or_insert_with(|| CleanItem {
                    id: "sys-temp".into(),
                    group: CleanGroup::System,
                    title: "Temporary files".into(),
                    detail: "Scratch files created by applications".into(),
                    warning: None,
                    size: 0,
                    files: 0,
                    selected: false,
                    targets: Vec::new(),
                });
                entry.size = entry.size.saturating_add(node.size);
                entry.files = entry.files.saturating_add(node.files);
                entry.targets.push(CleanTarget {
                    node_id: node.id,
                    path: node.full_path.clone(),
                    size: node.size,
                    files: node.files,
                });
            }
        } else {
            // Old installers in Downloads (> 30 days)
            if (lower_path.contains("\\downloads\\") || lower_path.contains("/downloads/"))
                && (lower_path.ends_with(".exe")
                    || lower_path.ends_with(".msi")
                    || lower_path.ends_with(".dmg")
                    || lower_path.ends_with(".pkg")
                    || lower_path.ends_with(".iso"))
            {
                let old = Path::new(&node.full_path)
                    .metadata()
                    .and_then(|m| m.modified())
                    .map(|t| t < installer_cutoff)
                    .unwrap_or(false);
                if old {
                    let key = (CleanGroup::System, "Old installers in Downloads".into());
                    let entry = grouped.entry(key).or_insert_with(|| CleanItem {
                        id: "sys-installers".into(),
                        group: CleanGroup::System,
                        title: "Old installers in Downloads".into(),
                        detail: "Unchanged for more than 30 days".into(),
                        warning: None,
                        size: 0,
                        files: 0,
                        selected: false,
                        targets: Vec::new(),
                    });
                    entry.size = entry.size.saturating_add(node.size);
                    entry.files = entry.files.saturating_add(1);
                    entry.targets.push(CleanTarget {
                        node_id: node.id,
                        path: node.full_path.clone(),
                        size: node.size,
                        files: 1,
                    });
                }
            }
        }
    }

    let mut items: Vec<CleanItem> = grouped.into_values().collect();
    items.sort_by(|a, b| a.group.cmp(&b.group).then_with(|| b.size.cmp(&a.size)));
    items
}

pub fn execute_cleanup(items: &[CleanItem], tree: &mut ScanTree) -> (u64, usize, Vec<String>) {
    let mut freed = 0u64;
    let mut removed = 0usize;
    let mut errors = Vec::new();
    for item in items.iter().filter(|i| i.selected) {
        for t in &item.targets {
            match delete_permanently(&t.path) {
                Ok(()) => {
                    freed = freed.saturating_add(t.size);
                    removed += 1;
                    tree.mark_deleted(t.node_id);
                }
                Err(e) => errors.push(format!("{}: {e}", t.path)),
            }
        }
    }
    (freed, removed, errors)
}
