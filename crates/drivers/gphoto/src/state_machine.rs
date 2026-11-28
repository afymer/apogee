use std::collections::BTreeMap;
use std::time::Duration;

use tracing::{debug, info, warn};

use crate::backend::{
    BackendError, CameraBackend, CameraEvent, Clock, ConfigEntry, ConnectInfo, RecoveryLevel,
};
use crate::types::CameraFileRef;

/// PTP state machine states (Section 2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PtpState {
    Disconnected,
    Draining,
    Idle,
    LiveView,
    Cooldown,
    ExposingManual,
    ExposingBulb,
    Transferring,
    Faulted,
}

/// Hard per-operation deadlines and protocol timing constants (I1, I2, I5).
#[derive(Clone, Debug)]
pub struct PtpTimeouts {
    pub connect: Duration,
    pub config: Duration,
    pub drain_poll: Duration,
    pub drain_deadline: Duration,
    pub manual_capture_margin: Duration,
    pub bulb_readout: Duration,
    pub download: Duration,
    pub delete: Duration,
    pub preview: Duration,
    pub live_view_cooldown: Duration,
    pub busy_retry_budget: u32,
    pub busy_retry_backoff: Duration,
    pub max_drain_events: usize,
}

impl Default for PtpTimeouts {
    fn default() -> Self {
        Self {
            connect: Duration::from_secs(10),
            config: Duration::from_secs(2),
            drain_poll: Duration::from_millis(75),
            drain_deadline: Duration::from_millis(1500),
            manual_capture_margin: Duration::from_secs(10),
            bulb_readout: Duration::from_secs(15),
            download: Duration::from_secs(15),
            delete: Duration::from_secs(10),
            preview: Duration::from_secs(2),
            live_view_cooldown: Duration::from_millis(500),
            busy_retry_budget: 3,
            busy_retry_backoff: Duration::from_millis(200),
            max_drain_events: 256,
        }
    }
}

/// Confirmed camera config cache for dirty-write deduplication (I3).
///
/// Cleared completely on any transition to `Disconnected` or `Faulted`.
#[derive(Clone, Debug, Default)]
pub struct ShadowConfig {
    values: BTreeMap<String, String>,
}

impl ShadowConfig {
    pub fn get(&self, key: &str) -> Option<&str> {
        self.values.get(key).map(String::as_str)
    }

    pub fn set(&mut self, key: impl Into<String>, value: impl Into<String>) {
        self.values.insert(key.into(), value.into());
    }

    pub fn clear(&mut self) {
        self.values.clear();
    }

    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }
}

/// Result of a completed capture + transfer cycle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CaptureResult {
    pub file_ref: CameraFileRef,
    pub data: Vec<u8>,
}

/// Active bulb exposure tracking (I4).
#[derive(Clone, Copy, Debug)]
struct BulbState {
    start: Duration,
    deadline: Duration,
    delete_from_cf: bool,
}

/// Returns `true` if `path` resides on a CF/SD card rather than Canon SDRAM (`"/"`).
pub fn is_cf_storage_path(path: &CameraFileRef) -> bool {
    path.folder.starts_with("/store_") || path.folder.contains("DCIM")
}

/// Pure, deterministic Canon EOS 7D PTP state machine driven over `CameraBackend` and `Clock`.
pub struct CameraStateMachine<B: CameraBackend, C: Clock> {
    state: PtpState,
    shadow: ShadowConfig,
    pending_config: BTreeMap<String, String>,
    consecutive_faults: u32,
    bulb: Option<BulbState>,
    connect_info: Option<ConnectInfo>,
    orphan_files_drained: u64,
    l1_recoveries: u64,
    l2_recoveries: u64,
    l3_recoveries: u64,
    timeouts: PtpTimeouts,
    backend: B,
    clock: C,
}

impl<B: CameraBackend, C: Clock> CameraStateMachine<B, C> {
    pub fn new(backend: B, clock: C) -> Self {
        Self::with_timeouts(backend, clock, PtpTimeouts::default())
    }

    pub fn with_timeouts(backend: B, clock: C, timeouts: PtpTimeouts) -> Self {
        Self {
            state: PtpState::Disconnected,
            shadow: ShadowConfig::default(),
            pending_config: BTreeMap::new(),
            consecutive_faults: 0,
            bulb: None,
            connect_info: None,
            orphan_files_drained: 0,
            l1_recoveries: 0,
            l2_recoveries: 0,
            l3_recoveries: 0,
            timeouts,
            backend,
            clock,
        }
    }

