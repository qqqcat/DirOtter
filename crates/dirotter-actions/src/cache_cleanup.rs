use super::{failure_dimensions, map_io_error, ActionFailureKind, ExecuteOutcome, ExecutionMode};
use super::{DeletionItem, FileProgress};
use dirotter_platform::CacheStage;
use dirotter_platform::{is_reparse_point, STAGING_DIR_NAME};
use std::fs;
use std::io;
use std::path::Path;

pub(super) struct Progress<'a> {
    callback: &'a mut dyn FnMut(FileProgress<'_>),
    stages: Vec<CacheStage>,
    processed: usize,
    failed: usize,
    bytes: u64,
}

impl<'a> Progress<'a> {
    pub fn new(callback: &'a mut dyn FnMut(FileProgress<'_>)) -> Self {
        Self {
            callback,
            stages: Vec::new(),
            processed: 0,
            failed: 0,
            bytes: 0,
        }
    }

    pub fn finish(self) -> io::Result<()> {
        self.stages
            .into_iter()
            .map(CacheStage::finish)
            .fold(Ok(()), Result::and)
    }

    fn clean(&mut self, path: &Path, meta: &fs::Metadata, removed: &mut Removed) -> io::Result<()> {
        let name = path.to_str().ok_or(io::ErrorKind::Unsupported)?;
        let size = meta.len();
        let result = clean_file(path, self.stages.first(), meta.permissions().readonly());
        self.record(name, size, result, removed)
    }

    fn record(
        &mut self,
        name: &str,
        size: u64,
        result: io::Result<()>,
        removed: &mut Removed,
    ) -> io::Result<()> {
        self.processed += 1;
        if let Err(error) = &result {
            self.failed += 1;
            if !matches!(
                error.kind(),
                io::ErrorKind::Unsupported | io::ErrorKind::InvalidData | io::ErrorKind::NotFound
            ) {
                removed.failures.push((name.to_owned(), size));
            }
        } else {
            self.bytes = self.bytes.saturating_add(size);
            removed.bytes = removed.bytes.saturating_add(size);
        }
        (self.callback)(FileProgress {
            path: name,
            processed_files: self.processed,
            failed_files: self.failed,
            removed_bytes: self.bytes,
        });
        result
    }
}

#[derive(Default)]
pub(super) struct Removed {
    pub paths: Vec<(String, bool, u64)>,
    pub bytes: u64,
    pub failures: Vec<(String, u64)>,
}

pub fn is_internal_cleanup_name(name: &std::ffi::OsStr) -> bool {
    let name = name.to_string_lossy().to_ascii_lowercase();
    name == STAGING_DIR_NAME
        || name.starts_with("dirotter-session-")
        || name.starts_with("dirotter-ephemeral-")
        || name.starts_with("dirotter-test-storage-")
}

pub(super) fn execute(
    file: &DeletionItem,
    mode: ExecutionMode,
    simulated: bool,
    removed: &mut Removed,
    progress: &mut Progress<'_>,
) -> ExecuteOutcome {
    let path = file.path.as_str();
    let root = Path::new(path);
    let result = clean(
        root,
        mode,
        simulated,
        removed,
        progress,
        file.file_only.then_some(file.size),
    );
    match result {
        Ok(()) => {
            removed.paths = Vec::new();
            (
                true,
                format!("{mode:?} ok"),
                None,
                0,
                None,
                None,
                None,
                None,
            )
        }
        Err(err) => {
            let kind = if err.kind() == io::ErrorKind::InvalidData {
                ActionFailureKind::PrecheckMismatch
            } else if err.kind() == io::ErrorKind::NotFound
                && !matches!(root.try_exists(), Ok(false))
            {
                ActionFailureKind::Io
            } else if err.kind() == io::ErrorKind::Unsupported {
                ActionFailureKind::Protected
            } else {
                map_io_error(&err)
            };
            let (platform, io) = failure_dimensions(kind, mode);
            (
                false,
                err.to_string(),
                Some(kind),
                0,
                platform,
                io,
                Some(super::path_kind(path).to_owned()),
                None,
            )
        }
    }
}

