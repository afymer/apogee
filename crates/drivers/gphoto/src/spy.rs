use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::backend::{
    BackendError, CameraBackend, CameraEvent, Clock, ConfigEntry, ConnectInfo, RecoveryLevel,
};
use crate::types::CameraFileRef;

/// Deterministic virtual monotonic clock for unit tests.
#[derive(Clone, Debug, Default)]
pub struct FakeClock {
    now: Arc<Mutex<Duration>>,
}

impl FakeClock {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn advance(&self, delta: Duration) {
        let mut guard = self.now.lock().unwrap();
        *guard = guard.saturating_add(delta);
    }
}

impl Clock for FakeClock {
    fn now(&self) -> Duration {
        *self.now.lock().unwrap()
    }

    fn sleep(&self, duration: Duration) {
        self.advance(duration);
    }
}

/// Ordered backend operation logged by `SpyBackend`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BackendOp {
    Connect,
    Disconnect,
    GetConfig(String),
    SetConfig(String, String),
    CaptureImage,
    CapturePreview,
    WaitEvent(Duration),
    DownloadFile(CameraFileRef),
    DeleteFile(CameraFileRef),
    Recover(RecoveryLevel),
}

/// Timestamped backend operation in `SpyBackend`'s trace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TraceEntry {
    pub at: Duration,
    pub op: BackendOp,
}

/// Scripted, fault-injecting `CameraBackend` for deterministic behavioral tests.
pub struct SpyBackend {
    clock: FakeClock,
    trace: Vec<TraceEntry>,
    pub connect_queue: VecDeque<Result<ConnectInfo, BackendError>>,
    pub get_config_queue: VecDeque<Result<ConfigEntry, BackendError>>,
    pub set_config_queue: VecDeque<Result<(), BackendError>>,
    pub capture_image_queue: VecDeque<Result<CameraFileRef, BackendError>>,
    pub capture_preview_queue: VecDeque<Result<Vec<u8>, BackendError>>,
    pub wait_event_queue: VecDeque<Result<CameraEvent, BackendError>>,
    pub download_file_queue: VecDeque<Result<Vec<u8>, BackendError>>,
    pub delete_file_queue: VecDeque<Result<(), BackendError>>,
    seq: u64,
}

impl SpyBackend {
    pub fn new(clock: FakeClock) -> Self {
        Self {
            clock,
            trace: Vec::new(),
            connect_queue: VecDeque::new(),
            get_config_queue: VecDeque::new(),
            set_config_queue: VecDeque::new(),
            capture_image_queue: VecDeque::new(),
            capture_preview_queue: VecDeque::new(),
            wait_event_queue: VecDeque::new(),
            download_file_queue: VecDeque::new(),
            delete_file_queue: VecDeque::new(),
            seq: 0,
        }
    }

    pub fn ops(&self) -> Vec<BackendOp> {
        self.trace.iter().map(|e| e.op.clone()).collect()
    }

    pub fn timed_ops(&self) -> &[TraceEntry] {
        &self.trace
    }

    pub fn clear_trace(&mut self) {
        self.trace.clear();
    }

    fn record(&mut self, op: BackendOp) {
        self.trace.push(TraceEntry {
            at: self.clock.now(),
            op,
        });
    }
}

impl CameraBackend for SpyBackend {
    fn connect(&mut self, _timeout: Duration) -> Result<ConnectInfo, BackendError> {
        self.record(BackendOp::Connect);
        self.connect_queue.pop_front().unwrap_or_else(|| {
            Ok(ConnectInfo {
                model: Some("Canon EOS 7D".into()),
                usb_port: Some("usb:001,004".into()),
                capabilities: None,
            })
        })
    }

    fn disconnect(&mut self) -> Result<(), BackendError> {
        self.record(BackendOp::Disconnect);
        Ok(())
    }

    fn get_config(&mut self, key: &str, _timeout: Duration) -> Result<ConfigEntry, BackendError> {
        self.record(BackendOp::GetConfig(key.to_string()));
        self.get_config_queue.pop_front().unwrap_or_else(|| {
            Ok(ConfigEntry {
                key: key.to_string(),
                value: String::new(),
                choices: Vec::new(),
            })
        })
    }

