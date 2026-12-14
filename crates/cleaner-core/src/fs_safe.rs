use anyhow::{bail, Context, Result};
use std::collections::HashMap;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;

/// Ensure `target` is strictly contained within `allowed_root` to prevent path traversal.
pub fn assert_safe_child(allowed_root: &Path, target: &Path) -> Result<()> {
    let norm_root = normalize_lexical(allowed_root);
    let norm_target = normalize_lexical(target);
    #[cfg(windows)]
    {
        let root_str = norm_root
            .to_string_lossy()
            .replace('\\', "/")
            .to_ascii_lowercase();
        let target_str = norm_target
            .to_string_lossy()
            .replace('\\', "/")
            .to_ascii_lowercase();
        let prefix = if root_str.ends_with('/') {
            root_str.clone()
        } else {
            format!("{root_str}/")
        };
        if !target_str.starts_with(&prefix) || target_str == root_str {
            bail!(
                "Path traversal detected: {:?} is not strictly inside {:?}",
                norm_target,
                norm_root
            );
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        if !norm_target.starts_with(&norm_root) || norm_target == norm_root {
            bail!(
                "Path traversal detected: {:?} is not strictly inside {:?}",
                norm_target,
                norm_root
            );
        }
        Ok(())
    }
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let raw = path.to_string_lossy();
    let stripped: std::borrow::Cow<'_, str> = if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        std::borrow::Cow::Owned(format!(r"\\{rest}"))
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        std::borrow::Cow::Borrowed(rest)
    } else {
        raw
    };
    let mut out = PathBuf::new();
    for comp in Path::new(stripped.as_ref()).components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            c => out.push(c.as_os_str()),
        }
    }
    out
}

/// Detect whether a path resides on an external/removable mountpoint or Windows drive root.
pub fn extract_external_mountpoint(path: &Path) -> Option<PathBuf> {
    let s = path.to_string_lossy();
    // macOS /Volumes/<vol> and Linux /mnt/<vol>
    for prefix in ["/Volumes/", "/mnt/"] {
        if let Some(rest) = s.strip_prefix(prefix) {
            if let Some(vol) = rest.split('/').next().filter(|v| !v.is_empty()) {
                return Some(PathBuf::from(format!("{prefix}{vol}")));
            }
        }
    }
    // Linux udisks2 /run/media/<user>/<vol> and /media/<user>/<vol> (or /media/<vol>)
    for prefix in ["/run/media/", "/media/"] {
        if let Some(rest) = s.strip_prefix(prefix) {
            let mut segs = rest.split('/').filter(|v| !v.is_empty());
            if let Some(first) = segs.next() {
                if prefix == "/run/media/" {
                    if let Some(vol) = segs.next() {
                        return Some(PathBuf::from(format!("{prefix}{first}/{vol}")));
                    }
                }
                return Some(PathBuf::from(format!("{prefix}{first}")));
            }
        }
    }
    // Windows drive root (`D:\...` or `D:/...`) or UNC share (`\\server\share`)
    let bytes = s.as_bytes();
    if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
    {
        let drive = (bytes[0] as char).to_ascii_uppercase();
        return Some(PathBuf::from(format!("{drive}:\\")));
    }
    if let Some(rest) = s.strip_prefix("\\\\") {
        let mut parts = rest.split('\\').filter(|v| !v.is_empty());
        if let (Some(server), Some(share)) = (parts.next(), parts.next()) {
            return Some(PathBuf::from(format!("\\\\{server}\\{share}")));
        }
    }
    None
}

/// Check whether a mountpoint exists and is stat-accessible.
pub fn is_mountpoint_accessible(mountpoint: &Path) -> bool {
    fs::metadata(mountpoint).is_ok()
}

/// Deterministic single-threaded directory traversal per target (avoids macOS EMFILE when
/// outer scanner runs targets in parallel). Adjusts sparse files (>16MB) to physical disk blocks.
pub fn get_dir_size(dir: &Path) -> u64 {
    DirSizeCache::new().entry_size(dir)
}

