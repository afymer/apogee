use std::net::SocketAddr;

use controller::Controller;
use gphoto::actor::CameraActor;
use synscan::MountActor;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

mod server;

#[cfg(test)]
mod tests;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    if std::env::args().any(|a| a == "--camera-worker") {
        let env_filter =
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
        tracing_subscriber::fmt()
            .with_env_filter(env_filter)
            .with_writer(std::io::stderr)
            .with_target(false)
            .with_file(true)
            .with_line_number(true)
            .init();
        gphoto::worker::run_worker_stdio()
            .await
            .map_err(|e| anyhow::anyhow!("Camera worker failed: {e}"))?;
        return Ok(());
    }

    let env_filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_env_filter(env_filter)
        .with_target(false)
        .with_file(true)
        .with_line_number(true)
        .init();

    if let Some(pos) = std::env::args().position(|a| a == "--hil-soak") {
        let cycles = std::env::args()
            .nth(pos + 1)
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(200);
        let exe = std::env::current_exe()?;
        let backend = gphoto::worker::WorkerBackend::new(exe, vec!["--camera-worker".into()]);
        let mut sm = gphoto::state_machine::CameraStateMachine::new(
            backend,
            gphoto::backend::SystemClock::new(),
        );
        let report = gphoto::soak::run_hil_soak(
            &mut sm,
            &gphoto::soak::SoakConfig {
                cycles,
                ..Default::default()
            },
        );
        println!("{report:#?}");
        if !report.passed {
            anyhow::bail!("HIL soak failed");
        }
        return Ok(());
    }

    if std::env::args().any(|a| a == "--hil-chaos") {
        let exe = std::env::current_exe()?;
        let report = gphoto::soak::run_hil_chaos(exe, vec!["--camera-worker".into()]);
        println!("{report:#?}");
        if !report.passed {
            anyhow::bail!("HIL chaos test failed");
        }
        return Ok(());
    }

    let sim_mode = std::env::args().any(|a| a == "--sim" || a == "--simulate")
        || matches!(
            std::env::var("APOGEE_SIM").ok().as_deref(),
            Some("1" | "true" | "TRUE" | "yes")
        );

    let (camera_handle, mount_handle) = if sim_mode {
        info!("Starting Apogee daemon in SIMULATED hardware mode (camera + NEQ6-Pro mount)...");
        (
            CameraActor::spawn_simulated(),
            MountActor::spawn_simulated(),
        )
    } else {
        info!("Starting Apogee daemon (process-isolated camera worker)...");
        let camera = match std::env::current_exe() {
            Ok(exe) => CameraActor::spawn_isolated(exe, vec!["--camera-worker".into()]),
            Err(err) => {
                warn!("current_exe() failed ({err}); falling back to in-process CameraActor");
                CameraActor::spawn()
            }
        };
        (camera, MountActor::spawn())
    };
    let controller_handle = Controller::spawn_with_mount(camera_handle, mount_handle);

    let bind_addr: SocketAddr = match std::env::var("APOGEE_DAEMON_ADDR") {
        Ok(raw_addr) => match raw_addr.parse() {
            Ok(addr) => addr,
            Err(err) => {
                warn!(
                    "Invalid APOGEE_DAEMON_ADDR '{raw_addr}': {err}. Falling back to 0.0.0.0:4000"
                );
                SocketAddr::from(([0, 0, 0, 0], 4000))
            }
        },
        Err(_) => SocketAddr::from(([0, 0, 0, 0], 4000)),
    };

    server::start_server(bind_addr, controller_handle).await?;

    Ok(())
}
