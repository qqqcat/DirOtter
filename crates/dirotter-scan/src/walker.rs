use crate::{classify_error, ProfileTuning};
use dirotter_core::ScanErrorRecord;
use std::collections::VecDeque;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    mpsc::{self, Receiver, SyncSender},
    Arc, Condvar, Mutex,
};
use std::time::{Duration, Instant};

const INTERNAL_STAGING_DIR_NAME: &str = ".dirotter-staging";
pub(crate) const ENTRY_BATCH_SIZE: usize = 32;
const PARALLEL_DIRECTORY_THRESHOLD: usize = 128;

#[derive(Debug, Clone)]
pub struct EntryEvent {
    pub path: Arc<str>,
    pub parent_path: Arc<str>,
    pub name: Arc<str>,
    pub is_dir: bool,
    pub size: u64,
    pub metadata_backlog: usize,
}

pub enum WalkerEvent {
    Entry(EntryEvent),
    Entries(Vec<EntryEvent>),
    Error(ScanErrorRecord),
}

#[derive(Default)]
pub struct WalkerTimings {
    pub directory_io_ns: u64,
    pub metadata_io_ns: u64,
    pub metadata_queries: u64,
    pub parallel_metadata_batches: u64,
    pub send_ns: u64,
    pub sends: u64,
}

impl WalkerTimings {
    fn add(&mut self, other: Self) {
        self.directory_io_ns += other.directory_io_ns;
        self.metadata_io_ns += other.metadata_io_ns;
        self.metadata_queries += other.metadata_queries;
        self.parallel_metadata_batches += other.parallel_metadata_batches;
        self.send_ns += other.send_ns;
        self.sends += other.sends;
    }
}

struct MetadataBatch {
    parent_path: Arc<str>,
    entries: Vec<io::Result<fs::DirEntry>>,
}

struct MetadataResult {
    entries: Vec<EntryEvent>,
    children: Vec<PathBuf>,
}

enum Work {
    Directory(PathBuf),
    Metadata {
        batch: MetadataBatch,
        results: SyncSender<MetadataResult>,
    },
}

struct QueueState {
    ready: VecDeque<Work>,
    active: usize,
    waiting: usize,
}

struct WorkQueue {
    state: Mutex<QueueState>,
    ready: Condvar,
    backlog: AtomicUsize,
}

impl WorkQueue {
    fn new(root: PathBuf) -> Self {
        Self {
            state: Mutex::new(QueueState {
                ready: VecDeque::from([Work::Directory(root)]),
                active: 0,
                waiting: 0,
            }),
            ready: Condvar::new(),
            backlog: AtomicUsize::new(1),
        }
    }

    fn schedule_directories(&self, children: impl ExactSizeIterator<Item = PathBuf>) {
        let count = children.len();
        if count == 0 {
            return;
        }
        let mut state = self.state.lock().expect("work queue lock");
        state.ready.extend(children.map(Work::Directory));
        self.backlog.fetch_add(count, Ordering::Relaxed);
        for _ in 0..count.min(state.waiting) {
            self.ready.notify_one();
        }
    }

    fn try_schedule_metadata(
        &self,
        batch: MetadataBatch,
    ) -> Result<Receiver<MetadataResult>, MetadataBatch> {
        let mut state = self.state.lock().expect("work queue lock");
        // Reserve a worker already waiting for work. Directory producers may
        // then wait for these results without tying up the whole pool.
        if state.ready.len() >= state.waiting {
            return Err(batch);
        }
        let (results, receive) = mpsc::sync_channel(1);
        state.ready.push_back(Work::Metadata { batch, results });
        self.backlog.fetch_add(1, Ordering::Relaxed);
        self.ready.notify_one();
        Ok(receive)
    }

