use std::time::Duration;

use tracing::{error, info};

use crate::backend::{CameraBackend, Clock};
use crate::state_machine::{CameraStateMachine, PtpState};

/// Configuration for the T8 Hardware-in-the-Loop (HIL) soak test.
#[derive(Clone, Debug)]
pub struct SoakConfig {
    pub cycles: usize,
    pub capture_target: String,
}

impl Default for SoakConfig {
    fn default() -> Self {
        Self {
            cycles: 200,
            capture_target: "Internal RAM".into(),
        }
    }
}

/// Summary report from `run_hil_soak`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SoakReport {
    pub cycles_completed: usize,
    pub cycles_requested: usize,
    pub unrecovered_hangs: u64,
    pub leftover_buffer_files: u64,
    pub l1_recoveries: u64,
    pub l2_recoveries: u64,
    pub l3_recoveries: u64,
    pub last_error: Option<String>,
    pub passed: bool,
}

/// Runs T8: `LiveView (3 frames) -> 1/100s Manual -> 5s Bulb -> 10s Bulb aborted at 2s`
/// for `config.cycles` iterations, targeting `config.capture_target`.
pub fn run_hil_soak<B: CameraBackend, C: Clock>(
    sm: &mut CameraStateMachine<B, C>,
    config: &SoakConfig,
) -> SoakReport {
    let mut unrecovered_hangs = 0u64;
    let mut cycles_completed = 0usize;
    let mut last_error: Option<String> = None;

    info!("HIL soak: connecting to camera...");
    match sm.connect() {
        Ok(info_conn) => {
            info!(
                "HIL soak: connected (model={:?}, port={:?})",
                info_conn.model, info_conn.usb_port
            );
            info!("HIL soak: setting capturetarget={}", config.capture_target);
            if let Err(err) = sm.set_config("capturetarget", &config.capture_target) {
                error!("HIL soak: set_config(capturetarget) failed: {err}");
                last_error = Some(format!("set_config(capturetarget): {err}"));
                unrecovered_hangs += 1;
            }
        }
        Err(err) => {
            error!("HIL soak: connect failed: {err}");
            last_error = Some(format!("connect: {err}"));
            unrecovered_hangs += 1;
        }
    }

    let mut has_1_100 = false;
    let mut bulb_choice: Option<String> = None;

    if unrecovered_hangs == 0 {
        if let Ok(shutter) = sm.get_config("shutterspeed") {
            has_1_100 = shutter.choices.iter().any(|c| c == "1/100");
            bulb_choice = shutter
                .choices
                .iter()
                .find(|c| c.eq_ignore_ascii_case("bulb"))
                .cloned();
            info!(
                "HIL soak: shutterspeed current='{}', has_1_100={}, bulb_choice={:?}",
                shutter.value, has_1_100, bulb_choice
            );
        }

        let mut consecutive_recoveries = 0u32;
        for cycle in 0..config.cycles {
            info!("HIL soak: starting cycle {}/{}", cycle + 1, config.cycles);
            match run_single_cycle(sm, has_1_100, bulb_choice.as_deref()) {
                Ok(()) => {
                    consecutive_recoveries = 0;
                    cycles_completed += 1;
                }
                Err(err) => {
                    error!("HIL soak: cycle {} failed: {err}", cycle + 1);
                    if sm.state() == PtpState::Faulted && consecutive_recoveries < 2 {
                        consecutive_recoveries += 1;
                        if sm.recover_from_fault().is_ok() {
                            let (_, l2, l3) = sm.recovery_counts();
                            if l2 == 0
                                && l3 == 0
                                && sm.connect().is_ok()
                                && sm
                                    .set_config("capturetarget", &config.capture_target)
                                    .is_ok()
                                && run_single_cycle(sm, has_1_100, bulb_choice.as_deref()).is_ok()
                            {
                                consecutive_recoveries = 0;
                                cycles_completed += 1;
                                continue;
                            }
                        }
                        let _ = consecutive_recoveries;
                    }
                    last_error = Some(format!("cycle {}: {err}", cycle + 1));
                    unrecovered_hangs += 1;
                    break;
                }
            }
        }
    }

    let _ = sm.disconnect();

    let (l1_recoveries, l2_recoveries, l3_recoveries) = sm.recovery_counts();
    let leftover_buffer_files = sm.orphan_files_drained();
    let passed = cycles_completed == config.cycles
        && unrecovered_hangs == 0
        && leftover_buffer_files == 0
        && l2_recoveries == 0
        && l3_recoveries == 0;

    SoakReport {
        cycles_completed,
        cycles_requested: config.cycles,
        unrecovered_hangs,
        leftover_buffer_files,
        l1_recoveries,
        l2_recoveries,
        l3_recoveries,
        last_error,
        passed,
    }
}

