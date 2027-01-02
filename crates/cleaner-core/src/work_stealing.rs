use crate::fs_safe::{is_os_metadata_name, path_key_string, DirSizeCache, DirStats};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// Optimal bounded worker concurrency for directory scanning (4 workers avoids APFS
/// metadata lock contention while keeping all cores saturated on large subtrees).
pub const DEFAULT_SCAN_CONCURRENCY: usize = 4;

/// Default throttle interval (140 ms) matching the progressive streaming UI pattern (~7 updates/sec).
pub const DEFAULT_STREAM_INTERVAL_MS: u64 = 140;

/// Byte threshold for triggering a producer-side throttle clock check.
const BYTE_FLUSH_THRESHOLD: u64 = 16 * 1024 * 1024;
/// Directory count threshold for triggering a producer-side throttle clock check.
const DIR_FLUSH_THRESHOLD: usize = 16;
/// Cooldown (in visited directories) before re-checking shared queue pressure when saturated.
const SHARE_COOLDOWN_DIRS: usize = 8;

/// Single directory entry read by `read_dir_bulk` (macOS `getattrlistbulk` or cross-platform fallback).
#[derive(Debug)]
pub struct BulkDirEntry {
    pub name: String,
    pub path: PathBuf,
    pub is_dir: bool,
    pub is_regular_file: bool,
    pub is_symlink: bool,
    pub size_bytes: u64,
    pub mtime_ms: Option<u64>,
    pub dev: u64,
    pub ino: u64,
    pub link_count: u32,
}

#[cfg(target_os = "macos")]
mod macos_bulk {
    use super::BulkDirEntry;
    use std::ffi::{CStr, CString, OsStr};
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    const ATTR_BIT_MAP_COUNT: u16 = 5;
    const ATTR_CMN_NAME: u32 = 0x0000_0001;
    const ATTR_CMN_DEVID: u32 = 0x0000_0002;
    const ATTR_CMN_OBJTYPE: u32 = 0x0000_0008;
    const ATTR_CMN_MODTIME: u32 = 0x0000_0400;
    const ATTR_CMN_FILEID: u32 = 0x0200_0000;
    const ATTR_CMN_RETURNED_ATTRS: u32 = 0x8000_0000;

    const ATTR_FILE_LINKCOUNT: u32 = 0x0000_0001;
    const ATTR_FILE_TOTALSIZE: u32 = 0x0000_0002;
    const ATTR_FILE_ALLOCSIZE: u32 = 0x0000_0004;

    const VREG: u32 = 1;
    const VDIR: u32 = 2;
    const VLNK: u32 = 5;

