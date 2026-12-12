use dirotter_platform::VolumeInfo;
use eframe::egui;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

#[derive(Default)]
pub(super) struct VolumeMonitor {
    root: String,
    volume: Option<VolumeInfo>,
    sampled: Option<Instant>,
    pending: Option<(String, Receiver<Option<VolumeInfo>>)>,
}

impl VolumeMonitor {
    pub(super) fn current(&self, root: &str) -> Option<&VolumeInfo> {
        self.volume.as_ref().filter(|_| self.root == root)
    }

    pub(super) fn refresh(&mut self, ctx: &egui::Context, root: &str, volumes: &mut [VolumeInfo]) {
        if self.root != root {
            self.root = root.to_owned();
            self.volume = None;
            self.sampled = None;
        }
        if let Some((pending_root, rx)) = &self.pending {
            let result = match rx.try_recv() {
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => None,
                Ok(volume) => volume,
            };
            if pending_root == root {
                self.volume = result;
                self.sampled = Some(Instant::now());
            }
            if let Some(info) = &self.volume {
                if let Some(entry) = volumes
                    .iter_mut()
                    .find(|v| v.mount_point == info.mount_point)
                {
                    *entry = info.clone();
                }
            }
            self.pending = None;
        }
        if root.is_empty()
            || self
                .sampled
                .is_some_and(|at| at.elapsed() < Duration::from_secs(3))
        {
            return;
        }
        let (tx, rx) = mpsc::channel();
        self.pending = Some((root.to_owned(), rx));
        let path = root.to_owned();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            if tx.send(dirotter_platform::volume_info(&path).ok()).is_ok() {
                ctx.request_repaint();
            }
        });
    }
}

#[test]
fn late_volume_sample_cannot_replace_current_drive() {
    let (tx, rx) = mpsc::channel();
    let mut monitor = VolumeMonitor {
        root: "old".into(),
        pending: Some(("old".into(), rx)),
        ..Default::default()
    };
    let ctx = egui::Context::default();
    monitor.refresh(&ctx, "new", &mut []);
    tx.send(Some(VolumeInfo {
        mount_point: "old".into(),
        name: String::new(),
        total_bytes: 9,
        available_bytes: 7,
    }))
    .unwrap();
    monitor.refresh(&ctx, "", &mut []);
    assert!(monitor.pending.is_none());
    assert!(monitor.current("").is_none());
}