    pub fn state(&self) -> PtpState {
        self.state
    }

    pub fn shadow(&self) -> &ShadowConfig {
        &self.shadow
    }

    pub fn consecutive_faults(&self) -> u32 {
        self.consecutive_faults
    }

    pub fn connect_info(&self) -> Option<&ConnectInfo> {
        self.connect_info.as_ref()
    }

    pub fn orphan_files_drained(&self) -> u64 {
        self.orphan_files_drained
    }

    pub fn recovery_counts(&self) -> (u64, u64, u64) {
        (self.l1_recoveries, self.l2_recoveries, self.l3_recoveries)
    }

    pub fn backend(&self) -> &B {
        &self.backend
    }

    pub fn backend_mut(&mut self) -> &mut B {
        &mut self.backend
    }

    pub fn clock(&self) -> &C {
        &self.clock
    }

    /// Validates and performs a state transition, clearing `ShadowConfig` on `Disconnected` or `Faulted` (I3).
    fn transition(&mut self, next: PtpState) {
        #[allow(clippy::unnested_or_patterns)]
        let legal = matches!(
            (self.state, next),
            (
                PtpState::Disconnected,
                PtpState::Draining | PtpState::Faulted
            ) | (PtpState::Draining, PtpState::Idle | PtpState::Faulted)
                | (
                    PtpState::Idle,
                    PtpState::LiveView
                        | PtpState::ExposingManual
                        | PtpState::ExposingBulb
                        | PtpState::Disconnected
                        | PtpState::Faulted
                )
                | (PtpState::LiveView, PtpState::Draining | PtpState::Faulted)
                | (PtpState::Cooldown, PtpState::Idle)
                | (
                    PtpState::ExposingManual,
                    PtpState::Transferring | PtpState::Draining | PtpState::Faulted
                )
                | (
                    PtpState::ExposingBulb,
                    PtpState::Transferring | PtpState::Draining | PtpState::Faulted
                )
                | (
                    PtpState::Transferring,
                    PtpState::Draining | PtpState::Faulted
                )
                | (PtpState::Faulted, PtpState::Disconnected)
        ) || (self.state == PtpState::Draining && next == PtpState::Cooldown);

        debug_assert!(
            legal,
            "Illegal PTP state transition: {:?} -> {:?}",
            self.state, next
        );

        self.state = next;
        if matches!(next, PtpState::Disconnected | PtpState::Faulted) {
            self.shadow.clear();
        }
    }

    fn enter_faulted(&mut self) {
        self.bulb = None;
        self.consecutive_faults = self.consecutive_faults.saturating_add(1);
        self.transition(PtpState::Faulted);
    }

    /// I1 — Quiescent Drain Barrier: loops `wait_event` until `Timeout`.
    /// Any `FileAdded` observed during draining is downloaded (and deleted if on CF).
    fn drain_to_quiescent(&mut self) -> Result<(), BackendError> {
        for _ in 0..self.timeouts.max_drain_events {
            match self
                .backend
                .wait_event(self.timeouts.drain_poll, self.timeouts.drain_deadline)
            {
                Ok(CameraEvent::Timeout) => return Ok(()),
                Ok(CameraEvent::FileAdded(file_ref)) => {
                    self.orphan_files_drained += 1;
                    warn!(
                        "Draining orphan FileAdded {}/{} from camera",
                        file_ref.folder, file_ref.filename
                    );
                    if let Err(err) = self
                        .backend
                        .download_file(&file_ref, self.timeouts.download)
                    {
                        self.enter_faulted();
                        return Err(err);
                    }
                    if is_cf_storage_path(&file_ref)
                        && let Err(err) = self.backend.delete_file(&file_ref, self.timeouts.delete)
                    {
                        self.enter_faulted();
                        return Err(err);
                    }
                }
                Ok(_) => continue,
                Err(err) => {
                    self.enter_faulted();
                    return Err(err);
                }
            }
        }

        let err = BackendError::Timeout("Drain loop exceeded max_drain_events".into());
        self.enter_faulted();
        Err(err)
    }