fn run_single_cycle<B: CameraBackend, C: Clock>(
    sm: &mut CameraStateMachine<B, C>,
    has_1_100: bool,
    bulb_choice: Option<&str>,
) -> Result<(), crate::backend::BackendError> {
    // 1. LiveView (3 frames)
    info!("HIL soak: phase 1/4 LiveView (3 frames)");
    sm.enter_live_view()?;
    for _ in 0..3 {
        sm.capture_preview()?;
    }

    // 2. 1/100s Manual (exits LiveView through Draining + 500ms Cooldown)
    info!("HIL soak: phase 2/4 Manual 1/100s");
    if has_1_100 {
        sm.set_config("shutterspeed", "1/100")?;
    }
    sm.capture_manual(Duration::from_millis(10), false)?;

    // 3. 5s Bulb
    info!("HIL soak: phase 3/4 Bulb 5s");
    if let Some(bulb) = bulb_choice {
        sm.set_config("shutterspeed", bulb)?;
    }
    sm.start_bulb(Duration::from_secs(5), false)?;
    sm.clock().sleep(Duration::from_secs(5));
    while sm.poll_bulb()?.is_none() {
        sm.clock().sleep(Duration::from_millis(50));
    }

    // 4. 10s Bulb aborted at 2s
    info!("HIL soak: phase 4/4 Bulb 10s aborted at 2s");
    sm.start_bulb(Duration::from_secs(10), false)?;
    sm.clock().sleep(Duration::from_secs(2));
    sm.abort_bulb()?;

    Ok(())
}

/// Outcome of a single `--hil-chaos` fault-injection scenario.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChaosScenarioResult {
    pub name: &'static str,
    pub passed: bool,
    pub detail: String,
}

/// Summary report from `run_hil_chaos`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChaosReport {
    pub scenarios: Vec<ChaosScenarioResult>,
    pub passed: bool,
}

fn reconnect_and_arm(
    sm: &mut CameraStateMachine<crate::worker::WorkerBackend, crate::backend::SystemClock>,
) -> Result<(), String> {
    let mut last_err = String::new();
    for _ in 0..5 {
        match sm.connect() {
            Ok(_) => {
                sm.set_config("capturetarget", "Internal RAM")
                    .map_err(|e| format!("set_config(capturetarget): {e}"))?;
                return Ok(());
            }
            Err(err) => {
                last_err = err.to_string();
                let _ = sm.recover_from_fault();
                std::thread::sleep(Duration::from_secs(1));
            }
        }
    }
    Err(format!("reconnect failed after 5 attempts: {last_err}"))
}

