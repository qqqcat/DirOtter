mod delete;
mod error;
mod explorer;
mod fs_meta;
mod trash;
mod volume;

use serde::Serialize;

pub use delete::{
    purge_all_staging_roots, purge_staged_path, stage_for_fast_cleanup, CacheStage,
    STAGING_DIR_NAME,
};
pub use error::{map_io_error, PlatformError, PlatformErrorKind};
pub use explorer::{reveal_in_explorer, select_in_explorer};
pub use fs_meta::{
    is_reparse_point, normalize_path, open_regular_file, stable_file_identity, FileIdentity,
};
pub use trash::move_to_recycle_bin;
pub use volume::{list_volumes, volume_info, VolumeInfo};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlatformCapabilities {
    pub reveal_in_explorer: bool,
    pub select_in_explorer: bool,
    pub recycle_bin: bool,
    pub stable_file_identity: bool,
    pub volume_info: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionBoundary {
    Allowed,
    ReadOnly,
    Denied,
    NotFound,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathAccessAssessment {
    pub normalized_path: String,
    pub is_dir: bool,
    pub is_reparse_point: bool,
    pub boundary: PermissionBoundary,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ProcessMemoryStats {
    pub working_set_bytes: u64,
    pub pagefile_bytes: u64,
    pub private_bytes: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct SystemMemoryStats {
    pub memory_load_percent: u32,
    pub total_phys_bytes: u64,
    pub available_phys_bytes: u64,
    pub low_memory_signal: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct SystemMemoryReleaseReport {
    pub before_working_set_bytes: Option<u64>,
    pub after_working_set_bytes: Option<u64>,
    pub before_available_phys_bytes: u64,
    pub after_available_phys_bytes: u64,
    pub before_memory_load_percent: u32,
    pub after_memory_load_percent: u32,
    pub trimmed_current_process: bool,
    pub trimmed_process_count: u32,
    pub scanned_process_count: u32,
    pub trimmed_system_file_cache: bool,
}

impl SystemMemoryReleaseReport {
    pub fn available_phys_delta(&self) -> u64 {
        self.after_available_phys_bytes
            .saturating_sub(self.before_available_phys_bytes)
    }
}

pub fn assess_path_access(path: &str) -> Result<PathAccessAssessment, PlatformError> {
    let normalized = normalize_path(path)?;
    let meta = std::fs::metadata(&normalized).map_err(|e| PlatformError {
        kind: map_io_error(&e),
        message: e.to_string(),
    })?;

    let boundary = if !meta.permissions().readonly() {
        PermissionBoundary::Allowed
    } else {
        PermissionBoundary::ReadOnly
    };

    Ok(PathAccessAssessment {
        normalized_path: normalized.clone(),
        is_dir: meta.is_dir(),
        is_reparse_point: is_reparse_point(&normalized).unwrap_or(false),
        boundary,
    })
}

pub fn capabilities() -> PlatformCapabilities {
    #[cfg(target_os = "windows")]
    {
        PlatformCapabilities {
            reveal_in_explorer: true,
            select_in_explorer: true,
            recycle_bin: true,
            stable_file_identity: true,
            volume_info: true,
        }
    }
    #[cfg(target_os = "macos")]
    {
        PlatformCapabilities {
            reveal_in_explorer: true,
            select_in_explorer: true,
            recycle_bin: true,
            stable_file_identity: true,
            volume_info: true,
        }
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        PlatformCapabilities {
            reveal_in_explorer: true,
            select_in_explorer: true,
            recycle_bin: true,
            stable_file_identity: cfg!(any(unix, target_os = "windows")),
            volume_info: true,
        }
    }
}

#[cfg(target_os = "windows")]
pub fn trim_process_memory() -> Result<(), PlatformError> {
    use windows_sys::Win32::System::ProcessStatus::EmptyWorkingSet;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    let process = unsafe { GetCurrentProcess() };
    let ok = unsafe { EmptyWorkingSet(process) };
    if ok == 0 {
        Err(PlatformError::new(
            PlatformErrorKind::System,
            format!("EmptyWorkingSet: {}", std::io::Error::last_os_error()),
        ))
    } else {
        Ok(())
    }
}

#[cfg(target_os = "windows")]
pub fn release_system_memory() -> Result<SystemMemoryReleaseReport, PlatformError> {
    release_memory_with(
        trim_interactive_process_working_sets,
        trim_system_file_cache,
    )
}

#[cfg(target_os = "windows")]
fn release_memory_with(
    trim_background: impl FnOnce(SystemMemoryStats) -> (u32, u32),
    trim_cache: impl FnOnce() -> Result<bool, PlatformError>,
) -> Result<SystemMemoryReleaseReport, PlatformError> {
    let before = system_memory_stats()?;
    let before_working_set_bytes = process_memory_stats().ok().map(|m| m.working_set_bytes);
    let current = trim_process_memory();
    let (scanned_process_count, trimmed_process_count) = trim_background(system_memory_stats()?);
    let trimmed_system_file_cache =
        system_memory_stats()?.low_memory_signal == Some(true) && trim_cache()?;
    if trimmed_process_count == 0 && !trimmed_system_file_cache {
        current.as_ref().map_err(Clone::clone)?;
    }
    // Measure after the worker and UI have had a chance to fault active pages back in.
    std::thread::sleep(std::time::Duration::from_millis(350));
    let after = system_memory_stats()?;
    Ok(SystemMemoryReleaseReport {
        before_working_set_bytes,
        after_working_set_bytes: process_memory_stats().ok().map(|m| m.working_set_bytes),
        before_available_phys_bytes: before.available_phys_bytes,
        after_available_phys_bytes: after.available_phys_bytes,
        before_memory_load_percent: before.memory_load_percent,
        after_memory_load_percent: after.memory_load_percent,
        trimmed_current_process: current.is_ok(),
        trimmed_process_count,
        scanned_process_count,
        trimmed_system_file_cache,
    })
}

#[cfg(target_os = "windows")]
pub fn process_memory_stats() -> Result<ProcessMemoryStats, PlatformError> {
    use std::mem::{size_of, zeroed};
    use windows_sys::Win32::System::ProcessStatus::{
        GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    let process = unsafe { GetCurrentProcess() };
    let mut counters: PROCESS_MEMORY_COUNTERS_EX = unsafe { zeroed() };
    counters.cb = size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
    let ok = unsafe {
        GetProcessMemoryInfo(
            process,
            (&mut counters as *mut PROCESS_MEMORY_COUNTERS_EX).cast(),
            counters.cb,
        )
    };
    if ok == 0 {
        Err(PlatformError::new(
            PlatformErrorKind::System,
            "GetProcessMemoryInfo failed",
        ))
    } else {
        Ok(ProcessMemoryStats {
            working_set_bytes: counters.WorkingSetSize as u64,
            pagefile_bytes: counters.PagefileUsage as u64,
            private_bytes: Some(counters.PrivateUsage as u64),
        })
    }
}

#[cfg(not(target_os = "windows"))]
pub fn process_memory_stats() -> Result<ProcessMemoryStats, PlatformError> {
    Err(PlatformError::new(
        PlatformErrorKind::Unsupported,
        "process memory stats are only implemented on Windows",
    ))
}

#[cfg(target_os = "windows")]
pub fn system_memory_stats() -> Result<SystemMemoryStats, PlatformError> {
    use std::mem::{size_of, zeroed};
    use std::sync::OnceLock;
    use windows_sys::Win32::System::Memory::{
        CreateMemoryResourceNotification, LowMemoryResourceNotification,
        QueryMemoryResourceNotification,
    };
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

    static LOW_MEMORY_HANDLE: OnceLock<Option<usize>> = OnceLock::new();

    let mut memory_status: MEMORYSTATUSEX = unsafe { zeroed() };
    memory_status.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
    let ok = unsafe { GlobalMemoryStatusEx(&mut memory_status) };
    if ok == 0 {
        return Err(PlatformError::new(
            PlatformErrorKind::System,
            "GlobalMemoryStatusEx failed",
        ));
    }

    let low_memory_signal = LOW_MEMORY_HANDLE
        .get_or_init(|| {
            let handle = unsafe { CreateMemoryResourceNotification(LowMemoryResourceNotification) };
            if handle.is_null() {
                None
            } else {
                Some(handle as usize)
            }
        })
        .and_then(|handle| {
            let mut state = 0;
            let ok = unsafe {
                QueryMemoryResourceNotification(handle as *mut core::ffi::c_void, &mut state)
            };
            if ok == 0 {
                None
            } else {
                Some(state != 0)
            }
        });

    Ok(SystemMemoryStats {
        memory_load_percent: memory_status.dwMemoryLoad,
        total_phys_bytes: memory_status.ullTotalPhys,
        available_phys_bytes: memory_status.ullAvailPhys,
        low_memory_signal,
    })
}

#[cfg(not(target_os = "windows"))]
pub fn system_memory_stats() -> Result<SystemMemoryStats, PlatformError> {
    Err(PlatformError::new(
        PlatformErrorKind::Unsupported,
        "system memory stats are only implemented on Windows",
    ))
}

#[cfg(not(target_os = "windows"))]
pub fn trim_process_memory() -> Result<(), PlatformError> {
    Err(PlatformError::new(
        PlatformErrorKind::Unsupported,
        "process memory trimming is only implemented on Windows",
    ))
}

#[cfg(not(target_os = "windows"))]
pub fn release_system_memory() -> Result<SystemMemoryReleaseReport, PlatformError> {
    Err(PlatformError::new(
        PlatformErrorKind::Unsupported,
        "system memory release is only implemented on Windows",
    ))
}

#[cfg(target_os = "windows")]
fn process_trim_policy(memory: SystemMemoryStats) -> (usize, u64) {
    const MIB: u64 = 1024 * 1024;
    // Avoid forcing large numbers of pages back into memory on the next app switch.
    if memory.low_memory_signal == Some(true) {
        return (12, 64 * MIB);
    }
    match memory.memory_load_percent {
        95.. => (12, 64 * MIB),
        85.. => (6, 128 * MIB),
        70.. => (3, 256 * MIB),
        _ => (0, 0),
    }
}

#[cfg(target_os = "windows")]
fn memory_pressure_eased(before: SystemMemoryStats, now: SystemMemoryStats) -> bool {
    now.low_memory_signal != Some(true)
        && (process_trim_policy(now).0 < process_trim_policy(before).0
            || before
                .memory_load_percent
                .saturating_sub(now.memory_load_percent)
                >= 3)
}

#[cfg(target_os = "windows")]
fn foreground_pid() -> Option<u32> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetWindowThreadProcessId,
    };
    let window = unsafe { GetForegroundWindow() };
    let mut pid = 0;
    if window.is_null() || unsafe { GetWindowThreadProcessId(window, &mut pid) } == 0 {
        return None;
    }
    (pid != 0).then_some(pid)
}

#[cfg(target_os = "windows")]
fn trim_interactive_process_working_sets(before: SystemMemoryStats) -> (u32, u32) {
    use std::mem::{size_of, zeroed};
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::System::ProcessStatus::{
        EmptyWorkingSet, EnumProcesses, GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX,
    };
    use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcessId, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SET_QUOTA,
    };

    struct Candidate {
        pid: u32,
        process: OwnedHandle,
        working_set_bytes: u64,
    }

    let (limit, threshold) = process_trim_policy(before);
    if limit == 0 {
        return (0, 0);
    }
    let Some(foreground) = foreground_pid() else {
        return (0, 0);
    };
    let current_pid = unsafe { GetCurrentProcessId() };
    let mut current_session_id = 0;
    let current_session_ok = unsafe { ProcessIdToSessionId(current_pid, &mut current_session_id) };
    if current_session_ok == 0 {
        return (0, 0);
    }

    let mut process_ids = vec![0u32; 1024];
    let ids = loop {
        let mut bytes_needed = 0u32;
        let ok = unsafe {
            EnumProcesses(
                process_ids.as_mut_ptr(),
                (process_ids.len() * size_of::<u32>()) as u32,
                &mut bytes_needed,
            )
        };
        if ok == 0 {
            return (0, 0);
        }
        let process_count = bytes_needed as usize / size_of::<u32>();
        if process_count < process_ids.len() {
            process_ids.truncate(process_count);
            break process_ids;
        }
        process_ids.resize(process_ids.len() * 2, 0);
    };

    let mut candidates = Vec::with_capacity(limit + 1);
    let mut scanned_process_count = 0;
    for pid in ids
        .into_iter()
        .filter(|pid| *pid != 0 && *pid != current_pid && *pid != foreground)
    {
        let process = unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SET_QUOTA,
                0,
                pid,
            )
        };
        if process.is_null() {
            continue;
        }
        // Hold the original process object until use. Reopening a PID after
        // ranking could select a different application that reused that PID.
        let process = unsafe { OwnedHandle::from_raw_handle(process) };
        let mut session_id = 0;
        let session_ok = unsafe { ProcessIdToSessionId(pid, &mut session_id) };
        if session_ok == 0 || session_id != current_session_id {
            continue;
        }

        let mut counters: PROCESS_MEMORY_COUNTERS_EX = unsafe { zeroed() };
        counters.cb = size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
        let ok = unsafe {
            GetProcessMemoryInfo(
                process.as_raw_handle(),
                (&mut counters as *mut PROCESS_MEMORY_COUNTERS_EX).cast(),
                counters.cb,
            )
        };
        if ok == 0 {
            continue;
        }

        let working_set_bytes = counters.WorkingSetSize as u64;
        if working_set_bytes < threshold {
            continue;
        }
        scanned_process_count += 1;
        candidates.push(Candidate {
            pid,
            process,
            working_set_bytes,
        });
        candidates.sort_unstable_by_key(|c| (std::cmp::Reverse(c.working_set_bytes), c.pid));
        candidates.truncate(limit);
    }

    let mut trimmed_process_count = 0u32;
    for (index, candidate) in candidates.into_iter().enumerate() {
        if index % 2 == 0 {
            let Ok(now) = system_memory_stats() else {
                break;
            };
            if memory_pressure_eased(before, now) {
                break;
            }
        }
        let Some(foreground) = foreground_pid() else {
            break;
        };
        if candidate.pid == foreground {
            continue;
        }
        let ok = unsafe { EmptyWorkingSet(candidate.process.as_raw_handle()) };
        if ok != 0 {
            trimmed_process_count = trimmed_process_count.saturating_add(1);
        }
    }

    (scanned_process_count, trimmed_process_count)
}

#[cfg(target_os = "windows")]
fn trim_system_file_cache() -> Result<bool, PlatformError> {
    use std::ptr::null;
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError};
    use windows_sys::Win32::Security::{
        AdjustTokenPrivileges, LookupPrivilegeValueW, LUID_AND_ATTRIBUTES, SE_PRIVILEGE_ENABLED,
        TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
    };
    use windows_sys::Win32::System::Memory::SetSystemFileCacheSize;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    let mut token = std::ptr::null_mut();
    let token_ok = unsafe {
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
            &mut token,
        )
    };
    if token_ok == 0 {
        return Ok(false);
    }

    let privilege_name: Vec<u16> = "SeIncreaseQuotaPrivilege\0".encode_utf16().collect();
    let mut luid = Default::default();
    let privilege_ok = unsafe { LookupPrivilegeValueW(null(), privilege_name.as_ptr(), &mut luid) };
    if privilege_ok == 0 {
        unsafe {
            CloseHandle(token);
        }
        return Ok(false);
    }

    let privileges = TOKEN_PRIVILEGES {
        PrivilegeCount: 1,
        Privileges: [LUID_AND_ATTRIBUTES {
            Luid: luid,
            Attributes: SE_PRIVILEGE_ENABLED,
        }],
    };
    let mut previous = TOKEN_PRIVILEGES::default();
    let mut length = 0;
    let adjusted = unsafe {
        AdjustTokenPrivileges(
            token,
            0,
            &privileges,
            std::mem::size_of_val(&previous) as u32,
            &mut previous,
            &mut length,
        )
    };
    let privilege_error = unsafe { GetLastError() };
    if adjusted == 0 || privilege_error != 0 {
        unsafe {
            CloseHandle(token);
        }
        return Ok(false);
    }

    let ok = unsafe { SetSystemFileCacheSize(usize::MAX, usize::MAX, 0) };
    let restored = previous.PrivilegeCount == 0
        || unsafe {
            AdjustTokenPrivileges(
                token,
                0,
                &previous,
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            ) != 0
                && GetLastError() == 0
        };
    let restore_error = std::io::Error::last_os_error();
    unsafe {
        CloseHandle(token);
    }
    if !restored {
        return Err(PlatformError::new(
            PlatformErrorKind::System,
            format!("AdjustTokenPrivileges (restore): {restore_error}"),
        ));
    }
    Ok(ok != 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "windows")]
    fn memory_at(load: u32, low: Option<bool>) -> SystemMemoryStats {
        SystemMemoryStats {
            memory_load_percent: load,
            total_phys_bytes: 100 * 1024 * 1024,
            available_phys_bytes: (100 - u64::from(load)) * 1024 * 1024,
            low_memory_signal: low,
        }
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn background_trim_scales_with_pressure_and_honors_windows_signal() {
        let policy = |load| process_trim_policy(memory_at(load, None));
        assert_eq!(policy(69).0, 0);
        assert_eq!(policy(70), (3, 256 * 1024 * 1024));
        assert_eq!(policy(85), (6, 128 * 1024 * 1024));
        assert_eq!(policy(95), (12, 64 * 1024 * 1024));
        assert_eq!(process_trim_policy(memory_at(65, Some(true))), policy(95));
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn background_trim_stops_when_pressure_drops_or_signal_clears() {
        let normal = |load| memory_at(load, Some(false));
        let low = |load| memory_at(load, Some(true));
        assert!(!memory_pressure_eased(normal(90), normal(88)));
        assert!(memory_pressure_eased(normal(90), normal(87)));
        assert!(memory_pressure_eased(normal(85), normal(84)));
        assert!(!memory_pressure_eased(low(90), low(85)));
        assert!(memory_pressure_eased(low(90), normal(90)));
    }

    #[cfg(windows)]
    #[test]
    fn memory_release_measures_only_the_test_process() {
        let mut pages = vec![0u8; 32 * 1024 * 1024];
        for page in pages.chunks_mut(4096) {
            page[0] = 1;
        }
        let report = release_memory_with(|_| (0, 0), || Ok(false)).unwrap();
        eprintln!("{report:?}");
        assert!(report.trimmed_current_process);
        assert_eq!(report.trimmed_process_count, 0);
        assert!(!report.trimmed_system_file_cache);
        assert!(report.before_working_set_bytes.unwrap() >= pages.len() as u64);
        assert!(report.after_working_set_bytes.is_some());
        assert!(pages.chunks(4096).all(|page| page[0] == 1));
    }

    #[test]
    fn reveal_invalid_path_is_error() {
        let res = reveal_in_explorer("/definitely/missing/dirotter/path");
        assert_eq!(
            res.expect_err("must error").kind,
            PlatformErrorKind::InvalidInput
        );
    }

    #[test]
    fn volume_info_current_dir() {
        let cwd = std::env::current_dir().expect("cwd");
        let info = volume_info(&cwd.display().to_string()).expect("volume info");
        assert!(info.total_bytes >= info.available_bytes);
    }

    #[test]
    fn list_volumes_returns_entries() {
        let volumes = list_volumes().expect("list volumes");
        assert!(!volumes.is_empty());
        assert!(volumes.iter().all(|volume| !volume.mount_point.is_empty()));
    }

    #[test]
    fn normalize_path_current_dir() {
        let cwd = std::env::current_dir().expect("cwd");
        let normalized = normalize_path(&cwd.display().to_string()).expect("normalize");
        assert!(!normalized.is_empty());
    }

    #[test]
    fn capabilities_have_core_features() {
        let c = capabilities();
        assert!(c.reveal_in_explorer);
        assert!(c.volume_info);
    }

    #[test]
    fn assess_path_access_current_dir() {
        let cwd = std::env::current_dir().expect("cwd");
        let assessment = assess_path_access(&cwd.display().to_string()).expect("assessment");
        assert!(assessment.is_dir);
        assert!(!assessment.normalized_path.is_empty());
    }

    #[test]
    fn assess_path_access_missing_path_error() {
        let missing = "/definitely/missing/dirotter/nope";
        let err = assess_path_access(missing).expect_err("must fail");
        assert_eq!(err.kind, PlatformErrorKind::InvalidInput);
    }
}