    const BULK_BUFFER_SIZE: usize = 256 * 1024;

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct AttrList {
        bitmapcount: u16,
        reserved: u16,
        commonattr: u32,
        volattr: u32,
        dirattr: u32,
        fileattr: u32,
        forkattr: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct AttributeSet {
        commonattr: u32,
        volattr: u32,
        dirattr: u32,
        fileattr: u32,
        forkattr: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct AttrReference {
        attr_dataoffset: i32,
        attr_length: u32,
    }

    extern "C" {
        fn getattrlistbulk(
            dirfd: libc::c_int,
            alist: *mut AttrList,
            attribute_buffer: *mut libc::c_void,
            buffer_size: libc::size_t,
            options: u64,
        ) -> libc::c_int;
    }

    struct FdGuard(libc::c_int);
    impl Drop for FdGuard {
        fn drop(&mut self) {
            if self.0 >= 0 {
                unsafe {
                    libc::close(self.0);
                }
            }
        }
    }

    /// Read all direct children of `dir` using macOS `getattrlistbulk` (one syscall per 256 KiB batch).
    pub fn read_dir_bulk_macos(dir: &Path) -> std::io::Result<Vec<BulkDirEntry>> {
        let c_path = CString::new(dir.as_os_str().as_bytes())
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "interior NUL"))?;

        let fd = unsafe {
            libc::open(
                c_path.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
            )
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let _guard = FdGuard(fd);

        let mut attr_list = AttrList {
            bitmapcount: ATTR_BIT_MAP_COUNT,
            reserved: 0,
            commonattr: ATTR_CMN_RETURNED_ATTRS
                | ATTR_CMN_NAME
                | ATTR_CMN_DEVID
                | ATTR_CMN_OBJTYPE
                | ATTR_CMN_MODTIME
                | ATTR_CMN_FILEID,
            volattr: 0,
            dirattr: 0,
            fileattr: ATTR_FILE_LINKCOUNT | ATTR_FILE_TOTALSIZE | ATTR_FILE_ALLOCSIZE,
            forkattr: 0,
        };

        // 8-byte aligned heap buffer for bulk results.
        let mut buf: Vec<u64> = vec![0u64; BULK_BUFFER_SIZE / 8];
        let buf_ptr = buf.as_mut_ptr() as *mut u8;
        let buf_len = buf.len() * 8;

        let mut entries = Vec::new();

        loop {
            let count = unsafe {
                getattrlistbulk(
                    fd,
                    &mut attr_list as *mut AttrList,
                    buf_ptr as *mut libc::c_void,
                    buf_len,
                    0,
                )
            };
            if count == 0 {
                break;
            }
            if count < 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                return Err(err);
            }

            let mut cursor: usize = 0;
            for _ in 0..count {
                if cursor + 4 > buf_len {
                    break;
                }
                let entry_len =
                    unsafe { std::ptr::read_unaligned(buf_ptr.add(cursor) as *const u32) } as usize;
                if entry_len < 4 + std::mem::size_of::<AttributeSet>()
                    || cursor + entry_len > buf_len
                {
                    break;
                }
                let entry_end = cursor + entry_len;
                let mut field = cursor + 4;

                let returned =
                    unsafe { std::ptr::read_unaligned(buf_ptr.add(field) as *const AttributeSet) };
                field += std::mem::size_of::<AttributeSet>();

                let mut name_bytes: Option<&[u8]> = None;
                if (returned.commonattr & ATTR_CMN_NAME) != 0 {
                    if field + std::mem::size_of::<AttrReference>() > entry_end {
                        cursor = entry_end;
                        continue;
                    }
                    let attr_ref = unsafe {
                        std::ptr::read_unaligned(buf_ptr.add(field) as *const AttrReference)
                    };
                    let name_start = (field as isize) + (attr_ref.attr_dataoffset as isize);
                    if name_start >= cursor as isize && (name_start as usize) < entry_end {
                        let cstr_slice = unsafe {
                            std::slice::from_raw_parts(
                                buf_ptr.add(name_start as usize),
                                entry_end - (name_start as usize),
                            )
                        };
                        if let Some(nul_pos) = cstr_slice.iter().position(|&b| b == 0) {
                            name_bytes = Some(&cstr_slice[..nul_pos]);
                        } else if let Ok(cstr) = CStr::from_bytes_until_nul(cstr_slice) {
                            name_bytes = Some(cstr.to_bytes());
                        }
                    }
                    field += std::mem::size_of::<AttrReference>();
                }

                let mut dev: u64 = 0;
                if (returned.commonattr & ATTR_CMN_DEVID) != 0 {
                    if field + std::mem::size_of::<libc::dev_t>() <= entry_end {
                        let d = unsafe {
                            std::ptr::read_unaligned(buf_ptr.add(field) as *const libc::dev_t)
                        };
                        dev = d as u64;
                    }
                    field += std::mem::size_of::<libc::dev_t>();
                }

                let mut obj_type: u32 = 0;
                if (returned.commonattr & ATTR_CMN_OBJTYPE) != 0 {
                    if field + 4 <= entry_end {
                        obj_type =
                            unsafe { std::ptr::read_unaligned(buf_ptr.add(field) as *const u32) };
                    }
                    field += 4;
                }

                let mut mtime_ms: Option<u64> = None;
                if (returned.commonattr & ATTR_CMN_MODTIME) != 0 {
                    if field + std::mem::size_of::<libc::timespec>() <= entry_end {
                        let ts = unsafe {
                            std::ptr::read_unaligned(buf_ptr.add(field) as *const libc::timespec)
                        };
                        if ts.tv_sec >= 0 {
                            let secs_ms = (ts.tv_sec as u64).saturating_mul(1000);
                            let nsec_ms = (ts.tv_nsec.max(0) as u64) / 1_000_000;
                            mtime_ms = Some(secs_ms.saturating_add(nsec_ms));
                        }
                    }
                    field += std::mem::size_of::<libc::timespec>();
                }

                let mut ino: u64 = 0;
                if (returned.commonattr & ATTR_CMN_FILEID) != 0 {
                    if field + 8 <= entry_end {
                        ino = unsafe { std::ptr::read_unaligned(buf_ptr.add(field) as *const u64) };
                    }
                    field += 8;
                }

                let mut link_count: u32 = 1;
                if (returned.fileattr & ATTR_FILE_LINKCOUNT) != 0 {
                    if field + 4 <= entry_end {
                        link_count =
                            unsafe { std::ptr::read_unaligned(buf_ptr.add(field) as *const u32) };
                    }
                    field += 4;
                }

                let mut total_size: u64 = 0;
                if (returned.fileattr & ATTR_FILE_TOTALSIZE) != 0 {
                    if field + std::mem::size_of::<libc::off_t>() <= entry_end {
                        let sz = unsafe {
                            std::ptr::read_unaligned(buf_ptr.add(field) as *const libc::off_t)
                        };
                        total_size = sz.max(0) as u64;
                    }
                    field += std::mem::size_of::<libc::off_t>();
                }

                let mut alloc_size: u64 = 0;
                if (returned.fileattr & ATTR_FILE_ALLOCSIZE) != 0 {
                    if field + std::mem::size_of::<libc::off_t>() <= entry_end {
                        let sz = unsafe {
                            std::ptr::read_unaligned(buf_ptr.add(field) as *const libc::off_t)
                        };
                        alloc_size = sz.max(0) as u64;
                    }
                    let _ = field + std::mem::size_of::<libc::off_t>();
                }

                if let Some(raw_name) = name_bytes {
                    if !raw_name.is_empty() && raw_name != b"." && raw_name != b".." {
                        let os_name = OsStr::from_bytes(raw_name);
                        let name_str = os_name.to_string_lossy().into_owned();
                        let path = dir.join(os_name);
                        let is_dir = obj_type == VDIR;
                        let is_regular_file = obj_type == VREG;
                        let is_symlink = obj_type == VLNK;
                        let size_bytes = if is_regular_file {
                            // Adjust sparse files (>16 MB) to actual allocated disk size, matching fs_safe.rs
                            if total_size > 16 * 1024 * 1024 && alloc_size < total_size {
                                alloc_size
                            } else {
                                total_size
                            }
                        } else if is_symlink {
                            std::fs::symlink_metadata(&path)
                                .map(|m| m.len())
                                .unwrap_or(0)
                        } else {
                            0
                        };
                        entries.push(BulkDirEntry {
                            name: name_str,
                            path,
                            is_dir,
                            is_regular_file,
                            is_symlink,
                            size_bytes,
                            mtime_ms,
                            dev,
                            ino,
                            link_count,
                        });
                    }
                }

                cursor = entry_end;
            }
        }

        Ok(entries)
    }
}