fn clean(
    root: &Path,
    mode: ExecutionMode,
    simulated: bool,
    removed: &mut Removed,
    progress: &mut Progress<'_>,
    expected_size: Option<u64>,
) -> io::Result<()> {
    if !root.is_absolute()
        || root.file_name().is_none()
        || root
            .iter()
            .any(|name| name == ".." || is_internal_cleanup_name(name))
    {
        return Err(io::ErrorKind::Unsupported.into());
    }
    verify_ancestors(root)?;
    if simulated {
        return Ok(());
    }

    let metadata = fs::symlink_metadata(root)?;
    if let Some(size) = expected_size {
        if !metadata.is_file() || metadata.len() != size {
            return Err(io::ErrorKind::InvalidData.into());
        }
    }
    // Reuse one independent, locked staging slot per active worker across roots.
    if mode == ExecutionMode::FastPurge && progress.stages.is_empty() {
        progress.stages.push(CacheStage::new()?);
    }
    if metadata.is_dir() {
        let mut batch = Batch::default();
        batch.visit(root, removed, progress, 0)?;
        batch.flush(removed, progress);
        batch.first_error.map_or(Ok(()), Err)
    } else if metadata.is_file() {
        progress.clean(root, &metadata, removed)
    } else {
        Err(io::ErrorKind::Unsupported.into())
    }
}

fn clean_file(path: &Path, stage: Option<&CacheStage>, readonly: bool) -> io::Result<()> {
    let Some(job) = stage else {
        return fs::remove_file(path);
    };
    if cfg!(windows) && readonly {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let slot = job.slot();
    // A previous failed restoration must never be overwritten.
    if slot.try_exists()? {
        return fs::remove_file(path);
    }
    match fs::rename(path, &slot) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::CrossesDevices => return fs::remove_file(path),
        Err(err) => return Err(err),
    }
    if let Err(err) = fs::remove_file(&slot) {
        // A rename back could overwrite a file just recreated by the app.
        fs::hard_link(&slot, path)
            .and_then(|_| fs::remove_file(&slot))
            .map_err(|restore| {
                io::Error::new(err.kind(), format!("{err}; {}: {restore}", slot.display()))
            })?;
        return Err(err);
    }
    Ok(())
}

// Bound both concurrent filesystem operations and callback latency. Never share a
// staging slot between concurrent workers or move a whole directory into staging.
const BATCH: usize = 128;
const WORKERS: usize = 4;

struct PendingFile {
    path: String,
    size: u64,
    readonly: bool,
    result: io::Result<()>,
}

// A batch can span multiple sibling folders. Check directory components again
// after enumeration and before accessing queued files or empty directories.
fn verify_ancestors(path: &Path) -> io::Result<()> {
    for p in path.ancestors() {
        let name = p.to_str().ok_or(io::ErrorKind::Unsupported)?;
        if is_reparse_point(name).map_err(|err| io::Error::other(err.message))? {
            return Err(io::Error::new(io::ErrorKind::Unsupported, name.to_owned()));
        }
    }
    Ok(())
}

#[derive(Default)]
struct Batch {
    files: Vec<PendingFile>,
    directories: Vec<String>,
    first_error: Option<io::Error>,
}

impl Batch {
    fn flush(&mut self, removed: &mut Removed, progress: &mut Progress<'_>) {
        self.flush_files(removed, progress);
        // Queued in post-order. Never recursively remove a folder, as an
        // application may have added files while the batch was in progress.
        for name in self.directories.drain(..) {
            let path = Path::new(&name);
            match verify_ancestors(path).and_then(|()| fs::remove_dir(path)) {
                Ok(()) => removed.paths.push((name, true, 0)),
                Err(err) => {
                    self.first_error.get_or_insert_with(|| {
                        io::Error::new(err.kind(), format!("{name}: {err}"))
                    });
                }
            }
        }
    }

