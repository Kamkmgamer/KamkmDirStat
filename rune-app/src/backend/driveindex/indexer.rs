//! Each drive's index, kept by a thread per drive, ported from `index_windows.go`.

use super::DriveState;
use super::usn::*;
use crate::backend::drives::{self, DriveKind};
use crate::backend::fslist;
use crate::backend::ntfs;
use crate::backend::search::{self, Index, Query, QueryResult, Source};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::os::windows::io::AsRawHandle;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use windows::Win32::Foundation::{
    ERROR_INVALID_PARAMETER, ERROR_JOURNAL_DELETE_IN_PROGRESS, ERROR_JOURNAL_ENTRY_DELETED,
    ERROR_JOURNAL_NOT_ACTIVE, GENERIC_READ, GENERIC_WRITE, HANDLE, WIN32_ERROR,
};
use windows::core::PCWSTR;

/// The app drops indexes from memory this long after the last search.
pub const DRIVE_IDLE: Duration = Duration::from_secs(5 * 60);
/// How often drives that come and go are looked for.
pub const DRIVE_LIST_EVERY: Duration = Duration::from_secs(30);
/// How often a changing live index is saved.
const DRIVE_SAVE_EVERY: Duration = Duration::from_secs(10 * 60);
const JOURNAL_POLL_EVERY: Duration = Duration::from_secs(1);

const DRIVE_FILE_MAGIC: &[u8] = b"KDSDRIVE1\n";

/// How old a snapshot gets before its folders are read again. The service reads them more
/// often, because it does so in the background with nobody waiting.
fn snapshot_stale(service: bool) -> Duration {
    Duration::from_secs(if service { 6 * 3600 } else { 24 * 3600 })
}

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