fn physical_or_logical_size_from_meta(meta: &fs::Metadata) -> u64 {
    let logical = meta.len();
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // For sparse files (e.g. VM disk images), report actual allocated blocks on disk.
        let physical = meta.blocks().saturating_mul(512);
        if logical > 16 * 1024 * 1024 && physical < logical {
            return physical;
        }
    }
    logical
}

fn meta_mtime_ms(meta: &fs::Metadata) -> Option<u64> {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
}

fn path_key_string(path: &Path) -> String {
    let norm = normalize_lexical(path);
    let mut s = norm.to_string_lossy().replace('\\', "/");
    while s.len() > 1 && s.ends_with('/') {
        // Keep Windows drive root like `c:/` intact
        let bytes = s.as_bytes();
        if bytes.len() == 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            break;
        }
        s.pop();
    }
    if cfg!(windows) || is_windows_drive_prefix(&s) {
        s.to_ascii_lowercase()
    } else {
        s
    }
}

fn is_windows_drive_prefix(s: &str) -> bool {
    let bytes = s.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

pub fn normalized_path_depth(path: &Path) -> usize {
    path_key_string(path)
        .split('/')
        .filter(|s| !s.is_empty())
        .count()
}

pub(crate) fn is_os_metadata_name(name: &str) -> bool {
    matches!(name, ".DS_Store" | "Thumbs.db" | "desktop.ini")
}

fn is_os_metadata_file(name: &std::ffi::OsStr) -> bool {
    name.to_str().is_some_and(is_os_metadata_name)
}

/// Return true if `candidate` is equal to `ancestor` or strictly nested inside `ancestor`.
/// Handles Unix and Windows paths (including case-insensitive Windows drive paths) without
/// mistaking sibling prefixes like `/tmp/foo` and `/tmp/foobar`.
pub fn is_same_or_descendant(candidate: &Path, ancestor: &Path) -> bool {
    let cand = path_key_string(candidate);
    let anc = path_key_string(ancestor);
    if cand == anc {
        return true;
    }
    if anc == "/" || (anc.len() == 3 && is_windows_drive_prefix(&anc) && anc.ends_with('/')) {
        return cand.starts_with(&anc);
    }
    cand.strip_prefix(&anc)
        .is_some_and(|rest| rest.starts_with('/'))
}

/// Deduplicate exact and nested paths, keeping only top-most (shallowest) roots so summing
/// their recursive sizes never double-counts overlapping subdirectories.
pub fn deduplicate_nested_paths(paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut keyed: Vec<(usize, String, PathBuf)> = paths
        .iter()
        .map(|p| {
            let key = path_key_string(p);
            let depth = key.split('/').filter(|s| !s.is_empty()).count();
            (depth, key, p.clone())
        })
        .collect();
    keyed.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

    let mut kept: Vec<PathBuf> = Vec::new();
    for (_, _, p) in keyed {
        if kept.iter().any(|anc| is_same_or_descendant(&p, anc)) {
            continue;
        }
        kept.push(p);
    }
    kept
}

#[derive(Debug, Clone, Copy, Default)]
pub struct DirStats {
    pub size_bytes: u64,
    /// Latest file modification timestamp (ms) anywhere inside the directory subtree.
    pub latest_file_mtime_ms: Option<u64>,
}

/// Single-pass directory tree size and mtime cache.
///
/// Walks each deduplicated root directory at most once using iterative post-order DFS,
/// storing per-directory recursive sizes and newest-file timestamps so subsequent lookups
/// for subdirectories and parent `disk_usage_bytes` are O(1) with zero extra filesystem I/O.
#[derive(Debug, Default)]
pub struct DirSizeCache {
    dir_stats: HashMap<String, DirStats>,
    indexed_roots: Vec<PathBuf>,
    dir_visits: usize,
}

struct WalkFrame {
    path: PathBuf,
    key: String,
    children: Vec<String>,
    own_size: u64,
    own_max_mtime_ms: Option<u64>,
    expanded: bool,
}

impl DirSizeCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of directories read via `fs::read_dir` across the lifetime of this cache.
    pub fn dir_visits(&self) -> usize {
        self.dir_visits
    }

    fn is_covered(&self, path: &Path) -> bool {
        self.indexed_roots
            .iter()
            .any(|root| is_same_or_descendant(path, root))
    }

    /// Index a single directory tree in one iterative post-order pass.
    pub fn index_root(&mut self, root: &Path) {
        let Ok(meta) = fs::symlink_metadata(root) else {
            return;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() || self.is_covered(root) {
            return;
        }
        let root_key = path_key_string(root);
        if self.dir_stats.contains_key(&root_key) {
            self.indexed_roots.push(root.to_path_buf());
            return;
        }

        let mut stack = vec![WalkFrame {
            path: root.to_path_buf(),
            key: root_key,
            children: Vec::new(),
            own_size: 0,
            own_max_mtime_ms: None,
            expanded: false,
        }];

        while let Some(mut frame) = stack.pop() {
            if !frame.expanded {
                self.dir_visits += 1;
                let mut child_dirs = Vec::new();
                if let Ok(entries) = fs::read_dir(&frame.path) {
                    for entry in entries.flatten() {
                        let Ok(ft) = entry.file_type() else {
                            continue;
                        };
                        let p = entry.path();
                        if ft.is_symlink() {
                            if let Ok(meta) = fs::symlink_metadata(&p) {
                                frame.own_size = frame.own_size.saturating_add(meta.len());
                            }
                        } else if ft.is_dir() {
                            let ck = path_key_string(&p);
                            let already_indexed = self.dir_stats.contains_key(&ck);
                            frame.children.push(ck);
                            if !already_indexed {
                                child_dirs.push(p);
                            }
                        } else if let Ok(meta) = fs::symlink_metadata(&p) {
                            frame.own_size = frame
                                .own_size
                                .saturating_add(physical_or_logical_size_from_meta(&meta));
                            if !is_os_metadata_file(&entry.file_name()) {
                                if let Some(ts) = meta_mtime_ms(&meta) {
                                    frame.own_max_mtime_ms = Some(
                                        frame.own_max_mtime_ms.map_or(ts, |prev| prev.max(ts)),
                                    );
                                }
                            }
                        }
                    }
                }
                frame.expanded = true;
                stack.push(frame);
                for child_path in child_dirs {
                    let ck = path_key_string(&child_path);
                    stack.push(WalkFrame {
                        path: child_path,
                        key: ck,
                        children: Vec::new(),
                        own_size: 0,
                        own_max_mtime_ms: None,
                        expanded: false,
                    });
                }
            } else {
                let mut total_size = frame.own_size;
                let mut max_mtime = frame.own_max_mtime_ms;
                for ck in &frame.children {
                    if let Some(cs) = self.dir_stats.get(ck) {
                        total_size = total_size.saturating_add(cs.size_bytes);
                        if let Some(ts) = cs.latest_file_mtime_ms {
                            max_mtime = Some(max_mtime.map_or(ts, |prev| prev.max(ts)));
                        }
                    }
                }
                self.dir_stats.insert(
                    frame.key,
                    DirStats {
                        size_bytes: total_size,
                        latest_file_mtime_ms: max_mtime,
                    },
                );
            }
        }

        self.indexed_roots.push(root.to_path_buf());
    }

    /// Deduplicate nested roots and index each unique existing root at most once.
    pub fn index_roots(&mut self, roots: &[PathBuf]) -> Vec<PathBuf> {
        let deduped = deduplicate_nested_paths(roots);
        for root in &deduped {
            self.index_root(root);
        }
        deduped
    }

    /// Return the recursive size of a file, symlink, or directory without redundant traversals.
    pub fn entry_size(&mut self, path: &Path) -> u64 {
        let Ok(meta) = fs::symlink_metadata(path) else {
            return 0;
        };
        if meta.file_type().is_symlink() {
            return meta.len();
        }
        if !meta.is_dir() {
            return physical_or_logical_size_from_meta(&meta);
        }
        let key = path_key_string(path);
        if let Some(stats) = self.dir_stats.get(&key) {
            return stats.size_bytes;
        }
        if self.is_covered(path) {
            return 0;
        }
        self.index_root(path);
        self.dir_stats.get(&key).map(|s| s.size_bytes).unwrap_or(0)
    }

    /// Return the effective last-modification timestamp (ms): for directories containing files,
    /// returns the newest descendant file mtime so active nested edits are always protected;
    /// otherwise falls back to the entry's own mtime.
    pub fn effective_mtime_ms(&mut self, path: &Path, fallback_ms: u64) -> u64 {
        let Ok(meta) = fs::symlink_metadata(path) else {
            return fallback_ms;
        };
        if meta.is_dir() && !meta.file_type().is_symlink() {
            let key = path_key_string(path);
            if !self.dir_stats.contains_key(&key) && !self.is_covered(path) {
                self.index_root(path);
            }
            if let Some(ts) = self
                .dir_stats
                .get(&key)
                .and_then(|s| s.latest_file_mtime_ms)
            {
                return ts;
            }
        }
        meta_mtime_ms(&meta).unwrap_or(fallback_ms)
    }

    /// Compute total disk usage across `roots` after deduplicating nested paths so overlapping
    /// parent/child roots are never double-counted or re-traversed.
    pub fn total_usage_bytes(&mut self, roots: &[PathBuf]) -> u64 {
        let deduped = self.index_roots(roots);
        deduped.iter().map(|r| self.entry_size(r)).sum()
    }
}

pub fn get_file_size(path: &Path) -> u64 {
    fs::symlink_metadata(path).map(|m| m.len()).unwrap_or(0)
}

pub fn safe_mtime_ms(path: &Path, fallback_ms: u64) -> u64 {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(fallback_ms)
}

pub fn safe_atime_ms(path: &Path, fallback_ms: u64) -> u64 {
    fs::metadata(path)
        .and_then(|m| m.accessed())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or_else(|| safe_mtime_ms(path, fallback_ms))
}

/// Safely move a file or directory across partitions: rename first, falling back to
/// recursive copy + verify + delete when EXDEV occurs.
pub fn safe_move(src: &Path, dest: &Path) -> Result<()> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create parent dir {:?}", parent))?;
    }

    match fs::rename(src, dest) {
        Ok(()) => Ok(()),
        Err(err) if is_cross_device_error(&err) => {
            copy_recursive(src, dest)?;
            if !dest.exists() {
                bail!("cross-device copy verification failed for {:?}", dest);
            }
            remove_path(src)?;
            Ok(())
        }
        Err(err) => Err(err).with_context(|| format!("failed to move {:?} -> {:?}", src, dest)),
    }
}

