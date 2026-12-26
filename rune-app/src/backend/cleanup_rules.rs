//! What Clean up looks for in a finished scan of this computer, ported from
//! `cleanup_rules.go`. The scan's tree is matched against these rules in memory, so Clean up
//! needs no second scan. Only the checks that ask other programs (git, Docker, the Recycle
//! Bin) run in [`crate::backend::cleanup::finish_cleanup`].

// The UI wires this API in a later round; until then parts of it are unused.
#![allow(dead_code)]

use crate::backend::cleanup::{
    CleanupEnv, CommandRunner, clean_path, count_text, is_abs, is_inside, join_path, same_name, same_path,
    scan_key, scan_roots, REMOTE_REFUSED,
};
use crate::backend::tree::ScanTree;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

/// How many paths of one item the page receives.
pub const CLEAN_PATH_LIMIT: usize = 200;

/// Worktrees changed or used more recently than this may still be in use by an agent.
pub const WORKTREE_QUIET: Duration = Duration::from_secs(72 * 3600);

/// Installers in Downloads older than this are offered.
pub const INSTALLER_AGE: Duration = Duration::from_secs(30 * 24 * 3600);

const WORKTREE_ORPHANED: &str = "orphaned";

/// Groups, in the order the page lists them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CleanGroup {
    /// Dependency folders and build output inside projects.
    Projects,
    /// Coding agents' git worktrees.
    Worktrees,
    /// Package manager caches.
    Packages,
    /// Compiler and editor caches.
    Build,
    /// Xcode data and Android emulators.
    Devices,
    /// Browser caches and browsers installed for tests.
    Browsers,
    /// Downloaded AI models.
    Models,
    /// Temporary files, old installers, Docker, the Recycle Bin.
    System,
}

impl CleanGroup {
    pub const ORDER: [CleanGroup; 8] = [
        CleanGroup::Projects,
        CleanGroup::Worktrees,
        CleanGroup::Packages,
        CleanGroup::Build,
        CleanGroup::Devices,
        CleanGroup::Browsers,
        CleanGroup::Models,
        CleanGroup::System,
    ];

    /// The id used in item ids ("projects", "worktrees", …).
    pub fn key(self) -> &'static str {
        match self {
            CleanGroup::Projects => "projects",
            CleanGroup::Worktrees => "worktrees",
            CleanGroup::Packages => "packages",
            CleanGroup::Build => "build",
            CleanGroup::Devices => "devices",
            CleanGroup::Browsers => "browsers",
            CleanGroup::Models => "models",
            CleanGroup::System => "system",
        }
    }

    /// The heading of the group in the list.
    pub fn label(self) -> &'static str {
        match self {
            CleanGroup::Projects => "Projects",
            CleanGroup::Worktrees => "Agent worktrees",
            CleanGroup::Packages => "Package caches",
            CleanGroup::Build => "Build and editor caches",
            CleanGroup::Devices => "Xcode and Android",
            CleanGroup::Browsers => "Browsers",
            CleanGroup::Models => "AI models",
            CleanGroup::System => "System",
        }
    }
}

/// How a target is cleared.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetKind {
    /// The folder or file itself.
    RemovePath,
    /// Everything inside the folder.
    RemoveContents,
    /// `git worktree remove`, which refuses one with changes.
    RemoveWorktree,
    /// An Android emulator's folder and its .ini file.
    RemoveAvd,
    /// A docker prune command.
    RunDocker,
    /// The Recycle Bin or Trash.
    EmptyBin,
    /// A tool's own clean command, then whatever is left.
    RunCommand,
}

/// One thing to remove.
#[derive(Debug, Clone)]
pub struct CleanTarget {
    pub kind: TargetKind,
    /// Its full path; for Docker the command, for the Recycle Bin "Recycle Bin".
    pub path: String,
    pub size: u64,
    pub files: usize,
    /// Its node in the scan (None for Docker and the Recycle Bin).
    pub node_id: Option<usize>,
    /// For RemoveContents and the Trash: the folder's entries in the scan, to take out of the
    /// views once they are gone.
    pub children: Vec<(usize, String)>,
    pub program: String,
    pub args: Vec<String>,
    /// Left out of its chosen item: the user unticked this one path.
    pub skip: bool,
}

impl CleanTarget {
    pub fn new(kind: TargetKind, path: String, size: u64) -> Self {
        Self {
            kind,
            path,
            size,
            files: 0,
            node_id: None,
            children: Vec::new(),
            program: String::new(),
            args: Vec::new(),
            skip: false,
        }
    }
}

/// One of an item's paths, for the page to show.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CleanPath {
    pub path: String,
    pub size: u64,
}

/// One line of the clean-up list. Its targets are cleared together.
#[derive(Debug, Clone)]
pub struct CleanItem {
    /// "group:name", stable between looks.
    pub id: String,
    pub group: CleanGroup,
    /// Its name, such as "node_modules folders".
    pub title: String,
    pub detail: String,
    /// What to know before clearing it. Items with a warning are not Recommended.
    pub warning: Option<String>,
    /// What was found but left out, and why.
    pub kept: Option<String>,
    pub size: u64,
    /// How many targets it has.
    pub count: usize,
    /// The largest targets' paths, at most [`CLEAN_PATH_LIMIT`].
    pub paths: Vec<CleanPath>,
    /// How many smaller paths are not listed.
    pub more: usize,
    /// After clearing: what was freed.
    pub freed: u64,
    /// After clearing: why parts were not cleared.
    pub failed: Vec<String>,
    /// Chosen in the list.
    pub selected: bool,
    pub targets: Vec<CleanTarget>,
}

impl CleanItem {
    pub fn new(group: CleanGroup, title: &str, detail: &str, warning: &str) -> Self {
        Self {
            id: String::new(),
            group,
            title: title.into(),
            detail: detail.into(),
            warning: (!warning.is_empty()).then(|| warning.to_string()),
            kept: None,
            size: 0,
            count: 0,
            paths: Vec::new(),
            more: 0,
            freed: 0,
            failed: Vec::new(),
            selected: false,
            targets: Vec::new(),
        }
    }

    /// Whether Recommended chooses it: it has no warning.
    pub fn is_recommended(&self) -> bool {
        self.warning.is_none()
    }

    /// Every target's path and size, largest first (the expanded item).
    pub fn all_paths(&self) -> Vec<CleanPath> {
        let mut ts: Vec<CleanPath> = self.targets.iter().map(|t| CleanPath { path: t.path.clone(), size: t.size }).collect();
        ts.sort_by(|a, b| b.size.cmp(&a.size));
        ts
    }

    /// The targets that clearing it removes: none unless it is chosen, and not the unticked ones.
    pub fn chosen_targets(&self) -> impl Iterator<Item = &CleanTarget> {
        self.targets.iter().filter(move |t| self.selected && !t.skip)
    }