/// Cross-platform directory batch read (uses macOS `getattrlistbulk`, standard `read_dir` elsewhere).
pub fn read_dir_bulk(dir: &Path) -> std::io::Result<Vec<BulkDirEntry>> {
    #[cfg(target_os = "macos")]
    {
        macos_bulk::read_dir_bulk_macos(dir)
    }
    #[cfg(not(target_os = "macos"))]
    {
        read_dir_fallback(dir)
    }
}

#[cfg(not(target_os = "macos"))]
fn read_dir_fallback(dir: &Path) -> std::io::Result<Vec<BulkDirEntry>> {
    use std::time::UNIX_EPOCH;
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir)?.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        let is_symlink = ft.is_symlink();
        let is_dir = !is_symlink && ft.is_dir();
        let is_regular_file = !is_symlink && ft.is_file();

        let (size_bytes, mtime_ms, dev, ino, link_count) = if is_symlink {
            let sz = std::fs::symlink_metadata(&path)
                .map(|m| m.len())
                .unwrap_or(0);
            (sz, None, 0, 0, 1)
        } else if is_regular_file {
            if let Ok(meta) = std::fs::symlink_metadata(&path) {
                let logical = meta.len();
                #[cfg(unix)]
                let (sz, d, i, lc) = {
                    use std::os::unix::fs::MetadataExt;
                    let physical = meta.blocks().saturating_mul(512);
                    let effective = if logical > 16 * 1024 * 1024 && physical < logical {
                        physical
                    } else {
                        logical
                    };
                    (effective, meta.dev(), meta.ino(), meta.nlink() as u32)
                };
                #[cfg(not(unix))]
                let (sz, d, i, lc) = (logical, 0u64, 0u64, 1u32);
                let mtime = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_millis() as u64);
                (sz, mtime, d, i, lc)
            } else {
                (0, None, 0, 0, 1)
            }
        } else {
            (0, None, 0, 0, 1)
        };

        out.push(BulkDirEntry {
            name,
            path,
            is_dir,
            is_regular_file,
            is_symlink,
            size_bytes,
            mtime_ms,
            dev,
            ino,
            link_count,
        });
    }
    Ok(out)
}