/// How long ago Unix millisecond `ms` was; very long ago for 0, as for Go's zero time.
fn since_ms(ms: i64) -> Duration {
    if ms == 0 {
        return Duration::from_secs(u64::MAX / 4);
    }
    Duration::from_millis(now_ms().saturating_sub(ms).max(0) as u64)
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn from_wide(b: &[u16]) -> String {
    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    String::from_utf16_lossy(&b[..end])
}

// ---------------------------------------------------------------------------------------
// Waiting

/// Something set once that threads wait for, like a closed Go channel.
#[derive(Default)]
pub struct Latch {
    set: Mutex<bool>,
    cv: Condvar,
}

impl Latch {
    pub fn set(&self) {
        *lock(&self.set) = true;
        self.cv.notify_all();
    }

    /// Waits up to `d` and reports whether it is set.
    pub fn wait(&self, d: Duration) -> bool {
        let g = lock(&self.set);
        let (g, _) = self.cv.wait_timeout_while(g, d, |set| !*set).unwrap_or_else(|e| e.into_inner());
        *g
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Woke {
    Cancelled,
    Refresh,
    Timeout,
}

/// A drive thread's cancellation and its refresh requests, which can be waited for
/// together, as Go selects on `ctx.Done()` and `s.refresh`.
#[derive(Default)]
pub struct Signal {
    cancelled: AtomicBool,
    refresh: Mutex<bool>,
    cv: Condvar,
}

impl Signal {
    pub fn cancel(&self) {
        let _g = lock(&self.refresh);
        self.cancelled.store(true, Ordering::SeqCst);
        self.cv.notify_all();
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    /// Asks for a refresh; a request already waiting is not doubled.
    pub fn request_refresh(&self) {
        *lock(&self.refresh) = true;
        self.cv.notify_all();
    }

    /// Waits up to `d` for cancellation or a refresh request, which it takes.
    fn wait(&self, d: Duration) -> Woke {
        let deadline = Instant::now() + d;
        let mut g = lock(&self.refresh);
        loop {
            if self.is_cancelled() {
                return Woke::Cancelled;
            }
            if *g {
                *g = false;
                return Woke::Refresh;
            }
            let now = Instant::now();
            if now >= deadline {
                return Woke::Timeout;
            }
            g = self.cv.wait_timeout(g, deadline - now).unwrap_or_else(|e| e.into_inner()).0;
        }
    }
}

// ---------------------------------------------------------------------------------------
// The indexer

/// Limits how many volumes run heavy initial MFT builds concurrently so multi-drive
/// startup does not multiply peak RAM.
const MAX_CONCURRENT_MFT_BUILDS: usize = 2;

#[derive(Debug, Default)]
struct BuildGate {
    active: Mutex<usize>,
    cv: Condvar,
}

struct BuildPermit<'a>(&'a BuildGate);

impl Drop for BuildPermit<'_> {
    fn drop(&mut self) {
        let mut g = lock(&self.0.active);
        *g = g.saturating_sub(1);
        drop(g);
        self.0.cv.notify_one();
    }
}

impl BuildGate {
    fn acquire(&self, signal: &Signal) -> Option<BuildPermit<'_>> {
        let mut g = lock(&self.active);
        while *g >= MAX_CONCURRENT_MFT_BUILDS {
            if signal.is_cancelled() {
                return None;
            }
            g = self
                .cv
                .wait_timeout(g, Duration::from_millis(100))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        if signal.is_cancelled() {
            return None;
        }
        *g += 1;
        Some(BuildPermit(self))
    }
}

/// What the stores of one indexer share.
#[derive(Debug, Default)]
pub struct IndexerConfig {
    /// Run by the background indexer, which keeps indexes and refreshes snapshots sooner.
    pub service: bool,
    /// Where indexes are saved; None for `%LOCALAPPDATA%\KamkmDirStat\drives`.
    pub dir: Option<PathBuf>,
    build_gate: BuildGate,
}

impl IndexerConfig {
    pub fn folder(&self) -> std::io::Result<PathBuf> {
        let dir = match &self.dir {
            Some(d) => d.clone(),
            None => crate::backend::tree_disk::user_cache_dir()
                .ok_or_else(|| std::io::Error::other("%LocalAppData% is not defined"))?
                .join("KamkmDirStat")
                .join("drives"),
        };
        std::fs::create_dir_all(&dir)?;
        Ok(dir)
    }
}

#[derive(Default)]
pub struct IndexerState {
    /// By volume; None when no drive is indexed.
    pub stores: Option<HashMap<String, Arc<DriveStore>>>,
    pub listed: Option<Instant>,
    pub used: Option<Instant>,
    pub watching: bool,
}

/// The indexes of every drive.
pub struct DriveIndexer {
    pub cfg: Arc<IndexerConfig>,
    pub state: Mutex<IndexerState>,
}

/// Whether a drive gets an index: drives in this computer and ones plugged into it, but
/// not network or optical drives.
pub fn indexable(kind: DriveKind) -> bool {
    matches!(kind, DriveKind::Fixed | DriveKind::Removable)
}

/// Names a drive's saved index. It stays the same when the drive letter changes.
pub fn volume_key(root: &str) -> String {
    use windows::Win32::Storage::FileSystem::GetVolumeInformationW;
    let p = wide(root);
    let mut serial = 0u32;
    let mut fs = vec![0u16; 64];
    let ok = unsafe { GetVolumeInformationW(PCWSTR(p.as_ptr()), None, Some(&mut serial), None, None, Some(&mut fs)) };
    if ok.is_err() || serial == 0 {
        return String::new();
    }
    format!("{serial:08X}-{}", from_wide(&fs))
}

impl DriveIndexer {
    pub fn new(service: bool, dir: Option<PathBuf>) -> DriveIndexer {
        DriveIndexer {
            cfg: Arc::new(IndexerConfig { service, dir, build_gate: BuildGate::default() }),
            state: Mutex::new(IndexerState::default()),
        }
    }

    /// Starts indexing every drive that is not indexed yet and returns them all, by root.
    pub fn active(self: &Arc<Self>) -> Vec<Arc<DriveStore>> {
        let mut st = lock(&self.state);
        st.used = Some(Instant::now());
        if !st.watching {
            st.watching = true;
            let ix = Arc::clone(self);
            std::thread::Builder::new()
                .name("drive-index-watch".into())
                .spawn(move || ix.watch())
                .ok();
        }
        let due = st.listed.is_none_or(|l| Instant::now().saturating_duration_since(l) >= DRIVE_LIST_EVERY);
        if st.stores.is_none() || due {
            self.sync_drives(&mut st);
        }
        let mut stores: Vec<Arc<DriveStore>> = st.stores.iter().flat_map(|m| m.values().cloned()).collect();
        stores.sort_by(|a, b| a.root.cmp(&b.root));
        stores
    }

    /// Starts stores for new drives and stops those of drives that went away.
    fn sync_drives(&self, st: &mut IndexerState) {
        st.listed = Some(Instant::now());
        let stores = st.stores.get_or_insert_with(HashMap::new);
        let mut seen: HashMap<String, bool> = HashMap::new();
        for d in drives::list_drives() {
            if !indexable(d.kind) {
                continue;
            }
            let key = volume_key(&d.path);
            if key.is_empty() || seen.contains_key(&key) {
                continue;
            }
            seen.insert(key.clone(), true);
            if let Some(s) = stores.get(&key) {
                if s.root == d.path {
                    continue;
                }
                s.signal.cancel(); // the drive letter changed
            }
            let s = Arc::new(DriveStore::new(Arc::clone(&self.cfg), &d.path, &d.label, &key));
            s.set(|x| x.state = "loading".into());
            stores.insert(key, Arc::clone(&s));
            std::thread::Builder::new()
                .name(format!("drive-index {}", d.path))
                .spawn(move || s.run())
                .ok();
        }
        stores.retain(|key, s| {
            let keep = seen.contains_key(key);
            if !keep {
                s.signal.cancel();
            }
            keep
        });
    }

    /// Looks for drives coming and going and, in the app, drops the indexes from memory
    /// once nobody has searched for a while.
    fn watch(self: Arc<Self>) {
        loop {
            std::thread::sleep(DRIVE_LIST_EVERY);
            let mut st = lock(&self.state);
            if !self.cfg.service && st.used.is_none_or(|u| u.elapsed() > DRIVE_IDLE) {
                st.watching = false;
                let stores = st.stores.take();
                drop(st);
                for s in stores.into_iter().flat_map(|m| m.into_values()) {
                    s.signal.cancel();
                }
                return;
            }
            self.sync_drives(&mut st);
        }
    }

    /// Saves and drops every index, waiting up to `timeout` for them to be saved.
    pub fn stop(&self, timeout: Duration) {
        let stores = lock(&self.state).stores.take();
        let stores: Vec<Arc<DriveStore>> = stores.into_iter().flat_map(|m| m.into_values()).collect();
        let deadline = Instant::now() + timeout;
        for s in &stores {
            s.signal.cancel();
        }
        for s in &stores {
            let left = deadline.saturating_duration_since(Instant::now());
            if !s.done.wait(left) {
                return;
            }
        }
    }

    /// Whether any index is in memory.
    pub fn loaded(&self) -> bool {
        lock(&self.state).stores.as_ref().is_some_and(|m| !m.is_empty())
    }

    pub fn states(self: &Arc<Self>) -> Vec<DriveState> {
        self.active().iter().map(|s| s.status()).collect()
    }

    /// Reads drive `root` again, or every drive with "".
    pub fn refresh_drive(self: &Arc<Self>, root: &str) -> Result<(), String> {
        for s in self.active() {
            if root.is_empty() || s.root.eq_ignore_ascii_case(root) {
                s.signal.request_refresh();
                if !root.is_empty() {
                    return Ok(());
                }
            }
        }
        if !root.is_empty() {
            return Err(format!("{root} is not indexed."));
        }
        Ok(())
    }

    /// Searches every drive whose index is ready or being built. It waits briefly for saved
    /// indexes to be read back into memory.
    pub fn search(self: &Arc<Self>, q: &Query, cancel: Option<&AtomicBool>) -> Result<QueryResult, String> {
        let stores = self.active();
        let deadline = Instant::now() + Duration::from_secs(15);
        let cancelled = || cancel.is_some_and(|c| c.load(Ordering::Relaxed));
        for s in &stores {
            while !s.loaded.wait(Duration::from_millis(50)) {
                if cancelled() {
                    return Err(search::CANCELLED.to_string());
                }
                if Instant::now() >= deadline {
                    break;
                }
            }
        }
        let idxs: Vec<Arc<Index>> = stores.iter().filter_map(|s| lock(&s.st).idx.clone()).collect();
        let join = join_drive_path;
        let sources: Vec<Source<'_>> = idxs.iter().map(|i| Source { index: i, join: &join }).collect();
        search::search_all(q, &sources, cancel)
    }
}

// ---------------------------------------------------------------------------------------
// One drive

/// What a drive's store keeps under its lock.
#[derive(Default)]
pub struct StoreState {
    pub idx: Option<Arc<Index>>,
    pub root_slot: i64,
    pub mode: String,
    pub state: String,
    pub err: String,
    /// When the folders were last read completely, Unix ms; 0 for never.
    pub built: i64,
    /// When the change journal was last read to the end, Unix ms; 0 for never.
    pub synced: i64,
    pub journal: u64,
    pub next: i64,
    /// Changed since it was saved.
    pub dirty: bool,
    /// Still being built for the first time.
    pub partial: bool,
}

/// One drive's index.
pub struct DriveStore {
    pub cfg: Arc<IndexerConfig>,
    /// `C:\`
    pub root: String,
    pub label: String,
    pub key: String,
    pub signal: Signal,
    /// Set when the store has stopped and saved.
    pub done: Latch,
    /// Set once a saved index has been read, or there was none.
    pub loaded: Latch,
    /// Entries read so far while building.
    pub read: AtomicI64,
    pub st: Mutex<StoreState>,
}

/// The header line of a saved drive index.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DriveFileHeader {
    pub root: String,
    pub mode: String,
    #[serde(rename = "rootSlot")]
    pub root_slot: i64,
    pub built: i64,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub synced: i64,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub journal: u64,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub next: i64,
}

fn is_zero_i64(v: &i64) -> bool {
    *v == 0
}
fn is_zero_u64(v: &u64) -> bool {
    *v == 0
}

/// Why a live index could not be kept.
#[derive(Debug)]
enum LiveErr {
    /// The drive cannot be read directly here, so its folders are read.
    Snapshot,
    Fail(String),
}

enum FollowErr {
    /// The change journal no longer holds every change since the index was made.
    Gone,
    Fail(String),
}

/// A volume opened for reading its file table and change journal.
struct Journal(File);

impl Journal {
    fn handle(&self) -> HANDLE {
        HANDLE(self.0.as_raw_handle())
    }
}

fn win32_code(e: &windows::core::Error) -> Option<WIN32_ERROR> {
    let code = e.code().0 as u32;
    (code & 0xFFFF_0000 == 0x8007_0000).then_some(WIN32_ERROR(code & 0xFFFF))
}

fn win_text(e: &windows::core::Error) -> String {
    e.message().trim_end().to_string()
}

fn query_journal(h: HANDLE) -> windows::core::Result<UsnJournalData> {
    use windows::Win32::System::IO::DeviceIoControl;
    let mut d = UsnJournalData::default();
    let mut n = 0u32;
    unsafe {
        DeviceIoControl(
            h,
            FSCTL_QUERY_USN_JOURNAL,
            None,
            0,
            Some(&mut d as *mut _ as *mut _),
            std::mem::size_of::<UsnJournalData>() as u32,
            Some(&mut n),
            None,
        )
    }?;
    Ok(d)
}

/// Turns the change journal on, with the size Windows uses for system drives.
fn create_journal(root: &str) -> windows::core::Result<()> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows::Win32::System::IO::DeviceIoControl;
    let p = wide(&format!(r"\\.\{}", root.trim_end_matches('\\')));
    let h = unsafe {
        CreateFileW(
            PCWSTR(p.as_ptr()),
            GENERIC_READ.0 | GENERIC_WRITE.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAGS_AND_ATTRIBUTES(0),
            None,
        )
    }?;
    #[repr(C)]
    struct Create {
        maximum_size: u64,
        allocation_delta: u64,
    }
    let input = Create { maximum_size: 32 << 20, allocation_delta: 8 << 20 };
    let mut n = 0u32;
    let r = unsafe {
        DeviceIoControl(
            h,
            FSCTL_CREATE_USN_JOURNAL,
            Some(&input as *const _ as *const _),
            std::mem::size_of::<Create>() as u32,
            None,
            0,
            Some(&mut n),
            None,
        )
    };
    unsafe {
        let _ = CloseHandle(h);
    }
    r
}