fn is_cross_device_error(err: &std::io::Error) -> bool {
    #[cfg(unix)]
    if matches!(err.raw_os_error(), Some(18)) {
        return true;
    }
    #[cfg(windows)]
    if matches!(err.raw_os_error(), Some(17)) {
        return true;
    }
    err.kind() == std::io::ErrorKind::CrossesDevices
}

pub fn copy_recursive(src: &Path, dest: &Path) -> Result<()> {
    let meta =
        fs::symlink_metadata(src).with_context(|| format!("failed to stat source {:?}", src))?;
    if meta.is_dir() {
        fs::create_dir_all(dest)?;
        for entry in fs::read_dir(src)? {
            let entry = entry?;
            let child_src = entry.path();
            let child_dest = dest.join(entry.file_name());
            copy_recursive(&child_src, &child_dest)?;
        }
    } else if meta.file_type().is_symlink() {
        let target = fs::read_link(src)?;
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, dest)?;
        #[cfg(windows)]
        {
            let _ = target;
            if fs::metadata(src).map(|m| m.is_dir()).unwrap_or(false) {
                fs::create_dir_all(dest)?;
                for entry in fs::read_dir(src)? {
                    let entry = entry?;
                    copy_recursive(&entry.path(), &dest.join(entry.file_name()))?;
                }
            } else if src.exists() {
                if let Some(parent) = dest.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::copy(src, dest)?;
            }
        }
    } else {
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::copy(src, dest)?;
    }
    Ok(())
}

