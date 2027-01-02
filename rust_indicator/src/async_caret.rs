//! Bounded background caret probing. The worker owns all COM state.
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use crate::caret_detector::{CaretDetector, CaretPos, DetectionSource};
use crate::win_ctx::ForegroundSnapshot;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotKey {
    pub fore: usize, pub focus: usize, pub raw_focus: usize, pub caret: usize,
    pub active: usize, pub ime_focus: usize, pub gui_info_ok: bool,
    pub tid: u32, pub langid: u16, pub exe: Option<String>,
    pub focus_generation: u64, pub config_generation: u64,
}
impl SnapshotKey {
    pub fn new(s: &ForegroundSnapshot, focus_generation: u64, config_generation: u64) -> Self {
        Self { fore: s.fore.0 as usize, focus: s.focus_hwnd.0 as usize,
            raw_focus: s.raw_focus_hwnd.0 as usize, caret: s.caret_hwnd.0 as usize,
            active: s.active_hwnd.0 as usize, ime_focus: s.ime_focus_hwnd.0 as usize,
            gui_info_ok: s.gui_info_ok, tid: s.tid, langid: s.langid, exe: s.exe.clone(),
            focus_generation, config_generation }
    }
}
#[derive(Clone)]
pub struct Request {
    pub key: SnapshotKey, pub id: u64, pub requested: Instant,
    pub methods: Vec<DetectionSource>, pub ime_comp_allowed: bool,
}
#[derive(Clone, Copy)]
pub struct NumericProbe {
    pub pos: Option<CaretPos>, pub popup_anchor: Option<CaretPos>,
    pub source: DetectionSource, pub readonly_doc: bool,
    pub held: bool, pub focus: Option<usize>,
}
impl NumericProbe {
    pub fn editable_pos(&self) -> Option<CaretPos> { if self.readonly_doc { None } else { self.pos } }
    pub fn editable_focus(&self) -> Option<usize> {
        if self.held || (self.editable_pos().is_none() && self.popup_anchor.is_none()) { None } else { self.focus }
    }
}
pub struct ResultItem { pub request: Request, pub completed: Instant, pub probe: NumericProbe }
impl ResultItem {
    pub fn valid(&self, key: &SnapshotKey, now: Instant, request_deadline: Duration) -> bool {
        const MAX_RESULT_AGE: Duration = Duration::from_millis(200);
        self.request.key == *key
            && now.saturating_duration_since(self.request.requested) <= request_deadline
            && now.saturating_duration_since(self.completed) <= MAX_RESULT_AGE
    }
}
#[derive(Default)]
struct Slots { request: Option<Request>, result: Option<ResultItem>, in_flight: bool, shutdown: bool }
struct Shared { slots: Mutex<Slots>, wake: Condvar }
pub struct AsyncCaret { shared: Arc<Shared> }
impl AsyncCaret {
    pub fn new(exe_dir: PathBuf, focus: Arc<AtomicU64>) -> Self {
        let shared = Arc::new(Shared { slots: Mutex::new(Slots::default()), wake: Condvar::new() });
        let worker = shared.clone();
        thread::spawn(move || {
            let mut detector = CaretDetector::new(exe_dir);
            let mut previous_key: Option<SnapshotKey> = None;
            loop {
                let request = {
                    let mut slots = worker.slots.lock().unwrap_or_else(|e| e.into_inner());
                    while slots.request.is_none() && !slots.shutdown {
                        slots = worker.wake.wait(slots).unwrap_or_else(|e| e.into_inner());
                    }
                    if slots.shutdown { slots.in_flight = false; break; }
                    slots.in_flight = true;
                    slots.request.take().unwrap()
                };
                if previous_key.as_ref() != Some(&request.key)
                    || request.key.exe.as_deref().is_some_and(|exe| exe.eq_ignore_ascii_case("chrome.exe"))
                {
                    detector.clear_hold();
                    previous_key = Some(request.key.clone());
                }
                let snap = ForegroundSnapshot::capture();
                let result = if focus.load(Ordering::Acquire) != request.key.focus_generation
                    || crate::config::generation() != request.key.config_generation
                    || snap.as_ref().map(|s| SnapshotKey::new(s, request.key.focus_generation, request.key.config_generation)).as_ref() != Some(&request.key) {
                    None
                } else {
                    let probe = detector.probe(snap.as_ref(), &request.methods, request.ime_comp_allowed);
                    let numeric = NumericProbe { pos: probe.pos, popup_anchor: probe.popup_anchor,
                        source: probe.source, readonly_doc: probe.readonly_doc,
                        held: probe.held, focus: probe.focus_hwnd.map(|h| h.0 as usize) };
                    let completed = Instant::now();
                    let after = ForegroundSnapshot::capture();
                    let current = focus.load(Ordering::Acquire) == request.key.focus_generation
                        && crate::config::generation() == request.key.config_generation
                        && after.as_ref().map(|s| SnapshotKey::new(s, request.key.focus_generation, request.key.config_generation)).as_ref() == Some(&request.key);
                    current.then_some(ResultItem { request, completed, probe: numeric })
                };
                let mut slots = worker.slots.lock().unwrap_or_else(|e| e.into_inner());
                slots.in_flight = false;
                if slots.shutdown { break; }
                let slot_focus = focus.load(Ordering::Acquire);
                let slot_config = crate::config::generation();
                let slot_snapshot = ForegroundSnapshot::capture().map(|s| {
                    SnapshotKey::new(&s, slot_focus, slot_config)
                });
                if let Some(result) = result.filter(|r| {
                    slot_focus == r.request.key.focus_generation
                        && slot_config == r.request.key.config_generation
                        && slot_snapshot.as_ref() == Some(&r.request.key)
                        && focus.load(Ordering::Acquire) == r.request.key.focus_generation
                        && crate::config::generation() == r.request.key.config_generation
                }) {
                    if crate::logger::caret_profile_enabled() {
                        log::debug!("[caret-profile] id={} request→ready={}us source={} hit={}",
                            result.request.id, result.completed.duration_since(result.request.requested).as_micros(),
                            result.probe.source.as_str(), result.probe.editable_pos().is_some());
                    }
                    debug_assert!(slots.result.is_none());
                    slots.result = Some(result);
                }
            }
        });
        Self { shared }
    }
    pub fn submit(&self, request: Request) -> bool {
        let mut slots = self.shared.slots.lock().unwrap_or_else(|e| e.into_inner());
        if slots.shutdown || slots.in_flight || slots.result.is_some() { return false; }
        slots.request = Some(request);
        self.shared.wake.notify_one();
        true
    }
    pub fn poll(&self) -> Option<ResultItem> {
        self.shared.slots.lock().unwrap_or_else(|e| e.into_inner()).result.take()
    }
}
impl Drop for AsyncCaret {
    fn drop(&mut self) {
        let mut slots = self.shared.slots.lock().unwrap_or_else(|e| e.into_inner());
        slots.shutdown = true;
        slots.request = None;
        slots.in_flight = false;
        self.shared.wake.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> SnapshotKey {
        SnapshotKey { fore: 1, focus: 2, raw_focus: 2, caret: 2, active: 1,
            ime_focus: 2, gui_info_ok: true, tid: 3, langid: 4, exe: Some("app.exe".into()),
            focus_generation: 5, config_generation: 6 }
    }
    fn request(id: u64) -> Request {
        Request { key: key(), id, requested: Instant::now(),
            methods: vec![DetectionSource::UiaSelection, DetectionSource::GuiInfo], ime_comp_allowed: false }
    }
    fn isolated() -> AsyncCaret {
        AsyncCaret { shared: Arc::new(Shared { slots: Mutex::new(Slots::default()), wake: Condvar::new() }) }
    }
    fn result(id: u64) -> ResultItem {
        ResultItem { request: request(id), completed: Instant::now(),
            probe: NumericProbe { pos: Some((1, 2, 3)), popup_anchor: Some((1, 2, 3)),
                source: DetectionSource::GuiInfo, readonly_doc: false, held: false, focus: Some(2) } }
    }
    #[test]
    fn popup_anchor_preserves_edit_focus_without_a_caret() {
        let probe = NumericProbe {
            pos: None,
            popup_anchor: Some((20, 30, 18)),
            source: DetectionSource::None,
            readonly_doc: false,
            held: false,
            focus: Some(7),
        };
        assert_eq!(probe.editable_pos(), None);
        assert_eq!(probe.editable_focus(), Some(7));
    }

    #[test]
    fn pending_latest_wins_and_method_order_is_preserved() {
        let worker = isolated();
        assert!(worker.submit(request(1)));
        assert!(worker.submit(request(2)));
        let slots = worker.shared.slots.lock().unwrap();
        let pending = slots.request.as_ref().unwrap();
        assert_eq!(pending.id, 2);
        assert_eq!(pending.methods, vec![DetectionSource::UiaSelection, DetectionSource::GuiInfo]);
    }
    #[test]
    fn in_flight_rejects_submit_and_result_is_not_overwritten() {
        let worker = isolated();
        {
            let mut slots = worker.shared.slots.lock().unwrap();
            slots.in_flight = true;
        }
        assert!(!worker.submit(request(2)));
        {
            let mut slots = worker.shared.slots.lock().unwrap();
            slots.in_flight = false;
            slots.result = Some(result(1));
        }
        assert!(!worker.submit(request(3)));
        assert_eq!(worker.poll().unwrap().request.id, 1);
        assert!(worker.submit(request(4)));
    }
    #[test]
    fn completed_worker_result_is_discarded_after_focus_generation_changes() {
        let result = result(1);
        let mut current = key();
        current.focus_generation += 1;
        assert!(!result.valid(&current, Instant::now(), Duration::from_millis(500)));
    }

    #[test]
    fn exact_key_focus_config_and_ttl_validation() {
        let result = result(1);
        let now = result.request.requested;
        assert!(result.valid(&key(), now, Duration::from_millis(500)));
        let mut changed = key(); changed.focus_generation += 1;
        assert!(!result.valid(&changed, now, Duration::from_millis(500)));
        changed = key(); changed.config_generation += 1;
        assert!(!result.valid(&changed, now, Duration::from_millis(500)));
        changed = key(); changed.caret += 1;
        assert!(!result.valid(&changed, now, Duration::from_millis(500)));
        assert!(!result.valid(&key(), now + Duration::from_millis(501), Duration::from_millis(500)));
        assert!(!result.valid(&key(), result.completed + Duration::from_millis(201), Duration::from_secs(1)));
    }
    #[test]
    fn drop_sets_shutdown_without_joining_and_clears_in_flight() {
        let worker = isolated();
        {
            let mut slots = worker.shared.slots.lock().unwrap();
            slots.in_flight = true;
            slots.request = Some(request(1));
        }
        let shared = worker.shared.clone();
        drop(worker);
        let slots = shared.slots.lock().unwrap();
        assert!(slots.shutdown);
        assert!(!slots.in_flight);
        assert!(slots.request.is_none());
    }
}
