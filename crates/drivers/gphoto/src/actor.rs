use std::path::PathBuf;
use std::time::Duration;

use protocol::camera::{CameraCapabilities, CameraStatus, DEFAULT_ISO_CHOICES};
use tokio::sync::{mpsc, watch};
use tracing::{debug, error, info};

use crate::backend::{CameraBackend, RecoveryLevel, SystemClock};
use crate::handle::CameraHandle;
use crate::libgphoto_backend::GphotoSession;
use crate::state_machine::{CameraStateMachine, PtpState};
use crate::types::{CameraCommand, CameraFileRef, CaptureError, DeleteError, DownloadError};
use crate::worker::WorkerBackend;

pub struct CameraActor;

impl CameraActor {
    /// Spawns an in-process camera actor backed by `GphotoSession` and `CameraStateMachine`.
    pub fn spawn() -> CameraHandle {
        Self::spawn_with_backend(GphotoSession::new())
    }

    /// Spawns a process-isolated camera actor that runs `libgphoto2` in a killable child worker.
    pub fn spawn_isolated(exe: PathBuf, args: Vec<String>) -> CameraHandle {
        Self::spawn_with_backend(WorkerBackend::new(exe, args))
    }

    /// Spawns a camera actor driving `CameraStateMachine` over any `CameraBackend`.
    pub fn spawn_with_backend<B: CameraBackend + 'static>(backend: B) -> CameraHandle {
        let (cmd_tx, cmd_rx) = mpsc::channel(32);
        let (status_tx, status_rx) = watch::channel(CameraStatus::Disconnected);
        let (capabilities_tx, capabilities_rx) = watch::channel(None);

        std::thread::Builder::new()
            .name("gphoto-supervisor".into())
            .spawn(move || {
                run_supervisor(backend, cmd_rx, &status_tx, &capabilities_tx);
            })
            .expect("Failed to spawn gphoto-supervisor thread");

        CameraHandle::with_capabilities(cmd_tx, status_rx, capabilities_rx)
    }

    /// Spawns a simulated camera actor that stays `CameraStatus::Ready` without polling USB.
    pub fn spawn_simulated() -> CameraHandle {
        let (cmd_tx, mut cmd_rx) = mpsc::channel(32);
        let (status_tx, status_rx) = watch::channel(CameraStatus::Ready);
        let sim_caps = CameraCapabilities {
            model: Some("Simulated DSLR".to_string()),
            iso_choices: DEFAULT_ISO_CHOICES.to_vec(),
            supports_auto_iso: true,
        };
        let (capabilities_tx, capabilities_rx) = watch::channel(Some(sim_caps));

        tokio::spawn(async move {
            info!("Simulated camera actor ready (no USB polling)");
            let mut seq: u64 = 0;
            while let Some(cmd) = cmd_rx.recv().await {
                match cmd {
                    CameraCommand::Capture {
                        exposure,
                        iso: _,
                        mut cancel,
                        reply,
                    } => {
                        let sleep = tokio::time::sleep(exposure.min(Duration::from_secs(10)));
                        tokio::pin!(sleep);
                        let res = if *cancel.borrow() {
                            Err(CaptureError::Interrupted)
                        } else {
                            tokio::select! {
                                () = &mut sleep => {
                                    seq += 1;
                                    Ok(CameraFileRef {
                                        folder: "/sim".to_string(),
                                        filename: format!("sim_frame_{seq:04}.raw"),
                                    })
                                }
                                () = wait_for_cancel(&mut cancel) => Err(CaptureError::Interrupted),
                            }
                        };
                        let _ = reply.send(res);
                    }
                    CameraCommand::Download { reply, .. } => {
                        let _ = reply.send(Ok(Vec::new()));
                    }
                    CameraCommand::DeleteFile { reply, .. } => {
                        let _ = reply.send(Ok(()));
                    }
                }
            }
            drop(capabilities_tx);
            drop(status_tx);
        });

        CameraHandle::with_capabilities(cmd_tx, status_rx, capabilities_rx)
    }
}