    /// Connects to the camera and drains the event queue before entering `Idle`.
    pub fn connect(&mut self) -> Result<ConnectInfo, BackendError> {
        if self.state != PtpState::Disconnected {
            return Err(BackendError::Protocol(format!(
                "Cannot connect from state {:?}",
                self.state
            )));
        }

        match self.backend.connect(self.timeouts.connect) {
            Ok(info) => {
                self.connect_info = Some(info.clone());
                self.transition(PtpState::Draining);
                self.drain_to_quiescent()?;
                self.transition(PtpState::Idle);
                Ok(info)
            }
            Err(err) => {
                self.enter_faulted();
                Err(err)
            }
        }
    }

    /// Cleanly disconnects from the camera and clears `ShadowConfig`.
    pub fn disconnect(&mut self) -> Result<(), BackendError> {
        if self.state == PtpState::Disconnected {
            return Ok(());
        }
        if self.state == PtpState::LiveView {
            self.exit_live_view()?;
        }
        if self.state == PtpState::Idle {
            let res = self.backend.disconnect();
            self.connect_info = None;
            self.transition(PtpState::Disconnected);
            return res;
        }
        Err(BackendError::Protocol(format!(
            "Cannot disconnect from state {:?}",
            self.state
        )))
    }

    /// I2 — Enters `LiveView` from `Idle` by setting `eosviewfinder=1`.
    pub fn enter_live_view(&mut self) -> Result<(), BackendError> {
        if self.state == PtpState::LiveView {
            return Ok(());
        }
        if self.state != PtpState::Idle {
            return Err(BackendError::Protocol(format!(
                "Cannot enter LiveView from state {:?}",
                self.state
            )));
        }

        self.set_config_with_busy_retry("eosviewfinder", "1")?;
        self.transition(PtpState::LiveView);
        Ok(())
    }

    /// Captures a LiveView preview frame, entering `LiveView` first if in `Idle`.
    pub fn capture_preview(&mut self) -> Result<Vec<u8>, BackendError> {
        if self.state == PtpState::Idle {
            self.enter_live_view()?;
        }
        if self.state != PtpState::LiveView {
            return Err(BackendError::Protocol(format!(
                "Cannot capture preview in state {:?}",
                self.state
            )));
        }

        match self.backend.capture_preview(self.timeouts.preview) {
            Ok(bytes) => Ok(bytes),
            Err(err) => {
                self.enter_faulted();
                Err(err)
            }
        }
    }

    /// I2 — Exits `LiveView`: `eosviewfinder=0` -> `Draining` -> `Cooldown` (>= 500ms zero USB) -> `Idle`.
    pub fn exit_live_view(&mut self) -> Result<(), BackendError> {
        if self.state != PtpState::LiveView {
            return Err(BackendError::Protocol(format!(
                "Cannot exit LiveView from state {:?}",
                self.state
            )));
        }

        if let Err(err) = self
            .backend
            .set_config("eosviewfinder", "0", self.timeouts.config)
        {
            self.enter_faulted();
            return Err(err);
        }

        self.transition(PtpState::Draining);
        self.drain_to_quiescent()?;

        self.transition(PtpState::Cooldown);
        self.clock.sleep(self.timeouts.live_view_cooldown);
        self.transition(PtpState::Idle);
        self.flush_pending_config()?;
        Ok(())
    }

    fn ensure_idle(&mut self) -> Result<(), BackendError> {
        match self.state {
            PtpState::Idle => Ok(()),
            PtpState::LiveView => self.exit_live_view(),
            other => Err(BackendError::Protocol(format!(
                "Expected Idle or LiveView, got {other:?}"
            ))),
        }
    }

    /// I3 — Sets a config key using `ShadowConfig` deduplication.
    ///
    /// If called during `ExposingManual`, `ExposingBulb`, or `Transferring`, the update is queued
    /// in `pending_config` with zero USB traffic and applied after `Draining -> Idle`.
    pub fn set_config(&mut self, key: &str, value: &str) -> Result<(), BackendError> {
        if matches!(
            self.state,
            PtpState::ExposingManual | PtpState::ExposingBulb | PtpState::Transferring
        ) {
            debug!("Deferring config {key}={value} during {:?}", self.state);
            self.pending_config
                .insert(key.to_string(), value.to_string());
            return Ok(());
        }

        self.ensure_idle()?;

        if self.shadow.get(key) == Some(value) {
            return Ok(());
        }

        self.set_config_with_busy_retry(key, value)?;
        self.shadow.set(key, value);
        Ok(())
    }