    fn flush_files(&mut self, removed: &mut Removed, progress: &mut Progress<'_>) {
        let files = &mut self.files;
        if files.is_empty() {
            return;
        }
        let mut workers = files.len().div_ceil(BATCH / WORKERS);
        if !progress.stages.is_empty() {
            while progress.stages.len() < workers {
                match CacheStage::new() {
                    Ok(stage) => progress.stages.push(stage),
                    // Extra slots are optional. Existing slots still cover all files.
                    Err(_) => workers = progress.stages.len(),
                }
            }
        }
        let stages = &progress.stages;
        let chunk_size = files.len().div_ceil(workers);
        let run = |chunk: &mut [PendingFile], stage: Option<&CacheStage>| {
            let mut verified = None;
            for file in chunk {
                let path = Path::new(&file.path);
                file.result = (|| {
                    if path.parent() != verified {
                        verify_ancestors(path.parent().ok_or(io::ErrorKind::Unsupported)?)?;
                        verified = path.parent();
                    }
                    let meta = fs::symlink_metadata(path)?;
                    #[cfg(windows)]
                    let link =
                        std::os::windows::fs::MetadataExt::file_attributes(&meta) & 0x400 != 0;
                    #[cfg(not(windows))]
                    let link = meta.file_type().is_symlink();
                    if link {
                        return Err(io::ErrorKind::Unsupported.into());
                    }
                    if !meta.is_file() || meta.len() != file.size {
                        return Err(io::ErrorKind::InvalidData.into());
                    }
                    clean_file(path, stage, file.readonly || meta.permissions().readonly())
                })();
            }
        };
        std::thread::scope(|scope| {
            let mut chunks = files.chunks_mut(chunk_size);
            let first = chunks.next().unwrap();
            for (index, chunk) in chunks.enumerate() {
                scope.spawn(move || run(chunk, stages.get(index + 1)));
            }
            run(first, stages.first());
        });
        for file in files.drain(..) {
            match progress.record(&file.path, file.size, file.result, removed) {
                Ok(()) => removed.paths.push((file.path, false, file.size)),
                Err(err) => {
                    self.first_error.get_or_insert_with(|| {
                        io::Error::new(err.kind(), format!("{}: {err}", file.path))
                    });
                }
            }
        }
    }