fn run_supervisor<B: CameraBackend>(
    backend: B,
    mut cmd_rx: mpsc::Receiver<CameraCommand>,
    status_tx: &watch::Sender<CameraStatus>,
    capabilities_tx: &watch::Sender<Option<CameraCapabilities>>,
) {
    let mut sm = CameraStateMachine::new(backend, SystemClock::new());
    let mut cached_download: Option<(CameraFileRef, Vec<u8>)> = None;
    let mut attempt: u32 = 0;

    loop {
        if sm.state() == PtpState::Faulted {
            attempt = attempt.saturating_add(1);
            let level = sm.next_recovery_level();
            let reason = match level {
                RecoveryLevel::L1RestartWorker => "L1: Restarting camera worker",
                RecoveryLevel::L2KillAndUsbReset => "L2: Resetting USB port",
                RecoveryLevel::L3PowerCut => "L3: Power-cycling camera",
            };
            let _ = status_tx.send(CameraStatus::Recovering {
                attempt,
                reason: reason.into(),
            });
            let _ = capabilities_tx.send(None);
            let _ = sm.recover_from_fault();
            if drain_commands_during_backoff(&mut cmd_rx, Duration::from_secs(2)) {
                return;
            }
        }

        if sm.state() == PtpState::Disconnected {
            attempt = attempt.saturating_add(1);
            let _ = status_tx.send(CameraStatus::Recovering {
                attempt,
                reason: "Detecting camera on USB bus".into(),
            });
            match sm.connect() {
                Ok(info) => {
                    attempt = 0;
                    configure_camera_defaults(&mut sm);
                    let _ = capabilities_tx.send(info.capabilities);
                    let _ = status_tx.send(CameraStatus::Ready);
                }
                Err(err) => {
                    debug!("Camera connect failed: {err}");
                    if attempt >= 6 {
                        let _ = status_tx.send(CameraStatus::Fatal(
                            "Hardware did not respond. Please check USB connection.".into(),
                        ));
                    }
                    if drain_commands_during_backoff(&mut cmd_rx, Duration::from_secs(3)) {
                        return;
                    }
                    continue;
                }
            }
        }

        match cmd_rx.blocking_recv() {
            Some(CameraCommand::Capture {
                exposure,
                iso,
                cancel,
                reply,
            }) => {
                if *cancel.borrow() {
                    let _ = reply.send(Err(CaptureError::Interrupted));
                    continue;
                }
                cached_download = None;
                let res = execute_capture_sm(&mut sm, exposure, iso, &cancel);
                match res {
                    Ok((file_ref, data)) => {
                        cached_download = Some((file_ref.clone(), data));
                        let _ = reply.send(Ok(file_ref));
                    }
                    Err(err) => {
                        let _ = reply.send(Err(err));
                    }
                }
            }
            Some(CameraCommand::Download {
                folder,
                filename,
                reply,
            }) => {
                if let Some((cached_ref, bytes)) = cached_download.take()
                    && cached_ref.folder == folder
                    && cached_ref.filename == filename
                {
                    let _ = reply.send(Ok(bytes));
                    continue;
                }
                let path = CameraFileRef { folder, filename };
                match sm
                    .backend_mut()
                    .download_file(&path, Duration::from_secs(15))
                {
                    Ok(bytes) => {
                        let _ = reply.send(Ok(bytes));
                    }
                    Err(err) => {
                        let _ = reply.send(Err(DownloadError::Failed(err.to_string())));
                    }
                }
            }
            Some(CameraCommand::DeleteFile {
                folder,
                filename,
                reply,
            }) => {
                let path = CameraFileRef { folder, filename };
                if !crate::state_machine::is_cf_storage_path(&path) {
                    let _ = reply.send(Ok(()));
                    continue;
                }
                match sm.backend_mut().delete_file(&path, Duration::from_secs(10)) {
                    Ok(()) => {
                        let _ = reply.send(Ok(()));
                    }
                    Err(err) => {
                        let _ = reply.send(Err(DeleteError::Failed(err.to_string())));
                    }
                }
            }
            None => {
                info!("Command channel closed, shutting down camera supervisor");
                let _ = sm.disconnect();
                return;
            }
        }
    }
}

fn drain_commands_during_backoff(
    cmd_rx: &mut mpsc::Receiver<CameraCommand>,
    duration: Duration,
) -> bool {
    let deadline = std::time::Instant::now() + duration;
    while std::time::Instant::now() < deadline {
        match cmd_rx.try_recv() {
            Ok(CameraCommand::Capture { reply, .. }) => {
                let _ = reply.send(Err(CaptureError::Interrupted));
            }
            Ok(CameraCommand::Download { reply, .. }) => {
                let _ = reply.send(Err(DownloadError::ActorDisconnected));
            }
            Ok(CameraCommand::DeleteFile { reply, .. }) => {
                let _ = reply.send(Err(DeleteError::ActorDisconnected));
            }
            Err(mpsc::error::TryRecvError::Disconnected) => return true,
            Err(mpsc::error::TryRecvError::Empty) => std::thread::sleep(Duration::from_millis(50)),
        }
    }
    false
}