/// Runs pre-night fault-injection scenarios against a real Canon EOS 7D over `WorkerBackend`.
pub fn run_hil_chaos(exe: std::path::PathBuf, worker_args: Vec<String>) -> ChaosReport {
    let backend = crate::worker::WorkerBackend::new(exe, worker_args);
    let mut sm = CameraStateMachine::new(backend, crate::backend::SystemClock::new());
    let mut scenarios = Vec::new();

    if let Err(err) = reconnect_and_arm(&mut sm) {
        scenarios.push(ChaosScenarioResult {
            name: "initial_connect",
            passed: false,
            detail: err,
        });
        return ChaosReport {
            passed: false,
            scenarios,
        };
    }

    // 1. SIGKILL mid-ExposingBulb
    let s1 = (|| -> Result<String, String> {
        info!("HIL chaos [1/5]: sigkill_mid_bulb");
        sm.start_bulb(Duration::from_secs(10), false)
            .map_err(|e| format!("start_bulb: {e}"))?;
        std::thread::sleep(Duration::from_secs(1));
        sm.backend_mut().kill_worker_now();
        let _ = sm.abort_bulb();
        if sm.state() != PtpState::Faulted {
            return Err(format!(
                "expected Faulted after SIGKILL, got {:?}",
                sm.state()
            ));
        }
        sm.recover_from_fault()
            .map_err(|e| format!("recover_from_fault: {e}"))?;
        reconnect_and_arm(&mut sm)?;
        sm.capture_manual(Duration::from_millis(10), false)
            .map_err(|e| format!("post-recovery capture_manual: {e}"))?;
        Ok("recovered from mid-bulb SIGKILL and completed manual capture".into())
    })();
    scenarios.push(ChaosScenarioResult {
        name: "sigkill_mid_bulb",
        passed: s1.is_ok(),
        detail: s1.unwrap_or_else(|e| e),
    });

    // 2. SIGKILL mid-LiveView
    let s2 = (|| -> Result<String, String> {
        info!("HIL chaos [2/5]: sigkill_mid_liveview");
        sm.enter_live_view()
            .map_err(|e| format!("enter_live_view: {e}"))?;
        for _ in 0..2 {
            sm.capture_preview()
                .map_err(|e| format!("capture_preview: {e}"))?;
        }
        sm.backend_mut().kill_worker_now();
        let _ = sm.capture_preview();
        if sm.state() != PtpState::Faulted {
            return Err(format!(
                "expected Faulted after SIGKILL, got {:?}",
                sm.state()
            ));
        }
        sm.recover_from_fault()
            .map_err(|e| format!("recover_from_fault: {e}"))?;
        reconnect_and_arm(&mut sm)?;
        sm.capture_manual(Duration::from_millis(10), false)
            .map_err(|e| format!("post-recovery capture_manual: {e}"))?;
        Ok("recovered from mid-LiveView SIGKILL and completed manual capture".into())
    })();
    scenarios.push(ChaosScenarioResult {
        name: "sigkill_mid_liveview",
        passed: s2.is_ok(),
        detail: s2.unwrap_or_else(|e| e),
    });

    // 3. Repeated orphan SDRAM kills (3 rounds)
    let s3 = (|| -> Result<String, String> {
        info!("HIL chaos [3/5]: repeated_orphan_sdram_kills");
        for round in 1..=3 {
            sm.start_bulb(Duration::from_secs(10), false)
                .map_err(|e| format!("round {round} start_bulb: {e}"))?;
            std::thread::sleep(Duration::from_secs(1));
            sm.backend_mut().kill_worker_now();
            let _ = sm.abort_bulb();
            if sm.state() != PtpState::Faulted {
                return Err(format!(
                    "round {round} expected Faulted, got {:?}",
                    sm.state()
                ));
            }
            sm.recover_from_fault()
                .map_err(|e| format!("round {round} recover_from_fault: {e}"))?;
            reconnect_and_arm(&mut sm)?;
        }
        sm.capture_manual(Duration::from_millis(10), false)
            .map_err(|e| format!("post-orphan capture_manual: {e}"))?;
        Ok("survived 3 consecutive mid-bulb SIGKILLs with SDRAM drained".into())
    })();
    scenarios.push(ChaosScenarioResult {
        name: "repeated_orphan_sdram_kills",
        passed: s3.is_ok(),
        detail: s3.unwrap_or_else(|e| e),
    });

    // 4. LiveView <-> Exposure thrashing (5 rapid cycles)
    let s4 = (|| -> Result<String, String> {
        info!("HIL chaos [4/5]: liveview_exposure_thrash");
        let has_1_100 = sm
            .get_config("shutterspeed")
            .map(|e| e.choices.iter().any(|c| c == "1/100"))
            .unwrap_or(false);
        let iso_pair = sm
            .get_config("iso")
            .ok()
            .filter(|e| {
                e.choices.iter().any(|c| c == "400") && e.choices.iter().any(|c| c == "800")
            })
            .map(|_| ("400", "800"));

        for i in 0..5 {
            sm.enter_live_view()
                .map_err(|e| format!("thrash {i} enter_live_view: {e}"))?;
            sm.capture_preview()
                .map_err(|e| format!("thrash {i} capture_preview: {e}"))?;
            if has_1_100 {
                sm.set_config("shutterspeed", "1/100")
                    .map_err(|e| format!("thrash {i} set shutter: {e}"))?;
            }
            sm.capture_manual(Duration::from_millis(10), false)
                .map_err(|e| format!("thrash {i} capture_manual: {e}"))?;
            if let Some((a, b)) = iso_pair {
                let target = if i % 2 == 0 { a } else { b };
                sm.set_config("iso", target)
                    .map_err(|e| format!("thrash {i} set iso: {e}"))?;
            }
            sm.start_bulb(Duration::from_secs(2), false)
                .map_err(|e| format!("thrash {i} start_bulb: {e}"))?;
            std::thread::sleep(Duration::from_secs(1));
            sm.abort_bulb()
                .map_err(|e| format!("thrash {i} abort_bulb: {e}"))?;
        }
        Ok("5 rapid LiveView/Manual/ISO/Bulb thrash cycles passed with 0 faults".into())
    })();
    scenarios.push(ChaosScenarioResult {
        name: "liveview_exposure_thrash",
        passed: s4.is_ok(),
        detail: s4.unwrap_or_else(|e| e),
    });

    // 5. L2 USBDEVFS_RESET from Idle
    let s5 = (|| -> Result<String, String> {
        info!("HIL chaos [5/5]: l2_usb_reset_recovery");
        let port = sm.backend().last_usb_port().map(str::to_string);
        sm.backend_mut().kill_worker_now();
        crate::reset::reset_usb_l2_sync(port.as_deref());
        let _ = sm.get_config("iso");
        if sm.state() != PtpState::Faulted {
            return Err(format!(
                "expected Faulted after L2 reset, got {:?}",
                sm.state()
            ));
        }
        sm.recover_from_fault()
            .map_err(|e| format!("recover_from_fault: {e}"))?;
        reconnect_and_arm(&mut sm)?;
        sm.capture_manual(Duration::from_millis(10), false)
            .map_err(|e| format!("post-L2 capture_manual: {e}"))?;
        Ok("recovered from L2 USB reset and completed manual capture".into())
    })();
    scenarios.push(ChaosScenarioResult {
        name: "l2_usb_reset_recovery",
        passed: s5.is_ok(),
        detail: s5.unwrap_or_else(|e| e),
    });

    let _ = sm.disconnect();
    let passed = scenarios.iter().all(|s| s.passed);
    ChaosReport { scenarios, passed }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::CameraEvent;
    use crate::spy::{FakeClock, SpyBackend};
    use crate::types::CameraFileRef;

    #[test]
    fn t8_soak_harness_200_cycles_on_spy_backend() {
        let clock = FakeClock::new();
        let mut spy = SpyBackend::new(clock.clone());

        // Pre-populate FileAdded + Timeout pairs for the two bulb shots in each of the 200 cycles.
        // Connect + LiveView exit + Manual capture drains default to CameraEvent::Timeout when queue is empty,
        // so we only need FileAdded for bulb shots; however, since SpyBackend pops from wait_event_queue
        // on every wait_event call, we can script a clean 200-cycle sequence:
        // Actually, SpyBackend returns Timeout when wait_event_queue is empty, which would time out bulb readout.
        // So let's push 1 FileAdded + 1 Timeout for each bulb shot, and 1 Timeout for each drain!
        // Per cycle:
        // - exit_live_view drain: 1 Timeout
        // - manual transfer drain: 1 Timeout
        // - 5s bulb readout: 1 FileAdded, then 1 Timeout for post-transfer drain
        // - 10s bulb abort readout: 1 FileAdded, then 1 Timeout for post-transfer drain
        // Plus 1 Timeout for initial connect drain.
        spy.wait_event_queue.push_back(Ok(CameraEvent::Timeout));
        for i in 0..200 {
            spy.wait_event_queue.push_back(Ok(CameraEvent::Timeout)); // exit_live_view drain
            spy.wait_event_queue.push_back(Ok(CameraEvent::Timeout)); // manual transfer drain
            spy.wait_event_queue
                .push_back(Ok(CameraEvent::FileAdded(CameraFileRef {
                    folder: "/".into(),
                    filename: format!("bulb5_{i:03}.cr2"),
                })));
            spy.wait_event_queue.push_back(Ok(CameraEvent::Timeout)); // bulb5 transfer drain
            spy.wait_event_queue
                .push_back(Ok(CameraEvent::FileAdded(CameraFileRef {
                    folder: "/".into(),
                    filename: format!("bulb10_{i:03}.cr2"),
                })));
            spy.wait_event_queue.push_back(Ok(CameraEvent::Timeout)); // bulb10 transfer drain
        }

        let mut sm = CameraStateMachine::new(spy, clock);
        let report = run_hil_soak(&mut sm, &SoakConfig::default());
        assert!(report.passed, "Soak report failed: {report:?}");
        assert_eq!(report.cycles_completed, 200);
        assert_eq!(report.l1_recoveries, 0);
        assert_eq!(report.l2_recoveries, 0);
        assert_eq!(report.l3_recoveries, 0);
    }
}
