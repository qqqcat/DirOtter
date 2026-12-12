use crate::error::{map_io_error, PlatformError, PlatformErrorKind};
use crate::volume::volume_info;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

pub const STAGING_DIR_NAME: &str = ".dirotter-staging";

static STAGING_COUNTER: AtomicU64 = AtomicU64::new(0);

pub fn stage_for_fast_cleanup(path: &str) -> Result<String, PlatformError> {
    let source = PathBuf::from(path);
    if !source.exists() {
        return Err(PlatformError::new(
            PlatformErrorKind::InvalidInput,
            format!("path does not exist: {path}"),
        ));
    }

    let canonical = source.canonicalize().unwrap_or_else(|_| source.clone());
    let mut last_error = None;
    for staging_root in staging_root_candidates(path, &source)? {
        let staged = staging_root.join(unique_stage_name(&canonical));
        match std::fs::rename(&source, &staged) {
            Ok(_) => return Ok(staged.display().to_string()),
            Err(err) => {
                last_error = Some(PlatformError::new(map_io_error(&err), err.to_string()));
            }
        }
    }

    if let Some(err) = last_error {
        if matches!(
            err.kind,
            PlatformErrorKind::Permission | PlatformErrorKind::Io
        ) {
            fast_delete_source_immediately(&source)?;
            return Ok(source.display().to_string());
        }
        return Err(err);
    }

    Err(PlatformError::new(
        PlatformErrorKind::Io,
        format!("failed to stage path: {path}"),
    ))
}

pub fn purge_staged_path(path: &str) -> Result<(), PlatformError> {
    let target = PathBuf::from(path);
    if !target.exists() {
        return Ok(());
    }
    let metadata = std::fs::metadata(&target)
        .map_err(|e| PlatformError::new(map_io_error(&e), e.to_string()))?;
    if metadata.is_dir() {
        std::fs::remove_dir_all(&target)
            .map_err(|e| PlatformError::new(map_io_error(&e), e.to_string()))?;
        return Ok(());
    }

    fast_permanent_delete_file(&target).or_else(|_| {
        std::fs::remove_file(&target)
            .map_err(|e| PlatformError::new(map_io_error(&e), e.to_string()))
    })
}

const OWNER: &str = "owner.v1";
const PAYLOAD: &str = "pending";

fn staging_home() -> io::Result<PathBuf> {
    let home = if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA").or_else(|| std::env::var_os("APPDATA"))
    } else {
        std::env::var_os("XDG_CONFIG_HOME").or_else(|| {
            std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config").into_os_string())
        })
    };
    let home = home
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .ok_or(io::ErrorKind::NotFound)?;
    Ok(home.join("DirOtter").join(STAGING_DIR_NAME))
}

fn plain_path(path: &Path) -> io::Result<bool> {
    let name = path.to_str().ok_or(io::ErrorKind::InvalidInput)?;
    crate::is_reparse_point(name)
        .map(|link| !link)
        .map_err(|e| io::Error::other(e.message))
}

fn ownership(job: &Path) -> io::Result<String> {
    let name = job.to_str().ok_or(io::ErrorKind::InvalidInput)?;
    let id = crate::stable_file_identity(name).map_err(|e| io::Error::other(e.message))?;
    Ok(format!(
        "DirOtter-cache-v1\n{name}\n{}:{}",
        id.dev, id.inode
    ))
}

/// Only this process's confirmed cache payload may be in flight in each job.
/// The OS releases the marker lock on exit, including after a crash.
pub struct CacheStage {
    job: PathBuf,
    _lease: fs::File,
}

impl CacheStage {
    pub fn new() -> io::Result<Self> {
        Self::create_in(&staging_home()?)
    }

    fn create_in(root: &Path) -> io::Result<Self> {
        fs::create_dir_all(root)?;
        for ancestor in root.ancestors() {
            if !plain_path(ancestor)? {
                return Err(io::ErrorKind::Unsupported.into());
            }
        }
        let job = root.join(unique_stage_name(Path::new("cache-v1")));
        fs::create_dir(&job)?;
        let mut lease = fs::File::create_new(job.join(OWNER))?;
        // A simultaneous recovery can briefly inspect the new, empty marker.
        lease.lock()?;
        lease.write_all(ownership(&job)?.as_bytes())?;
        lease.sync_all()?;
        Ok(Self { job, _lease: lease })
    }

    pub fn slot(&self) -> PathBuf {
        self.job.join(PAYLOAD)
    }

    pub fn finish(self) -> io::Result<()> {
        // Retain the lease record for interrupted or failed payload deletion.
        if self.slot().try_exists()? {
            return Err(io::ErrorKind::DirectoryNotEmpty.into());
        }
        fs::remove_file(self.job.join(OWNER))?;
        drop(self._lease);
        fs::remove_dir(self.job)
    }
}