    /// How many targets clearing it removes, and their size.
    pub fn chosen(&self) -> (usize, u64) {
        self.chosen_targets().fold((0, 0), |(n, s), t| (n + 1, s + t.size))
    }

    /// It is chosen, but some of its paths are unticked.
    pub fn partly_chosen(&self) -> bool {
        self.selected && self.targets.iter().any(|t| t.skip)
    }

    /// Chooses it with every path, or none of it.
    pub fn set_selected(&mut self, on: bool) {
        self.selected = on;
        for t in &mut self.targets {
            t.skip = false;
        }
    }

    /// The item's checkbox: a partly chosen item becomes fully chosen, a fully chosen one is
    /// cleared, an unchosen one is chosen with every path.
    pub fn toggle(&mut self) {
        let on = !self.selected || self.partly_chosen();
        self.set_selected(on);
    }

    /// Ticks or unticks one path (an index into `targets`, which is also the index into
    /// `paths`). Ticking a path of an unchosen item chooses that path alone; unticking the
    /// last ticked path leaves the item unchosen.
    pub fn toggle_target(&mut self, index: usize) {
        if index >= self.targets.len() {
            return;
        }
        if !self.selected {
            self.selected = true;
            for (i, t) in self.targets.iter_mut().enumerate() {
                t.skip = i != index;
            }
            return;
        }
        self.targets[index].skip = !self.targets[index].skip;
        if self.targets.iter().all(|t| t.skip) {
            self.set_selected(false);
        }
    }

    /// Fills in the totals and the list of paths from the targets. The targets are put largest
    /// first, so `paths[i]` is `targets[i]`.
    pub(crate) fn finish(&mut self) {
        self.targets.sort_by_key(|t| std::cmp::Reverse(t.size));
        self.count = self.targets.len();
        self.size = self.targets.iter().map(|t| t.size).sum();
        let mut all = self.all_paths();
        self.more = all.len().saturating_sub(CLEAN_PATH_LIMIT);
        all.truncate(CLEAN_PATH_LIMIT);
        self.paths = all;
        if self.id.is_empty() {
            self.id = format!("{}:{}", self.group.key(), self.title);
        }
    }
}

/// A git worktree in an agent's folder, checked with git before it is offered.
#[derive(Debug, Clone)]
pub struct WorktreeCandidate {
    pub tool: String,
    pub target: CleanTarget,
}

/// What the tree holds that can be cleared, before git, Docker and the Recycle Bin are asked.
/// It holds no reference to the tree, so it can move to a worker thread.
#[derive(Debug, Clone, Default)]
pub struct CleanupPlan {
    pub entries: Vec<CleanItem>,
    pub worktrees: Vec<WorktreeCandidate>,
    /// Candidate installer files in Downloads whose on-disk age is checked on the worker thread.
    pub installers: Vec<CleanTarget>,
    /// The user's folder is part of the scan.
    pub home_in: bool,
    pub roots: Vec<String>,
    pub scan_key: String,
}

/// A cache at a fixed place in the user's folder. The paths cover every platform; only those
/// that exist are offered.
struct CleanRule {
    group: CleanGroup,
    name: &'static str,
    detail: &'static str,
    note: &'static str,
    paths: &'static [&'static str],
    kind: TargetKind,
    program: &'static str,
    args: &'static [&'static str],
}

const fn rule(group: CleanGroup, name: &'static str, detail: &'static str, paths: &'static [&'static str]) -> CleanRule {
    CleanRule { group, name, detail, note: "", paths, kind: TargetKind::RemovePath, program: "", args: &[] }
}

const fn noted(
    group: CleanGroup,
    name: &'static str,
    detail: &'static str,
    note: &'static str,
    paths: &'static [&'static str],
) -> CleanRule {
    CleanRule { group, name, detail, note, paths, kind: TargetKind::RemovePath, program: "", args: &[] }
}

use CleanGroup::{Browsers as GB, Build as GD, Devices as GV, Models as GM, Packages as GP, System as GS};

