use std::time::{Duration, Instant};

use protocol::camera::CameraCapabilities;
use serde::{Deserialize, Serialize};

use crate::types::CameraFileRef;

/// Injectable monotonic clock so cooldowns, bulb timers, and timeouts run deterministically
/// in unit tests without wall-clock waits.
pub trait Clock: Send + Sync {
    /// Monotonic elapsed duration from an arbitrary epoch.
    fn now(&self) -> Duration;

    /// Sleeps for `duration` (advances virtual time in test clocks).
    fn sleep(&self, duration: Duration);
}

/// Production monotonic clock backed by `std::time::Instant` and `std::thread::sleep`.
#[derive(Debug, Clone)]
pub struct SystemClock {
    origin: Instant,
}

impl SystemClock {
    pub fn new() -> Self {
        Self {
            origin: Instant::now(),
        }
    }
}

impl Default for SystemClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for SystemClock {
    fn now(&self) -> Duration {
        self.origin.elapsed()
    }

    fn sleep(&self, duration: Duration) {
        std::thread::sleep(duration);
    }
}

/// Errors returned by `CameraBackend` primitives.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
pub enum BackendError {
    #[error("Camera busy (PTP 0x2019): {0}")]
    DeviceBusy(String),
    #[error("Backend call timed out: {0}")]
    Timeout(String),
    #[error("Backend I/O error: {0}")]
    Io(String),
    #[error("Unsupported camera operation or config: {0}")]
    NotSupported(String),
    #[error("PTP protocol error: {0}")]
    Protocol(String),
    #[error("Camera backend not connected")]
    NotConnected,
}

impl BackendError {
    pub fn is_device_busy(&self) -> bool {
        matches!(self, Self::DeviceBusy(_))
    }

    pub fn is_fatal(&self) -> bool {
        matches!(self, Self::Timeout(_) | Self::Io(_) | Self::NotConnected)
    }
}

/// A camera configuration widget's current value and available choices.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigEntry {
    pub key: String,
    pub value: String,
    pub choices: Vec<String>,
}

/// Normalized PTP camera event returned by `CameraBackend::wait_event`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CameraEvent {
    Timeout,
    FileAdded(CameraFileRef),
    FileChanged(CameraFileRef),
    FolderAdded(CameraFileRef),
    CaptureComplete,
    PropertyChanged(String),
    Unknown(String),
}

/// Metadata returned on successful `CameraBackend::connect`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectInfo {
    pub model: Option<String>,
    pub usb_port: Option<String>,
    pub capabilities: Option<CameraCapabilities>,
}

/// Escalating recovery actions executed when the state machine enters `Faulted`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RecoveryLevel {
    /// L1: Clean session drop + worker restart.
    L1RestartWorker,
    /// L2: `SIGKILL` worker + USB port reset (`USBDEVFS_RESET` / `uhubctl`).
    L2KillAndUsbReset,
    /// L3: GPIO dummy-battery / LCUS relay power cut (>= 3 s off) + re-enumeration wait.
    L3PowerCut,
}

/// Thin, synchronous surface mirroring `libgphoto2` primitives.
///
/// Every method takes an explicit hard deadline `timeout` enforced at the IPC/driver boundary.
pub trait CameraBackend: Send {
    fn connect(&mut self, timeout: Duration) -> Result<ConnectInfo, BackendError>;
    fn disconnect(&mut self) -> Result<(), BackendError>;
    fn get_config(&mut self, key: &str, timeout: Duration) -> Result<ConfigEntry, BackendError>;
    fn set_config(&mut self, key: &str, value: &str, timeout: Duration)
    -> Result<(), BackendError>;
    fn capture_image(&mut self, timeout: Duration) -> Result<CameraFileRef, BackendError>;
    fn capture_preview(&mut self, timeout: Duration) -> Result<Vec<u8>, BackendError>;
    fn wait_event(
        &mut self,
        poll_timeout: Duration,
        hard_deadline: Duration,
    ) -> Result<CameraEvent, BackendError>;
    fn download_file(
        &mut self,
        path: &CameraFileRef,
        timeout: Duration,
    ) -> Result<Vec<u8>, BackendError>;
    fn delete_file(&mut self, path: &CameraFileRef, timeout: Duration) -> Result<(), BackendError>;
    fn recover(&mut self, level: RecoveryLevel);
}
