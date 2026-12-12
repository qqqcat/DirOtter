use super::{failure_dimensions, map_io_error, ActionFailureKind, ExecuteOutcome, ExecutionMode};
use dirotter_platform::{is_reparse_point, STAGING_DIR_NAME};
use std::fs;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT: AtomicU64 = AtomicU64::new(0);

#[derive(Default)]
pub(super) struct Removed {
    pub paths: Vec<(String, bool, u64)>,
    pub bytes: u64,
}

pub fn is_internal_cleanup_name(name: &std::ffi::OsStr) -> bool {
    let name = name.to_string_lossy().to_ascii_lowercase();
    name == STAGING_DIR_NAME
        || name.starts_with("dirotter-session-")
        || name.starts_with("dirotter-ephemeral-")
        || name.starts_with("dirotter-test-storage-")
}

pub(super) fn execute(
    path: &str,
    mode: ExecutionMode,
    simulated: bool,
    removed: &mut Removed,
) -> ExecuteOutcome {
    let root = Path::new(path);
    let result = clean(root, mode, simulated, removed);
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
            let kind = if err.kind() == io::ErrorKind::NotFound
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
) -> io::Result<()> {
    if !root.is_absolute()
        || root.file_name().is_none()
        || root
            .iter()
            .any(|name| name == ".." || is_internal_cleanup_name(name))
    {
        return Err(io::ErrorKind::Unsupported.into());
    }
    for path in root.ancestors() {
        if is_reparse_point(path.to_str().unwrap()).map_err(|err| io::Error::other(err.message))? {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                path.display().to_string(),
            ));
        }
    }
    if simulated {
        return Ok(());
    }

    let metadata = fs::symlink_metadata(root)?;
    let is_dir = metadata.is_dir();
    // One private directory per job. The UI already runs this on a worker. Wait for
    // each purge before reporting success, and never queue a source path again.
    let stage = if mode == ExecutionMode::FastPurge {
        let parent = if is_dir { root } else { root.parent().unwrap() };
        let staging = parent.join(STAGING_DIR_NAME);
        match fs::create_dir(&staging) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                if is_reparse_point(staging.to_str().unwrap())
                    .map_err(|err| io::Error::other(err.message))?
                {
                    return Err(io::ErrorKind::Unsupported.into());
                }
            }
            Err(e) => return Err(e),
        }
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let job = staging.join(format!("{}-{id}", std::process::id()));
        fs::create_dir(&job)?;
        Some(job)
    } else {
        None
    };

    let result = if is_dir {
        clean_directory(root, stage.as_deref(), removed, 0)
    } else {
        clean_file(root, stage.as_deref()).map(|()| removed.bytes = metadata.len())
    };
    if let Some(job) = stage {
        let cleanup = fs::remove_dir(&job);
        // Other jobs or earlier failures may still own entries here.
        let _ = fs::remove_dir(job.parent().unwrap());
        result.and(cleanup)
    } else {
        result
    }
}

fn clean_file(path: &Path, stage: Option<&Path>) -> io::Result<()> {
    let Some(job) = stage else {
        return fs::remove_file(path);
    };
    #[cfg(windows)]
    if fs::symlink_metadata(path)?.permissions().readonly() {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let slot = job.join(NEXT.fetch_add(1, Ordering::Relaxed).to_string());
    fs::rename(path, &slot)?;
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

fn clean_directory(
    dir: &Path,
    stage: Option<&Path>,
    removed: &mut Removed,
    depth: usize,
) -> io::Result<()> {
    if depth > 128 {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            dir.display().to_string(),
        ));
    }
    let mut first_error = None;
    for entry in fs::read_dir(dir)? {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) => {
                first_error.get_or_insert(err);
                continue;
            }
        };
        if is_internal_cleanup_name(&entry.file_name()) {
            continue;
        }
        let path = entry.path();

        let result: io::Result<()> = (|| {
            let name = path.to_str().ok_or(io::ErrorKind::Unsupported)?;
            if is_reparse_point(name).map_err(|err| io::Error::other(err.message))? {
                return Err(io::ErrorKind::Unsupported.into());
            }
            let meta = entry.metadata()?;
            let kind = meta.file_type();
            if kind.is_dir() {
                clean_directory(&path, stage, removed, depth + 1)?;
                fs::remove_dir(&path)?;
            } else if kind.is_file() {
                clean_file(&path, stage)?;
                removed.bytes = removed.bytes.saturating_add(meta.len());
            } else {
                return Err(io::ErrorKind::Unsupported.into());
            }
            removed.paths.push((
                name.to_owned(),
                kind.is_dir(),
                if kind.is_dir() { 0 } else { meta.len() },
            ));
            Ok(())
        })();
        if let Err(err) = result {
            first_error.get_or_insert_with(|| {
                io::Error::new(err.kind(), format!("{}: {err}", path.display()))
            });
        }
    }
    first_error.map_or(Ok(()), Err)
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
            let report = execute_plan(&request, mode);
            drop(handle);
            assert_eq!(report.failed, 1, "{report:?}");
            let item = &report.items[0];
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