    /// I3 — Reads a config key; forbidden in `Exposing*` and `Transferring`.
    pub fn get_config(&mut self, key: &str) -> Result<ConfigEntry, BackendError> {
        if self.state != PtpState::Idle {
            return Err(BackendError::Protocol(format!(
                "get_config('{key}') forbidden in state {:?}",
                self.state
            )));
        }

        let mut attempt = 0u32;
        loop {
            match self.backend.get_config(key, self.timeouts.config) {
                Ok(entry) => return Ok(entry),
                Err(err) if err.is_device_busy() && attempt < self.timeouts.busy_retry_budget => {
                    attempt += 1;
                    warn!("get_config('{key}') returned 0x2019 (attempt {attempt}); draining");
                    self.drain_to_quiescent()?;
                    self.clock.sleep(self.timeouts.busy_retry_backoff);
                }
                Err(err) => {
                    if err.is_fatal() || err.is_device_busy() {
                        self.enter_faulted();
                    }
                    return Err(err);
                }
            }
        }
    }

    fn set_config_with_busy_retry(&mut self, key: &str, value: &str) -> Result<(), BackendError> {
        let mut attempt = 0u32;
        loop {
            match self.backend.set_config(key, value, self.timeouts.config) {
                Ok(()) => return Ok(()),
                Err(err) if err.is_device_busy() && attempt < self.timeouts.busy_retry_budget => {
                    attempt += 1;
                    warn!(
                        "set_config('{key}', '{value}') returned 0x2019 (attempt {attempt}/{}); draining",
                        self.timeouts.busy_retry_budget
                    );
                    self.drain_to_quiescent()?;
                    self.clock.sleep(self.timeouts.busy_retry_backoff);
                }
                Err(err) => {
                    self.enter_faulted();
                    return Err(err);
                }
            }
        }
    }

    fn flush_pending_config(&mut self) -> Result<(), BackendError> {
        if self.pending_config.is_empty() || self.state != PtpState::Idle {
            return Ok(());
        }
        let pending = std::mem::take(&mut self.pending_config);
        for (key, value) in pending {
            self.set_config(&key, &value)?;
        }
        Ok(())
    }

    /// Executes a manual-shutter capture: `Idle -> ExposingManual -> Transferring -> Draining -> Idle`.
    pub fn capture_manual(
        &mut self,
        exposure: Duration,
        delete_from_cf: bool,
    ) -> Result<CaptureResult, BackendError> {
        self.ensure_idle()?;
        self.transition(PtpState::ExposingManual);

        let timeout = exposure.saturating_add(self.timeouts.manual_capture_margin);
        let file_ref = match self.backend.capture_image(timeout) {
            Ok(file_ref) => file_ref,
            Err(err) => {
                self.enter_faulted();
                return Err(err);
            }
        };

        self.transition(PtpState::Transferring);
        self.transfer_and_finish(file_ref, delete_from_cf)
    }

    /// I4 — Starts an atomic bulb exposure: `Idle -> ExposingBulb`.
    pub fn start_bulb(
        &mut self,
        duration: Duration,
        delete_from_cf: bool,
    ) -> Result<(), BackendError> {
        self.ensure_idle()?;

        self.set_config_with_busy_retry("eosremoterelease", "Immediate")?;
        let start = self.clock.now();
        self.bulb = Some(BulbState {
            start,
            deadline: start.saturating_add(duration),
            delete_from_cf,
        });
        self.transition(PtpState::ExposingBulb);
        Ok(())
    }

    /// I4 — Polls an active bulb exposure; finishes and returns `Some(CaptureResult)` once deadline is reached.
    pub fn poll_bulb(&mut self) -> Result<Option<CaptureResult>, BackendError> {
        if self.state != PtpState::ExposingBulb {
            return Err(BackendError::Protocol(format!(
                "poll_bulb called in state {:?}",
                self.state
            )));
        }
        let Some(bulb) = self.bulb else {
            self.enter_faulted();
            return Err(BackendError::Protocol("Missing BulbState".into()));
        };

        if self.clock.now() < bulb.deadline {
            return Ok(None);
        }

        self.finish_bulb().map(Some)
    }

