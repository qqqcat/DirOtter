use dirotter_core::{Node, NodeId, NodeStore, StringId};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::fs;
use std::io::{BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const SETTINGS_SCHEMA_VERSION: u32 = 1;
use std::sync::atomic::{AtomicU64, Ordering};
const TRANSIENT_STORAGE_MAX_AGE: Duration = Duration::from_secs(60 * 60 * 24);
const COMPACT_SNAPSHOT_HEADER: &[u8] = b"DFSNAP\x01";
static TEST_SESSION_COUNTER: AtomicU64 = AtomicU64::new(0);
static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageErrorKind {
    Io,
    Encode,
    Decode,
}

#[derive(Debug, Clone)]
pub struct StorageError {
    pub kind: StorageErrorKind,
    pub message: String,
}

impl StorageError {
    fn new(kind: StorageErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
}

impl fmt::Display for StorageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for StorageError {}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SettingsDocument {
    schema_version: u32,
    values: BTreeMap<String, String>,
}

impl Default for SettingsDocument {
    fn default() -> Self {
        Self {
            schema_version: SETTINGS_SCHEMA_VERSION,
            values: BTreeMap::new(),
        }
    }
}

#[derive(Serialize)]
struct SnapshotRef<'a> {
    nodes: &'a [Node],
    children: &'a HashMap<NodeId, Vec<NodeId>>,
    names: SnapshotNames<'a>,
    rc_tracker: &'a HashMap<StringId, usize>,
    top_file_ids: &'a [NodeId],
    top_dir_ids: &'a [NodeId],
}

struct SnapshotNames<'a>(&'a NodeStore);

impl Serialize for SnapshotNames<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.0.string_pool.iter().map(|name| name.as_str()))
    }
}

#[derive(Deserialize)]
struct SnapshotData {
    nodes: Vec<Node>,
    children: HashMap<NodeId, Vec<NodeId>>,
    names: Vec<String>,
    rc_tracker: HashMap<StringId, usize>,
    top_file_ids: Vec<NodeId>,
    top_dir_ids: Vec<NodeId>,
}

impl SnapshotData {
    fn into_store(self) -> Result<NodeStore, StorageError> {
        let mut store = NodeStore {
            path_index: HashMap::with_capacity(self.nodes.len()),
            string_index: HashMap::with_capacity(self.names.len()),
            nodes: self.nodes,
            children: self.children,
            string_pool: self.names.into_iter().map(Into::into).collect(),
            rc_tracker: self.rc_tracker,
            top_file_ids: self.top_file_ids,
            top_dir_ids: self.top_dir_ids,
        };
        for (index, node) in store.nodes.iter().enumerate() {
            if node.id != NodeId(index)
                || node.name_id.0 >= store.string_pool.len()
                || store
                    .path_index
                    .insert(node.path.clone(), node.id)
                    .is_some()
            {
                return Err(decode_err("invalid node or duplicate path in snapshot"));
            }
        }
        for (index, name) in store.string_pool.iter().enumerate() {
            if store
                .string_index
                .insert(name.clone(), StringId(index))
                .is_some()
            {
                return Err(decode_err("duplicate name in snapshot string pool"));
            }
        }
        Ok(store)
    }
}

fn indexes_can_be_rebuilt(store: &NodeStore) -> bool {
    store.path_index.len() == store.nodes.len()
        && store.string_index.len() == store.string_pool.len()
        && store.nodes.iter().enumerate().all(|(index, node)| {
            node.id == NodeId(index)
                && node.name_id.0 < store.string_pool.len()
                && store.path_index.get(node.path.as_ref()) == Some(&node.id)
        })
        && store
            .string_pool
            .iter()
            .enumerate()
            .all(|(index, name)| store.string_index.get(name.as_str()) == Some(&StringId(index)))
}

/// Aggregate only. Never include file names or target paths in the history.
#[derive(Debug, Serialize, Deserialize, Default)]
pub struct CleanupRecord {
    pub timestamp: u64,
    pub recycle: bool,
    pub fast: bool,
    pub succeeded: usize,
    pub failed: usize,
    pub estimated: u64,
    pub deleted_bytes: Option<u64>,
    pub free_delta: Option<i64>,
    pub elapsed_ms: u64,
}

pub struct CacheStore {
    settings_path: PathBuf,
    session_root: PathBuf,
    ephemeral_settings: bool,
}