fn recover_job(job: PathBuf) -> io::Result<()> {
    if !job
        .file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|s| s.ends_with("-cache-v1"))
        || !job.is_dir()
        || !plain_path(&job)?
    {
        return Ok(());
    }
    let marker = job.join(OWNER);
    if !marker.is_file() || !plain_path(&marker)? {
        return Ok(());
    }
    let mut lease = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&marker)?;
    match lease.try_lock() {
        Ok(()) => {}
        Err(fs::TryLockError::WouldBlock) => return Ok(()),
        Err(fs::TryLockError::Error(err)) => return Err(err),
    }
    let expected = ownership(&job)?;
    if lease.metadata()?.len() != expected.len() as u64 {
        return Ok(());
    }
    let mut actual = vec![0; expected.len()];
    lease.read_exact(&mut actual)?;
    if actual != expected.as_bytes() {
        return Ok(());
    }
    let stage = CacheStage { job, _lease: lease };
    let slot = stage.slot();
    if slot.try_exists()? {
        if !plain_path(&slot)? || !slot.is_file() {
            return Ok(());
        }
        fs::remove_file(&slot)?;
    }
    stage.finish()
}

fn recover_staging(root: &Path) -> io::Result<()> {
    if !root.try_exists()? {
        return Ok(());
    }
    for ancestor in root.ancestors() {
        if !plain_path(ancestor)? {
            return Err(io::ErrorKind::Unsupported.into());
        }
    }
    let mut first = None;
    for entry in fs::read_dir(root)? {
        if let Err(err) = entry.and_then(|e| recover_job(e.path())) {
            if err.kind() != io::ErrorKind::NotFound {
                first.get_or_insert(err);
            }
        }
    }
    first.map_or(Ok(()), Err)
}

pub fn purge_all_staging_roots() -> Result<(), PlatformError> {
    // Never sweep arbitrary volume-root directories by name. Legacy unmarked
    // entries cannot be distinguished from third-party data or active jobs.
    staging_home()
        .and_then(|path| recover_staging(&path))
        .map_err(|e| PlatformError::new(map_io_error(&e), e.to_string()))
}

fn staging_root_candidates(path: &str, source: &Path) -> Result<Vec<PathBuf>, PlatformError> {
    let volume = volume_info(path)?;
    let preferred_root = PathBuf::from(volume.mount_point).join(STAGING_DIR_NAME);
    let fallback_root = source.parent().unwrap_or(source).join(STAGING_DIR_NAME);

    let mut roots = Vec::new();
    match create_staging_root(&preferred_root) {
        Ok(root) => roots.push(root),
        Err(err)
            if !matches!(
                err.kind,
                PlatformErrorKind::Permission | PlatformErrorKind::Io
            ) =>
        {
            return Err(err);
        }
        Err(_) => {}
    }

    if fallback_root != preferred_root {
        match create_staging_root(&fallback_root) {
            Ok(root) => roots.push(root),
            Err(err)
                if !matches!(
                    err.kind,
                    PlatformErrorKind::Permission | PlatformErrorKind::Io
                ) =>
            {
                return Err(err);
            }
            Err(_) => {}
        }
    }

    if roots.is_empty() {
        return Err(PlatformError::new(
            PlatformErrorKind::Permission,
            format!("no writable staging root available for {path}"),
        ));
    }

    Ok(roots)
}

fn create_staging_root(root: &Path) -> Result<PathBuf, PlatformError> {
    std::fs::create_dir_all(root)
        .map_err(|e| PlatformError::new(map_io_error(&e), e.to_string()))?;
    hide_staging_root(root);
    Ok(root.to_path_buf())
}

fn fast_delete_source_immediately(source: &Path) -> Result<(), PlatformError> {
    let metadata = std::fs::metadata(source)
        .map_err(|e| PlatformError::new(map_io_error(&e), e.to_string()))?;
    if metadata.is_dir() {
        std::fs::remove_dir_all(source)
            .map_err(|e| PlatformError::new(map_io_error(&e), e.to_string()))?;
        return Ok(());
    }

    fast_permanent_delete_file(source).or_else(|_| {
        std::fs::remove_file(source)
            .map_err(|e| PlatformError::new(map_io_error(&e), e.to_string()))
    })
}

fn unique_stage_name(path: &Path) -> String {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let pid = std::process::id();
    let seq = STAGING_COUNTER.fetch_add(1, Ordering::Relaxed);
    let stem = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("item")
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            _ => c,
        })
        .collect::<String>();
    format!("{stamp}-{pid}-{seq}-{stem}")
}