    fn next(&self, finished_work: bool, cancel: &AtomicBool) -> Option<Work> {
        let mut state = self.state.lock().expect("work queue lock");
        if finished_work {
            state.active -= 1;
            self.backlog.fetch_sub(1, Ordering::Relaxed);
        }

        loop {
            if cancel.load(Ordering::Relaxed) {
                let ready = state.ready.len();
                state.ready.clear();
                self.backlog.fetch_sub(ready, Ordering::Relaxed);
                self.ready.notify_all();
                return None;
            }
            if let Some(work) = state.ready.pop_front() {
                state.active += 1;
                return Some(work);
            }
            if state.active == 0 {
                self.ready.notify_all();
                return None;
            }

            state.waiting += 1;
            (state, _) = self
                .ready
                .wait_timeout(state, Duration::from_millis(50))
                .expect("work queue wait");
            state.waiting -= 1;
        }
    }
}

struct Walker<'a> {
    root: &'a str,
    tuning: ProfileTuning,
    queue: &'a WorkQueue,
    cancel: &'a AtomicBool,
    events: &'a SyncSender<WalkerEvent>,
    directory_backlog_throttle: usize,
    timings: WalkerTimings,
}

pub fn walk_events(
    root: PathBuf,
    tuning: ProfileTuning,
    cancel: Arc<AtomicBool>,
    event_tx: SyncSender<WalkerEvent>,
) -> WalkerTimings {
    let root_string = root.display().to_string();
    let queue = WorkQueue::new(root);
    let directory_backlog_throttle = tuning
        .deep_tasks_throttle
        .saturating_mul((tuning.deep_tasks_throttle / tuning.metadata_parallelism).max(1));
    std::thread::scope(|scope| {
        let mut workers = Vec::with_capacity(tuning.metadata_parallelism);
        for _ in 0..tuning.metadata_parallelism {
            workers.push(scope.spawn(|| {
                let mut walker = Walker {
                    root: &root_string,
                    tuning,
                    queue: &queue,
                    cancel: &cancel,
                    events: &event_tx,
                    directory_backlog_throttle,
                    timings: WalkerTimings::default(),
                };
                walker.run();
                walker.timings
            }));
        }

        let mut timings = WalkerTimings::default();
        for worker in workers {
            timings.add(worker.join().expect("walk worker"));
        }
        timings
    })
}

#[cfg(windows)]
pub(crate) fn is_local_windows_drive(path: &std::path::Path) -> bool {
    use std::path::{Component, Prefix};

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetDriveTypeW(root: *const u16) -> u32;
    }

    let Some(Component::Prefix(prefix)) = path.components().next() else {
        return false;
    };
    let drive = match prefix.kind() {
        Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) => drive,
        _ => return false,
    };
    let drive_root = [u16::from(drive), u16::from(b':'), u16::from(b'\\'), 0];
    // SAFETY: The buffer contains a nul-terminated UTF-16 drive root.
    let drive_type = unsafe { GetDriveTypeW(drive_root.as_ptr()) };
    const DRIVE_REMOVABLE: u32 = 2;
    const DRIVE_FIXED: u32 = 3;
    const DRIVE_RAMDISK: u32 = 6;
    matches!(drive_type, DRIVE_REMOVABLE | DRIVE_FIXED | DRIVE_RAMDISK)
}

#[cfg(not(windows))]
pub(crate) fn is_local_windows_drive(_: &std::path::Path) -> bool {
    false
}