static CLEAN_RULES: &[CleanRule] = &[
    // Package managers.
    rule(GP, "npm cache", "Downloaded packages, fetched again when needed", &["AppData/Local/npm-cache", ".npm/_cacache"]),
    rule(GP, "pnpm store", "Packages shared by pnpm projects; projects relink them on the next install", &["AppData/Local/pnpm/store", "AppData/Local/pnpm-cache", ".local/share/pnpm/store", "Library/pnpm/store", ".cache/pnpm", "Library/Caches/pnpm"]),
    rule(GP, "Yarn cache", "Downloaded packages", &["AppData/Local/Yarn/Cache", ".cache/yarn", "Library/Caches/Yarn", ".yarn/berry/cache"]),
    rule(GP, "bun cache", "Downloaded packages", &[".bun/install/cache"]),
    CleanRule {
        group: GP,
        name: "Go module cache",
        detail: "Downloaded modules, fetched again on the next build",
        note: "",
        paths: &["go/pkg/mod"],
        kind: TargetKind::RunCommand,
        program: "go",
        args: &["clean", "-modcache"],
    },
    rule(GP, "Cargo registry", "Downloaded crates and their unpacked sources", &[".cargo/registry/cache", ".cargo/registry/src", ".cargo/git/checkouts"]),
    rule(GP, "uv cache", "Python packages and builds", &["AppData/Local/uv/cache", ".cache/uv", "Library/Caches/uv"]),
    rule(GP, "pip cache", "Python packages", &["AppData/Local/pip/Cache", ".cache/pip", "Library/Caches/pip"]),
    rule(GP, "Gradle caches", "Dependencies and Gradle versions", &[".gradle/caches", ".gradle/wrapper/dists"]),
    rule(GP, "Maven repository", "Java dependencies", &[".m2/repository"]),
    rule(GP, "NuGet packages", ".NET dependencies", &[".nuget/packages", "AppData/Local/NuGet/v3-cache", "AppData/Local/NuGet/Cache"]),
    rule(GP, "Deno cache", "Downloaded modules", &["AppData/Local/deno", ".cache/deno", "Library/Caches/deno"]),
    rule(GP, "Composer cache", "PHP packages", &["AppData/Local/Composer", ".cache/composer", ".composer/cache", "Library/Caches/composer"]),
    rule(GP, "Dart and Flutter packages", "pub packages", &["AppData/Local/Pub/Cache", ".pub-cache"]),
    rule(GP, "Homebrew cache", "Downloaded bottles and sources", &["Library/Caches/Homebrew", ".cache/Homebrew"]),
    rule(GP, "CocoaPods cache", "Downloaded pods", &["Library/Caches/CocoaPods"]),
    rule(GP, "Electron downloads", "Electron releases used by builds", &["AppData/Local/electron/Cache", ".cache/electron", "Library/Caches/electron"]),
    // Build caches.
    rule(GD, "Go build cache", "Compiled packages, made again on the next build", &["AppData/Local/go-build", ".cache/go-build", "Library/Caches/go-build"]),
    rule(GD, "Bazel cache", "Build outputs and downloads", &[".cache/bazel", "_bazel_cache"]),
    rule(GD, "ccache and sccache", "Compiler caches", &["AppData/Local/ccache", ".cache/ccache", ".ccache", "Library/Caches/ccache", "AppData/Local/Mozilla/sccache", ".cache/sccache", "Library/Caches/Mozilla.sccache"]),
    noted(GD, "JetBrains caches", "IDE indexes and caches, rebuilt when a project opens", "Close JetBrains IDEs first.", &["AppData/Local/JetBrains/*/caches", "AppData/Local/JetBrains/*/index", ".cache/JetBrains", "Library/Caches/JetBrains"]),
    noted(GD, "VS Code caches", "Editor caches and downloaded extension packages", "Close VS Code first; files it has open are skipped.", &[
        "AppData/Roaming/Code/Cache", "AppData/Roaming/Code/CachedData", "AppData/Roaming/Code/CachedExtensionVSIXs", "AppData/Roaming/Code/Code Cache", "AppData/Roaming/Code/GPUCache",
        ".config/Code/Cache", ".config/Code/CachedData", ".config/Code/CachedExtensionVSIXs", ".config/Code/Code Cache",
        "Library/Application Support/Code/Cache", "Library/Application Support/Code/CachedData", "Library/Application Support/Code/CachedExtensionVSIXs", "Library/Application Support/Code/Code Cache",
    ]),
    rule(GD, "TypeScript cache", "Type definitions downloaded by editors", &["AppData/Local/Microsoft/TypeScript", ".cache/typescript", "Library/Caches/typescript"]),
    // Xcode and Android.
    rule(GV, "Xcode derived data", "Build products and indexes, made again on the next build", &["Library/Developer/Xcode/DerivedData"]),
    noted(GV, "Xcode archives", "Archived app builds", "Archives hold the symbols needed to read crash reports from released builds.", &["Library/Developer/Xcode/Archives"]),
    rule(GV, "iOS device support", "Symbols copied from connected devices, copied again when a device connects", &["Library/Developer/Xcode/iOS DeviceSupport", "Library/Developer/Xcode/watchOS DeviceSupport"]),
    rule(GV, "Simulator caches", "Caches of the iOS simulators", &["Library/Developer/CoreSimulator/Caches"]),
    // Browsers.
    rule(GB, "Test browsers", "Browsers downloaded by Playwright, Cypress and Puppeteer, downloaded again by the next test run", &["AppData/Local/ms-playwright", ".cache/ms-playwright", "Library/Caches/ms-playwright", "AppData/Local/Cypress/Cache", ".cache/Cypress", "Library/Caches/Cypress", ".cache/puppeteer"]),
    noted(GB, "Chrome cache", "Web pages and images kept by Chrome", "Close Chrome first; files it has open are skipped.", &["AppData/Local/Google/Chrome/User Data/*/Cache", "AppData/Local/Google/Chrome/User Data/*/Code Cache", ".cache/google-chrome", "Library/Caches/Google/Chrome"]),
    noted(GB, "Edge cache", "Web pages and images kept by Edge", "Close Edge first; files it has open are skipped.", &["AppData/Local/Microsoft/Edge/User Data/*/Cache", "AppData/Local/Microsoft/Edge/User Data/*/Code Cache", ".cache/microsoft-edge", "Library/Caches/Microsoft Edge"]),
    noted(GB, "Brave cache", "Web pages and images kept by Brave", "Close Brave first; files it has open are skipped.", &["AppData/Local/BraveSoftware/Brave-Browser/User Data/*/Cache", "AppData/Local/BraveSoftware/Brave-Browser/User Data/*/Code Cache", ".cache/BraveSoftware", "Library/Caches/BraveSoftware"]),
    rule(GB, "Chromium cache", "Web pages and images kept by Chromium", &[".cache/chromium", "Library/Caches/Chromium"]),
    noted(GB, "Firefox cache", "Web pages and images kept by Firefox", "Close Firefox first; files it has open are skipped.", &["AppData/Local/Mozilla/Firefox/Profiles/*/cache2", ".cache/mozilla/firefox", "Library/Caches/Firefox"]),
    // Models.
    noted(GM, "Hugging Face models", "Models and datasets", "Models are downloaded again the next time something uses them, which can take a long time.", &[".cache/huggingface"]),
    noted(GM, "Ollama models", "Models pulled with Ollama", "Removed models have to be pulled again before Ollama can run them.", &[".ollama/models"]),
    noted(GM, "LM Studio models", "Models downloaded in LM Studio", "Removed models have to be downloaded again in LM Studio.", &[".lmstudio/models", ".cache/lm-studio/models"]),
    rule(GM, "PyTorch models", "Model weights downloaded by torch.hub", &[".cache/torch"]),
    // System.
    CleanRule {
        group: GS,
        name: "Temporary files",
        detail: "Files programs left in the temporary folder",
        note: "Files that are in use are skipped.",
        paths: &["AppData/Local/Temp"],
        kind: TargetKind::RemoveContents,
        program: "",
        args: &[],
    },
    CleanRule {
        group: GS,
        name: "Crash dumps",
        detail: "Memory dumps written when programs crashed",
        note: "",
        paths: &["AppData/Local/CrashDumps"],
        kind: TargetKind::RemoveContents,
        program: "",
        args: &[],
    },
];

/// Project folders found anywhere in the scan, outside programs' own folders.
struct ProjectRule {
    name: &'static str,
    detail: &'static str,
    matches: fn(&Finder, usize) -> bool,
}

static PROJECT_RULES: &[ProjectRule] = &[
    ProjectRule {
        name: "node_modules folders",
        detail: "JavaScript dependencies, installed again by npm, pnpm, yarn or bun install",
        matches: |f, n| same_name(f.t.name(n), "node_modules"),
    },
    ProjectRule {
        name: "Rust build output",
        detail: "target folders of Cargo projects, made again by cargo build",
        matches: |f, n| {
            same_name(f.t.name(n), "target")
                && f.t.parent(n).is_some_and(|p| f.child(Some(p), "Cargo.toml").is_some())
        },
    },
    ProjectRule {
        name: "Web build caches",
        detail: ".next, .nuxt, .svelte-kit, .turbo, .parcel-cache and .angular folders",
        matches: |f, n| {
            [".next", ".nuxt", ".svelte-kit", ".turbo", ".parcel-cache", ".angular"]
                .iter()
                .any(|s| same_name(f.t.name(n), s))
        },
    },
    ProjectRule {
        name: "Python virtual environments",
        detail: ".venv and venv folders, made again from the project's requirements",
        matches: |f, n| {
            let name = f.t.name(n);
            if !same_name(name, ".venv") && !same_name(name, "venv") {
                return false;
            }
            f.child(Some(n), "pyvenv.cfg").is_some_and(|c| !f.t.is_dir(c))
        },
    },
];