    /// I4 — Immediately aborts an active bulb exposure by emitting `eosremoterelease="Release Full"`.
    pub fn abort_bulb(&mut self) -> Result<CaptureResult, BackendError> {
        if self.state != PtpState::ExposingBulb {
            return Err(BackendError::Protocol(format!(
                "abort_bulb called in state {:?}",
                self.state
            )));
        }
        self.finish_bulb()
    }

    /// Returns the remaining bulb exposure duration if currently in `ExposingBulb`.
    pub fn bulb_remaining(&self) -> Option<Duration> {
        let bulb = self.bulb?;
        let now = self.clock.now();
        Some(bulb.deadline.saturating_sub(now))
    }

    /// Returns the bulb start timestamp if currently in `ExposingBulb`.
    pub fn bulb_started_at(&self) -> Option<Duration> {
        self.bulb.map(|b| b.start)
    }

    fn finish_bulb(&mut self) -> Result<CaptureResult, BackendError> {
        let Some(bulb) = self.bulb.take() else {
            self.enter_faulted();
            return Err(BackendError::Protocol("Missing BulbState".into()));
        };

        if let Err(err) =
            self.backend
                .set_config("eosremoterelease", "Release Full", self.timeouts.config)
        {
            self.enter_faulted();
            return Err(err);
        }

        let readout_deadline = self.clock.now().saturating_add(self.timeouts.bulb_readout);
        let file_ref = loop {
            if self.clock.now() >= readout_deadline {
                let err =
                    BackendError::Timeout("Timed out waiting for bulb FileAdded event".into());
                self.enter_faulted();
                return Err(err);
            }
            match self
                .backend
                .wait_event(self.timeouts.drain_poll, self.timeouts.drain_deadline)
            {
                Ok(CameraEvent::FileAdded(file_ref)) => break file_ref,
                Ok(_) => continue,
                Err(err) => {
                    self.enter_faulted();
                    return Err(err);
                }
            }
        };

        self.transition(PtpState::Transferring);
        self.transfer_and_finish(file_ref, bulb.delete_from_cf)
    }

    fn transfer_and_finish(
        &mut self,
        file_ref: CameraFileRef,
        delete_from_cf: bool,
    ) -> Result<CaptureResult, BackendError> {
        let data = match self
            .backend
            .download_file(&file_ref, self.timeouts.download)
        {
            Ok(data) => data,
            Err(err) => {
                self.enter_faulted();
                return Err(err);
            }
        };

        if delete_from_cf
            && is_cf_storage_path(&file_ref)
            && let Err(err) = self.backend.delete_file(&file_ref, self.timeouts.delete)
        {
            self.enter_faulted();
            return Err(err);
        }

        self.transition(PtpState::Draining);
        self.drain_to_quiescent()?;
        self.transition(PtpState::Idle);

        // I5: Reset escalation counter only after a full capture->transfer->drain->Idle cycle succeeds.
        self.consecutive_faults = 0;
        self.flush_pending_config()?;

        info!(
            "Completed capture cycle for {}/{} ({} bytes)",
            file_ref.folder,
            file_ref.filename,
            data.len()
        );
        Ok(CaptureResult { file_ref, data })
    }

    /// I5 — Returns the recovery level for the current `consecutive_faults` count.
    pub fn next_recovery_level(&self) -> RecoveryLevel {
        match self.consecutive_faults {
            0 | 1 => RecoveryLevel::L1RestartWorker,
            2 => RecoveryLevel::L2KillAndUsbReset,
            _ => RecoveryLevel::L3PowerCut,
        }
    }

    /// I5 — Executes the next escalating recovery step from `Faulted` and transitions to `Disconnected`.
    pub fn recover_from_fault(&mut self) -> Result<RecoveryLevel, BackendError> {
        if self.state != PtpState::Faulted {
            return Err(BackendError::Protocol(format!(
                "recover_from_fault called in state {:?}",
                self.state
            )));
        }

        let level = self.next_recovery_level();
        match level {
            RecoveryLevel::L1RestartWorker => self.l1_recoveries += 1,
            RecoveryLevel::L2KillAndUsbReset => self.l2_recoveries += 1,
            RecoveryLevel::L3PowerCut => self.l3_recoveries += 1,
        }
        warn!(
            "Recovering from Faulted state (consecutive_faults={}, level={level:?})",
            self.consecutive_faults
        );
        self.backend.recover(level);
        self.connect_info = None;
        self.transition(PtpState::Disconnected);
        Ok(level)
    }
}