/// Opens a drive for reading its file table and change journal, turning the journal on if
/// it is off.
fn open_journal(root: &str) -> Result<Journal, LiveErr> {
    let f = ntfs::open_volume(root).map_err(|_| LiveErr::Snapshot)?;
    let j = Journal(f);
    let mut r = query_journal(j.handle());
    if let Err(e) = &r {
        let code = win32_code(e);
        if code == Some(ERROR_JOURNAL_NOT_ACTIVE) || code == Some(ERROR_JOURNAL_DELETE_IN_PROGRESS) {
            r = create_journal(root).and_then(|_| query_journal(j.handle()));
        }
    }
    match r {
        Ok(_) => Ok(j),
        Err(_) => Err(LiveErr::Snapshot), // the change journal is not available
    }
}

/// Whether a live index (loaded from disk, or kept since the drive was last opened) can
/// carry on from the change journal: it is the same journal, and the journal still holds
/// every change since the index's next USN. Otherwise the file table is read again.
pub fn can_resume(s: &StoreState, jd: &UsnJournalData) -> bool {
    s.idx.is_some() && s.mode == "live" && s.journal == jd.id && s.next >= jd.lowest_valid_usn && s.next <= jd.next_usn
}

impl DriveStore {
    pub fn new(cfg: Arc<IndexerConfig>, root: &str, label: &str, key: &str) -> DriveStore {
        DriveStore {
            cfg,
            root: root.to_string(),
            label: label.to_string(),
            key: key.to_string(),
            signal: Signal::default(),
            done: Latch::default(),
            loaded: Latch::default(),
            read: AtomicI64::new(0),
            st: Mutex::new(StoreState::default()),
        }
    }