impl CacheStore {
    pub fn open_default() -> Result<Self, StorageError> {
        let _ = purge_stale_transient_storage_roots();
        let settings_dir = default_settings_dir();
        let session_root = default_session_root();
        Self::from_paths_internal(settings_dir.join("settings.json"), session_root, false)
    }

    pub fn open_ephemeral() -> Result<Self, StorageError> {
        let _ = purge_stale_transient_storage_roots();
        let root = std::env::temp_dir().join(format!(
            "dirotter-ephemeral-{}-{}",
            std::process::id(),
            now_unix_ms()
        ));
        Self::from_paths_internal(root.join("settings.json"), root.join("session"), true)
    }

    pub fn for_tests() -> Result<Self, StorageError> {
        let nonce = TEST_SESSION_COUNTER.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "dirotter-test-storage-{}-{}",
            std::process::id(),
            nonce
        ));
        Self::from_paths_internal(root.join("settings.json"), root.join("session"), true)
    }

    pub fn from_paths(
        settings_path: impl AsRef<Path>,
        session_root: impl AsRef<Path>,
    ) -> Result<Self, StorageError> {
        Self::from_paths_internal(settings_path, session_root, false)
    }

    fn from_paths_internal(
        settings_path: impl AsRef<Path>,
        session_root: impl AsRef<Path>,
        ephemeral_settings: bool,
    ) -> Result<Self, StorageError> {
        let settings_path = settings_path.as_ref().to_path_buf();
        let session_root = session_root.as_ref().to_path_buf();

        if let Some(parent) = settings_path.parent() {
            fs::create_dir_all(parent).map_err(io_err)?;
        }
        fs::create_dir_all(&session_root).map_err(io_err)?;

        Ok(Self {
            settings_path,
            session_root,
            ephemeral_settings,
        })
    }

    pub fn settings_path(&self) -> &Path {
        &self.settings_path
    }

    pub fn session_root(&self) -> &Path {
        &self.session_root
    }

    pub fn uses_ephemeral_settings(&self) -> bool {
        self.ephemeral_settings
    }

    pub fn get_setting(&self, key: &str) -> Result<Option<String>, StorageError> {
        let doc = self.read_settings_document()?;
        Ok(doc.values.get(key).cloned())
    }

    pub fn set_setting(&self, key: &str, value: &str) -> Result<(), StorageError> {
        let mut doc = self.read_settings_document()?;
        doc.values.insert(key.to_string(), value.to_string());
        self.write_settings_document(&doc)
    }

    pub fn cleanup_history(&self) -> Result<Vec<CleanupRecord>, StorageError> {
        self.get_setting("cleanup_history_v1")?
            .map(|s| serde_json::from_str(&s).map_err(decode_err))
            .transpose()
            .map(Option::unwrap_or_default)
    }

    pub fn save_cleanup_history(&self, rows: &[CleanupRecord]) -> Result<(), StorageError> {
        self.set_setting(
            "cleanup_history_v1",
            &serde_json::to_string(rows).map_err(encode_err)?,
        )
    }

    /// Keep only hashed identities and byte counts. A missing row implies a new
    /// directory only if the previous scan covered its depth without gaps.
    pub fn folder_growth(
        &self,
        scope: &str,
        store: &NodeStore,
        errors: &[dirotter_core::ScanErrorRecord],
    ) -> Result<Option<Vec<(NodeId, u64)>>, StorageError> {
        #[derive(Serialize, Deserialize)]
        struct Baseline {
            scope: String,
            complete: bool,
            #[serde(default)]
            recursive: bool,
            sizes: HashMap<String, u64>,
        }
        let Some(root) = store.nodes.first() else {
            return Ok(None);
        };
        let digest = |s: &str| blake3::hash(s.as_bytes()).to_hex().to_string();
        let key = digest(scope);
        let path = self.settings_path.with_file_name("folder-growth-v1.json");
        let mut list: Vec<Baseline> = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(decode_err)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(io_err(e)),
        };
        let prev = list.iter().find(|b| b.scope == key);
        // Errors invalidate the containing totals up to the root. Complete
        // siblings remain comparable even if a different branch is unreadable.
        let incomplete: std::collections::HashSet<_> = errors
            .iter()
            .flat_map(|e| Path::new(&e.path).ancestors())
            .filter_map(|p| store.path_index.get(p.to_str()?).copied())
            .collect();
        // Bound hashing and JSON work even for a whole volume. Selecting by
        // size also retains the ancestors of each tracked subtree.
        const LIMIT: usize = 4096;
        let mut dirs: Vec<_> = store
            .nodes
            .iter()
            .skip(1)
            .filter(|n| n.kind == dirotter_core::NodeKind::Dir && !incomplete.contains(&n.id))
            .collect();
        let complete = errors.is_empty() && dirs.len() <= LIMIT;
        if dirs.len() > LIMIT {
            dirs.select_nth_unstable_by(LIMIT, |a, b| {
                b.size_subtree
                    .cmp(&a.size_subtree)
                    .then_with(|| a.path.cmp(&b.path))
            });
            dirs.truncate(LIMIT);
        }
        let mut sizes = HashMap::with_capacity(dirs.len());
        let mut growth = Vec::new();
        for node in dirs {
            let direct = node.parent == Some(root.id);
            // Preserve v1 top-level identities without confusing equal leaf
            // names in different branches.
            let name = digest(if direct {
                store.node_name(node)
            } else {
                store.node_path(node)
            });
            let size = node.size_self.max(node.size_subtree);
            if let Some(old) = prev
                .filter(|b| direct || b.recursive)
                .and_then(|b| b.sizes.get(&name).copied().or(b.complete.then_some(0)))
            {
                if size > old {
                    growth.push((node.id, size - old));
                }
            }
            sizes.insert(name, size);
        }
        let result = prev.map(|_| growth_hotspots(store, growth));
        list.retain(|b| b.scope != key);
        list.truncate(7);
        list.insert(
            0,
            Baseline {
                scope: key,
                complete,
                recursive: true,
                sizes,
            },
        );
        self.write_file_atomically(&path, |file| {
            serde_json::to_writer(file, &list).map_err(encode_err)
        })?;
        Ok(result)
    }

    pub fn save_snapshot(&self, root: &str, store: &NodeStore) -> Result<(), StorageError> {
        let path = snapshot_path_for(&self.session_root, root);
        self.write_file_atomically(&path, |file| {
            let compact = indexes_can_be_rebuilt(store);
            if compact {
                file.write_all(COMPACT_SNAPSHOT_HEADER).map_err(io_err)?;
            }
            let mut encoder = zstd::stream::write::Encoder::new(file, 3).map_err(encode_err)?;
            encoder.include_checksum(true).map_err(encode_err)?;
            let mut writer = BufWriter::new(encoder);
            if compact {
                bincode::serialize_into(
                    &mut writer,
                    &SnapshotRef {
                        nodes: &store.nodes,
                        children: &store.children,
                        names: SnapshotNames(store),
                        rc_tracker: &store.rc_tracker,
                        top_file_ids: &store.top_file_ids,
                        top_dir_ids: &store.top_dir_ids,
                    },
                )
            } else {
                // A caller can keep additional path indexes through upsert_resolved_node.
                bincode::serialize_into(&mut writer, store)
            }
            .map_err(|error| match *error {
                bincode::ErrorKind::Io(error) => io_err(error),
                error => encode_err(error),
            })?;
            let encoder = writer
                .into_inner()
                .map_err(|err| io_err(err.into_error()))?;
            encoder.finish().map_err(io_err)?;
            Ok(())
        })
    }

    pub fn has_snapshot(&self, root: &str) -> bool {
        snapshot_path_for(&self.session_root, root).is_file()
    }

    pub fn load_latest_snapshot(&self, root: &str) -> Result<Option<NodeStore>, StorageError> {
        Self::load_snapshot_from_session_root(&self.session_root, root)
    }

    pub fn load_snapshot_from_session_root(
        session_root: impl AsRef<Path>,
        root: &str,
    ) -> Result<Option<NodeStore>, StorageError> {
        let path = snapshot_path_for(session_root.as_ref(), root);
        let file = match fs::File::open(path) {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(io_err(err)),
        };
        let mut file = BufReader::new(file);
        let mut header = [0; COMPACT_SNAPSHOT_HEADER.len()];
        let compact = match file.read_exact(&mut header) {
            Ok(()) => header == COMPACT_SNAPSHOT_HEADER,
            Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => false,
            Err(err) => return Err(io_err(err)),
        };
        if compact {
            let decoder = zstd::stream::read::Decoder::with_buffer(file).map_err(decode_err)?;
            let mut reader = BufReader::new(decoder);
            let snapshot: SnapshotData =
                bincode::deserialize_from(&mut reader).map_err(decode_err)?;
            if !reader.fill_buf().map_err(decode_err)?.is_empty() {
                return Err(decode_err("trailing data in snapshot"));
            }
            return snapshot.into_store().map(Some);
        }
        file.seek(SeekFrom::Start(0)).map_err(io_err)?;
        let decoded = zstd::stream::decode_all(file).map_err(decode_err)?;
        bincode::deserialize(&decoded).map(Some).map_err(decode_err)
    }

    fn read_settings_document(&self) -> Result<SettingsDocument, StorageError> {
        if !self.settings_path.exists() {
            return Ok(SettingsDocument::default());
        }
        let bytes = fs::read(&self.settings_path).map_err(io_err)?;
        serde_json::from_slice(&bytes)
            .map_err(|err| StorageError::new(StorageErrorKind::Decode, err.to_string()))
    }

    fn write_settings_document(&self, doc: &SettingsDocument) -> Result<(), StorageError> {
        let payload = serde_json::to_vec_pretty(doc)
            .map_err(|err| StorageError::new(StorageErrorKind::Encode, err.to_string()))?;
        self.write_file_atomically(&self.settings_path, |file| {
            file.write_all(&payload).map_err(io_err)
        })
    }

    fn write_file_atomically(
        &self,
        path: &Path,
        write: impl FnOnce(&mut fs::File) -> Result<(), StorageError>,
    ) -> Result<(), StorageError> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(io_err)?;
        }
        let temp_path = path.with_extension(format!(
            "tmp-{}-{}",
            std::process::id(),
            TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed),
        ));
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)
            .map_err(io_err)?;
        let result = write(&mut file);
        drop(file);
        let result = result.and_then(|()| fs::rename(&temp_path, path).map_err(io_err));
        if result.is_err() {
            let _ = fs::remove_file(&temp_path);
        }
        result
    }
}

