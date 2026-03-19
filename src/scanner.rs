use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use jwalk::{ClientState, WalkDirGeneric};

#[derive(Debug, Clone, PartialEq)]
pub struct DirEntry {
    pub name: String,
    pub path: PathBuf,
    pub size: u64,
    pub is_dir: bool,
    pub children: Vec<DirEntry>,
    pub file_count: u64,
    pub dir_count: u64,
    pub error_count: u64,
}

impl DirEntry {
    pub fn sort_children(&mut self) {
        self.children.sort_unstable_by(|a, b| b.size.cmp(&a.size));
    }
}

impl Default for DirEntry {
    fn default() -> Self {
        Self {
            name: String::new(),
            path: PathBuf::new(),
            size: 0,
            is_dir: false,
            children: Vec::new(),
            file_count: 0,
            dir_count: 0,
            error_count: 0,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ScanProgress {
    pub files_found: u64,
    pub dirs_found: u64,
    pub bytes_found: u64,
    pub disk_total_bytes: u64,
    pub disk_used_bytes: u64,
    pub disk_free_bytes: u64,
    pub errors: u64,
    pub current_path: PathBuf,
    pub elapsed: std::time::Duration,
    pub phase: ScanPhase,
}

#[derive(Clone, Copy)]
pub struct DiskInfo {
    pub total: u64,
    pub used: u64,
    pub free: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ScanPhase {
    Counting,
    Building,
    Complete(Arc<DirEntry>),
    Cancelled,
}

/// Per-entry state: file size fetched in the parallel worker thread.
#[derive(Debug, Default)]
struct EntryState {
    size: u64,
}

#[derive(Debug, Default, Clone)]
struct ReadState;

#[derive(Debug, Default)]
struct ScanClientState;

impl ClientState for ScanClientState {
    type ReadDirState = ReadState;
    type DirEntryState = EntryState;
}

struct SharedCounters {
    files: AtomicU64,
    dirs: AtomicU64,
    bytes: AtomicU64,
    errors: AtomicU64,
    done: AtomicBool,
}

struct FlatEntry {
    parent: Arc<Path>,
    name: Box<OsStr>,
    size: u64,
    is_dir: bool,
}

impl FlatEntry {
    fn full_path(&self) -> PathBuf {
        self.parent.join(&*self.name)
    }
}

// ---------------------------------------------------------------------------
// Platform-specific: disk info
// ---------------------------------------------------------------------------

#[cfg(unix)]
fn get_disk_info(path: &Path) -> DiskInfo {
    use std::ffi::CString;
    use std::mem::MaybeUninit;

    let c_path = match CString::new(path.as_os_str().as_encoded_bytes()) {
        Ok(p) => p,
        Err(_) => return DiskInfo { total: 0, used: 0, free: 0 },
    };

    unsafe {
        let mut stat: MaybeUninit<libc::statvfs> = MaybeUninit::uninit();
        if libc::statvfs(c_path.as_ptr(), stat.as_mut_ptr()) == 0 {
            let stat = stat.assume_init();
            let block_size = stat.f_frsize as u64;
            let total = stat.f_blocks as u64 * block_size;
            let free = stat.f_bavail as u64 * block_size;
            let used = total.saturating_sub(free);
            DiskInfo { total, used, free }
        } else {
            DiskInfo { total: 0, used: 0, free: 0 }
        }
    }
}

#[cfg(windows)]
fn get_disk_info(path: &Path) -> DiskInfo {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    use windows::core::PCWSTR;

    let root = path
        .ancestors()
        .last()
        .unwrap_or(path)
        .to_path_buf();
    let wide: Vec<u16> = root
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    let mut free_available: u64 = 0;
    let mut total: u64 = 0;
    let mut total_free: u64 = 0;

    unsafe {
        if GetDiskFreeSpaceExW(
            PCWSTR(wide.as_ptr()),
            Some(&mut free_available as *mut u64),
            Some(&mut total as *mut u64),
            Some(&mut total_free as *mut u64),
        )
        .is_ok()
        {
            let used = total.saturating_sub(free_available);
            DiskInfo {
                total,
                used,
                free: free_available,
            }
        } else {
            DiskInfo { total: 0, used: 0, free: 0 }
        }
    }
}

#[cfg(not(any(unix, windows)))]
fn get_disk_info(_path: &Path) -> DiskInfo {
    DiskInfo { total: 0, used: 0, free: 0 }
}

// ---------------------------------------------------------------------------
// Platform-specific: file size
// ---------------------------------------------------------------------------

/// Get actual disk usage for a file.
/// Unix: st_blocks * 512 (accounts for sparse files, APFS clones, compression).
/// Windows: metadata.len() (logical size — Windows doesn't expose allocation easily).
fn file_disk_usage(meta: &std::fs::Metadata) -> u64 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        meta.blocks() * 512
    }
    #[cfg(not(unix))]
    {
        meta.len()
    }
}

/// Get inode for a directory (used for APFS firmlink deduplication on macOS).
/// Returns None on platforms without inode support.
#[cfg(unix)]
fn dir_inode(meta: &std::fs::Metadata) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    Some(meta.ino())
}

#[cfg(not(unix))]
fn dir_inode(_meta: &std::fs::Metadata) -> Option<u64> {
    None
}

// ---------------------------------------------------------------------------
// Scanner
// ---------------------------------------------------------------------------

pub fn scan_with_progress(
    path: PathBuf,
    cancelled: Arc<AtomicBool>,
    mut sender: iced::futures::channel::mpsc::Sender<ScanProgress>,
) {
    let start = Instant::now();
    let disk_info = get_disk_info(&path);
    let counters = Arc::new(SharedCounters {
        files: AtomicU64::new(0),
        dirs: AtomicU64::new(0),
        bytes: AtomicU64::new(0),
        errors: AtomicU64::new(0),
        done: AtomicBool::new(false),
    });

    let current_path: Arc<Mutex<PathBuf>> = Arc::new(Mutex::new(path.clone()));
    let current_phase: Arc<Mutex<ScanPhase>> = Arc::new(Mutex::new(ScanPhase::Counting));

    // Ticker thread: sends progress every 100ms independent of consumer loop.
    let ticker_sender = sender.clone();
    let ticker_counters = counters.clone();
    let ticker_cancelled = cancelled.clone();
    let ticker_path = current_path.clone();
    let ticker_phase = current_phase.clone();
    let ticker = std::thread::spawn(move || {
        let mut sender = ticker_sender;
        loop {
            std::thread::sleep(Duration::from_millis(100));

            if ticker_counters.done.load(Ordering::Relaxed)
                || ticker_cancelled.load(Ordering::Relaxed)
            {
                break;
            }

            let phase = ticker_phase.lock().unwrap().clone();
            let path = ticker_path.lock().unwrap().clone();

            let _ = sender.try_send(ScanProgress {
                files_found: ticker_counters.files.load(Ordering::Relaxed),
                dirs_found: ticker_counters.dirs.load(Ordering::Relaxed),
                bytes_found: ticker_counters.bytes.load(Ordering::Relaxed),
                disk_total_bytes: disk_info.total,
                disk_used_bytes: disk_info.used,
                disk_free_bytes: disk_info.free,
                errors: ticker_counters.errors.load(Ordering::Relaxed),
                current_path: path,
                elapsed: start.elapsed(),
                phase,
            });
        }
    });

    let cref = counters.clone();
    let worker_path = current_path.clone();

    // Track seen directory inodes to avoid double-counting via APFS firmlinks.
    let seen_dirs: Arc<Mutex<HashSet<u64>>> = Arc::new(Mutex::new(HashSet::new()));
    let seen_dirs_ref = seen_dirs.clone();

    let walker = WalkDirGeneric::<ScanClientState>::new(&path)
        .skip_hidden(false)
        .follow_links(false)
        .sort(false)
        .process_read_dir(move |_depth, dir_path, _state, children| {
            if let Ok(mut p) = worker_path.try_lock() {
                *p = dir_path.to_path_buf();
            }

            children.iter_mut().for_each(|child_result| {
                if let Ok(child) = child_result {
                    if child.file_type.is_symlink() {
                        return;
                    }
                    let child_path = child.parent_path.join(&child.file_name);
                    if child.file_type.is_dir() {
                        if let Ok(meta) = std::fs::symlink_metadata(&child_path) {
                            if let Some(ino) = dir_inode(&meta) {
                                let mut seen = seen_dirs_ref.lock().unwrap();
                                if !seen.insert(ino) {
                                    child.read_children_path = None;
                                    return;
                                }
                            }
                        }
                        cref.dirs.fetch_add(1, Ordering::Relaxed);
                    } else if child.file_type.is_file() {
                        let size = std::fs::symlink_metadata(&child_path)
                            .map(|m| file_disk_usage(&m))
                            .unwrap_or(0);
                        child.client_state = EntryState { size };
                        cref.files.fetch_add(1, Ordering::Relaxed);
                        cref.bytes.fetch_add(size, Ordering::Relaxed);
                    }
                } else {
                    cref.errors.fetch_add(1, Ordering::Relaxed);
                }
            });
        });

    let mut flat_entries: Vec<FlatEntry> = Vec::with_capacity(100_000);

    for result in walker {
        if cancelled.load(Ordering::Relaxed) {
            counters.done.store(true, Ordering::Relaxed);
            let _ = ticker.join();
            let _ = sender.try_send(make_progress(
                &counters, &path, start, disk_info, ScanPhase::Cancelled,
            ));
            return;
        }

        match result {
            Ok(entry) => {
                if entry.file_type.is_symlink() {
                    continue;
                }
                if entry.file_type.is_dir() && entry.read_children_path.is_none() && entry.depth > 0
                {
                    continue;
                }
                flat_entries.push(FlatEntry {
                    parent: entry.parent_path.clone(),
                    name: entry.file_name.into(),
                    size: entry.client_state.size,
                    is_dir: entry.file_type.is_dir(),
                });
            }
            Err(_) => {
                counters.errors.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    if cancelled.load(Ordering::Relaxed) {
        counters.done.store(true, Ordering::Relaxed);
        let _ = ticker.join();
        let _ = sender.try_send(make_progress(
            &counters, &path, start, disk_info, ScanPhase::Cancelled,
        ));
        return;
    }

    *current_phase.lock().unwrap() = ScanPhase::Building;

    let tree = build_tree(&path, &flat_entries);
    drop(flat_entries);

    counters.done.store(true, Ordering::Relaxed);
    let _ = ticker.join();

    let _ = sender.try_send(make_progress(
        &counters, &path, start, disk_info, ScanPhase::Complete(Arc::new(tree)),
    ));
}

fn make_progress(
    counters: &SharedCounters,
    current_path: &Path,
    start: Instant,
    disk_info: DiskInfo,
    phase: ScanPhase,
) -> ScanProgress {
    ScanProgress {
        files_found: counters.files.load(Ordering::Relaxed),
        dirs_found: counters.dirs.load(Ordering::Relaxed),
        bytes_found: counters.bytes.load(Ordering::Relaxed),
        disk_total_bytes: disk_info.total,
        disk_used_bytes: disk_info.used,
        disk_free_bytes: disk_info.free,
        errors: counters.errors.load(Ordering::Relaxed),
        current_path: current_path.to_path_buf(),
        elapsed: start.elapsed(),
        phase,
    }
}

fn build_tree(root_path: &Path, flat: &[FlatEntry]) -> DirEntry {
    let mut path_to_idx: HashMap<PathBuf, usize> = HashMap::with_capacity(flat.len() / 4);
    let mut nodes: Vec<DirEntry> = Vec::with_capacity(flat.len() / 4);

    let root_name = root_path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| root_path.display().to_string());

    nodes.push(DirEntry {
        name: root_name,
        path: root_path.to_path_buf(),
        size: 0,
        is_dir: true,
        children: Vec::new(),
        file_count: 0,
        dir_count: 0,
        error_count: 0,
    });
    path_to_idx.insert(root_path.to_path_buf(), 0);

    for entry in flat {
        if entry.is_dir {
            let full = entry.full_path();
            if full == root_path {
                continue;
            }
            let name = entry.name.to_string_lossy().to_string();
            let idx = nodes.len();
            nodes.push(DirEntry {
                name,
                path: full.clone(),
                size: 0,
                is_dir: true,
                children: Vec::new(),
                file_count: 0,
                dir_count: 0,
                error_count: 0,
            });
            path_to_idx.insert(full, idx);
        }
    }

    let mut file_children: Vec<(usize, DirEntry)> = Vec::with_capacity(flat.len());

    for entry in flat {
        if !entry.is_dir {
            let name = entry.name.to_string_lossy().to_string();
            let parent: &Path = &entry.parent;
            if let Some(&parent_idx) = path_to_idx.get(parent) {
                file_children.push((
                    parent_idx,
                    DirEntry {
                        name,
                        path: entry.full_path(),
                        size: entry.size,
                        is_dir: false,
                        children: Vec::new(),
                        file_count: 0,
                        dir_count: 0,
                        error_count: 0,
                    },
                ));
            }
        }
    }

    for (parent_idx, child) in file_children {
        nodes[parent_idx].children.push(child);
    }

    let mut dir_indices: Vec<usize> = (1..nodes.len())
        .filter(|&i| nodes[i].is_dir)
        .collect();
    dir_indices.sort_unstable_by(|&a, &b| {
        let depth_a = nodes[a].path.components().count();
        let depth_b = nodes[b].path.components().count();
        depth_b.cmp(&depth_a)
    });

    for idx in dir_indices {
        let mut size = 0u64;
        let mut file_count = 0u64;
        let mut dir_count = 0u64;
        for child in &nodes[idx].children {
            size += child.size;
            if child.is_dir {
                dir_count += 1 + child.dir_count;
                file_count += child.file_count;
            } else {
                file_count += 1;
            }
        }
        nodes[idx].size = size;
        nodes[idx].file_count = file_count;
        nodes[idx].dir_count = dir_count;
        nodes[idx].sort_children();

        if let Some(parent_path) = nodes[idx].path.parent() {
            if let Some(&parent_idx) = path_to_idx.get(parent_path) {
                let node = std::mem::take(&mut nodes[idx]);
                nodes[parent_idx].children.push(node);
            }
        }
    }

    let root = &mut nodes[0];
    let mut size = 0u64;
    let mut file_count = 0u64;
    let mut dir_count = 0u64;
    for child in &root.children {
        size += child.size;
        if child.is_dir {
            dir_count += 1 + child.dir_count;
            file_count += child.file_count;
        } else {
            file_count += 1;
        }
    }
    root.size = size;
    root.file_count = file_count;
    root.dir_count = dir_count;
    root.sort_children();

    std::mem::take(&mut nodes[0])
}