    fn set_config(
        &mut self,
        key: &str,
        value: &str,
        _timeout: Duration,
    ) -> Result<(), BackendError> {
        self.record(BackendOp::SetConfig(key.to_string(), value.to_string()));
        self.set_config_queue.pop_front().unwrap_or(Ok(()))
    }

    fn capture_image(&mut self, _timeout: Duration) -> Result<CameraFileRef, BackendError> {
        self.record(BackendOp::CaptureImage);
        if let Some(res) = self.capture_image_queue.pop_front() {
            return res;
        }
        self.seq += 1;
        Ok(CameraFileRef {
            folder: "/".into(),
            filename: format!("capt{:04}.cr2", self.seq),
        })
    }

    fn capture_preview(&mut self, _timeout: Duration) -> Result<Vec<u8>, BackendError> {
        self.record(BackendOp::CapturePreview);
        self.capture_preview_queue
            .pop_front()
            .unwrap_or_else(|| Ok(vec![0xFF, 0xD8, 0xFF]))
    }

    fn wait_event(
        &mut self,
        poll_timeout: Duration,
        _hard_deadline: Duration,
    ) -> Result<CameraEvent, BackendError> {
        self.record(BackendOp::WaitEvent(poll_timeout));
        self.wait_event_queue
            .pop_front()
            .unwrap_or(Ok(CameraEvent::Timeout))
    }

    fn download_file(
        &mut self,
        path: &CameraFileRef,
        _timeout: Duration,
    ) -> Result<Vec<u8>, BackendError> {
        self.record(BackendOp::DownloadFile(path.clone()));
        self.download_file_queue
            .pop_front()
            .unwrap_or_else(|| Ok(vec![0x42; 16]))
    }

    fn delete_file(
        &mut self,
        path: &CameraFileRef,
        _timeout: Duration,
    ) -> Result<(), BackendError> {
        self.record(BackendOp::DeleteFile(path.clone()));
        self.delete_file_queue.pop_front().unwrap_or(Ok(()))
    }