    pub fn set(&self, f: impl FnOnce(&mut StoreState)) {
        f(&mut lock(&self.st));
    }

    pub fn status(&self) -> DriveState {
        let s = lock(&self.st);
        let mut st = DriveState {
            root: self.root.clone(),
            label: self.label.clone(),
            mode: s.mode.clone(),
            state: s.state.clone(),
            error: s.err.clone(),
            ..Default::default()
        };
        if let Some(idx) = &s.idx {
            st.entries = idx.len();
        }
        if s.state == "building" {
            st.read = self.read.load(Ordering::Relaxed);
        }
        st.built = s.built;
        if s.mode == "live" && s.synced != 0 {
            st.built = s.synced;
        }
        st
    }

    /// Keeps the index until the store is cancelled, then saves it.
    pub fn run(self: Arc<Self>) {
        self.load();
        while !self.signal.is_cancelled() {
            let r = self.run_live();
            if self.signal.is_cancelled() {
                break;
            }
            match r {
                Err(LiveErr::Snapshot) => {
                    self.run_snapshot();
                    break;
                }
                Err(LiveErr::Fail(e)) => {
                    self.set(|s| {
                        s.state = "error".into();
                        s.err = e;
                    });
                    self.signal.wait(Duration::from_secs(60));
                }
                Ok(()) => {}
            }
        }
        self.save();
        self.done.set();
    }