/// Folders in the user's folder that belong to programs, where the project search does not
/// look.
const HOME_SKIPS: &[&str] = &["AppData", "Library", "Application Data", "go", "snap"];

/// Folders at the top of a drive or of / that belong to the system or to programs.
pub fn system_skips() -> &'static [&'static str] {
    if cfg!(windows) {
        &["Windows", "Program Files", "Program Files (x86)", "ProgramData", "$Recycle.Bin", "System Volume Information", "Recovery", "$WinREAgent", "PerfLogs"]
    } else if cfg!(target_os = "macos") {
        &["System", "Library", "Applications", "private", "usr", "bin", "sbin", "opt", "cores", "Volumes"]
    } else if cfg!(target_os = "linux") {
        &["bin", "boot", "dev", "etc", "lib", "lib32", "lib64", "libx32", "opt", "proc", "run", "sbin", "snap", "srv", "sys", "usr", "var", "nix"]
    } else {
        &[]
    }
}

/// Where coding agents keep their git worktrees, under the user's folder.
const AGENT_WORKTREE_BASES: &[(&str, &str)] = &[
    ("T3 Code", ".t3/worktrees"),
    ("Codex", ".codex/worktrees"),
    ("Cursor", ".cursor/worktrees"),
    ("Conductor", "conductor/workspaces"),
    ("Claude Code", ".claude/worktrees"),
    ("Capy", ".capy/worktrees"),
    ("Verdent", ".verdent/worktrees"),
];

const INSTALLER_EXTS: &[&str] = &[".exe", ".msi", ".msix", ".dmg", ".pkg", ".deb", ".rpm", ".appimage"];

/// Matches a finished scan of this computer against the rules. It is quick and asks no other
/// program, so it can run on the UI thread; [`crate::backend::cleanup::finish_cleanup`]
/// completes it.
pub fn plan_cleanup(tree: &ScanTree, env: &CleanupEnv) -> Result<CleanupPlan, String> {
    if !tree.is_local {
        return Err(REMOTE_REFUSED.into());
    }
    if tree.root >= tree.len() {
        return Err("Scan this computer first.".into());
    }
    let mut f = Finder::new(tree, env);
    f.fixed_rules();
    f.projects();
    let installers = f.installer_candidates();
    f.android_emulators();
    let worktrees = f.worktree_candidates();
    if let Some(trash) = f.trash_target() {
        f.entries.push(trash);
    }
    Ok(CleanupPlan {
        entries: std::mem::take(&mut f.entries),
        worktrees,
        installers,
        home_in: f.home.is_some(),
        roots: scan_roots(tree),
        scan_key: scan_key(tree),
    })
}

struct Finder<'a> {
    t: &'a ScanTree,
    env: &'a CleanupEnv,
    home: Option<usize>,
    /// Scanned folder nodes and their paths.
    roots: Vec<(usize, String)>,
    /// Targets found so far.
    claimed: Vec<bool>,
    /// Folders that contain a target.
    holders: Vec<bool>,
    /// Folders the project search leaves alone.
    skip: Vec<bool>,
    /// Where Claude Code keeps worktrees in projects.
    bases: Vec<usize>,
    entries: Vec<CleanItem>,
}

impl<'a> Finder<'a> {
    fn new(t: &'a ScanTree, env: &'a CleanupEnv) -> Self {
        let n = t.len();
        let mut f = Finder {
            t,
            env,
            home: None,
            roots: Vec::new(),
            claimed: vec![false; n],
            holders: vec![false; n],
            skip: vec![false; n],
            bases: Vec::new(),
            entries: Vec::new(),
        };
        let root_path = t.path_of(t.root);
        if is_abs(&root_path) {
            f.roots.push((t.root, clean_path(&root_path)));
        } else {
            for c in t.children(t.root) {
                if t.is_dir(c) && !t.deleted(c) {
                    let cp = t.path_of(c);
                    if is_abs(&cp) {
                        f.roots.push((c, clean_path(&cp)));
                    }
                }
            }
        }
        let home = env.home.as_deref().filter(|h| is_abs(h)).map(clean_path);
        if let Some(home) = home {
            for (n, p) in f.roots.clone() {
                if same_path(&p, &home) {
                    f.home = Some(n);
                } else if is_inside(&home, &p) {
                    let skip = p.split(crate::backend::cleanup::SEP).filter(|s| !s.is_empty()).count();
                    let mut cur = Some(n);
                    for seg in home.split(crate::backend::cleanup::SEP).filter(|s| !s.is_empty()).skip(skip) {
                        cur = f.child(cur, seg);
                        if cur.is_none() {
                            break;
                        }
                    }
                    if let Some(c) = cur
                        && t.is_dir(c)
                    {
                        f.home = Some(c);
                    }
                }
            }
        }
        f
    }

