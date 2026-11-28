use std::time::Duration;

use crate::backend::{CameraBackend, Clock};
use crate::state_machine::CameraStateMachine;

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

    if sm.connect().is_err()
        || sm
            .set_config("capturetarget", &config.capture_target)
            .is_err()
    {
        unrecovered_hangs += 1;
    }

    if unrecovered_hangs == 0 {
        for _ in 0..config.cycles {
            if run_single_cycle(sm).is_err() {
                unrecovered_hangs += 1;
                break;
            }
            cycles_completed += 1;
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
        passed,
    }
}

fn run_single_cycle<B: CameraBackend, C: Clock>(
    sm: &mut CameraStateMachine<B, C>,
) -> Result<(), crate::backend::BackendError> {
    // 1. LiveView (3 frames)
    sm.enter_live_view()?;
    for _ in 0..3 {
        sm.capture_preview()?;
    }

    // 2. 1/100s Manual (exits LiveView through Draining + 500ms Cooldown)
    sm.capture_manual(Duration::from_millis(10), false)?;

    // 3. 5s Bulb
    sm.start_bulb(Duration::from_secs(5), false)?;
    sm.clock().sleep(Duration::from_secs(5));
    while sm.poll_bulb()?.is_none() {
        sm.clock().sleep(Duration::from_millis(50));
    }

    // 4. 10s Bulb aborted at 2s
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