    fn file(&self) -> std::io::Result<PathBuf> {
        Ok(self.cfg.folder()?.join(format!("{}.idx", self.key)))
    }

    /// Reads the index saved by an earlier run, if there is one.
    pub fn load(&self) {
        self.load_file();
        self.loaded.set();
    }

    fn load_file(&self) {
        let Ok(p) = self.file() else { return };
        let Ok(f) = File::open(p) else { return };
        let mut r = BufReader::with_capacity(1 << 20, f);
        let mut magic = vec![0u8; DRIVE_FILE_MAGIC.len()];
        if r.read_exact(&mut magic).is_err() || magic != DRIVE_FILE_MAGIC {
            return;
        }
        let mut line = Vec::new();
        if r.read_until(b'\n', &mut line).is_err() || line.last() != Some(&b'\n') {
            return;
        }
        let Ok(h) = serde_json::from_slice::<DriveFileHeader>(&line) else { return };
        let Ok(idx) = search::read_index_buffered(&mut r) else { return };
        if !idx.is_live() {
            return;
        }
        let ok = idx.view(|v| matches!(v.entry(h.root_slot), Some((_, -1, _, true))));
        if !ok {
            return;
        }
        if h.root != self.root {
            // the drive letter changed
            idx.update(|u| u.set(h.root_slot, &self.root, -1, 0, true));
        }
        self.set(|s| {
            s.idx = Some(Arc::new(idx));
            s.root_slot = h.root_slot;
            s.mode = h.mode;
            s.state = "ready".into();
            s.built = h.built;
            s.journal = h.journal;
            s.next = h.next;
            s.synced = h.synced;
        });
    }

    /// Writes the index so the next run starts from it.
    pub fn save(&self) {
        let (idx, h) = {
            let mut s = lock(&self.st);
            let Some(idx) = s.idx.clone() else { return };
            if !s.dirty || s.partial {
                return;
            }
            let h = DriveFileHeader {
                root: self.root.clone(),
                mode: s.mode.clone(),
                root_slot: s.root_slot,
                built: s.built,
                synced: s.synced,
                journal: s.journal,
                next: s.next,
            };
            s.dirty = false;
            (idx, h)
        };
        if self.write_file(&idx, &h).is_err() {
            self.set(|s| s.dirty = true);
        }
    }

    fn write_file(&self, idx: &Index, h: &DriveFileHeader) -> std::io::Result<()> {
        let p = self.file()?;
        let head = serde_json::to_vec(h).map_err(std::io::Error::other)?;
        let mut tmp = p.clone().into_os_string();
        tmp.push(".tmp");
        let tmp = PathBuf::from(tmp);
        let res = (|| {
            let f = File::create(&tmp)?;
            let mut w = BufWriter::with_capacity(1 << 20, f);
            w.write_all(DRIVE_FILE_MAGIC)?;
            w.write_all(&head)?;
            w.write_all(b"\n")?;
            idx.save_to(&mut w)?;
            let f = w.into_inner().map_err(|e| e.into_error())?;
            drop(f);
            std::fs::rename(&tmp, &p)
        })();
        if res.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        res
    }