// MARK: - Generic Bounded Work-Stealing Pool (Local-First LIFO + Shallow-End Stealing)

struct PoolState<Item> {
    queue: VecDeque<Item>,
    active_items: usize,
    idle_workers: usize,
    spawned_workers: usize,
    input_closed: bool,
}

/// Bounded shared work-stealing pool.
///
/// Workers perform lock-free local LIFO DFS and only steal from the shallow end (bottom) of their
/// local stack when other workers are idle or the shared queue is shallow, with an 8-dir cooldown
/// on saturated hot paths. Strictly enforces single-direction non-nested locking.
pub struct WorkStealingPool<Item: Send> {
    worker_limit: usize,
    state: Mutex<PoolState<Item>>,
    cvar: Condvar,
    cancelled: Arc<AtomicBool>,
}

impl<Item: Send> WorkStealingPool<Item> {
    pub fn new(worker_limit: usize, cancelled: Arc<AtomicBool>) -> Self {
        Self {
            worker_limit: worker_limit.max(1),
            state: Mutex::new(PoolState {
                queue: VecDeque::new(),
                active_items: 0,
                idle_workers: 0,
                spawned_workers: 0,
                input_closed: false,
            }),
            cvar: Condvar::new(),
            cancelled,
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }

    /// Enqueue work items into the shared queue (never holds queue lock while invoking callbacks).
    pub fn enqueue(&self, items: Vec<Item>) {
        if items.is_empty() || self.is_cancelled() {
            return;
        }
        let mut st = self.state.lock().unwrap();
        let count = items.len();
        st.queue.extend(items);
        st.active_items += count;
        self.cvar.notify_all();
    }

    /// Seal the pool so idle workers exit once `active_items == 0`.
    pub fn finish_input(&self) {
        let mut st = self.state.lock().unwrap();
        st.input_closed = true;
        self.cvar.notify_all();
    }

    /// Run `initial_items` across up to `worker_limit` scoped threads while optionally executing
    /// `on_caller_thread` concurrently on the calling thread before joining all workers.
    pub fn run_scoped<FW, FC>(&self, initial_items: Vec<Item>, worker_fn: FW, on_caller_thread: FC)
    where
        FW: Fn(Item, &WorkStealingPool<Item>) + Send + Sync,
        FC: FnOnce(),
    {
        if initial_items.is_empty() || self.is_cancelled() {
            on_caller_thread();
            return;
        }
        let num_workers = self.worker_limit.min(initial_items.len().max(1));
        // Always allow scaling up to `worker_limit` so shallow-end stealing from even 1 giant root
        // immediately wakes all `worker_limit` threads!
        let spawn_count = self.worker_limit;
        {
            let mut st = self.state.lock().unwrap();
            let count = initial_items.len();
            st.queue.extend(initial_items);
            st.active_items += count;
            st.spawned_workers = spawn_count;
            st.input_closed = true;
        }
        let _ = num_workers;

        thread::scope(|s| {
            let worker_ref = &worker_fn;
            for _ in 0..spawn_count {
                let _ = thread::Builder::new()
                    .name("ac-scan-worker".to_string())
                    .spawn_scoped(s, move || {
                        self.run_loop(worker_ref);
                    });
            }
            on_caller_thread();
        });
    }

    /// Check whether other workers can accept stolen work (single brief lock, immediately released).
    fn needs_more_shared_work(&self) -> bool {
        if self.worker_limit <= 1 {
            return false;
        }
        let st = self.state.lock().unwrap();
        st.idle_workers > 0
            || st.spawned_workers < self.worker_limit
            || st.queue.len() < self.worker_limit * 2
    }

    /// Steal shallowest entries from the bottom of `local_stack` only when needed.
    /// Calls `make_items` OUTSIDE the shared queue lock to prevent nested locking.
    pub fn share_if_needed<Sub, F>(
        &self,
        local_stack: &mut Vec<Sub>,
        cooldown: &mut usize,
        force_check: bool,
        make_items: F,
    ) where
        F: FnOnce(Vec<Sub>) -> Vec<Item>,
    {
        if self.worker_limit <= 1 || local_stack.len() < 2 {
            return;
        }
        if !force_check && *cooldown > 0 {
            *cooldown -= 1;
            return;
        }
        if self.needs_more_shared_work() {
            *cooldown = 0;
            let share_count = (local_stack.len() / 2).clamp(1, self.worker_limit * 2);
            let stolen: Vec<Sub> = local_stack.drain(..share_count).collect();
            let items = make_items(stolen);
            self.enqueue(items);
        } else {
            *cooldown = SHARE_COOLDOWN_DIRS;
        }
    }

    fn run_loop<FW>(&self, worker_fn: &FW)
    where
        FW: Fn(Item, &WorkStealingPool<Item>) + Sync,
    {
        loop {
            let item = {
                let mut st = self.state.lock().unwrap();
                loop {
                    if self.is_cancelled() {
                        return;
                    }
                    if let Some(next) = st.queue.pop_front() {
                        break next;
                    }
                    if st.input_closed && st.active_items == 0 {
                        return;
                    }
                    st.idle_workers += 1;
                    let (guard, _) = self
                        .cvar
                        .wait_timeout(st, Duration::from_millis(50))
                        .unwrap();
                    st = guard;
                    st.idle_workers -= 1;
                }
            };

            worker_fn(item, self);

            let mut st = self.state.lock().unwrap();
            st.active_items = st.active_items.saturating_sub(1);
            if st.input_closed && st.active_items == 0 {
                self.cvar.notify_all();
            }
        }
    }
}

// MARK: - Parallel Directory Indexing Tree State

#[derive(Debug)]
pub(crate) struct RawDirNode {
    pub own_size: u64,
    pub own_max_mtime_ms: Option<u64>,
    pub children: Vec<String>,
}

struct GroupInner {
    remaining_tasks: usize,
    raw_nodes: HashMap<String, RawDirNode>,
    seen_hardlinks: HashSet<(u64, u64)>,
    last_report_at: Instant,
}

/// Shared state for one logical scan group (e.g. one AI Agent's deduplicated root directories).
pub(crate) struct AgentIndexGroup {
    pub agent_id: String,
    pub roots: Vec<PathBuf>,
    partial_bytes: AtomicU64,
    inner: Mutex<GroupInner>,
}

impl AgentIndexGroup {
    pub fn new(agent_id: String, roots: Vec<PathBuf>, initial_tasks: usize) -> Arc<Self> {
        Arc::new(Self {
            agent_id,
            roots,
            partial_bytes: AtomicU64::new(0),
            inner: Mutex::new(GroupInner {
                remaining_tasks: initial_tasks,
                raw_nodes: HashMap::new(),
                seen_hardlinks: HashSet::new(),
                last_report_at: Instant::now()
                    .checked_sub(Duration::from_millis(DEFAULT_STREAM_INTERVAL_MS))
                    .unwrap_or_else(Instant::now),
            }),
        })
    }