fn configure_camera_defaults<B: CameraBackend>(sm: &mut CameraStateMachine<B, SystemClock>) {
    if sm.get_config("autopoweroff").is_ok() {
        let _ = sm.set_config("autopoweroff", "0");
    }

    for key in ["imageformat", "imagequality"] {
        if let Ok(entry) = sm.get_config(key) {
            if let Some(choice) =
                select_raw_image_format_choice(entry.choices.iter().map(String::as_str))
            {
                let choice = choice.to_string();
                let _ = sm.set_config(key, &choice);
            }
            break;
        }
    }

    if let Ok(entry) = sm.get_config("capturetarget")
        && let Some(ram) = entry
            .choices
            .iter()
            .find(|c| c.to_ascii_lowercase().contains("internal ram"))
            .cloned()
    {
        let _ = sm.set_config("capturetarget", &ram);
    }
}

fn execute_capture_sm<B: CameraBackend>(
    sm: &mut CameraStateMachine<B, SystemClock>,
    exposure: Duration,
    iso: Option<u32>,
    cancel: &watch::Receiver<bool>,
) -> Result<(CameraFileRef, Vec<u8>), CaptureError> {
    if let Some(target_iso) = iso
        && let Ok(entry) = sm.get_config("iso")
        && let Some(choice) =
            select_closest_iso_choice(entry.choices.iter().map(String::as_str), target_iso)
    {
        let choice = choice.to_string();
        sm.set_config("iso", &choice)
            .map_err(|e| CaptureError::Fatal(e.to_string()))?;
    }

    let shutter_entry = sm.get_config("shutterspeed").ok();
    let plan = shutter_entry
        .as_ref()
        .map(|e| plan_shutter(&e.choices, exposure))
        .unwrap_or(ShutterPlan::None);

    match plan {
        ShutterPlan::Bulb { choice } => {
            let choice = choice.to_string();
            sm.set_config("shutterspeed", &choice)
                .map_err(|e| CaptureError::Fatal(e.to_string()))?;
            sm.start_bulb(exposure, false)
                .map_err(|e| CaptureError::Fatal(e.to_string()))?;

            loop {
                if *cancel.borrow() {
                    let _ = sm.abort_bulb();
                    return Err(CaptureError::Interrupted);
                }
                match sm.poll_bulb() {
                    Ok(Some(res)) => return Ok((res.file_ref, res.data)),
                    Ok(None) => std::thread::sleep(Duration::from_millis(25)),
                    Err(err) => {
                        error!("Bulb capture failed: {err}");
                        return Err(CaptureError::Fatal(err.to_string()));
                    }
                }
            }
        }
        ShutterPlan::Unavailable { max_fixed_secs } => Err(CaptureError::Fatal(format!(
            "Requested exposure {exposure:?} exceeds max fixed shutter speed ({max_fixed_secs:.1}s) and camera bulb mode is unavailable"
        ))),
        ShutterPlan::Fixed { choice } => {
            let choice = choice.to_string();
            sm.set_config("shutterspeed", &choice)
                .map_err(|e| CaptureError::Fatal(e.to_string()))?;
            let res = sm
                .capture_manual(exposure, false)
                .map_err(|e| CaptureError::Fatal(e.to_string()))?;
            Ok((res.file_ref, res.data))
        }
        ShutterPlan::None => {
            let res = sm
                .capture_manual(exposure, false)
                .map_err(|e| CaptureError::Fatal(e.to_string()))?;
            Ok((res.file_ref, res.data))
        }
    }
}

#[derive(Debug, PartialEq)]
pub(crate) enum ShutterPlan<'a> {
    Bulb { choice: &'a str },
    Fixed { choice: &'a str },
    Unavailable { max_fixed_secs: f64 },
    None,
}

pub(crate) fn plan_shutter(choices: &[String], exposure: Duration) -> ShutterPlan<'_> {
    let max_finite = choices
        .iter()
        .filter_map(|c| parse_shutter_choice_secs(c))
        .reduce(f64::max);
    let bulb_choice = choices
        .iter()
        .map(String::as_str)
        .find(|c| c.trim().eq_ignore_ascii_case("bulb"));

    match max_finite {
        None => {
            if let Some(choice) = bulb_choice {
                ShutterPlan::Bulb { choice }
            } else {
                ShutterPlan::None
            }
        }
        Some(max_s) if exposure.as_secs_f64() > max_s * 1.15 => {
            if let Some(choice) = bulb_choice {
                ShutterPlan::Bulb { choice }
            } else {
                ShutterPlan::Unavailable {
                    max_fixed_secs: max_s,
                }
            }
        }
        Some(_) => {
            if let Some(choice) =
                select_closest_shutter_choice(choices.iter().map(String::as_str), exposure)
            {
                ShutterPlan::Fixed { choice }
            } else {
                ShutterPlan::None
            }
        }
    }
}