impl Drop for CacheStore {
    fn drop(&mut self) {
        if is_transient_storage_root(&self.session_root) {
            let _ = fs::remove_dir_all(&self.session_root);
            if self.ephemeral_settings {
                if let Some(parent) = self.settings_path.parent() {
                    let _ = fs::remove_dir_all(parent);
                }
            }
        }
    }
}

fn io_err(err: std::io::Error) -> StorageError {
    StorageError::new(StorageErrorKind::Io, err.to_string())
}

fn encode_err(err: impl fmt::Display) -> StorageError {
    StorageError::new(StorageErrorKind::Encode, err.to_string())
}

fn decode_err(err: impl fmt::Display) -> StorageError {
    StorageError::new(StorageErrorKind::Decode, err.to_string())
}

fn growth_hotspots(store: &NodeStore, mut growth: Vec<(NodeId, u64)>) -> Vec<(NodeId, u64)> {
    // Prefer a deeper explanation if growing descendants account for at
    // least half of a folder's net increase. A shrinking sibling must not
    // conceal a child's increase, even when the parent has no net gain.
    let ancestors =
        |id: NodeId| std::iter::successors(store.nodes[id.0].parent, |p| store.nodes[p.0].parent);
    let mut covered: HashMap<_, u64> = growth.iter().map(|&(id, _)| (id, 0)).collect();
    // Scanner node IDs are allocated parent first. Credit each branch once,
    // passing through any ancestors without a positive comparable delta.
    growth.sort_unstable_by_key(|(id, _)| std::cmp::Reverse(id.0));
    growth.retain(|&(id, delta)| {
        let children = covered[&id];
        for parent in ancestors(id) {
            if let Some(bytes) = covered.get_mut(&parent) {
                *bytes = bytes.saturating_add(children.max(delta));
                break;
            }
        }
        children.saturating_mul(2) < delta
    });
    let retained: std::collections::HashSet<_> = growth.iter().map(|&(id, _)| id).collect();
    growth.retain(|&(id, _)| !ancestors(id).any(|p| retained.contains(&p)));
    growth.sort_unstable_by(|(a, da), (b, db)| {
        db.cmp(da)
            .then_with(|| store.nodes[a.0].path.cmp(&store.nodes[b.0].path))
    });
    growth.truncate(5);
    growth
}