#[cfg(windows)]
#[allow(clippy::permissions_set_readonly_false)]
fn clear_readonly_recursive(path: &Path) {
    let mut stack = vec![path.to_path_buf()];
    while let Some(cur) = stack.pop() {
        let Ok(meta) = fs::symlink_metadata(&cur) else {
            continue;
        };
        let mut perms = meta.permissions();
        if perms.readonly() {
            perms.set_readonly(false);
            let _ = fs::set_permissions(&cur, perms);
        }
        if meta.is_dir() && !meta.file_type().is_symlink() {
            if let Ok(entries) = fs::read_dir(&cur) {
                for entry in entries.flatten() {
                    stack.push(entry.path());
                }
            }
        }
    }
}

pub fn remove_path(path: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(path)?;
    #[cfg(windows)]
    {
        let attempt = || -> std::io::Result<()> {
            if meta.file_type().is_symlink() {
                if path.is_dir() {
                    fs::remove_dir(path)
                } else {
                    fs::remove_file(path)
                }
            } else if meta.is_dir() {
                fs::remove_dir_all(path)
            } else {
                fs::remove_file(path)
            }
        };
        match attempt() {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
                clear_readonly_recursive(path);
                attempt()?;
                Ok(())
            }
            Err(err) => Err(err.into()),
        }
    }
    #[cfg(not(windows))]
    {
        if meta.is_dir() {
            fs::remove_dir_all(path)?;
        } else {
            fs::remove_file(path)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, SystemTime};
    use tempfile::TempDir;

    #[test]
    fn test_is_same_or_descendant_and_deduplicate_nested_paths() {
        assert!(is_same_or_descendant(
            Path::new("/tmp/app/cache"),
            Path::new("/tmp/app")
        ));
        assert!(is_same_or_descendant(
            Path::new("/tmp/app"),
            Path::new("/tmp/app")
        ));
        // Sibling prefix must NOT be treated as descendant
        assert!(!is_same_or_descendant(
            Path::new("/tmp/app-extra"),
            Path::new("/tmp/app")
        ));
        // Windows case-insensitive & slash normalization
        assert!(is_same_or_descendant(
            Path::new(r"C:\Users\Alice\AppData\Local\Cursor\Cache"),
            Path::new("c:/users/alice/appdata/local/cursor")
        ));
        assert!(!is_same_or_descendant(
            Path::new(r"C:\Users\Alice\AppData\Local\Cursor2"),
            Path::new(r"C:\Users\Alice\AppData\Local\Cursor")
        ));

        let deduped = deduplicate_nested_paths(&[
            PathBuf::from("/home/u/AppData/Local/Cursor/Cache"),
            PathBuf::from("/home/u/AppData/Local/Cursor/logs"),
            PathBuf::from("/home/u/AppData/Local/Cursor"),
            PathBuf::from("/home/u/.cursor"),
            PathBuf::from("/home/u/.cursor/projects"),
        ]);
        assert_eq!(deduped.len(), 2);
        assert!(deduped.contains(&PathBuf::from("/home/u/AppData/Local/Cursor")));
        assert!(deduped.contains(&PathBuf::from("/home/u/.cursor")));
    }

    #[test]
    fn test_dir_size_cache_single_pass_no_double_counting_and_effective_mtime() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("agent");
        let sub_a = root.join("sub_a");
        let sub_a_nested = sub_a.join("nested");
        let sub_b = root.join("sub_b");
        fs::create_dir_all(&sub_a_nested).unwrap();
        fs::create_dir_all(&sub_b).unwrap();

        let f1 = sub_a.join("a.bin");
        let f2 = sub_a_nested.join("n.bin");
        let f3 = sub_b.join("b.bin");
        fs::write(&f1, vec![1u8; 100]).unwrap();
        fs::write(&f2, vec![2u8; 250]).unwrap();
        fs::write(&f3, vec![3u8; 400]).unwrap();

        // Set f1 and f2 to old mtime (72h ago), keep f3 recent
        let old_time = SystemTime::now() - Duration::from_secs(72 * 3600);
        fs::OpenOptions::new()
            .write(true)
            .open(&f1)
            .unwrap()
            .set_modified(old_time)
            .unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&f2)
            .unwrap()
            .set_modified(old_time)
            .unwrap();

        let mut cache = DirSizeCache::new();
        // Pass overlapping root + children; must walk each dir exactly once and NOT double-count
        let usage = cache.total_usage_bytes(&[root.clone(), sub_a.clone(), sub_a_nested.clone()]);
        assert_eq!(usage, 750);
        let visits_after_index = cache.dir_visits();
        assert_eq!(visits_after_index, 4); // agent, sub_a, sub_a/nested, sub_b

        // Subsequent queries on root and subdirs must be O(1) cache hits (0 additional dir visits)
        assert_eq!(cache.entry_size(&root), 750);
        assert_eq!(cache.entry_size(&sub_a), 350);
        assert_eq!(cache.entry_size(&sub_a_nested), 250);
        assert_eq!(cache.entry_size(&sub_b), 400);
        assert_eq!(cache.entry_size(&root.join("missing")), 0);
        assert_eq!(cache.dir_visits(), visits_after_index);

        // Effective mtime reflects oldest/newest file inside each subdir
        let now_ms = crate::types::current_time_ms();
        let mtime_a = cache.effective_mtime_ms(&sub_a, now_ms);
        let mtime_b = cache.effective_mtime_ms(&sub_b, now_ms);
        assert!(now_ms.saturating_sub(mtime_a) >= 48 * 3_600_000);
        assert!(now_ms.saturating_sub(mtime_b) < 3_600_000);
        assert_eq!(cache.dir_visits(), visits_after_index);
    }

    #[test]
    fn test_dir_size_cache_child_then_parent_reuses_indexed_child() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("root");
        let child = root.join("child");
        fs::create_dir_all(&child).unwrap();
        fs::write(child.join("c.bin"), vec![0u8; 128]).unwrap();
        fs::write(root.join("r.bin"), vec![0u8; 64]).unwrap();

        let mut cache = DirSizeCache::new();
        assert_eq!(cache.entry_size(&child), 128);
        assert_eq!(cache.dir_visits(), 1);

        assert_eq!(cache.entry_size(&root), 192);
        // Must only read `root` (1 more visit), reusing already-indexed `child`!
        assert_eq!(cache.dir_visits(), 2);
    }

    #[test]
    fn test_dir_size_cache_ignores_ds_store_mtime_and_symlink_roots() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("stale_dir");
        fs::create_dir_all(&dir).unwrap();

        let old_file = dir.join("old.dat");
        fs::write(&old_file, vec![1u8; 200]).unwrap();
        let old_time = SystemTime::now() - Duration::from_secs(72 * 3600);
        fs::OpenOptions::new()
            .write(true)
            .open(&old_file)
            .unwrap()
            .set_modified(old_time)
            .unwrap();

        // Fresh .DS_Store touched by Finder must NOT make stale_dir appear recently modified
        fs::write(dir.join(".DS_Store"), vec![0u8; 16]).unwrap();

        let mut cache = DirSizeCache::new();
        assert_eq!(cache.entry_size(&dir), 216);
        let now_ms = crate::types::current_time_ms();
        let eff = cache.effective_mtime_ms(&dir, now_ms);
        assert!(now_ms.saturating_sub(eff) >= 48 * 3_600_000);

        // Symlinked root must not be walked recursively
        #[cfg(unix)]
        {
            let link = tmp.path().join("link_to_stale");
            std::os::unix::fs::symlink(&dir, &link).unwrap();
            let visits_before = cache.dir_visits();
            cache.index_root(&link);
            assert_eq!(cache.dir_visits(), visits_before);
        }
    }
}