    fn recover(&mut self, level: RecoveryLevel) {
        self.record(BackendOp::Recover(level));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state_machine::{CameraStateMachine, PtpState};

    // T1 — Post-Transition Drain Completeness (verifies I1)
    #[test]
    fn t1_post_transition_drain_completeness() {
        let clock = FakeClock::new();
        let spy = SpyBackend::new(clock.clone());
        let mut sm = CameraStateMachine::new(spy, clock);

        sm.connect().unwrap();
        sm.backend_mut().clear_trace();

        let stray = CameraFileRef {
            folder: "/".into(),
            filename: "orphan_001.cr2".into(),
        };
        sm.backend_mut().wait_event_queue.extend([
            Ok(CameraEvent::Unknown("ptp_unknown".into())),
            Ok(CameraEvent::PropertyChanged("iso".into())),
            Ok(CameraEvent::FileAdded(stray.clone())),
            Ok(CameraEvent::Timeout),
        ]);

        sm.capture_manual(Duration::from_millis(10), false).unwrap();
        sm.set_config("iso", "800").unwrap();

        let ops = sm.backend().ops();
        let download_orphan_idx = ops
            .iter()
            .position(|op| matches!(op, BackendOp::DownloadFile(p) if p == &stray))
            .expect("orphan FileAdded must be downloaded during drain");
        let set_iso_idx = ops
            .iter()
            .position(|op| matches!(op, BackendOp::SetConfig(k, v) if k == "iso" && v == "800"))
            .expect("iso config must be emitted after drain");

        assert!(
            download_orphan_idx < set_iso_idx,
            "All queued drain events including orphan download must finish before set_config('iso'): {ops:?}"
        );
        assert_eq!(sm.orphan_files_drained(), 1);
    }

    // T2 — LiveView Teardown Ordering & Cooldown (verifies I2)
    #[test]
    fn t2_liveview_teardown_ordering_and_cooldown() {
        let clock = FakeClock::new();
        let spy = SpyBackend::new(clock.clone());
        let mut sm = CameraStateMachine::new(spy, clock);

        sm.connect().unwrap();
        sm.enter_live_view().unwrap();
        assert_eq!(sm.state(), PtpState::LiveView);
        sm.backend_mut().clear_trace();

        sm.capture_manual(Duration::from_millis(10), false).unwrap();

        let timed = sm.backend().timed_ops();
        let vf_off_idx = timed
            .iter()
            .position(|e| {
                matches!(
                    &e.op,
                    BackendOp::SetConfig(k, v) if k == "eosviewfinder" && v == "0"
                )
            })
            .expect("eosviewfinder=0 must be emitted");
        let wait_idx = timed
            .iter()
            .position(|e| matches!(&e.op, BackendOp::WaitEvent(_)))
            .expect("drain wait_event must be emitted");
        let capture_idx = timed
            .iter()
            .position(|e| matches!(&e.op, BackendOp::CaptureImage))
            .expect("capture_image must be emitted");

        assert!(vf_off_idx < wait_idx && wait_idx < capture_idx);
        let cooldown_delta = timed[capture_idx].at.saturating_sub(timed[wait_idx].at);
        assert!(
            cooldown_delta >= Duration::from_millis(500),
            "Expected >= 500ms zero-USB cooldown, got {cooldown_delta:?}"
        );
    }

    // T3 — Config Idempotency & Exposure Silence (verifies I3)
    #[test]
    fn t3_config_idempotency_and_exposure_silence() {
        let clock = FakeClock::new();
        let spy = SpyBackend::new(clock.clone());
        let mut sm = CameraStateMachine::new(spy, clock.clone());

        sm.connect().unwrap();
        // Apply S1
        sm.set_config("iso", "400").unwrap();
        sm.set_config("imageformat", "RAW").unwrap();
        sm.set_config("capturetarget", "Internal RAM").unwrap();
        sm.backend_mut().clear_trace();

        // Capture 1 with S1 (no new config)
        sm.set_config("iso", "400").unwrap();
        sm.set_config("imageformat", "RAW").unwrap();
        sm.capture_manual(Duration::from_millis(10), false).unwrap();
        assert!(
            !sm.backend()
                .ops()
                .iter()
                .any(|op| matches!(op, BackendOp::SetConfig(_, _))),
            "Expected zero set_config ops before capture 1 when S1 already cached"
        );

        // Capture 2 with S1
        sm.backend_mut().clear_trace();
        sm.set_config("iso", "400").unwrap();
        sm.capture_manual(Duration::from_millis(10), false).unwrap();
        assert!(
            !sm.backend()
                .ops()
                .iter()
                .any(|op| matches!(op, BackendOp::SetConfig(_, _))),
            "Expected zero set_config ops before capture 2"
        );

        // Capture 3 with S1 except new ISO
        sm.backend_mut().clear_trace();
        sm.set_config("iso", "800").unwrap();
        sm.set_config("imageformat", "RAW").unwrap();
        sm.capture_manual(Duration::from_millis(10), false).unwrap();
        let set_ops: Vec<_> = sm
            .backend()
            .ops()
            .into_iter()
            .filter(|op| matches!(op, BackendOp::SetConfig(_, _)))
            .collect();
        assert_eq!(
            set_ops,
            vec![BackendOp::SetConfig("iso".into(), "800".into())]
        );

        // Concurrent config update S2 during ExposingBulb must be deferred until Draining -> Idle
        sm.backend_mut().clear_trace();
        sm.start_bulb(Duration::from_secs(5), false).unwrap();
        assert_eq!(sm.state(), PtpState::ExposingBulb);

        sm.set_config("iso", "1600").unwrap();
        assert!(
            !sm.backend().ops().iter().any(
                |op| matches!(op, BackendOp::SetConfig(k, _) | BackendOp::GetConfig(k) if k == "iso")
            ),
            "No get_config/set_config allowed during ExposingBulb"
        );

        clock.advance(Duration::from_secs(5));
        let bulb_file = CameraFileRef {
            folder: "/".into(),
            filename: "bulb_s2.cr2".into(),
        };
        sm.backend_mut()
            .wait_event_queue
            .push_back(Ok(CameraEvent::FileAdded(bulb_file.clone())));
        sm.backend_mut()
            .wait_event_queue
            .push_back(Ok(CameraEvent::Timeout));
        assert!(sm.poll_bulb().unwrap().is_some());

        let ops = sm.backend().ops();
        let download_idx = ops
            .iter()
            .position(|op| matches!(op, BackendOp::DownloadFile(p) if p == &bulb_file))
            .unwrap();
        let s2_idx = ops
            .iter()
            .position(|op| matches!(op, BackendOp::SetConfig(k, v) if k == "iso" && v == "1600"))
            .expect("Deferred S2 must be applied after Draining -> Idle");
        assert!(download_idx < s2_idx);
    }

    // T4A — Mid-Bulb Clean Abort (verifies I4)
    #[test]
    fn t4a_mid_bulb_clean_abort() {
        let clock = FakeClock::new();
        let spy = SpyBackend::new(clock.clone());
        let mut sm = CameraStateMachine::new(spy, clock.clone());

        sm.connect().unwrap();
        sm.start_bulb(Duration::from_secs(60), false).unwrap();
        clock.advance(Duration::from_secs(2));

        let bulb_file = CameraFileRef {
            folder: "/".into(),
            filename: "bulb_abort.cr2".into(),
        };
        sm.backend_mut()
            .wait_event_queue
            .push_back(Ok(CameraEvent::FileAdded(bulb_file.clone())));
        sm.backend_mut()
            .wait_event_queue
            .push_back(Ok(CameraEvent::Timeout));

        let res = sm.abort_bulb().unwrap();
        assert_eq!(res.file_ref, bulb_file);
        assert_eq!(sm.state(), PtpState::Idle);

        let timed = sm.backend().timed_ops();
        let release_entry = timed
            .iter()
            .find(|e| {
                matches!(
                    &e.op,
                    BackendOp::SetConfig(k, v) if k == "eosremoterelease" && v == "Release Full"
                )
            })
            .expect("Release Full must be emitted");
        assert_eq!(release_entry.at, Duration::from_secs(2));
    }

    // T4B — Mid-Bulb Failed Release Safety (verifies I4)
    #[test]
    fn t4b_mid_bulb_failed_release_transitions_to_faulted() {
        let clock = FakeClock::new();
        let spy = SpyBackend::new(clock.clone());
        let mut sm = CameraStateMachine::new(spy, clock.clone());

        sm.connect().unwrap();
        sm.start_bulb(Duration::from_secs(60), false).unwrap();
        clock.advance(Duration::from_secs(2));

        sm.backend_mut()
            .set_config_queue
            .push_back(Err(BackendError::Io(
                "USB I/O error on Release Full".into(),
            )));

        let err = sm.abort_bulb().unwrap_err();
        assert!(matches!(err, BackendError::Io(_)));
        assert_eq!(sm.state(), PtpState::Faulted);
    }

    // T5 — Orphan SDRAM Cleanup & Transient 0x2019 Recovery (verifies I1, I5)
    #[test]
    fn t5_orphan_sdram_cleanup_and_transient_0x2019_recovery() {
        let clock = FakeClock::new();
        let spy = SpyBackend::new(clock.clone());
        let mut sm = CameraStateMachine::new(spy, clock);

        sm.connect().unwrap();
        sm.backend_mut().clear_trace();

        let stray = CameraFileRef {
            folder: "/".into(),
            filename: "stray_sdram.cr2".into(),
        };
        sm.backend_mut()
            .set_config_queue
            .push_back(Err(BackendError::DeviceBusy("0x2019".into())));
        sm.backend_mut()
            .wait_event_queue
            .push_back(Ok(CameraEvent::FileAdded(stray.clone())));
        sm.backend_mut()
            .wait_event_queue
            .push_back(Ok(CameraEvent::Timeout));

        sm.set_config("iso", "1600").unwrap();
        assert_eq!(sm.state(), PtpState::Idle);
        assert_eq!(sm.orphan_files_drained(), 1);
        assert_eq!(sm.recovery_counts(), (0, 0, 0));

        // Persistent 0x2019 past retry budget (3 tries -> 4th attempt fails) enters Faulted
        for _ in 0..4 {
            sm.backend_mut()
                .set_config_queue
                .push_back(Err(BackendError::DeviceBusy("0x2019".into())));
        }
        let err = sm.set_config("iso", "3200").unwrap_err();
        assert!(err.is_device_busy());
        assert_eq!(sm.state(), PtpState::Faulted);
    }

    // T6 — Cache Invalidation Across Fault Recovery (verifies I3)
    #[test]
    fn t6_cache_invalidation_across_fault_recovery() {
        let clock = FakeClock::new();
        let spy = SpyBackend::new(clock.clone());
        let mut sm = CameraStateMachine::new(spy, clock);

        sm.connect().unwrap();
        sm.set_config("iso", "1600").unwrap();
        assert_eq!(sm.shadow().get("iso"), Some("1600"));

        // Induce fault on download
        sm.backend_mut()
            .download_file_queue
            .push_back(Err(BackendError::Timeout("download hung".into())));
        let _ = sm
            .capture_manual(Duration::from_millis(10), false)
            .unwrap_err();
        assert_eq!(sm.state(), PtpState::Faulted);
        assert!(sm.shadow().is_empty());

        sm.recover_from_fault().unwrap();
        sm.connect().unwrap();
        sm.backend_mut().clear_trace();

        sm.set_config("iso", "1600").unwrap();
        assert!(
            sm.backend()
                .ops()
                .contains(&BackendOp::SetConfig("iso".into(), "1600".into())),
            "ShadowConfig must be wiped across fault recovery so ISO=1600 is re-emitted"
        );
    }

    // T7 — Escalation Ladder & Counter Reset (verifies I5)
    #[test]
    fn t7_escalation_ladder_and_counter_reset() {
        let clock = FakeClock::new();
        let spy = SpyBackend::new(clock.clone());
        let mut sm = CameraStateMachine::new(spy, clock);

        sm.connect().unwrap();

        // Fault 1 -> L1
        sm.backend_mut()
            .download_file_queue
            .push_back(Err(BackendError::Timeout("hang 1".into())));
        assert!(sm.capture_manual(Duration::from_millis(10), false).is_err());
        assert_eq!(
            sm.recover_from_fault().unwrap(),
            RecoveryLevel::L1RestartWorker
        );

        // Fault 2 -> L2
        sm.connect().unwrap();
        sm.backend_mut()
            .download_file_queue
            .push_back(Err(BackendError::Timeout("hang 2".into())));
        assert!(sm.capture_manual(Duration::from_millis(10), false).is_err());
        assert_eq!(
            sm.recover_from_fault().unwrap(),
            RecoveryLevel::L2KillAndUsbReset
        );

        // Fault 3 -> L3
        sm.connect().unwrap();
        sm.backend_mut()
            .download_file_queue
            .push_back(Err(BackendError::Timeout("hang 3".into())));
        assert!(sm.capture_manual(Duration::from_millis(10), false).is_err());
        assert_eq!(sm.recover_from_fault().unwrap(), RecoveryLevel::L3PowerCut);

        // Reconnect and complete one full successful capture cycle -> resets counter to 0
        sm.connect().unwrap();
        sm.capture_manual(Duration::from_millis(10), false).unwrap();
        assert_eq!(sm.consecutive_faults(), 0);

        // Next fault must reset to L1 rather than jumping to L3
        sm.backend_mut()
            .download_file_queue
            .push_back(Err(BackendError::Timeout("hang 4".into())));
        assert!(sm.capture_manual(Duration::from_millis(10), false).is_err());
        assert_eq!(
            sm.recover_from_fault().unwrap(),
            RecoveryLevel::L1RestartWorker
        );
    }
}