    /// Keeps a live index of an NTFS drive. It returns [`LiveErr::Snapshot`] when the drive
    /// cannot be read directly, and Ok when the index has to be made again or the store was
    /// cancelled. The drive is opened only while it is read, so a USB drive can still be
    /// safely removed.
    fn run_live(&self) -> Result<(), LiveErr> {
        let j = open_journal(&self.root)?;
        let jd = query_journal(j.handle()).map_err(|_| LiveErr::Snapshot)?;
        let resume = can_resume(&lock(&self.st), &jd);
        if !resume {
            // Changes made while the table is read are in the journal from this point on,
            // and applying them again to entries read after they happened changes nothing.
            let next = jd.next_usn;
            self.read.store(0, Ordering::Relaxed);
            self.set(|s| {
                s.state = "building".into();
                s.err.clear();
            });
            let Some(_permit) = self.cfg.build_gate.acquire(&self.signal) else {
                return Ok(());
            };
            let vol = ntfs::Volume::open(&j.0).map_err(|_| LiveErr::Snapshot)?;
            let cancelled = || self.signal.is_cancelled();
            let progress = |records: i64, _files: i64, _bytes: i64| self.read.store(records, Ordering::Relaxed);
            let m = vol.read(&cancelled, Some(&progress)).map_err(|e| LiveErr::Fail(e.to_string()))?;
            drop(vol);
            let idx = Arc::new(mft_to_index(&m, &self.root));
            drop(m);
            drop(_permit);
            self.set(|s| {
                s.idx = Some(idx);
                s.root_slot = i64::from(ntfs::ROOT_RECORD);
                s.mode = "live".into();
                s.journal = jd.id;
                s.next = next;
                s.built = now_ms();
                s.dirty = true;
                s.partial = false;
            });
        }
        let mut buf = vec![0u64; (1 << 18) / 8];
        let mut saved = Instant::now();
        let mut open = Some(j);
        loop {
            let j = match open.take() {
                Some(j) => j,
                None => open_journal(&self.root)?,
            };
            let r = self.follow(&j, &mut buf);
            drop(j);
            match r {
                Err(FollowErr::Gone) => {
                    self.set(|s| s.journal = 0);
                    return Ok(());
                }
                Err(FollowErr::Fail(e)) => return Err(LiveErr::Fail(e)),
                Ok(()) => {}
            }
            self.set(|s| {
                s.state = "ready".into();
                s.err.clear();
                s.synced = now_ms();
            });
            if saved.elapsed() > DRIVE_SAVE_EVERY {
                self.save();
                saved = Instant::now();
            }
            // A refresh wakes it early: a live index is always current.
            if self.signal.wait(JOURNAL_POLL_EVERY) == Woke::Cancelled {
                return Ok(());
            }
        }
    }

    /// Applies the journal's changes until it reaches the end, coalescing file metadata
    /// lookups across chunks so files written many times or created-then-deleted are only
    /// queried once (or skipped altogether).
    fn follow(&self, j: &Journal, buf: &mut [u64]) -> Result<(), FollowErr> {
        use windows::Win32::System::IO::DeviceIoControl;
        const NEED_FLUSH_LIMIT: usize = 16_384;
        let idx = lock(&self.st).idx.clone();
        let mut need: HashMap<i64, bool> = HashMap::new();
        while !self.signal.is_cancelled() {
            let input = {
                let s = lock(&self.st);
                ReadUsnJournalData { start_usn: s.next, reason_mask: 0xFFFF_FFFF, usn_journal_id: s.journal, ..Default::default() }
            };
            let mut n = 0u32;
            let r = unsafe {
                DeviceIoControl(
                    j.handle(),
                    FSCTL_READ_USN_JOURNAL,
                    Some(&input as *const _ as *const _),
                    std::mem::size_of::<ReadUsnJournalData>() as u32,
                    Some(buf.as_mut_ptr() as *mut _),
                    (buf.len() * 8) as u32,
                    Some(&mut n),
                    None,
                )
            };
            if let Err(e) = r {
                if let Some(ref idx) = idx {
                    Self::resolve_needed(idx, &mut need);
                }
                let gone = [
                    ERROR_JOURNAL_ENTRY_DELETED,
                    ERROR_JOURNAL_DELETE_IN_PROGRESS,
                    ERROR_JOURNAL_NOT_ACTIVE,
                    ERROR_INVALID_PARAMETER,
                ];
                if win32_code(&e).is_some_and(|c| gone.contains(&c)) {
                    return Err(FollowErr::Gone);
                }
                return Err(FollowErr::Fail(win_text(&e)));
            }
            let n = (n as usize).min(buf.len() * 8);
            if n < 8 {
                if let Some(ref idx) = idx {
                    Self::resolve_needed(idx, &mut need);
                }
                return Ok(());
            }
            // SAFETY: buf is buf.len() * 8 initialised bytes.
            let bytes: &[u8] = unsafe { std::slice::from_raw_parts(buf.as_ptr() as *const u8, n) };
            let next = i64::from_le_bytes(bytes[..8].try_into().unwrap());
            let records = parse_usn_records(&bytes[8..n]);
            if !records.is_empty() {
                if let Some(ref idx) = idx {
                    if apply_usn_records(idx, &records, &mut need) {
                        self.set(|s| s.dirty = true);
                    }
                    if need.len() >= NEED_FLUSH_LIMIT {
                        Self::resolve_needed(idx, &mut need);
                    }
                }
            }
            self.set(|s| {
                if next != s.next {
                    s.next = next;
                    s.dirty = true;
                }
            });
            if n == 8 || next == input.start_usn {
                if let Some(ref idx) = idx {
                    Self::resolve_needed(idx, &mut need);
                }
                return Ok(());
            }
        }
        if let Some(ref idx) = idx {
            Self::resolve_needed(idx, &mut need);
        }
        Err(FollowErr::Fail("context canceled".into()))
    }

