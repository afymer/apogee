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