    fn kids(&self, n: usize) -> impl Iterator<Item = usize> + '_ {
        self.t.children(n).filter(|&c| !self.t.deleted(c))
    }

    fn child(&self, n: Option<usize>, name: &str) -> Option<usize> {
        let n = n?;
        self.kids(n).find(|&c| same_name(self.t.name(c), name))
    }

    fn is_root(&self, n: usize) -> bool {
        self.roots.iter().any(|(r, _)| *r == n)
    }

    fn path(&self, n: usize) -> String {
        if let Some((_, p)) = self.roots.iter().find(|(r, _)| *r == n) {
            return p.clone();
        }
        clean_path(&self.t.path_of(n))
    }

    /// Finds the folders matching a slash-separated pattern under the user's folder. A
    /// segment of * matches any folder.
    fn resolve(&self, pattern: &str) -> Vec<usize> {
        let Some(home) = self.home else {
            return Vec::new();
        };
        let mut nodes = vec![home];
        for seg in pattern.split('/') {
            let mut next = Vec::new();
            for &n in &nodes {
                if seg == "*" {
                    next.extend(self.kids(n).filter(|&c| self.t.is_dir(c)));
                } else if let Some(c) = self.child(Some(n), seg) {
                    next.push(c);
                }
            }
            nodes = next;
        }
        nodes
    }

    /// Whether n is, contains or is inside a target found earlier.
    fn overlaps(&self, n: usize) -> bool {
        let mut p = Some(n);
        while let Some(i) = p {
            if self.claimed[i] {
                return true;
            }
            p = self.t.parent(i);
        }
        self.holders[n]
    }

    fn mark(&mut self, n: usize) {
        self.claimed[n] = true;
        let mut p = self.t.parent(n);
        while let Some(i) = p {
            if self.holders[i] {
                break;
            }
            self.holders[i] = true;
            p = self.t.parent(i);
        }
    }

    fn target(&self, n: usize, kind: TargetKind) -> CleanTarget {
        let dir = self.path(n);
        let is_dir = self.t.is_dir(n);
        let mut t = CleanTarget::new(kind, dir.clone(), self.t.size(n));
        t.node_id = Some(n);
        t.files = if is_dir { self.t.files(n) } else { 1 };
        if matches!(kind, TargetKind::RemoveContents | TargetKind::EmptyBin) {
            let sep = crate::backend::cleanup::SEP;
            let has_sep = dir.ends_with(sep);
            t.children = self
                .kids(n)
                .map(|c| {
                    let name = self.t.name(c);
                    let child_path = if has_sep {
                        format!("{dir}{name}")
                    } else {
                        format!("{dir}{sep}{name}")
                    };
                    (c, child_path)
                })
                .collect();
        }
        t
    }

    /// Records the folder n as a target, unless it overlaps one found earlier or is a scanned
    /// folder itself.
    fn claim(&mut self, n: usize, kind: TargetKind) -> Option<CleanTarget> {
        if !self.t.is_dir(n)
            || self.t.size(n) == 0
            || self.t.parent(n).is_none()
            || self.is_root(n)
            || self.overlaps(n)
        {
            return None;
        }
        self.mark(n);
        Some(self.target(n, kind))
    }

    fn add(&mut self, mut e: CleanItem) {
        if e.targets.is_empty() {
            return;
        }
        e.finish();
        if e.size > 0 {
            self.entries.push(e);
        }
    }

    fn fixed_rules(&mut self) {
        for r in CLEAN_RULES {
            let mut e = CleanItem::new(r.group, r.name, r.detail, r.note);
            for pattern in r.paths {
                for n in self.resolve(pattern) {
                    if let Some(mut t) = self.claim(n, r.kind) {
                        t.program = r.program.into();
                        t.args = r.args.iter().map(|s| s.to_string()).collect();
                        e.targets.push(t);
                    }
                }
            }
            self.add(e);
        }
    }

    fn projects(&mut self) {
        let t = self.t;
        let has = |list: &[&str], name: &str| list.iter().any(|s| same_name(s, name));
        if let Some(home) = self.home {
            for c in t.children(home).filter(|&c| !t.deleted(c)) {
                let name = t.name(c);
                if t.is_dir(c) && (name.starts_with('.') || has(HOME_SKIPS, name)) {
                    self.skip[c] = true;
                }
            }
            // Other people's folders beside the user's own are theirs.
            if let Some(p) = t.parent(home) {
                for c in t.children(p).filter(|&c| !t.deleted(c)) {
                    if c != home && t.is_dir(c) {
                        self.skip[c] = true;
                    }
                }
            }
        }
        // Agents' worktrees are offered whole, so the search leaves them out.
        for (_, dir) in AGENT_WORKTREE_BASES {
            for n in self.resolve(dir) {
                self.skip[n] = true;
            }
        }
        let mut found: Vec<Vec<CleanTarget>> = vec![Vec::new(); PROJECT_RULES.len()];
        let skips = system_skips();
        let mut stack: Vec<(usize, bool)> = Vec::new();
        for (n, p) in self.roots.clone() {
            stack.push((n, (self.env.system_top)(&p)));
        }
        let mut kids_buf: Vec<usize> = Vec::new();
        while let Some((n, top)) = stack.pop() {
            kids_buf.clear();
            kids_buf.extend(t.children(n));
            for &c in kids_buf.iter().rev() {
                let name = t.name(c);
                if t.deleted(c) || !t.is_dir(c) || self.skip[c] || self.claimed[c] || same_name(name, ".git") {
                    continue;
                }
                if top && has(skips, name) {
                    continue;
                }
                // Claude Code keeps worktrees in .claude/worktrees of each project.
                if same_name(name, "worktrees") && same_name(t.name(n), ".claude") {
                    self.bases.push(c);
                    continue;
                }
                match PROJECT_RULES.iter().position(|r| (r.matches)(self, c)) {
                    Some(i) => {
                        if let Some(target) = self.claim(c, TargetKind::RemovePath) {
                            found[i].push(target);
                        }
                    }
                    None => stack.push((c, false)),
                }
            }
        }
        for (r, targets) in PROJECT_RULES.iter().zip(found) {
            let detail = format!("{}. {}", count_text(targets.len(), "folder"), r.detail);
            let mut e = CleanItem::new(CleanGroup::Projects, r.name, &detail, "");
            e.targets = targets;
            self.add(e);
        }
    }

    /// Git worktrees up to three levels below the agents' folders.
    fn worktree_candidates(&mut self) -> Vec<WorktreeCandidate> {
        let mut out = Vec::new();
        let mut bases: Vec<(&'static str, usize)> = Vec::new();
        for (tool, dir) in AGENT_WORKTREE_BASES {
            for n in self.resolve(dir) {
                bases.push((tool, n));
            }
        }
        for n in self.bases.clone() {
            bases.push(("Claude Code", n));
        }
        for (tool, base) in bases {
            self.look_worktrees(tool, base, 1, &mut out);
        }
        out
    }

    fn look_worktrees(&mut self, tool: &str, n: usize, depth: usize, out: &mut Vec<WorktreeCandidate>) {
        let t = self.t;
        for c in t.children(n) {
            if t.deleted(c) || !t.is_dir(c) || self.overlaps(c) {
                continue;
            }
            if self.child(Some(c), ".git").is_some_and(|g| !t.is_dir(g)) {
                self.mark(c);
                out.push(WorktreeCandidate { tool: tool.into(), target: self.target(c, TargetKind::RemoveWorktree) });
            } else if depth < 3 {
                self.look_worktrees(tool, c, depth + 1, out);
            }
        }
    }

    fn installer_candidates(&self) -> Vec<CleanTarget> {
        let Some(downloads) = self.child(self.home, "Downloads") else {
            return Vec::new();
        };
        let dir = self.path(downloads);
        let sep = crate::backend::cleanup::SEP;
        let has_sep = dir.ends_with(sep);
        let mut out = Vec::new();
        for c in self.t.children(downloads) {
            if self.t.deleted(c) || self.t.is_dir(c) {
                continue;
            }
            let name = self.t.name(c);
            let nb = name.as_bytes();
            let is_installer = INSTALLER_EXTS.iter().any(|ext| {
                let eb = ext.as_bytes();
                nb.len() > eb.len() && nb[nb.len() - eb.len()..].eq_ignore_ascii_case(eb)
            });
            if !is_installer {
                continue;
            }
            let path = if has_sep {
                format!("{dir}{name}")
            } else {
                format!("{dir}{sep}{name}")
            };
            let mut t = CleanTarget::new(TargetKind::RemovePath, path, self.t.size(c));
            t.node_id = Some(c);
            t.files = 1;
            out.push(t);
        }
        out
    }

    fn android_emulators(&mut self) {
        let Some(avd) = self.child(self.child(self.home, ".android"), "avd") else {
            return;
        };
        let mut e = CleanItem::new(
            CleanGroup::Devices,
            "Android emulators",
            "Emulator images that are not running",
            "The emulators are deleted with their data; Android Studio can make new ones.",
        );
        let mut running = 0;
        let t = self.t;
        for c in t.children(avd).filter(|&c| !t.deleted(c)) {
            if !t.is_dir(c) || !t.name(c).to_lowercase().ends_with(".avd") {
                continue;
            }
            if t.children(c)
                .filter(|&k| !t.deleted(k))
                .any(|k| t.name(k).to_lowercase().ends_with(".lock"))
            {
                running += 1;
                continue;
            }
            if let Some(target) = self.claim(c, TargetKind::RemoveAvd) {
                e.targets.push(target);
            }
        }
        if running > 0 {
            e.kept = Some(format!("{} kept.", count_text(running, "running emulator")));
        }
        self.add(e);
    }

    /// The Trash in the user's folder on macOS and Linux. The Recycle Bin of Windows is
    /// outside it and is asked for when Clean up finishes looking.
    fn trash_node(&self) -> Option<usize> {
        if cfg!(target_os = "macos") {
            self.child(self.home, ".Trash")
        } else if cfg!(target_os = "linux") {
            self.child(self.child(self.child(self.home, ".local"), "share"), "Trash")
        } else {
            None
        }
    }

    fn trash_target(&mut self) -> Option<CleanItem> {
        let n = self.trash_node()?;
        if self.t.size(n) == 0 || self.overlaps(n) {
            return None;
        }
        self.mark(n);
        let mut e = CleanItem::new(CleanGroup::System, "Trash", "Files you moved to the Trash", "");
        e.targets.push(self.target(n, TargetKind::EmptyBin));
        e.finish();
        Some(e)
    }
}