    /// Reads the sizes and reparse-link tags of coalesced changed files in parallel.
    fn resolve_needed(idx: &Index, need: &mut HashMap<i64, bool>) {
        use rayon::prelude::*;
        if need.is_empty() {
            return;
        }
        let jobs: Vec<(i64, String)> = idx.view(|v| {
            let mut parent_paths: HashMap<i64, Option<String>> = HashMap::new();
            need.keys()
                .filter_map(|&slot| {
                    let (name, parent, _, _) = v.entry(slot)?;
                    if parent == -1 {
                        return Some((slot, name));
                    }
                    let dir = parent_paths.entry(parent).or_insert_with(|| {
                        if !matches!(v.entry(parent), Some((_, _, _, true))) {
                            return None;
                        }
                        let (names, ok) = v.path(parent);
                        ok.then(|| join_drive_path(&names))
                    });
                    let dir = dir.as_deref()?;
                    let full = if name.is_empty() {
                        dir.to_string()
                    } else if dir.is_empty() {
                        name
                    } else {
                        ntfs::join_path(dir, '\\', &name)
                    };
                    Some((slot, full))
                })
                .collect()
        });
        need.clear();
        if jobs.is_empty() {
            return;
        }
        struct Found {
            size: i64,
            link: bool,
            gone: bool,
        }
        let results: Vec<Found> = if jobs.len() >= 16 {
            jobs.par_iter().map(|(_, p)| find_file(p)).collect()
        } else {
            jobs.iter().map(|(_, p)| find_file(p)).collect()
        };
        if results.iter().all(|r| r.gone) {
            return;
        }
        idx.update(|u| {
            for ((slot, _), r) in jobs.iter().zip(&results) {
                if r.link {
                    u.remove(*slot); // links are not listed, as in scans
                } else if !r.gone && matches!(u.entry(*slot), Some((_, _, _, false))) {
                    u.set_size(*slot, r.size);
                }
            }
        });

        fn find_file(path: &str) -> Found {
            use windows::Win32::Storage::FileSystem::{FindClose, FindFirstFileW, WIN32_FIND_DATAW};
            const TAG_MOUNT_POINT: u32 = 0xA000_0003;
            const TAG_SYMLINK: u32 = 0xA000_000C;
            let p = wide(&fslist::long_path(path));
            let mut d = WIN32_FIND_DATAW::default();
            match unsafe { FindFirstFileW(PCWSTR(p.as_ptr()), &mut d) } {
                Ok(h) => {
                    unsafe {
                        let _ = FindClose(h);
                    }
                    Found {
                        size: ((u64::from(d.nFileSizeHigh) << 32) | u64::from(d.nFileSizeLow)) as i64,
                        link: d.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
                            && (d.dwReserved0 == TAG_MOUNT_POINT || d.dwReserved0 == TAG_SYMLINK),
                        gone: false,
                    }
                }
                Err(_) => Found { size: 0, link: false, gone: true },
            }
        }
    }

    /// Keeps an index made by reading the drive's folders, reading them again when the
    /// index gets old or when asked to.
    fn run_snapshot(&self) {
        self.set(|s| {
            if s.idx.is_some() && s.mode == "live" && s.synced != 0 {
                // Saved by a run that could follow the journal: it was current when last synced.
                s.built = s.synced;
            }
            s.mode = "snapshot".into();
        });
        let stale = snapshot_stale(self.cfg.service);
        let mut force = false;
        loop {
            let (due, mut wait) = {
                let s = lock(&self.st);
                let age = since_ms(s.built);
                (s.idx.is_none() || force || age >= stale, stale.saturating_sub(age))
            };
            if due {
                wait = stale;
                if let Err(e) = self.walk() {
                    if self.signal.is_cancelled() {
                        return;
                    }
                    self.set(|s| {
                        s.state = "error".into();
                        s.err = e;
                    });
                    wait = Duration::from_secs(10 * 60);
                }
            }
            force = false;
            match self.signal.wait(wait.max(Duration::from_secs(60))) {
                Woke::Cancelled => return,
                Woke::Refresh => force = true,
                Woke::Timeout => {}
            }
        }
    }