impl Walker<'_> {
    fn run(&mut self) {
        let mut finished_work = false;
        while let Some(work) = self.queue.next(finished_work, self.cancel) {
            match work {
                Work::Directory(path) => {
                    self.walk_directory(path);
                    if self.queue.backlog.load(Ordering::Relaxed).saturating_sub(1)
                        > self.directory_backlog_throttle
                    {
                        std::thread::yield_now();
                    }
                }
                Work::Metadata { batch, results } => {
                    self.timings.parallel_metadata_batches += 1;
                    let _ = results.send(self.process_metadata(batch));
                }
            }
            finished_work = true;
        }
    }

    fn walk_directory(&mut self, path: PathBuf) {
        if self.cancel.load(Ordering::Relaxed) {
            return;
        }
        let display: Arc<str> = Arc::from(path.display().to_string());
        let (entries, elapsed, _) = self.retry_io(&display, "read_dir", || fs::read_dir(&path));
        self.timings.directory_io_ns += elapsed;
        let Some(mut directory) = entries else {
            return;
        };

        if !self.tuning.parallel_directory_metadata {
            self.walk_directory_serially(&display, directory);
            return;
        }

        let mut entries_seen = 0;
        let mut entries_since_pause = 0;
        let mut pending = Vec::new();
        while !self.cancel.load(Ordering::Relaxed) {
            let allow_parallel = entries_seen >= PARALLEL_DIRECTORY_THRESHOLD;
            let mut remaining = self.tuning.large_dir_entry_threshold + 1 - entries_since_pause;
            let mut batch = self.read_batch(&display, &mut directory, remaining);
            if batch.entries.is_empty() {
                break;
            }

            while allow_parallel
                && batch.entries.len() == ENTRY_BATCH_SIZE
                && remaining > ENTRY_BATCH_SIZE
                && pending.len() + 1 < self.tuning.metadata_parallelism
            {
                match self.queue.try_schedule_metadata(batch) {
                    Ok(results) => pending.push(results),
                    Err(local) => {
                        batch = local;
                        break;
                    }
                }
                entries_seen += ENTRY_BATCH_SIZE;
                remaining -= ENTRY_BATCH_SIZE;
                batch = self.read_batch(&display, &mut directory, remaining);
            }

            // Probe the last batch locally while the borrowed workers run, then
            // publish in directory iteration order. Only this worker owns a ReadDir.
            entries_seen += batch.entries.len();
            let local = self.process_metadata(batch);
            for results in pending.drain(..) {
                if let Ok(result) = results.recv() {
                    entries_since_pause += self.publish_metadata(result);
                }
            }
            entries_since_pause += self.publish_metadata(local);

            self.apply_large_directory_pause(&mut entries_since_pause);
        }
    }

    fn walk_directory_serially(&mut self, display: &Arc<str>, mut directory: fs::ReadDir) {
        let mut entries_since_pause = 0;
        while !self.cancel.load(Ordering::Relaxed) {
            let started = Instant::now();
            let next = directory.next();
            self.timings.directory_io_ns += started.elapsed().as_nanos() as u64;
            let Some(next) = next else {
                break;
            };
            if self.cancel.load(Ordering::Relaxed) {
                break;
            }
            let Some((entry, child)) = self.inspect_entry(display, next) else {
                continue;
            };
            if !self.send(WalkerEvent::Entry(entry)) {
                break;
            }
            self.queue.schedule_directories(child.into_iter());
            entries_since_pause += 1;
            self.apply_large_directory_pause(&mut entries_since_pause);
        }
    }

    fn apply_large_directory_pause(&self, entries_since_pause: &mut usize) {
        if *entries_since_pause > self.tuning.large_dir_entry_threshold {
            std::thread::sleep(Duration::from_millis(self.tuning.large_dir_backoff_ms));
            *entries_since_pause = 0;
        }
    }

    fn read_batch(
        &mut self,
        parent_path: &Arc<str>,
        directory: &mut fs::ReadDir,
        remaining: usize,
    ) -> MetadataBatch {
        let capacity = ENTRY_BATCH_SIZE.min(remaining);
        let mut entries = Vec::with_capacity(capacity);
        let started = Instant::now();
        for entry in directory.by_ref().take(capacity) {
            if self.cancel.load(Ordering::Relaxed) {
                break;
            }
            entries.push(entry);
        }
        self.timings.directory_io_ns += started.elapsed().as_nanos() as u64;
        MetadataBatch {
            parent_path: Arc::clone(parent_path),
            entries,
        }
    }

    fn process_metadata(&mut self, batch: MetadataBatch) -> MetadataResult {
        let mut events = Vec::with_capacity(batch.entries.len());
        let mut children = Vec::new();
        for entry in batch.entries {
            if self.cancel.load(Ordering::Relaxed) {
                break;
            }
            let Some((event, child)) = self.inspect_entry(&batch.parent_path, entry) else {
                continue;
            };
            events.push(event);
            children.extend(child);
        }

        MetadataResult {
            entries: events,
            children,
        }
    }

    fn inspect_entry(
        &mut self,
        parent_path: &Arc<str>,
        entry: io::Result<fs::DirEntry>,
    ) -> Option<(EntryEvent, Option<PathBuf>)> {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                self.report_error(parent_path, "read_dir entry", error);
                return None;
            }
        };
        let path = entry.path();
        let name = path.file_name().expect("directory entry has a name");
        if name == INTERNAL_STAGING_DIR_NAME {
            return None;
        }
        let display: Arc<str> = Arc::from(path.display().to_string());
        if display.as_ref() == self.root {
            return None;
        }
        let (metadata, elapsed, queries) =
            self.retry_io(&display, "metadata", || fs::symlink_metadata(&path));
        self.timings.metadata_io_ns += elapsed;
        self.timings.metadata_queries += queries;
        let metadata = metadata?;
        let is_dir = metadata.is_dir();
        let event = EntryEvent {
            path: display,
            parent_path: Arc::clone(parent_path),
            name: Arc::from(name.to_string_lossy().as_ref()),
            is_dir,
            size: if is_dir { 0 } else { metadata.len() },
            metadata_backlog: self.queue.backlog.load(Ordering::Relaxed),
        };
        Some((event, is_dir.then_some(path)))
    }

    fn publish_metadata(&mut self, result: MetadataResult) -> usize {
        let count = result.entries.len();
        // The directory entry reaches the aggregator before any of its children.
        if count > 0 && self.send(WalkerEvent::Entries(result.entries)) {
            self.queue.schedule_directories(result.children.into_iter());
        }
        count
    }

    fn retry_io<T>(
        &mut self,
        path: &str,
        operation: &str,
        mut query: impl FnMut() -> io::Result<T>,
    ) -> (Option<T>, u64, u64) {
        let mut elapsed = 0;
        for attempt in 0..=self.tuning.error_retry_limit {
            let started = Instant::now();
            let result = query();
            elapsed += started.elapsed().as_nanos() as u64;
            match result {
                Ok(value) => return (Some(value), elapsed, u64::from(attempt) + 1),
                Err(error) => {
                    self.report_error(path, operation, error);
                    if attempt == self.tuning.error_retry_limit
                        || self.cancel.load(Ordering::Relaxed)
                    {
                        return (None, elapsed, u64::from(attempt) + 1);
                    }
                    std::thread::sleep(Duration::from_millis(
                        self.tuning.network_retry_backoff_ms * (u64::from(attempt) + 1),
                    ));
                }
            }
        }
        unreachable!("retry loop returns after the final attempt")
    }

    fn report_error(&mut self, path: &str, operation: &str, error: io::Error) {
        let reason = format!("{operation}: {error}");
        self.send(WalkerEvent::Error(ScanErrorRecord {
            path: path.to_owned(),
            kind: classify_error(&reason),
            reason,
        }));
    }

    fn send(&mut self, event: WalkerEvent) -> bool {
        let started = Instant::now();
        let sent = self.events.send(event).is_ok();
        self.timings.send_ns += started.elapsed().as_nanos() as u64;
        self.timings.sends += 1;
        if !sent {
            self.cancel.store(true, Ordering::Relaxed);
        }
        sent
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ScanConfig, ScanMode};
    use std::sync::mpsc;

    #[test]
    fn nonparallel_profiles_send_each_file_without_waiting_for_a_batch() {
        let fixture = dirotter_testkit::FixtureTree::wide_tree(4).expect("wide tree");
        for mode in [ScanMode::Deep, ScanMode::LargeDisk] {
            let (tx, rx) = mpsc::sync_channel(0);
            let path = fixture.root.clone();
            let worker = std::thread::spawn(move || {
                walk_events(
                    path,
                    ScanConfig::for_mode(mode).tuned(),
                    Arc::new(AtomicBool::new(false)),
                    tx,
                )
            });

            for _ in 0..4 {
                match rx.recv_timeout(Duration::from_secs(5)).expect("live entry") {
                    WalkerEvent::Entry(entry) => assert_eq!(entry.size, 64),
                    WalkerEvent::Entries(_) => panic!("{mode:?} held entries in a batch"),
                    WalkerEvent::Error(error) => panic!("unexpected scan error: {error:?}"),
                }
            }
            drop(rx);
            let timings = worker.join().expect("walker");
            assert_eq!(timings.metadata_queries, 4);
            assert_eq!(timings.sends, 4);
            assert_eq!(timings.parallel_metadata_batches, 0);
        }
    }

    #[cfg(windows)]
    #[test]
    fn quick_walk_keeps_wide_directory_entries_in_enumeration_order() {
        let fixture = dirotter_testkit::FixtureTree::wide_tree(512).expect("wide tree");
        let expected: Vec<_> = fs::read_dir(&fixture.root)
            .expect("enumerate fixture")
            .map(|entry| entry.expect("directory entry").file_name())
            .collect();
        let (tx, rx) = mpsc::sync_channel(0);
        let path = fixture.root.clone();
        let worker = std::thread::spawn(move || {
            walk_events(
                path,
                ScanConfig::default().tuned(),
                Arc::new(AtomicBool::new(false)),
                tx,
            )
        });

        let mut observed = Vec::new();
        loop {
            match rx.recv_timeout(Duration::from_secs(5)) {
                Ok(WalkerEvent::Entries(entries)) => {
                    // Give the walker time to encounter a busy receiver.
                    if observed.is_empty() {
                        std::thread::sleep(Duration::from_millis(30));
                    }
                    observed.extend(
                        entries
                            .into_iter()
                            .map(|entry| std::ffi::OsString::from(entry.name.as_ref())),
                    );
                }
                Ok(WalkerEvent::Entry(_)) => panic!("Quick did not batch entries"),
                Ok(WalkerEvent::Error(error)) => panic!("unexpected scan error: {error:?}"),
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => panic!("walker did not finish"),
            }
        }
        let timings = worker.join().expect("walker");
        assert_eq!(observed, expected);
        assert!(timings.parallel_metadata_batches > 0);
        assert!(timings.send_ns >= 5_000_000);
    }

    #[cfg(windows)]
    #[test]
    fn unc_roots_do_not_use_parallel_directory_metadata() {
        use std::path::Path;

        assert!(!is_local_windows_drive(Path::new(r"\\server\share")));
        assert!(!is_local_windows_drive(Path::new(r"\\?\UNC\server\share")));
    }

    #[cfg(windows)]
    #[test]
    fn wide_walk_can_cancel_while_metadata_workers_are_sending() {
        let fixture = dirotter_testkit::FixtureTree::wide_tree(512).expect("wide tree");
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let (tx, rx) = mpsc::sync_channel(0);
        let path = fixture.root.clone();
        let worker = std::thread::spawn(move || {
            walk_events(path, ScanConfig::default().tuned(), worker_cancel, tx)
        });

        let mut received = 0;
        while received <= PARALLEL_DIRECTORY_THRESHOLD {
            match rx.recv_timeout(Duration::from_secs(5)).expect("live batch") {
                WalkerEvent::Entries(entries) => received += entries.len(),
                WalkerEvent::Entry(_) => panic!("Quick did not batch entries"),
                WalkerEvent::Error(error) => panic!("unexpected scan error: {error:?}"),
            }
        }

        cancel.store(true, Ordering::Relaxed);
        loop {
            match rx.recv_timeout(Duration::from_secs(5)) {
                Ok(WalkerEvent::Entries(entries)) => received += entries.len(),
                Ok(WalkerEvent::Entry(_)) => panic!("Quick did not batch entries"),
                Ok(WalkerEvent::Error(error)) => panic!("unexpected scan error: {error:?}"),
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => panic!("cancelled walker did not exit"),
            }
        }
        let timings = worker.join().expect("cancelled walker");
        assert!(received < 512, "the walker completed instead of cancelling");
        assert_eq!(received as u64, timings.metadata_queries);
    }
}