fn modified_within(meta: &fs::Metadata, d: Duration) -> bool {
    match meta.modified() {
        Ok(t) => SystemTime::now().duration_since(t).map(|age| age < d).unwrap_or(true),
        Err(_) => false,
    }
}

/// Checks installer candidates on disk (worker thread) and returns the Old installers item
/// for files older than [`INSTALLER_AGE`].
pub(crate) fn installer_item(candidates: &[CleanTarget], cancel: &AtomicBool) -> Option<CleanItem> {
    if candidates.is_empty() {
        return None;
    }
    let mut e = CleanItem::new(
        CleanGroup::System,
        "Old installers",
        "Installers in Downloads not changed for 30 days",
        "",
    );
    for t in candidates {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let Ok(meta) = fs::symlink_metadata(&t.path) else {
            continue;
        };
        if !meta.is_file() || meta.file_type().is_symlink() || modified_within(&meta, INSTALLER_AGE) {
            continue;
        }
        e.targets.push(t.clone());
    }
    if e.targets.is_empty() {
        return None;
    }
    e.finish();
    (e.size > 0).then_some(e)
}

// ---------------------------------------------------------------------------------------------
// Agent worktrees
// ---------------------------------------------------------------------------------------------

/// Whether the folder or anything at its top changed within d.
fn touched_within(dir: &str, d: Duration) -> bool {
    if fs::metadata(dir).is_ok_and(|m| modified_within(&m, d)) {
        return true;
    }
    fs::read_dir(dir)
        .map(|rd| rd.flatten().any(|e| e.metadata().is_ok_and(|m| modified_within(&m, d))))
        .unwrap_or(false)
}

/// Reads the .git file of a linked worktree and returns the folder it names.
pub fn worktree_git_dir(dir: &str) -> Result<String, String> {
    let b = fs::read_to_string(Path::new(dir).join(".git")).map_err(|e| crate::backend::cleanup::os_error_text(&e))?;
    let line = b.lines().next().unwrap_or("").trim();
    let Some(p) = line.strip_prefix("gitdir:") else {
        return Err("no gitdir".into());
    };
    let p = p.trim();
    if is_abs(p) { Ok(clean_path(p)) } else { Ok(join_path(dir, p)) }
}

fn git_output(runner: &dyn CommandRunner, dir: &str, args: &[&str], cancel: &AtomicBool) -> Result<String, ()> {
    let git = runner.look_path("git").ok_or(())?;
    let mut all = vec!["-C".to_string(), dir.to_string()];
    all.extend(args.iter().map(|s| s.to_string()));
    match runner.run(&git, &all, Duration::from_secs(20), cancel) {
        Ok(o) if o.success => Ok(o.stdout),
        _ => Err(()),
    }
}

/// Why a worktree should be kept, or "" when it can go: "used recently", "with changes",
/// "with commits on no branch", "unreadable by git", "not a linked worktree", or "orphaned"
/// when its repository no longer lists it.
pub(crate) fn worktree_busy_default(runner: &dyn CommandRunner, dir: &str, cancel: &AtomicBool) -> String {
    let Ok(git_dir) = worktree_git_dir(dir) else {
        return "not a linked worktree".into();
    };
    if matches!(fs::metadata(&git_dir), Err(e) if e.kind() == std::io::ErrorKind::NotFound) {
        // The repository no longer knows this worktree: it was pruned, or the repository
        // moved or was deleted.
        if touched_within(dir, WORKTREE_QUIET) {
            return "used recently".into();
        }
        return WORKTREE_ORPHANED.into();
    }
    for name in ["index", "HEAD", "logs/HEAD"] {
        let p = Path::new(&git_dir).join(name);
        if fs::metadata(p).is_ok_and(|m| modified_within(&m, WORKTREE_QUIET)) {
            return "used recently".into();
        }
    }
    let Ok(out) = git_output(runner, dir, &["status", "--porcelain", "--untracked-files=normal"], cancel) else {
        return "unreadable by git".into();
    };
    if !out.trim().is_empty() {
        return "with changes".into();
    }
    // A detached HEAD whose commit is on no branch would be lost.
    if git_output(runner, dir, &["symbolic-ref", "-q", "HEAD"], cancel).is_err() {
        let refs = git_output(
            runner,
            dir,
            &["for-each-ref", "--count=1", "--contains", "HEAD", "refs/heads", "refs/remotes", "refs/tags"],
            cancel,
        );
        if refs.map(|r| r.trim().is_empty()).unwrap_or(true) {
            return "with commits on no branch".into();
        }
    }
    String::new()
}