    /// Reads every folder on the drive into a new index. A drive's first index can be
    /// searched while it is being made; a new one replaces the old when it is complete.
    pub fn walk(&self) -> Result<(), String> {
        let idx = Arc::new(Index::new_live());
        self.read.store(0, Ordering::Relaxed);
        self.set(|s| {
            s.state = "building".into();
            s.err.clear();
            if s.idx.is_none() {
                s.idx = Some(Arc::clone(&idx));
                s.root_slot = 0;
                s.partial = true;
            }
        });
        walk_drive(&self.signal.cancelled, &self.root, &idx, &self.read)?;
        self.set(|s| {
            s.idx = Some(idx);
            s.root_slot = 0;
            s.mode = "snapshot".into();
            s.state = "ready".into();
            s.built = now_ms();
            s.dirty = true;
            s.partial = false;
            s.journal = 0;
            s.next = 0;
        });
        self.save();
        Ok(())
    }
}

/// Lists every folder beneath `root` into `idx`, with the root in slot 0. Folders are
/// opened relative to their parent, as in local scans.
pub fn walk_drive(cancel: &AtomicBool, root: &str, idx: &Index, read: &AtomicI64) -> Result<(), String> {
    use std::ffi::{OsStr, OsString};
    idx.update(|u| u.set(0, root, -1, 0, true));
    struct Job {
        parent: Option<Arc<fslist::DirHandle>>,
        name: OsString,
        slot: i64,
    }
    struct Shared {
        stack: Vec<Job>,
        active: usize,
        waiting: usize,
        root_err: Option<String>,
    }
    let next = AtomicUsize::new(1);
    let shared = Mutex::new(Shared {
        stack: vec![Job { parent: None, name: OsString::from(fslist::nt_root(root)), slot: 0 }],
        active: 0,
        waiting: 0,
        root_err: None,
    });
    let cond = Condvar::new();
    let visit = |j: Job, buf: &mut fslist::Buffer| -> Vec<Job> {
        if cancel.load(Ordering::Relaxed) {
            return Vec::new();
        }
        let h = match fslist::open_relative(j.parent.as_ref(), OsStr::new(&j.name)) {
            Ok(h) => h,
            Err(e) => {
                if j.parent.is_none() {
                    lock(&shared).root_err = Some(fslist::error_message(&e));
                }
                return Vec::new();
            }
        };
        drop(j.parent);
        let (mut entries, _) = fslist::read(&h, buf);
        if entries.is_empty() {
            return Vec::new();
        }
        let base = next.fetch_add(entries.len(), Ordering::Relaxed);
        let mut dirs = 0usize;
        let prepared: Vec<(String, i64, bool)> = entries
            .iter_mut()
            .map(|e| {
                let dir = e.kind == fslist::Kind::Dir;
                let name = if dir {
                    dirs += 1;
                    e.name.to_string_lossy().into_owned()
                } else {
                    std::mem::take(&mut e.name)
                        .into_string()
                        .unwrap_or_else(|raw| raw.to_string_lossy().into_owned())
                };
                (name, e.size as i64, dir)
            })
            .collect();
        idx.update(|u| {
            for (i, (name, size, dir)) in prepared.iter().enumerate() {
                u.set((base + i) as i64, name, j.slot, *size, *dir);
            }
        });
        read.fetch_add(entries.len() as i64, Ordering::Relaxed);
        if dirs == 0 {
            return Vec::new();
        }
        let ph = Arc::new(h);
        entries
            .into_iter()
            .enumerate()
            .filter(|(_, e)| e.kind == fslist::Kind::Dir)
            .map(|(i, e)| Job { parent: Some(Arc::clone(&ph)), name: e.name, slot: (base + i) as i64 })
            .collect()
    };
    std::thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| {
                let mut buf = fslist::Buffer::new();
                loop {
                    let mut g = lock(&shared);
                    while g.stack.is_empty() && g.active > 0 {
                        g.waiting += 1;
                        g = cond.wait(g).unwrap_or_else(|e| e.into_inner());
                        g.waiting -= 1;
                    }
                    let Some(j) = g.stack.pop() else {
                        let notify = g.waiting > 0;
                        drop(g);
                        if notify {
                            cond.notify_all();
                        }
                        return;
                    };
                    g.active += 1;
                    drop(g);
                    let jobs = visit(j, &mut buf);
                    let mut g = lock(&shared);
                    let pushed = jobs.len();
                    g.stack.extend(jobs);
                    g.active -= 1;
                    let notify_all = g.waiting > 0 && (pushed > 1 || g.active == 0);
                    let notify_one = g.waiting > 0 && pushed == 1 && !notify_all;
                    drop(g);
                    if notify_all {
                        cond.notify_all();
                    } else if notify_one {
                        cond.notify_one();
                    }
                }
            });
        }
    });
    if cancel.load(Ordering::Relaxed) {
        return Err(search::CANCELLED.to_string());
    }
    if let Some(e) = lock(&shared).root_err.take() {
        return Err(format!("{root} could not be read: {e}"));
    }
    Ok(())
}