    fn visit(
        &mut self,
        dir: &Path,
        removed: &mut Removed,
        progress: &mut Progress<'_>,
        depth: usize,
    ) -> io::Result<()> {
        if depth > 128 {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                dir.display().to_string(),
            ));
        }
        for entry in fs::read_dir(dir)? {
            let entry = match entry {
                Ok(entry) => entry,
                Err(err) => {
                    self.first_error.get_or_insert(err);
                    continue;
                }
            };
            if is_internal_cleanup_name(&entry.file_name()) {
                continue;
            }
            let path = entry.path();

            let result: io::Result<()> = (|| {
                let name = path.to_str().ok_or(io::ErrorKind::Unsupported)?;
                let meta = entry.metadata()?;
                if meta.is_file() {
                    self.files.push(PendingFile {
                        path: name.to_owned(),
                        size: meta.len(),
                        readonly: meta.permissions().readonly(),
                        result: Ok(()),
                    });
                } else if meta.is_dir() {
                    if is_reparse_point(name).map_err(|err| io::Error::other(err.message))? {
                        return Err(io::ErrorKind::Unsupported.into());
                    }
                    self.visit(&path, removed, progress, depth + 1)?;
                    self.directories.push(name.to_owned());
                } else {
                    return Err(io::ErrorKind::Unsupported.into());
                }
                Ok(())
            })();
            if let Err(err) = result {
                self.first_error.get_or_insert_with(|| {
                    io::Error::new(err.kind(), format!("{}: {err}", path.display()))
                });
            }
            if self.files.len() == BATCH || self.directories.len() == BATCH {
                self.flush(removed, progress);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        build_deletion_plan_with_origin, execute_plan, execute_plan_simulated, SelectionOrigin,
    };
    use dirotter_core::RiskLevel;

    fn plan(path: &Path) -> crate::DeletionPlan {
        build_deletion_plan_with_origin(
            vec![(path.display().to_string(), 8, RiskLevel::Medium)],
            SelectionOrigin::CacheCleanup,
        )
    }

    #[test]
    #[ignore = "writes 10240 files in an isolated nested cache for release timing"]
    fn fragmented_cache_timing() {
        const DIRS: usize = 640;
        const FILES: usize = 16;
        let root = std::env::temp_dir().join(format!("dirotter-fragments-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let data = [42u8; 1024];
        for mode in [ExecutionMode::FastPurge, ExecutionMode::Permanent] {
            for i in 0..DIRS {
                let leaf = root.join((i / 32).to_string()).join(i.to_string());
                fs::create_dir_all(&leaf).unwrap();
                for j in 0..FILES {
                    fs::write(leaf.join(j.to_string()), data).unwrap();
                }
            }
            let request = build_deletion_plan_with_origin(
                vec![(
                    root.display().to_string(),
                    (DIRS * FILES * data.len()) as u64,
                    RiskLevel::Medium,
                )],
                SelectionOrigin::CacheCleanup,
            );
            let start = std::time::Instant::now();
            let mut count = 0;
            let report = crate::execute_plan_with_file_progress(
                &request,
                mode,
                |_| {},
                |p| count = p.processed_files,
            );
            println!(
                "{mode:?} files={count} leaves={DIRS} elapsed={:?}",
                start.elapsed()
            );
            assert_eq!(count, DIRS * FILES);
            assert_eq!(report.failed, 0, "{report:?}");
            assert_eq!(
                report.items[0].removed_bytes,
                (DIRS * FILES * data.len()) as u64
            );
            assert!(fs::read_dir(&root).unwrap().next().is_none());
        }
        fs::remove_dir(root).unwrap();
    }

    #[test]
    #[ignore = "writes isolated cache fixtures for a release-mode timing comparison"]
    fn cache_cleanup_timing() {
        const TOTAL: usize = 16 * 1024 * 1024;
        let root = std::env::temp_dir().join(format!("dirotter-timing-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        for (count, dirs) in [(4, 1), (16, 16), (1024, 1)] {
            let roots: Vec<_> = (0..dirs).map(|i| root.join(i.to_string())).collect();
            for dir in &roots {
                fs::create_dir(dir).unwrap();
            }
            let request = build_deletion_plan_with_origin(
                roots
                    .iter()
                    .map(|dir| {
                        (
                            dir.display().to_string(),
                            (TOTAL / dirs) as u64,
                            RiskLevel::Medium,
                        )
                    })
                    .collect(),
                SelectionOrigin::CacheCleanup,
            );
            let data = vec![42u8; TOTAL / count];
            for mode in [ExecutionMode::FastPurge, ExecutionMode::Permanent] {
                let mut timings = Vec::new();
                for _ in 0..3 {
                    for index in 0..count {
                        fs::write(roots[index % dirs].join(index.to_string()), &data).unwrap();
                    }
                    let start = std::time::Instant::now();
                    let report = execute_plan(&request, mode);
                    timings.push(start.elapsed());
                    assert_eq!(report.failed, 0, "{report:?}");
                    assert_eq!(
                        report.items.iter().map(|i| i.removed_bytes).sum::<u64>(),
                        TOTAL as u64
                    );
                    assert!(roots
                        .iter()
                        .all(|dir| fs::read_dir(dir).unwrap().next().is_none()));
                }
                timings.sort();
                println!("{mode:?} files={count} dirs={dirs} median={:?}", timings[1]);
            }
            for dir in roots {
                fs::remove_dir(dir).unwrap();
            }
        }
        fs::remove_dir(root).unwrap();
    }

    #[test]
    fn file_only_rejects_replacement_directory_and_changed_size() {
        let root = std::env::temp_dir().join(format!("dirotter-retry-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let target = root.join("cache.bin");
        let mut request = plan(&target);
        request.files[0].file_only = true;
        fs::write(&target, b"changed").unwrap();
        let report = execute_plan(&request, ExecutionMode::FastPurge);
        assert_eq!(
            report.items[0].failure_kind,
            Some(ActionFailureKind::PrecheckMismatch)
        );
        assert_eq!(fs::read(&target).unwrap(), b"changed");
        fs::remove_file(&target).unwrap();
        fs::create_dir(&target).unwrap();
        let child = target.join("keep");
        fs::write(&child, b"keep").unwrap();
        let report = execute_plan(&request, ExecutionMode::Permanent);
        assert_eq!(
            report.items[0].failure_kind,
            Some(ActionFailureKind::PrecheckMismatch)
        );
        assert!(report.items[0].failed_files.is_empty());
        assert!(child.exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cache_file_progress_accumulates_across_selected_roots() {
        let root =
            std::env::temp_dir().join(format!("dirotter-progress-files-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let folder = root.join("cache");
        fs::create_dir(&folder).unwrap();
        let a = folder.join("first");
        let b = root.join("second");
        fs::write(&a, b"abc").unwrap();
        fs::write(&b, b"xy").unwrap();
        let request = build_deletion_plan_with_origin(
            vec![
                (folder.display().to_string(), 3, RiskLevel::Low),
                (b.display().to_string(), 2, RiskLevel::Low),
            ],
            SelectionOrigin::CacheCleanup,
        );
        let mut updates = Vec::new();
        let report = crate::execute_plan_with_file_progress(
            &request,
            ExecutionMode::Permanent,
            |_| {},
            |p| {
                updates.push((
                    p.path.to_owned(),
                    p.processed_files,
                    p.failed_files,
                    p.removed_bytes,
                ));
            },
        );
        assert_eq!(report.succeeded, 2);
        assert_eq!(
            updates,
            vec![
                (a.display().to_string(), 1, 0, 3),
                (b.display().to_string(), 2, 0, 5)
            ]
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cache_cleanup_preserves_root_session_and_unselected_sibling() {
        for mode in [ExecutionMode::FastPurge, ExecutionMode::Permanent] {
            let root = std::env::temp_dir()
                .join(format!("dirotter-contents-{mode:?}-{}", std::process::id()));
            fs::create_dir(&root).unwrap();
            let cache = root.join("Cache");
            let file = cache.join("nested").join("test.bin");
            let session = cache.join("dirotter-session-current").join("snapshot");
            let sibling = root.join("other.bin");
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::create_dir_all(session.parent().unwrap()).unwrap();
            for path in [&file, &session, &sibling] {
                fs::write(path, b"keep").unwrap();
            }
            let request = plan(&cache);
            assert_eq!(execute_plan_simulated(&request, mode).succeeded, 1);
            assert!(file.exists());
            let report = execute_plan(&request, mode);
            assert_eq!(report.succeeded, 1, "{report:?}");
            assert!(cache.is_dir());
            assert!(!file.parent().unwrap().exists());
            assert!(!cache.join(STAGING_DIR_NAME).exists());
            assert_eq!(fs::read(&session).unwrap(), b"keep");
            assert_eq!(fs::read(&sibling).unwrap(), b"keep");
            assert_eq!(execute_plan(&plan(&session), mode).failed, 1);
            assert!(session.exists());
            assert_eq!(execute_plan(&plan(&sibling), mode).succeeded, 1);
            assert!(!sibling.exists());
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[cfg(windows)]
    #[test]
    fn fragmented_batches_preserve_locked_files_and_late_writes() {
        use std::os::windows::fs::OpenOptionsExt;
        let root = std::env::temp_dir().join(format!(
            "dirotter-fragmented-progress-{}",
            std::process::id()
        ));
        fs::create_dir(&root).unwrap();
        for index in 0..70 {
            let dir = root.join(index.to_string());
            fs::create_dir(&dir).unwrap();
            fs::write(dir.join("a"), b"12").unwrap();
            fs::write(dir.join("b"), b"12").unwrap();
        }
        let locked = root.join("35").join("b");
        let lock = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&locked)
            .unwrap();
        let mut late = None;
        let mut seen = std::collections::HashSet::new();
        let report = crate::execute_plan_with_file_progress(
            &plan(&root),
            ExecutionMode::FastPurge,
            |_| {},
            |p| {
                assert!(seen.insert(p.path.to_owned()));
                assert_eq!(seen.len(), p.processed_files);
                if late.is_none() {
                    let file = Path::new(p.path).with_file_name("late");
                    fs::write(&file, b"keep").unwrap();
                    late = Some(file);
                }
            },
        );
        drop(lock);
        assert_eq!(seen.len(), 140);
        assert_eq!(report.failed, 1);
        let item = &report.items[0];
        assert_eq!(item.removed_bytes, 278);
        assert_eq!(item.failed_files, vec![(locked.display().to_string(), 2)]);
        assert_eq!(fs::read(late.unwrap()).unwrap(), b"keep");
        assert_eq!(fs::read(&locked).unwrap(), b"12");
        assert_eq!(
            item.removed_paths
                .iter()
                .filter(|(_, is_dir, _)| !is_dir)
                .count(),
            139
        );
        assert!(fs::read_dir(&root).unwrap().count() <= 2);
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn batched_cleanup_reports_locked_file_and_final_partial_batch_once() {
        use std::os::windows::fs::OpenOptionsExt;
        let count = BATCH * 2 + 3;
        for mode in [ExecutionMode::FastPurge, ExecutionMode::Permanent] {
            let root = std::env::temp_dir()
                .join(format!("dirotter-batch-{mode:?}-{}", std::process::id()));
            fs::create_dir(&root).unwrap();
            for index in 0..count {
                fs::write(root.join(format!("{index:04}")), b"abc").unwrap();
            }
            let locked = root.join("0010");
            let lock = fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(&locked)
                .unwrap();
            let mut seen = std::collections::HashSet::new();
            let report = crate::execute_plan_with_file_progress(
                &plan(&root),
                mode,
                |_| {},
                |p| {
                    assert!(seen.insert(p.path.to_owned()));
                    assert_eq!(p.processed_files, seen.len());
                    assert_eq!(
                        p.removed_bytes,
                        ((p.processed_files - p.failed_files) * 3) as u64
                    );
                },
            );
            drop(lock);
            assert_eq!(seen.len(), count);
            assert_eq!(report.failed, 1);
            assert_eq!(
                report.items[0].failed_files,
                vec![(locked.display().to_string(), 3)]
            );
            assert_eq!(report.items[0].removed_paths.len(), count - 1);
            assert_eq!(fs::read(&locked).unwrap(), b"abc");
            fs::remove_file(locked).unwrap();
            fs::remove_dir(root).unwrap();
        }
    }

    #[cfg(windows)]
    #[test]
    fn cache_cleanup_continues_after_lock_and_reports_partial_progress() {
        use std::os::windows::fs::OpenOptionsExt;
        for mode in [ExecutionMode::FastPurge, ExecutionMode::Permanent] {
            let root = std::env::temp_dir()
                .join(format!("dirotter-partial-{mode:?}-{}", std::process::id()));
            fs::create_dir(&root).unwrap();
            let cache = root.join("Cache");
            let locked = cache.join("a.bin");
            let free = cache.join("b.bin");
            let nested = cache.join("nested");
            fs::create_dir_all(&nested).unwrap();
            for path in [&locked, &free, &nested.join("c.bin")] {
                fs::write(path, b"data").unwrap();
            }
            let handle = fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(&locked)
                .unwrap();
            let request = plan(&cache);
            let mut totals = (0, 0, 0);
            let report = crate::execute_plan_with_file_progress(
                &request,
                mode,
                |_| {},
                |p| {
                    totals = (p.processed_files, p.failed_files, p.removed_bytes);
                },
            );
            drop(handle);
            assert_eq!(totals, (3, 1, 8));
            assert_eq!(report.failed, 1, "{report:?}");
            let item = &report.items[0];
            assert_eq!(item.failed_files, vec![(locked.display().to_string(), 4)]);
            assert!(item.message.contains("a.bin"), "{report:?}");
            assert_eq!(item.removed_bytes, 8);
            assert_eq!(item.removed_paths.len(), 3);
            assert!(item
                .removed_paths
                .contains(&(nested.display().to_string(), true, 0)));
            assert!(item
                .removed_paths
                .contains(&(free.display().to_string(), false, 4)));
            assert!(locked.exists());
            assert!(!nested.exists());
            assert!(!free.exists());
            assert!(!cache.join(STAGING_DIR_NAME).exists());
            assert_eq!(execute_plan(&request, mode).succeeded, 1);
            assert!(cache.is_dir());
            assert!(!locked.exists());
            fs::remove_dir_all(root).unwrap();
        }
    }
}