/// Asks git about each worktree and groups the ones that can go by tool.
pub(crate) fn worktree_entries(env: &CleanupEnv, candidates: &[WorktreeCandidate], cancel: &AtomicBool) -> Vec<CleanItem> {
    let busy: Vec<Mutex<String>> = candidates.iter().map(|_| Mutex::new(String::new())).collect();
    let next = AtomicUsize::new(0);
    std::thread::scope(|s| {
        for _ in 0..candidates.len().min(8) {
            s.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(c) = candidates.get(i) else {
                        break;
                    };
                    let why = if cancel.load(Ordering::Relaxed) {
                        "not checked".to_string()
                    } else {
                        env.worktree_busy(&c.target.path, cancel)
                    };
                    *busy[i].lock().unwrap() = why;
                }
            });
        }
    });
    struct Group {
        tool: String,
        targets: Vec<CleanTarget>,
        kept: Vec<(String, usize)>,
    }
    let mut groups: Vec<Group> = Vec::new();
    let mut orphans = CleanItem::new(
        CleanGroup::Worktrees,
        "Orphaned worktrees",
        "Worktree folders whose repository no longer lists them, unchanged for 3 days",
        "Git can no longer tell whether these folders hold uncommitted work. Look through them first if you are not sure.",
    );
    for (c, why) in candidates.iter().zip(busy) {
        let why = why.into_inner().unwrap_or_default();
        if why == WORKTREE_ORPHANED {
            let mut t = c.target.clone();
            t.kind = TargetKind::RemovePath;
            orphans.targets.push(t);
            continue;
        }
        let gi = match groups.iter().position(|g| g.tool == c.tool) {
            Some(i) => i,
            None => {
                groups.push(Group { tool: c.tool.clone(), targets: Vec::new(), kept: Vec::new() });
                groups.len() - 1
            }
        };
        let g = &mut groups[gi];
        if why.is_empty() {
            g.targets.push(c.target.clone());
        } else if let Some(k) = g.kept.iter_mut().find(|(w, _)| *w == why) {
            k.1 += 1;
        } else {
            g.kept.push((why, 1));
        }
    }
    let mut out = Vec::new();
    for g in groups {
        let detail = format!(
            "{} without changes and unused for 3 days. Their branches stay in the repository.",
            count_text(g.targets.len(), "worktree")
        );
        let mut e = CleanItem::new(CleanGroup::Worktrees, &format!("{} worktrees", g.tool), &detail, "");
        let total: usize = g.kept.iter().map(|(_, n)| n).sum();
        if total > 0 {
            let mut kept: Vec<String> = g.kept.iter().map(|(why, n)| format!("{n} {why}")).collect();
            kept.sort();
            e.kept = Some(format!("{} kept: {}.", count_text(total, "worktree"), kept.join(", ")));
        }
        e.targets = g.targets;
        out.push(e);
    }
    out.push(orphans);
    out
}

// ---------------------------------------------------------------------------------------------
// Docker and the Recycle Bin
// ---------------------------------------------------------------------------------------------

/// The id of the stopped containers item. It is cleared before the other Docker items, so the
/// images those containers held become unused first.
pub const DOCKER_CONTAINERS_ID: &str = "system:Stopped Docker containers";

/// What Docker can clear, and lines for the top of the list.
#[derive(Debug, Default, Clone)]
pub struct DockerFindings {
    pub items: Vec<CleanItem>,
    pub notes: Vec<String>,
    /// Docker is installed but did not answer: [`start_docker`] can start it.
    pub down: bool,
}

/// What the list says while Docker does not answer.
pub const DOCKER_DOWN_NOTE: &str = "Docker did not answer, so its containers, images and build cache are not listed.";

fn strings(args: &[&str]) -> Vec<String> {
    args.iter().map(|s| s.to_string()).collect()
}

/// Asks Docker about its stopped containers, unused images and build cache.
pub(crate) fn docker_items(env: &CleanupEnv, cancel: &AtomicBool) -> DockerFindings {
    let mut found = DockerFindings::default();
    let Some(docker) = find_docker(env) else {
        return found;
    };
    let Some(out) = docker_df(env, &docker, cancel) else {
        if !cancel.load(Ordering::Relaxed) {
            found.notes.push(DOCKER_DOWN_NOTE.into());
            found.down = true;
        }
        return found;
    };
    found.items.extend(docker_containers(env, &docker, cancel));
    found.items.extend(docker_df_items(&docker, &out));
    if let Some(note) = docker_disk_note(docker_used(&out)) {
        found.notes.push(note);
    }
    found
}

fn find_docker(env: &CleanupEnv) -> Option<String> {
    env.runner.look_path("docker").or_else(|| {
        ["/usr/local/bin/docker", "/opt/homebrew/bin/docker", "/Applications/Docker.app/Contents/Resources/bin/docker"]
            .iter()
            .find(|p| !cfg!(windows) && Path::new(p).exists())
            .map(|p| p.to_string())
    })
}

/// `docker system df`, or None when Docker does not answer.
fn docker_df(env: &CleanupEnv, docker: &str, cancel: &AtomicBool) -> Option<String> {
    let args = strings(&["system", "df", "--format", "{{.Type}}\t{{.Reclaimable}}\t{{.Size}}"]);
    match env.runner.run(docker, &args, Duration::from_secs(15), cancel) {
        Ok(o) if o.success => Some(o.stdout),
        _ => None,
    }
}

/// How long [`start_docker`] waits for Docker to answer.
const DOCKER_START_WAIT: Duration = Duration::from_secs(4 * 60);

/// Starts Docker Desktop, waits until Docker answers, and asks it what can be cleared.
/// `docker desktop start` does it on Docker Desktop 4.37 and later; older versions are
/// opened as an app. A Docker Engine without Docker Desktop is a system service the app
/// does not start.
pub fn start_docker(env: &CleanupEnv, cancel: &AtomicBool) -> Result<DockerFindings, String> {
    let docker = find_docker(env).ok_or("Docker is not installed.")?;
    let args = strings(&["desktop", "start", "--timeout", &DOCKER_START_WAIT.as_secs().to_string()]);
    let started = env.runner.run(&docker, &args, DOCKER_START_WAIT + Duration::from_secs(30), cancel);
    if cancel.load(Ordering::Relaxed) {
        return Err("Stopped.".into());
    }
    let why = match &started {
        Ok(o) if o.success => String::new(),
        Ok(o) => o.first_line(),
        Err(e) => e.clone(),
    };
    if !why.is_empty() && !(env.open_docker_app)() {
        return Err(format!("Docker could not be started: {why}"));
    }
    let until = std::time::Instant::now() + DOCKER_START_WAIT;
    loop {
        if docker_df(env, &docker, cancel).is_some() {
            return Ok(docker_items(env, cancel));
        }
        if cancel.load(Ordering::Relaxed) {
            return Err("Stopped.".into());
        }
        if std::time::Instant::now() >= until {
            return Err("Docker did not answer within 4 minutes of starting it.".into());
        }
        std::thread::sleep(env.docker_poll);
    }
}