pub(crate) async fn wait_for_cancel(cancel: &mut watch::Receiver<bool>) {
    if *cancel.borrow() {
        return;
    }
    if cancel.wait_for(|&c| c).await.is_err() {
        std::future::pending::<()>().await;
    }
}

fn strip_iso_prefix(trimmed: &str) -> &str {
    if trimmed
        .get(..3)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("iso"))
    {
        trimmed[3..].trim()
    } else {
        trimmed
    }
}

fn parse_iso_choice(choice: &str) -> Option<u32> {
    let trimmed = choice.trim();
    let numeric_part = strip_iso_prefix(trimmed);
    let val: u32 = numeric_part.parse().ok()?;
    (val > 0).then_some(val)
}

pub(crate) fn parse_iso_capabilities<'a>(
    choices: impl IntoIterator<Item = &'a str>,
) -> (Vec<u32>, bool) {
    let mut supports_auto = false;
    let mut values = Vec::new();
    for raw in choices {
        let trimmed = raw.trim();
        let after_iso = strip_iso_prefix(trimmed);
        if after_iso.eq_ignore_ascii_case("auto") {
            supports_auto = true;
            continue;
        }
        if let Some(val) = parse_iso_choice(trimmed) {
            values.push(val);
        }
    }
    values.sort_unstable();
    values.dedup();
    (values, supports_auto)
}

fn select_closest_iso_choice<'a>(
    choices: impl IntoIterator<Item = &'a str>,
    target_iso: u32,
) -> Option<&'a str> {
    let target = f64::from(target_iso);
    if target <= 0.0 {
        return None;
    }

    choices
        .into_iter()
        .filter_map(|choice| {
            let val = f64::from(parse_iso_choice(choice)?);
            let log_dist = (val / target).ln().abs();
            Some((choice, log_dist))
        })
        .min_by(|a, b| a.1.total_cmp(&b.1))
        .map(|(choice, _)| choice)
}

fn parse_shutter_choice_secs(choice: &str) -> Option<f64> {
    let trimmed = choice.trim();
    let stripped = trimmed.strip_suffix(['s', 'S']).unwrap_or(trimmed).trim();
    if stripped.is_empty()
        || stripped.eq_ignore_ascii_case("bulb")
        || stripped.eq_ignore_ascii_case("time")
    {
        return None;
    }

    let secs = if let Some((num, den)) = stripped.split_once('/') {
        let n: f64 = num.trim().parse().ok()?;
        let d: f64 = den.trim().parse().ok()?;
        if d <= 0.0 {
            return None;
        }
        n / d
    } else {
        stripped.replace('"', ".").parse::<f64>().ok()?
    };

    (secs.is_finite() && secs > 0.0).then_some(secs)
}

fn select_closest_shutter_choice<'a>(
    choices: impl IntoIterator<Item = &'a str>,
    target: Duration,
) -> Option<&'a str> {
    let target_secs = target.as_secs_f64();
    if !target_secs.is_finite() || target_secs <= 0.0 {
        return None;
    }

    choices
        .into_iter()
        .filter_map(|choice| {
            let secs = parse_shutter_choice_secs(choice)?;
            let log_dist = (secs / target_secs).ln().abs();
            Some((choice, log_dist))
        })
        .min_by(|a, b| a.1.total_cmp(&b.1))
        .map(|(choice, _)| choice)
}