fn snapshot_path_for(session_root: &Path, root: &str) -> PathBuf {
    let digest = blake3::hash(root.as_bytes()).to_hex().to_string();
    session_root.join(format!("{digest}.snapshot"))
}

fn default_settings_dir() -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        if let Some(base) = std::env::var_os("LOCALAPPDATA").or_else(|| std::env::var_os("APPDATA"))
        {
            return PathBuf::from(base).join("DirOtter");
        }
    }

    #[cfg(target_os = "macos")]
    {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home)
                .join("Library")
                .join("Application Support")
                .join("DirOtter");
        }
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Some(base) = std::env::var_os("XDG_CONFIG_HOME") {
            return PathBuf::from(base).join("dirotter");
        }
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home).join(".config").join("dirotter");
        }
    }

    std::env::current_dir()
        .unwrap_or_else(|_| PathBuf::from("."))
        .join("dirotter-data")
}

fn default_session_root() -> PathBuf {
    std::env::temp_dir().join(format!(
        "dirotter-session-{}-{}",
        std::process::id(),
        now_unix_ms()
    ))
}

fn purge_stale_transient_storage_roots() -> Result<(), StorageError> {
    let temp_dir = std::env::temp_dir();
    let now = SystemTime::now();
    let entries = fs::read_dir(&temp_dir).map_err(io_err)?;

    for entry in entries {
        let entry = entry.map_err(io_err)?;
        let path = entry.path();
        if !path.is_dir() || !is_transient_storage_root(&path) {
            continue;
        }

        let modified = entry
            .metadata()
            .ok()
            .and_then(|meta| meta.modified().ok())
            .unwrap_or(UNIX_EPOCH);
        let age = now.duration_since(modified).unwrap_or_default();
        if age >= TRANSIENT_STORAGE_MAX_AGE {
            let _ = fs::remove_dir_all(path);
        }
    }

    Ok(())
}