/// Opens Docker Desktop as an app, for versions without `docker desktop start`. Returns
/// whether it was found.
pub(crate) fn open_docker_app() -> bool {
    #[cfg(windows)]
    {
        let base = std::env::var("ProgramFiles").unwrap_or_else(|_| "C:\\Program Files".into());
        let exe = join_path(&base, "Docker\\Docker\\Docker Desktop.exe");
        Path::new(&exe).exists() && std::process::Command::new(exe).spawn().is_ok()
    }
    #[cfg(target_os = "macos")]
    {
        Path::new("/Applications/Docker.app").exists()
            && std::process::Command::new("open").args(["-a", "Docker"]).status().is_ok_and(|s| s.success())
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        std::process::Command::new("systemctl").args(["--user", "start", "docker-desktop"]).status().is_ok_and(|s| s.success())
    }
}

/// One target per container that has stopped or never started. `docker rm` refuses a
/// container that was started since, and leaves its volumes alone.
fn docker_containers(env: &CleanupEnv, docker: &str, cancel: &AtomicBool) -> Option<CleanItem> {
    let args = strings(&[
        "ps",
        "-a",
        "--size",
        "--filter",
        "status=exited",
        "--filter",
        "status=created",
        "--filter",
        "status=dead",
        "--format",
        "{{.ID}}\t{{.Names}}\t{{.Image}}\t{{.Size}}",
    ]);
    let out = match env.runner.run(docker, &args, Duration::from_secs(60), cancel) {
        Ok(o) if o.success => o.stdout,
        _ => return None,
    };
    let mut e = CleanItem::new(
        CleanGroup::System,
        "Stopped Docker containers",
        "Containers that have stopped or were never started",
        "Anything a container saved outside its volumes is lost. Volumes are not touched.",
    );
    e.id = DOCKER_CONTAINERS_ID.into();
    for line in out.lines() {
        let f: Vec<&str> = line.trim().split('\t').collect();
        let [id, name, image, size] = f[..] else {
            continue;
        };
        if id.is_empty() || !id.chars().all(|c| c.is_ascii_hexdigit()) {
            continue;
        }
        let mut t = CleanTarget::new(TargetKind::RunDocker, format!("{name} ({image})"), docker_bytes(size).unwrap_or(0));
        t.program = docker.to_string();
        t.args = strings(&["rm", id]);
        e.targets.push(t);
    }
    (!e.targets.is_empty()).then_some(e)
}

/// The build cache and unused images, from `docker system df`.
fn docker_df_items(docker: &str, out: &str) -> Vec<CleanItem> {
    let mut items = Vec::new();
    for line in out.lines() {
        let mut f = line.trim().split('\t');
        let (Some(kind), Some(value)) = (f.next(), f.next()) else {
            continue;
        };
        let Some(size) = docker_bytes(value).filter(|&s| s > 0) else {
            continue;
        };
        let (name, detail, note, command): (&str, &str, &str, &[&str]) = match kind {
            "Build Cache" => ("Docker build cache", "Layers kept to speed up docker build", "", &["builder", "prune", "-af"]),
            "Images" => ("Unused Docker images", "Images no container uses", "Volumes and containers are not touched.", &["image", "prune", "-af"]),
            _ => continue,
        };
        let mut e = CleanItem::new(CleanGroup::System, name, detail, note);
        let mut t = CleanTarget::new(TargetKind::RunDocker, format!("docker {}", command.join(" ")), size);
        t.program = docker.to_string();
        t.args = strings(command);
        e.targets.push(t);
        items.push(e);
    }
    items
}

/// All the space Docker's images, containers, volumes and build cache take, from the third
/// column of `docker system df`; None when a line has no size.
pub(crate) fn docker_used(out: &str) -> Option<u64> {
    out.lines().filter(|l| !l.trim().is_empty()).map(|l| l.trim().split('\t').nth(2).and_then(docker_bytes)).sum()
}

/// Docker Desktop on Windows keeps its data in a disk image. Unless the file is sparse, it
/// keeps its size when Docker frees space inside it, so clearing gives the drive nothing back.
fn docker_disk_note(used: Option<u64>) -> Option<String> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_SPARSE_FILE: u32 = 0x200;
        let path = docker_disk_path(std::env::var("APPDATA").ok(), std::env::var("LOCALAPPDATA").ok())?;
        let meta = fs::metadata(&path).ok()?;
        if meta.file_attributes() & FILE_ATTRIBUTE_SPARSE_FILE != 0 {
            return None;
        }
        Some(disk_note_text(&path, meta.len(), used))
    }
    #[cfg(not(windows))]
    {
        let _ = used;
        None
    }
}

/// The words of [`docker_disk_note`] for a file of `file` bytes.
pub(crate) fn disk_note_text(path: &str, file: u64, used: Option<u64>) -> String {
    use crate::format::format_bytes;
    let holds = match used {
        Some(u) if file > u + (1 << 30) => format!(", though Docker holds only {} in it", format_bytes(u)),
        _ => String::new(),
    };
    format!(
        "Docker keeps its data in {path}, which takes {}{holds}. The file does not get smaller when Docker frees space inside it, so clearing Docker items gives the drive nothing back.",
        format_bytes(file)
    )
}

/// Where Docker Desktop keeps its data disk: the folder set in its settings, or its default.
pub(crate) fn docker_disk_path(appdata: Option<String>, localappdata: Option<String>) -> Option<String> {
    let custom = appdata
        .and_then(|a| fs::read_to_string(join_path(&a, "Docker\\settings-store.json")).ok())
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| v.get("CustomWslDistroDir").and_then(|d| d.as_str()).map(str::to_string))
        .filter(|d| !d.trim().is_empty());
    let dir = match custom {
        Some(d) => d,
        None => join_path(&localappdata?, "Docker\\wsl"),
    };
    Some(join_path(&dir, "disk\\docker_data.vhdx"))
}

/// Reads a size such as "1.25GB" or "512.3MB (40%)". Docker uses decimal units.
pub fn docker_bytes(s: &str) -> Option<u64> {
    let s = s.trim().split(' ').next().unwrap_or("");
    let i = s.find(|c: char| !c.is_ascii_digit() && c != '.')?;
    if i == 0 {
        return None;
    }
    let v: f64 = s[..i].parse().ok()?;
    let mult = match &s[i..] {
        "B" => 1.0,
        "KB" | "kB" => 1e3,
        "MB" => 1e6,
        "GB" => 1e9,
        "TB" => 1e12,
        _ => return None,
    };
    Some((v * mult).round() as u64)
}

/// Offers to empty the Recycle Bin of every drive.
pub(crate) fn recycle_bin_item(env: &CleanupEnv) -> Option<CleanItem> {
    let (size, items) = env.recycle_bin.query()?;
    if size == 0 {
        return None;
    }
    let detail = format!("{} on all drives", count_text(items as usize, "deleted item"));
    let mut e = CleanItem::new(CleanGroup::System, "Recycle Bin", &detail, "");
    e.targets.push(CleanTarget::new(TargetKind::EmptyBin, "Recycle Bin".into(), size));
    Some(e)
}