    pub fn add_spawned_tasks(&self, count: usize) {
        let mut guard = self.inner.lock().unwrap();
        guard.remaining_tasks += count;
    }

    pub fn claim_hardlink(&self, dev: u64, ino: u64) -> bool {
        let mut guard = self.inner.lock().unwrap();
        guard.seen_hardlinks.insert((dev, ino))
    }

    /// Add partial bytes atomically; returns `Some(new_total)` if throttle window has elapsed.
    pub fn record_partial_bytes(&self, delta: u64, interval: Duration) -> Option<u64> {
        if delta == 0 {
            return None;
        }
        let total = self.partial_bytes.fetch_add(delta, Ordering::Relaxed) + delta;
        let mut guard = self.inner.lock().unwrap();
        if interval.is_zero() || guard.last_report_at.elapsed() >= interval {
            guard.last_report_at = Instant::now();
            return Some(total);
        }
        None
    }

    /// Commit worker-local nodes & residual bytes, decrementing `remaining_tasks`.
    /// Returns `Some(DirSizeCache)` when the final task for this group finishes.
    pub fn complete_task(
        &self,
        local_nodes: Vec<(String, RawDirNode)>,
        remaining_delta: u64,
    ) -> Option<DirSizeCache> {
        if remaining_delta > 0 {
            self.partial_bytes
                .fetch_add(remaining_delta, Ordering::Relaxed);
        }
        let finished_nodes = {
            let mut guard = self.inner.lock().unwrap();
            for (k, v) in local_nodes {
                guard.raw_nodes.entry(k).or_insert(v);
            }
            guard.remaining_tasks = guard.remaining_tasks.saturating_sub(1);
            if guard.remaining_tasks == 0 {
                Some(std::mem::take(&mut guard.raw_nodes))
            } else {
                None
            }
        };

        finished_nodes.map(|raw_nodes| build_dir_size_cache(raw_nodes, &self.roots))
    }
}

/// Convert raw per-directory node records into a fully populated `DirSizeCache` in O(N) bottom-up pass.
pub(crate) fn build_dir_size_cache(
    raw_nodes: HashMap<String, RawDirNode>,
    indexed_roots: &[PathBuf],
) -> DirSizeCache {
    let dir_visits = raw_nodes.len();
    let mut stats: HashMap<String, DirStats> = HashMap::with_capacity(dir_visits);

    // Iterative post-order DFS over the in-memory adjacency graph (no filesystem I/O).
    let mut visited: HashSet<String> = HashSet::with_capacity(dir_visits);
    let mut stack: Vec<(String, bool)> = Vec::new();

    for key in raw_nodes.keys() {
        if visited.contains(key) {
            continue;
        }
        stack.push((key.clone(), false));
        while let Some((cur_key, expanded)) = stack.pop() {
            if expanded {
                if let Some(node) = raw_nodes.get(&cur_key) {
                    let mut total_size = node.own_size;
                    let mut max_mtime = node.own_max_mtime_ms;
                    for ck in &node.children {
                        if let Some(cs) = stats.get(ck) {
                            total_size = total_size.saturating_add(cs.size_bytes);
                            if let Some(ts) = cs.latest_file_mtime_ms {
                                max_mtime = Some(max_mtime.map_or(ts, |prev| prev.max(ts)));
                            }
                        }
                    }
                    stats.insert(
                        cur_key,
                        DirStats {
                            size_bytes: total_size,
                            latest_file_mtime_ms: max_mtime,
                        },
                    );
                }
            } else if visited.insert(cur_key.clone()) {
                stack.push((cur_key.clone(), true));
                if let Some(node) = raw_nodes.get(&cur_key) {
                    for ck in &node.children {
                        if raw_nodes.contains_key(ck) && !visited.contains(ck) {
                            stack.push((ck.clone(), false));
                        }
                    }
                }
            }
        }
    }

    DirSizeCache::from_precomputed(stats, indexed_roots.to_vec(), dir_visits)
}

/// Work item processed by the shared work-stealing pool during parallel directory indexing.
pub(crate) struct IndexWorkItem<M> {
    pub group: Arc<AgentIndexGroup>,
    pub meta: Arc<M>,
    pub dir: PathBuf,
}

/// Execute local-first LIFO DFS with shallow-end stealing for one `IndexWorkItem`.
pub(crate) fn process_index_work_item<M, FP, FC>(
    item: IndexWorkItem<M>,
    pool: &WorkStealingPool<IndexWorkItem<M>>,
    partial_interval: Duration,
    on_partial: &FP,
    on_group_done: &FC,
) where
    M: Send + Sync,
    FP: Fn(&str, u64),
    FC: Fn(Arc<M>, DirSizeCache),
{
    let group = item.group;
    let meta = item.meta;

    let mut local_stack: Vec<PathBuf> = vec![item.dir];
    let mut local_nodes: Vec<(String, RawDirNode)> = Vec::new();
    let mut unreported_delta: u64 = 0;
    let mut dirs_since_report_check: usize = 0;
    let mut share_cooldown: usize = 0;
    let mut last_local_report = Instant::now();
    let mut is_first_dir = true;

    while let Some(dir) = local_stack.pop() {
        if pool.is_cancelled() {
            return;
        }
        let was_first_dir = is_first_dir;
        is_first_dir = false;

        let dir_key = path_key_string(&dir);
        let mut own_size: u64 = 0;
        let mut own_max_mtime_ms: Option<u64> = None;
        let mut child_keys: Vec<String> = Vec::new();

        if let Ok(entries) = read_dir_bulk(&dir) {
            for entry in entries {
                if entry.is_symlink {
                    own_size = own_size.saturating_add(entry.size_bytes);
                } else if entry.is_dir {
                    child_keys.push(path_key_string(&entry.path));
                    local_stack.push(entry.path);
                } else if entry.is_regular_file {
                    if entry.link_count > 1
                        && entry.ino != 0
                        && !group.claim_hardlink(entry.dev, entry.ino)
                    {
                        continue;
                    }
                    own_size = own_size.saturating_add(entry.size_bytes);
                    if !is_os_metadata_name(&entry.name) {
                        if let Some(ts) = entry.mtime_ms {
                            own_max_mtime_ms =
                                Some(own_max_mtime_ms.map_or(ts, |prev| prev.max(ts)));
                        }
                    }
                }
            }
        }

        local_nodes.push((
            dir_key,
            RawDirNode {
                own_size,
                own_max_mtime_ms,
                children: child_keys,
            },
        ));

        if own_size > 0 {
            unreported_delta = unreported_delta.saturating_add(own_size);
            dirs_since_report_check += 1;
            if partial_interval.is_zero()
                || dirs_since_report_check >= DIR_FLUSH_THRESHOLD
                || unreported_delta >= BYTE_FLUSH_THRESHOLD
            {
                dirs_since_report_check = 0;
                if partial_interval.is_zero() || last_local_report.elapsed() >= partial_interval {
                    last_local_report = Instant::now();
                    let delta = unreported_delta;
                    unreported_delta = 0;
                    if let Some(snapshot) = group.record_partial_bytes(delta, partial_interval) {
                        if !pool.is_cancelled() {
                            on_partial(&group.agent_id, snapshot);
                        }
                    }
                }
            }
        }

        // Shallow-end stealing: lock group first (`remaining_tasks += k`) and unlock BEFORE
        // locking the shared queue inside `enqueue`.
        pool.share_if_needed(
            &mut local_stack,
            &mut share_cooldown,
            was_first_dir,
            |stolen| {
                group.add_spawned_tasks(stolen.len());
                stolen
                    .into_iter()
                    .map(|sub_dir| IndexWorkItem {
                        group: Arc::clone(&group),
                        meta: Arc::clone(&meta),
                        dir: sub_dir,
                    })
                    .collect()
            },
        );
    }

    if pool.is_cancelled() {
        return;
    }

    if unreported_delta > 0 {
        let delta = unreported_delta;
        unreported_delta = 0;
        if let Some(snapshot) = group.record_partial_bytes(delta, partial_interval) {
            if !pool.is_cancelled() {
                on_partial(&group.agent_id, snapshot);
            }
        }
    }

    if let Some(cache) = group.complete_task(local_nodes, unreported_delta) {
        if !pool.is_cancelled() {
            on_group_done(meta, cache);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn test_read_dir_bulk_and_work_stealing_matches_single_threaded_cache() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("big_agent");
        for i in 0..12 {
            let sub = root.join(format!("sub_{i}"));
            let deep = sub.join("deep/nested");
            fs::create_dir_all(&deep).unwrap();
            fs::write(sub.join("a.bin"), vec![1u8; 1024 * (i + 1)]).unwrap();
            fs::write(deep.join("b.bin"), vec![2u8; 512 * (i + 1)]).unwrap();
        }

        // Single-threaded baseline
        let mut baseline = DirSizeCache::new();
        let expected_total = baseline.entry_size(&root);
        assert!(expected_total > 0);

        // Work-stealing parallel index
        let group = AgentIndexGroup::new("test".to_string(), vec![root.clone()], 1);
        let result_slot: Arc<Mutex<Option<DirSizeCache>>> = Arc::new(Mutex::new(None));
        let result_slot_cb = Arc::clone(&result_slot);
        let partials = Arc::new(Mutex::new(Vec::<u64>::new()));
        let partials_cb = Arc::clone(&partials);

        let pool =
            WorkStealingPool::new(DEFAULT_SCAN_CONCURRENCY, Arc::new(AtomicBool::new(false)));
        pool.run_scoped(
            vec![IndexWorkItem {
                group,
                meta: Arc::new(()),
                dir: root.clone(),
            }],
            |item, pool| {
                process_index_work_item(
                    item,
                    pool,
                    Duration::ZERO,
                    &|_agent, bytes| {
                        partials_cb.lock().unwrap().push(bytes);
                    },
                    &|_meta, cache| {
                        *result_slot_cb.lock().unwrap() = Some(cache);
                    },
                );
            },
            || {},
        );

        let mut par_cache = result_slot.lock().unwrap().take().expect("cache produced");
        assert_eq!(par_cache.entry_size(&root), expected_total);
        for i in 0..12 {
            let sub = root.join(format!("sub_{i}"));
            assert_eq!(par_cache.entry_size(&sub), baseline.entry_size(&sub));
        }
        assert!(!partials.lock().unwrap().is_empty());
    }
}