fn is_transient_storage_root(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    name.starts_with("dirotter-session-")
        || name.starts_with("dirotter-ephemeral-")
        || name.starts_with("dirotter-test-storage-")
}

fn now_unix_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use dirotter_core::NodeKind;

    fn growth_tree(direct: u64, a: u64, b: u64) -> NodeStore {
        let mut tree = NodeStore::default();
        let root = tree.add_node(None, "root".into(), "root".into(), NodeKind::Dir, 0);
        let user = tree.add_node(
            Some(root),
            "user".into(),
            "root/user".into(),
            NodeKind::Dir,
            0,
        );
        tree.add_node(
            Some(user),
            "main".into(),
            "root/user/main".into(),
            NodeKind::File,
            direct,
        );
        for (app, bytes) in [("A", a), ("B", b)] {
            let path = format!("root/user/{app}");
            let parent = tree.add_node(Some(user), app.into(), path.clone(), NodeKind::Dir, 0);
            let cache = tree.add_node(
                Some(parent),
                "Cache".into(),
                format!("{path}/Cache"),
                NodeKind::Dir,
                0,
            );
            tree.add_node(
                Some(cache),
                "private".into(),
                format!("{path}/Cache/private"),
                NodeKind::File,
                bytes,
            );
        }
        tree
    }

    #[test]
    fn growth_attributes_deep_changes_without_double_counting_or_sibling_cancellation() {
        let cache = CacheStore::for_tests().unwrap();
        let scan = |tree: &NodeStore| cache.folder_growth("scope", tree, &[]).unwrap();
        assert_eq!(scan(&growth_tree(0, 10, 80)), None);
        let second = growth_tree(0, 60, 20);
        assert_eq!(
            scan(&second),
            Some(vec![(second.path_index["root/user/A/Cache"], 50)])
        );
        let third = growth_tree(0, 90, 45);
        assert_eq!(
            scan(&third),
            Some(vec![
                (third.path_index["root/user/A/Cache"], 30),
                (third.path_index["root/user/B/Cache"], 25)
            ])
        );
        let fourth = growth_tree(100, 91, 45);
        assert_eq!(
            scan(&fourth),
            Some(vec![(fourth.path_index["root/user"], 101)])
        );
        let json = fs::read_to_string(cache.settings_path.with_file_name("folder-growth-v1.json"))
            .unwrap();
        assert!(!json.contains("user") && !json.contains("Cache"));
    }

    #[test]
    fn growth_skips_incomplete_branches_on_both_sides_of_a_comparison() {
        let cache = CacheStore::for_tests().unwrap();
        cache
            .folder_growth("scope", &growth_tree(0, 10, 10), &[])
            .unwrap();
        let errors = [dirotter_core::ScanErrorRecord {
            path: "root/user/A/Cache/missing".into(),
            reason: "permission".into(),
            kind: dirotter_core::ErrorKind::System,
        }];
        let partial = growth_tree(0, 30, 15);
        let b = partial.path_index["root/user/B/Cache"];
        assert_eq!(
            cache.folder_growth("scope", &partial, &errors).unwrap(),
            Some(vec![(b, 5)])
        );
        let complete = growth_tree(0, 60, 16);
        assert_eq!(
            cache.folder_growth("scope", &complete, &[]).unwrap(),
            Some(vec![(b, 1)])
        );
    }

    #[test]
    fn growth_migrates_top_level_only_baseline_without_counting_existing_children_as_new() {
        let cache = CacheStore::for_tests().unwrap();
        let digest = |name: &str| blake3::hash(name.as_bytes()).to_hex().to_string();
        let baseline = serde_json::json!([{"scope":digest("scope"),"complete":true,"sizes":{(digest("user")):25}}]);
        fs::write(
            cache.settings_path.with_file_name("folder-growth-v1.json"),
            baseline.to_string(),
        )
        .unwrap();
        let tree = growth_tree(0, 20, 10);
        assert_eq!(
            cache.folder_growth("scope", &tree, &[]).unwrap(),
            Some(vec![(tree.path_index["root/user"], 5)])
        );
        assert_eq!(
            cache
                .folder_growth("scope", &growth_tree(0, 21, 10), &[])
                .unwrap(),
            Some(vec![(tree.path_index["root/user/A/Cache"], 1)])
        );
    }

    #[test]
    fn settings_round_trip() {
        let store = CacheStore::for_tests().expect("store");

        store.set_setting("language", "en").expect("set language");
        store.set_setting("theme", "dark").expect("set theme");

        assert_eq!(
            store.get_setting("language").expect("get language"),
            Some("en".to_string())
        );
        assert_eq!(
            store.get_setting("theme").expect("get theme"),
            Some("dark".to_string())
        );
    }

    #[test]
    fn snapshot_round_trip() {
        let store = CacheStore::for_tests().expect("store");
        let mut tree = NodeStore::default();
        let root = tree.add_node(
            None,
            "root".to_string(),
            "C:\\".to_string(),
            NodeKind::Dir,
            0,
        );
        tree.nodes[root.0].size_subtree = 2;
        tree.nodes[root.0].file_count = 1;
        tree.nodes[root.0].dir_count = 1;

        store.save_snapshot("C:\\", &tree).expect("save snapshot");
        let loaded = store
            .load_latest_snapshot("C:\\")
            .expect("load snapshot")
            .expect("snapshot");

        assert_eq!(loaded.nodes[0].size_subtree, 2);
        assert_eq!(loaded.nodes.len(), 1);
    }

    #[test]
    fn scan_snapshot_stores_paths_once_and_round_trips_indexes() {
        let cache = CacheStore::for_tests().expect("cache");
        let root_path = r"C:\project\workspace\build-output";
        let mut tree = NodeStore::default();
        let root = tree.add_node(
            None,
            "build-output".into(),
            root_path.into(),
            NodeKind::Dir,
            0,
        );
        for i in 0..512 {
            let name = format!("generated-content-{i:04}.bin");
            tree.add_node(
                Some(root),
                name.clone(),
                format!(r"{root_path}\{name}"),
                NodeKind::File,
                i % 7,
            );
        }
        let legacy = zstd::stream::encode_all(bincode::serialize(&tree).unwrap().as_slice(), 3)
            .expect("encode legacy snapshot");

        cache
            .save_snapshot(root_path, &tree)
            .expect("save snapshot");
        let disk_size = fs::metadata(snapshot_path_for(cache.session_root(), root_path))
            .expect("snapshot metadata")
            .len();
        assert!(
            disk_size < legacy.len() as u64,
            "scan snapshot stores {disk_size} bytes, legacy stores {}",
            legacy.len()
        );
        let restored = cache.load_latest_snapshot(root_path).unwrap().unwrap();
        assert_eq!(
            restored.nodes[root.0].size_subtree,
            tree.nodes[root.0].size_subtree
        );
        assert_eq!(restored.path_index, tree.path_index);
        assert_eq!(restored.children, tree.children);
        assert_eq!(restored.string_index, tree.string_index);
        assert_eq!(restored.rc_tracker, tree.rc_tracker);
        assert_eq!(restored.top_file_ids, tree.top_file_ids);
    }

    #[test]
    fn reads_unversioned_snapshot() {
        let cache = CacheStore::for_tests().expect("cache");
        let root_path = r"C:\legacy";
        let mut tree = NodeStore::default();
        let root = tree.add_node(None, "legacy".into(), root_path.into(), NodeKind::Dir, 0);
        tree.add_node(
            Some(root),
            "saved.bin".into(),
            r"C:\legacy\saved.bin".into(),
            NodeKind::File,
            17,
        );
        let encoded = bincode::serialize(&tree).unwrap();
        let compressed = zstd::stream::encode_all(encoded.as_slice(), 3).unwrap();
        fs::write(
            snapshot_path_for(cache.session_root(), root_path),
            compressed,
        )
        .unwrap();

        let restored = cache.load_latest_snapshot(root_path).unwrap().unwrap();
        assert_eq!(restored.nodes[root.0].size_subtree, 17);
        assert_eq!(restored.path_index, tree.path_index);
        assert_eq!(restored.children, tree.children);
    }

    #[test]
    fn retains_additional_path_keys_in_snapshots() {
        let cache = CacheStore::for_tests().expect("cache");
        let root_path = r"C:\workspace";
        let mut tree = NodeStore::default();
        let original = tree.add_node(None, "workspace".into(), root_path.into(), NodeKind::Dir, 0);
        let mut moved = tree.resolved_node(&tree.nodes[original.0]);
        moved.path = r"C:\new-location".into();
        tree.upsert_resolved_node(moved);

        cache.save_snapshot(root_path, &tree).unwrap();

        let restored = cache.load_latest_snapshot(root_path).unwrap().unwrap();
        assert_eq!(restored.path_index.get(root_path), Some(&original));
        assert_eq!(restored.path_index.get(r"C:\new-location"), Some(&original));
    }

    #[test]
    fn failed_write_keeps_the_previous_snapshot() {
        let cache = CacheStore::for_tests().expect("cache");
        let root_path = r"C:\workspace";
        let mut tree = NodeStore::default();
        let root = tree.add_node(None, "workspace".into(), root_path.into(), NodeKind::Dir, 0);
        tree.add_node(
            Some(root),
            "previous.txt".into(),
            r"C:\workspace\previous.txt".into(),
            NodeKind::File,
            42,
        );
        cache.save_snapshot(root_path, &tree).unwrap();
        let path = snapshot_path_for(cache.session_root(), root_path);

        let error = cache
            .write_file_atomically(&path, |file| {
                file.write_all(b"incomplete snapshot").map_err(io_err)?;
                Err(StorageError::new(StorageErrorKind::Io, "write interrupted"))
            })
            .unwrap_err();

        assert_eq!(error.kind, StorageErrorKind::Io);
        assert_eq!(fs::read_dir(cache.session_root()).unwrap().count(), 1);
        let restored = cache.load_latest_snapshot(root_path).unwrap().unwrap();
        assert_eq!(restored.nodes[root.0].size_subtree, 42);
    }

    #[test]
    fn replaces_the_snapshot_for_the_same_root() {
        let cache = CacheStore::for_tests().expect("cache");
        let root_path = r"C:\workspace";
        let mut tree = NodeStore::default();
        let root = tree.add_node(None, "workspace".into(), root_path.into(), NodeKind::Dir, 0);
        cache.save_snapshot(root_path, &tree).unwrap();

        tree.add_node(
            Some(root),
            "new.bin".into(),
            r"C:\workspace\new.bin".into(),
            NodeKind::File,
            11,
        );
        cache.save_snapshot(root_path, &tree).unwrap();

        let restored = cache.load_latest_snapshot(root_path).unwrap().unwrap();
        assert_eq!(restored.nodes[root.0].size_subtree, 11);
        assert_eq!(restored.nodes.len(), 2);
        assert_eq!(fs::read_dir(cache.session_root()).unwrap().count(), 1);
    }
}