fn select_raw_image_format_choice<'a>(
    choices: impl IntoIterator<Item = &'a str>,
) -> Option<&'a str> {
    let choices: Vec<&'a str> = choices.into_iter().collect();

    if let Some(&exact) = choices
        .iter()
        .find(|&&c| c.trim().eq_ignore_ascii_case("raw"))
    {
        return Some(exact);
    }

    const DISALLOWED: &[&str] = &[
        "+", "jpeg", "jpg", "heif", "basic", "normal", "fine", "small", "medium", "mraw", "sraw",
        "craw",
    ];
    const RAW_TOKENS: &[&str] = &[
        "raw", "nef", "cr2", "cr3", "arw", "dng", "orf", "raf", "pef", "rw2",
    ];

    choices.into_iter().find(|&c| {
        let lower = c.to_ascii_lowercase();
        if DISALLOWED.iter().any(|pat| lower.contains(pat)) {
            return false;
        }
        lower
            .split(|ch: char| !ch.is_ascii_alphanumeric())
            .any(|word| RAW_TOKENS.contains(&word))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_iso_choice_handles_prefixed_and_non_numeric_values() {
        assert_eq!(parse_iso_choice("100"), Some(100));
        assert_eq!(parse_iso_choice("  ISO 800 "), Some(800));
        assert_eq!(parse_iso_choice("iso1600"), Some(1600));
        assert_eq!(parse_iso_choice("Iso 3200"), Some(3200));
        assert_eq!(parse_iso_choice("Auto"), None);
        assert_eq!(parse_iso_choice("ISO Auto"), None);
        assert_eq!(parse_iso_choice("Hi 1"), None);
        assert_eq!(parse_iso_choice("0"), None);
        assert_eq!(parse_iso_choice("élan"), None);
    }

    #[test]
    fn parse_iso_capabilities_extracts_auto_sorts_and_dedups() {
        let (choices, auto) = parse_iso_capabilities([
            "Auto", "ISO 1600", "100", "Hi 1", "ISO 400", "400", "iso 800", "ISO 200",
        ]);
        assert!(auto);
        assert_eq!(choices, vec![100, 200, 400, 800, 1600]);

        let (no_auto_choices, no_auto) = parse_iso_capabilities(["100", "125", "160", "200"]);
        assert!(!no_auto);
        assert_eq!(no_auto_choices, vec![100, 125, 160, 200]);
    }

    #[test]
    fn select_closest_iso_choice_picks_nearest_log_stop() {
        let choices = ["Auto", "100", "ISO 200", "400", "ISO 800", "1600"];
        assert_eq!(select_closest_iso_choice(choices, 800), Some("ISO 800"));
        assert_eq!(select_closest_iso_choice(choices, 320), Some("400"));
        assert_eq!(select_closest_iso_choice(choices, 50), Some("100"));
    }

    #[test]
    fn plan_shutter_handles_eos_7d_b_dial_and_m_dial() {
        let b_dial = vec!["bulb".to_string()];
        assert_eq!(
            plan_shutter(&b_dial, Duration::from_secs(120)),
            ShutterPlan::Bulb { choice: "bulb" }
        );
        assert_eq!(
            plan_shutter(&b_dial, Duration::from_secs(1)),
            ShutterPlan::Bulb { choice: "bulb" }
        );

        let m_dial = vec!["1/4000".to_string(), "1".to_string(), "30".to_string()];
        assert_eq!(
            plan_shutter(&m_dial, Duration::from_secs(10)),
            ShutterPlan::Fixed { choice: "30" }
        );
        assert_eq!(
            plan_shutter(&m_dial, Duration::from_secs(60)),
            ShutterPlan::Unavailable {
                max_fixed_secs: 30.0
            }
        );

        let combined = vec!["1/100".to_string(), "30".to_string(), "Bulb".to_string()];
        assert_eq!(
            plan_shutter(&combined, Duration::from_secs(60)),
            ShutterPlan::Bulb { choice: "Bulb" }
        );
    }

    #[test]
    fn select_raw_image_format_choice_handles_canon_nikon_sony_and_rejects_combos() {
        let canon = [
            "Large Fine JPEG",
            "RAW + Large Fine JPEG",
            "mRAW",
            "sRAW",
            "RAW",
        ];
        assert_eq!(select_raw_image_format_choice(canon), Some("RAW"));

        let nikon = ["JPEG Basic", "JPEG Fine", "NEF+Fine", "NEF (Raw)"];
        assert_eq!(select_raw_image_format_choice(nikon), Some("NEF (Raw)"));

        let sony = ["Fine", "RAW+JPEG", "RAW"];
        assert_eq!(select_raw_image_format_choice(sony), Some("RAW"));

        let jpeg_only = ["Large Fine JPEG", "Small Normal JPEG"];
        assert_eq!(select_raw_image_format_choice(jpeg_only), None);

        let reduced_or_combo = ["mRAW", "sRAW", "RAW + Large Fine JPEG"];
        assert_eq!(select_raw_image_format_choice(reduced_or_combo), None);
    }
}