#[cfg(target_os = "windows")]
fn hide_staging_root(root: &Path) {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{SetFileAttributesW, FILE_ATTRIBUTE_HIDDEN};

    let wide: Vec<u16> = root.as_os_str().encode_wide().chain(Some(0)).collect();
    unsafe {
        let _ = SetFileAttributesW(wide.as_ptr(), FILE_ATTRIBUTE_HIDDEN);
    }
}

#[cfg(not(target_os = "windows"))]
fn hide_staging_root(_root: &Path) {}

#[cfg(target_os = "windows")]
fn fast_permanent_delete_file(path: &Path) -> Result<(), PlatformError> {
    use std::mem::size_of;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FileDispositionInfoEx, SetFileInformationByHandle, DELETE,
        FILE_DISPOSITION_FLAG_DELETE, FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE,
        FILE_DISPOSITION_INFO_EX, FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE, OPEN_EXISTING,
    };

    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            DELETE,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            std::ptr::null_mut(),
        )
    };

    if handle == INVALID_HANDLE_VALUE {
        return Err(last_platform_error("CreateFileW"));
    }

    let info = FILE_DISPOSITION_INFO_EX {
        Flags: FILE_DISPOSITION_FLAG_DELETE | FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE,
    };
    let status = unsafe {
        SetFileInformationByHandle(
            handle,
            FileDispositionInfoEx,
            &info as *const _ as *const _,
            size_of::<FILE_DISPOSITION_INFO_EX>() as u32,
        )
    };
    unsafe {
        let _ = CloseHandle(handle);
    }

    if status == 0 {
        return Err(last_platform_error("SetFileInformationByHandle"));
    }

    Ok(())
}

#[cfg(not(target_os = "windows"))]
fn fast_permanent_delete_file(path: &Path) -> Result<(), PlatformError> {
    std::fs::remove_file(path).map_err(|e| PlatformError::new(map_io_error(&e), e.to_string()))
}

#[cfg(target_os = "windows")]
fn last_platform_error(op: &str) -> PlatformError {
    use windows_sys::Win32::Foundation::{
        GetLastError, ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_SHARING_VIOLATION,
    };

    let code = unsafe { GetLastError() };
    let kind = match code {
        ERROR_FILE_NOT_FOUND => PlatformErrorKind::NotFound,
        ERROR_ACCESS_DENIED => PlatformErrorKind::Permission,
        ERROR_SHARING_VIOLATION => PlatformErrorKind::Busy,
        _ => PlatformErrorKind::Io,
    };
    PlatformError::new(kind, format!("{op} failed with win32 error {code}"))
}

#[cfg(not(target_os = "windows"))]
fn last_platform_error(_op: &str) -> PlatformError {
    PlatformError::new(PlatformErrorKind::Io, "platform error".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_only_purges_interrupted_owned_cache_payloads() {
        let root = std::env::temp_dir().join(unique_stage_name(Path::new("recovery")));
        fs::create_dir(&root).unwrap();
        let stage = CacheStage::create_in(&root).unwrap();
        let orphan = stage.job.clone();
        fs::write(stage.slot(), b"cache").unwrap();
        let unknown = root.join("other-cache-v1");
        fs::create_dir(&unknown).unwrap();
        // A copied marker is not valid for another directory.
        fs::write(unknown.join(OWNER), ownership(&orphan).unwrap()).unwrap();
        fs::write(unknown.join(PAYLOAD), b"keep").unwrap();
        fs::write(root.join("unrelated"), b"keep").unwrap();
        let unexpected = CacheStage::create_in(&root).unwrap();
        let nested = unexpected.slot().join("keep");
        fs::create_dir(unexpected.slot()).unwrap();
        fs::write(&nested, b"keep").unwrap();
        drop(unexpected);

        recover_staging(&root).unwrap();
        assert!(stage.slot().exists());
        drop(stage); // Abandoned before finish, as on process exit.
        recover_staging(&root).unwrap();
        recover_staging(&root).unwrap();
        assert!(!orphan.exists());
        assert_eq!(fs::read(unknown.join(PAYLOAD)).unwrap(), b"keep");
        assert_eq!(fs::read(root.join("unrelated")).unwrap(), b"keep");
        assert_eq!(fs::read(nested).unwrap(), b"keep");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn stage_and_purge_file_roundtrip() {
        let root = std::env::temp_dir().join(format!(
            "dirotter_platform_stage_test_{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&root);
        let file = root.join("cache.bin");
        std::fs::write(&file, vec![7u8; 1024]).expect("write");

        let staged = stage_for_fast_cleanup(&file.display().to_string()).expect("stage");
        assert!(!file.exists());
        assert!(Path::new(&staged).exists());

        purge_staged_path(&staged).expect("purge");
        assert!(!Path::new(&staged).exists());

        let _ = std::fs::remove_dir_all(&root);
    }
}
