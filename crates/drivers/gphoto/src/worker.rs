use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use protocol::camera::{CameraCapabilities, CameraStatus};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::{mpsc, watch};
use tracing::{debug, error, warn};

use crate::actor::{
    CameraActor, CaptureOutcome, ConnectionConfig, ConnectionError, wait_for_cancel,
};
use crate::handle::CameraHandle;
use crate::types::{CameraCommand, CameraFileRef, CaptureError, DeleteError, DownloadError};
use crate::{Driver, Uninitialized};

const MAX_JSON_FRAME_BYTES: usize = 1024 * 1024;
const MAX_BLOB_FRAME_BYTES: usize = 256 * 1024 * 1024;

#[derive(Debug, Serialize, Deserialize)]
pub(crate) enum WorkerRequest {
    Connect,
    KeepAlive,
    Capture { exposure_ms: u64, iso: Option<u32> },
    CancelCapture,
    Download { folder: String, filename: String },
    DeleteFile { folder: String, filename: String },
    Shutdown,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) enum WorkerResponse {
    Connected {
        capabilities: Option<CameraCapabilities>,
        usb_port: Option<String>,
    },
    Ok,
    Captured {
        folder: String,
        filename: String,
    },
    Cancelled {
        needs_reconnect: bool,
    },
    Downloaded,
    Error {
        fatal: bool,
        message: String,
    },
}

pub(crate) async fn write_frame<W: AsyncWrite + Unpin, T: Serialize>(
    writer: &mut W,
    msg: &T,
    blob: &[u8],
) -> std::io::Result<()> {
    let json = serde_json::to_vec(msg).map_err(std::io::Error::other)?;
    let json_len = u32::try_from(json.len())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "JSON too large"))?;
    let blob_len = u32::try_from(blob.len())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "Blob too large"))?;

    writer.write_all(&json_len.to_be_bytes()).await?;
    writer.write_all(&json).await?;
    writer.write_all(&blob_len.to_be_bytes()).await?;
    if !blob.is_empty() {
        writer.write_all(blob).await?;
    }
    writer.flush().await
}

pub(crate) async fn read_frame<R: AsyncRead + Unpin, T: for<'de> Deserialize<'de>>(
    reader: &mut R,
) -> std::io::Result<(T, Vec<u8>)> {
    let mut len_buf = [0u8; 4];
    reader.read_exact(&mut len_buf).await?;
    let json_len = u32::from_be_bytes(len_buf) as usize;
    if json_len > MAX_JSON_FRAME_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "JSON frame exceeds limit",
        ));
    }
    let mut json_buf = vec![0u8; json_len];
    reader.read_exact(&mut json_buf).await?;
    let msg: T = serde_json::from_slice(&json_buf).map_err(std::io::Error::other)?;

    reader.read_exact(&mut len_buf).await?;
    let blob_len = u32::from_be_bytes(len_buf) as usize;
    if blob_len > MAX_BLOB_FRAME_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "Blob frame exceeds limit",
        ));
    }
    let mut blob = vec![0u8; blob_len];
    if blob_len > 0 {
        reader.read_exact(&mut blob).await?;
    }
    Ok((msg, blob))
}

/// Runs the isolated `libgphoto2` camera worker over stdin/stdout binary-framed IPC.
///
/// All logging in this mode must go to `stderr` so `stdout` remains pure IPC.
pub async fn run_worker_stdio() -> Result<(), Box<dyn std::error::Error>> {
    let mut stdin = tokio::io::stdin();
    let mut stdout = tokio::io::stdout();

    let (req_tx, mut req_rx) = mpsc::channel::<WorkerRequest>(16);
    let (cancel_tx, cancel_rx) = watch::channel(false);

    tokio::spawn(async move {
        loop {
            match read_frame::<_, WorkerRequest>(&mut stdin).await {
                Ok((WorkerRequest::CancelCapture, _)) => {
                    let _ = cancel_tx.send(true);
                }
                Ok((req, _)) => {
                    if req_tx.send(req).await.is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });

    let mut driver: Option<Driver<crate::Initialized>> = None;

    while let Some(req) = req_rx.recv().await {
        match req {
            WorkerRequest::Connect => {
                let ctx = match gphoto2::Context::new() {
                    Ok(ctx) => ctx,
                    Err(err) => {
                        write_frame(
                            &mut stdout,
                            &WorkerResponse::Error {
                                fatal: true,
                                message: format!("Failed to create gphoto2 context: {err}"),
                            },
                            &[],
                        )
                        .await?;
                        continue;
                    }
                };
                match Driver::<Uninitialized>::default().initialize(&ctx).await {
                    Ok(d) => {
                        // Disable auto power-off if supported.
                        if let Ok(autopoweroff) = d
                            .camera()
                            .config_key::<gphoto2::widget::RadioWidget>("autopoweroff")
                            .await
                            && autopoweroff.set_choice("0").is_ok()
                        {
                            let _ = d.camera().set_config(&autopoweroff).await;
                        }
                        let capabilities = CameraActor::query_capabilities(&d).await;
                        let usb_port = d.camera().port_info().ok().map(|p| p.path().to_string());
                        driver = Some(d);
                        write_frame(
                            &mut stdout,
                            &WorkerResponse::Connected {
                                capabilities,
                                usb_port,
                            },
                            &[],
                        )
                        .await?;
                    }
                    Err(err) => {
                        write_frame(
                            &mut stdout,
                            &WorkerResponse::Error {
                                fatal: false,
                                message: err.to_string(),
                            },
                            &[],
                        )
                        .await?;
                    }
                }
            }
            WorkerRequest::KeepAlive => {
                let Some(d) = driver.as_ref() else {
                    write_frame(
                        &mut stdout,
                        &WorkerResponse::Error {
                            fatal: true,
                            message: "Worker not connected".into(),
                        },
                        &[],
                    )
                    .await?;
                    continue;
                };
                match d.keep_alive().await {
                    Ok(()) => write_frame(&mut stdout, &WorkerResponse::Ok, &[]).await?,
                    Err(err) => {
                        write_frame(
                            &mut stdout,
                            &WorkerResponse::Error {
                                fatal: true,
                                message: err.to_string(),
                            },
                            &[],
                        )
                        .await?;
                    }
                }
            }
            WorkerRequest::Capture { exposure_ms, iso } => {
                let Some(d) = driver.as_mut() else {
                    write_frame(
                        &mut stdout,
                        &WorkerResponse::Error {
                            fatal: true,
                            message: "Worker not connected".into(),
                        },
                        &[],
                    )
                    .await?;
                    continue;
                };
                let mut rx = cancel_rx.clone();
                let exposure = Duration::from_millis(exposure_ms);
                let outcome = CameraActor::execute_capture(d, exposure, iso, &mut rx).await;
                let resp = match outcome {
                    CaptureOutcome::Completed(Ok(file_ref)) => WorkerResponse::Captured {
                        folder: file_ref.folder,
                        filename: file_ref.filename,
                    },
                    CaptureOutcome::Completed(Err(err)) => WorkerResponse::Error {
                        fatal: matches!(err, CaptureError::Fatal(_)),
                        message: err.to_string(),
                    },
                    CaptureOutcome::Cancelled { needs_reconnect } => {
                        WorkerResponse::Cancelled { needs_reconnect }
                    }
                };
                write_frame(&mut stdout, &resp, &[]).await?;
            }
            WorkerRequest::Download { folder, filename } => {
                let Some(d) = driver.as_ref() else {
                    write_frame(
                        &mut stdout,
                        &WorkerResponse::Error {
                            fatal: true,
                            message: "Worker not connected".into(),
                        },
                        &[],
                    )
                    .await?;
                    continue;
                };
                match CameraActor::execute_download(d, &folder, &filename).await {
                    Ok(bytes) => {
                        write_frame(&mut stdout, &WorkerResponse::Downloaded, &bytes).await?;
                    }
                    Err((err, fatal)) => {
                        write_frame(
                            &mut stdout,
                            &WorkerResponse::Error {
                                fatal,
                                message: err.to_string(),
                            },
                            &[],
                        )
                        .await?;
                    }
                }
            }
            WorkerRequest::DeleteFile { folder, filename } => {
                let Some(d) = driver.as_ref() else {
                    write_frame(
                        &mut stdout,
                        &WorkerResponse::Error {
                            fatal: true,
                            message: "Worker not connected".into(),
                        },
                        &[],
                    )
                    .await?;
                    continue;
                };
                match d.camera().fs().delete_file(&folder, &filename).await {
                    Ok(()) => write_frame(&mut stdout, &WorkerResponse::Ok, &[]).await?,
                    Err(err) => {
                        write_frame(
                            &mut stdout,
                            &WorkerResponse::Error {
                                fatal: false,
                                message: err.to_string(),
                            },
                            &[],
                        )
                        .await?;
                    }
                }
            }
            WorkerRequest::CancelCapture => {}
            WorkerRequest::Shutdown => break,
        }
    }

    if let Some(d) = driver.take() {
        d.close().await;
    }
    Ok(())
}

struct WorkerProcess {
    child: Child,
    stdin: ChildStdin,
    stdout: ChildStdout,
}

impl WorkerProcess {
    fn spawn(exe: &PathBuf, args: &[String]) -> std::io::Result<Self> {
        let mut child = Command::new(exe)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()?;

        let stdin = child.stdin.take().ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::BrokenPipe, "Missing worker stdin")
        })?;
        let stdout = child.stdout.take().ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::BrokenPipe, "Missing worker stdout")
        })?;

        Ok(Self {
            child,
            stdin,
            stdout,
        })
    }

    async fn exchange(
        &mut self,
        req: &WorkerRequest,
        timeout: Duration,
    ) -> Result<(WorkerResponse, Vec<u8>), String> {
        tokio::time::timeout(timeout, async {
            write_frame(&mut self.stdin, req, &[])
                .await
                .map_err(|e| format!("Worker write failed: {e}"))?;
            read_frame::<_, WorkerResponse>(&mut self.stdout)
                .await
                .map_err(|e| format!("Worker read failed: {e}"))
        })
        .await
        .map_err(|_| format!("Worker timed out after {timeout:?}"))?
    }

    async fn kill(mut self) {
        let _ = self.child.kill().await;
        let _ = self.child.wait().await;
    }
}

struct IsolatedSupervisor {
    exe: PathBuf,
    args: Vec<String>,
    rx: mpsc::Receiver<CameraCommand>,
    status_tx: watch::Sender<CameraStatus>,
    capabilities_tx: watch::Sender<Option<CameraCapabilities>>,
    config: ConnectionConfig,
    last_usb_port: Option<String>,
}

impl CameraActor {
    /// Spawns a process-isolated camera actor that runs `libgphoto2` in a child worker.
    ///
    /// If any `libgphoto2` C call hangs or wedges, the supervisor kills (`SIGKILL`) the child
    /// worker, runs layered USB/relay recovery, and respawns a fresh worker.
    pub fn spawn_isolated(exe: PathBuf, args: Vec<String>) -> CameraHandle {
        let (cmd_tx, cmd_rx) = mpsc::channel(32);
        let (status_tx, status_rx) = watch::channel(CameraStatus::Disconnected);
        let (capabilities_tx, capabilities_rx) = watch::channel(None);

        let supervisor = IsolatedSupervisor {
            exe,
            args,
            rx: cmd_rx,
            status_tx,
            capabilities_tx,
            config: ConnectionConfig {
                max_soft_retries: 3,
                max_total_retries: 6,
            },
            last_usb_port: None,
        };

        tokio::spawn(async move {
            supervisor.run().await;
        });

        CameraHandle::with_capabilities(cmd_tx, status_rx, capabilities_rx)
    }
}

impl IsolatedSupervisor {
    async fn run(mut self) {
        loop {
            let (mut worker, caps, usb_port) = match self.connect().await {
                Ok(res) => res,
                Err(ConnectionError::AppQuitting) => return,
                Err(ConnectionError::HardwareUnresponsive) => {
                    self.set_capabilities(None);
                    self.set_status(CameraStatus::Fatal(
                        "Hardware did not respond. Please check USB connection.".into(),
                    ));
                    if self
                        .sleep_and_drain_commands(Duration::from_secs(5))
                        .await
                        .is_err()
                    {
                        return;
                    }
                    continue;
                }
            };

            if usb_port.is_some() {
                self.last_usb_port = usb_port;
            }
            self.set_capabilities(caps);
            self.set_status(CameraStatus::Ready);

            let failure = self.serve_requests(&mut worker).await;
            worker.kill().await;
            self.set_capabilities(None);

            let Some(reason) = failure else {
                return;
            };
            warn!("Isolated camera worker stopped: {reason}. Recovering");
        }
    }

    async fn connect(
        &mut self,
    ) -> Result<(WorkerProcess, Option<CameraCapabilities>, Option<String>), ConnectionError> {
        for attempt in 1..=self.config.max_total_retries {
            let is_hard_reset = attempt == self.config.max_soft_retries + 1;
            self.set_status(CameraStatus::Recovering {
                attempt,
                reason: if attempt <= self.config.max_soft_retries {
                    "Detecting camera on USB bus".into()
                } else {
                    "Resetting USB port and re-detecting".into()
                },
            });

            if is_hard_reset {
                crate::reset::reset_camera_hardware(self.last_usb_port.as_deref()).await;
            }

            if let Ok(mut worker) = WorkerProcess::spawn(&self.exe, &self.args) {
                match worker
                    .exchange(&WorkerRequest::Connect, Duration::from_secs(10))
                    .await
                {
                    Ok((
                        WorkerResponse::Connected {
                            capabilities,
                            usb_port,
                        },
                        _,
                    )) => {
                        return Ok((worker, capabilities, usb_port));
                    }
                    Ok((WorkerResponse::Error { message, .. }, _)) => {
                        debug!("Worker connect failed: {message}");
                        worker.kill().await;
                    }
                    Ok(_) => {
                        worker.kill().await;
                    }
                    Err(err) => {
                        warn!("Worker connect error: {err}");
                        worker.kill().await;
                    }
                }
            }

            self.sleep_and_drain_commands(Duration::from_secs(3))
                .await?;
        }

        Err(ConnectionError::HardwareUnresponsive)
    }

    async fn serve_requests(&mut self, worker: &mut WorkerProcess) -> Option<String> {
        let mut keep_alive_interval = tokio::time::interval(Duration::from_secs(25));
        keep_alive_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        keep_alive_interval.tick().await;

        loop {
            tokio::select! {
                cmd = self.rx.recv() => {
                    match cmd {
                        Some(CameraCommand::Capture { exposure, iso, mut cancel, reply }) => {
                            if *cancel.borrow() {
                                let _ = reply.send(Err(CaptureError::Interrupted));
                                continue;
                            }
                            let exposure_ms = u64::try_from(exposure.as_millis()).unwrap_or(u64::MAX);
                            let req = WorkerRequest::Capture { exposure_ms, iso };
                            if let Err(err) = write_frame(&mut worker.stdin, &req, &[]).await {
                                let _ = reply.send(Err(CaptureError::Fatal(err.to_string())));
                                return Some(format!("Worker write failed: {err}"));
                            }

                            let capture_timeout = exposure
                                .saturating_add(Duration::from_secs(25))
                                .max(Duration::from_secs(30));

                            tokio::select! {
                                res = tokio::time::timeout(
                                    capture_timeout,
                                    read_frame::<_, WorkerResponse>(&mut worker.stdout),
                                ) => {
                                    match res {
                                        Ok(Ok((WorkerResponse::Captured { folder, filename }, _))) => {
                                            let _ = reply.send(Ok(CameraFileRef { folder, filename }));
                                            keep_alive_interval.reset();
                                        }
                                        Ok(Ok((WorkerResponse::Cancelled { needs_reconnect }, _))) => {
                                            let _ = reply.send(Err(CaptureError::Interrupted));
                                            if needs_reconnect {
                                                return Some("Capture aborted; reconnecting worker".into());
                                            }
                                            keep_alive_interval.reset();
                                        }
                                        Ok(Ok((WorkerResponse::Error { fatal, message }, _))) => {
                                            let err = if fatal {
                                                CaptureError::Fatal(message.clone())
                                            } else {
                                                CaptureError::Interrupted
                                            };
                                            let _ = reply.send(Err(err));
                                            if fatal {
                                                return Some(format!("Fatal camera error: {message}"));
                                            }
                                        }
                                        Ok(Ok(_)) => {
                                            let _ = reply.send(Err(CaptureError::Fatal("Unexpected worker response".into())));
                                            return Some("Unexpected worker response".into());
                                        }
                                        Ok(Err(err)) => {
                                            let _ = reply.send(Err(CaptureError::Fatal(err.to_string())));
                                            return Some(format!("Worker read failed: {err}"));
                                        }
                                        Err(_) => {
                                            error!("Isolated capture timed out after {capture_timeout:?}; killing worker");
                                            let _ = reply.send(Err(CaptureError::Fatal(format!(
                                                "Camera capture timed out after {capture_timeout:?}"
                                            ))));
                                            return Some("Capture timed out".into());
                                        }
                                    }
                                }
                                () = wait_for_cancel(&mut cancel) => {
                                    let _ = write_frame(&mut worker.stdin, &WorkerRequest::CancelCapture, &[]).await;
                                    let _ = reply.send(Err(CaptureError::Interrupted));
                                    match tokio::time::timeout(
                                        Duration::from_secs(3),
                                        read_frame::<_, WorkerResponse>(&mut worker.stdout),
                                    ).await {
                                        Ok(Ok((WorkerResponse::Cancelled { needs_reconnect: false }, _))) => {
                                            keep_alive_interval.reset();
                                        }
                                        _ => {
                                            return Some("Capture cancelled; respawning worker".into());
                                        }
                                    }
                                }
                            }
                        }
                        Some(CameraCommand::Download { folder, filename, reply }) => {
                            match worker
                                .exchange(
                                    &WorkerRequest::Download { folder, filename },
                                    Duration::from_secs(60),
                                )
                                .await
                            {
                                Ok((WorkerResponse::Downloaded, bytes)) => {
                                    let _ = reply.send(Ok(bytes));
                                    keep_alive_interval.reset();
                                }
                                Ok((WorkerResponse::Error { fatal, message }, _)) => {
                                    let _ = reply.send(Err(DownloadError::Failed(message.clone())));
                                    if fatal {
                                        return Some(format!("Fatal download error: {message}"));
                                    }
                                }
                                Ok(_) => {
                                    let _ = reply.send(Err(DownloadError::Failed("Unexpected worker response".into())));
                                    return Some("Unexpected worker response".into());
                                }
                                Err(err) => {
                                    let _ = reply.send(Err(DownloadError::Failed(err.clone())));
                                    return Some(err);
                                }
                            }
                        }
                        Some(CameraCommand::DeleteFile { folder, filename, reply }) => {
                            match worker
                                .exchange(
                                    &WorkerRequest::DeleteFile { folder, filename },
                                    Duration::from_secs(12),
                                )
                                .await
                            {
                                Ok((WorkerResponse::Ok, _)) => {
                                    let _ = reply.send(Ok(()));
                                    keep_alive_interval.reset();
                                }
                                Ok((WorkerResponse::Error { message, .. }, _)) => {
                                    let _ = reply.send(Err(DeleteError::Failed(message)));
                                }
                                Ok(_) => {
                                    let _ = reply.send(Err(DeleteError::Failed("Unexpected worker response".into())));
                                    return Some("Unexpected worker response".into());
                                }
                                Err(err) => {
                                    let _ = reply.send(Err(DeleteError::Failed(err.clone())));
                                    return Some(err);
                                }
                            }
                        }
                        None => {
                            let _ = write_frame(&mut worker.stdin, &WorkerRequest::Shutdown, &[]).await;
                            return None;
                        }
                    }
                }
                _ = keep_alive_interval.tick() => {
                    match worker
                        .exchange(&WorkerRequest::KeepAlive, Duration::from_secs(5))
                        .await
                    {
                        Ok((WorkerResponse::Ok, _)) => {}
                        Ok((WorkerResponse::Error { message, .. }, _)) => {
                            return Some(format!("Keep-alive failed: {message}"));
                        }
                        Ok(_) => return Some("Unexpected keep-alive response".into()),
                        Err(err) => return Some(format!("Keep-alive timed out: {err}")),
                    }
                }
            }
        }
    }

    async fn sleep_and_drain_commands(
        &mut self,
        duration: Duration,
    ) -> Result<(), ConnectionError> {
        let sleep = tokio::time::sleep(duration);
        tokio::pin!(sleep);
        loop {
            tokio::select! {
                () = &mut sleep => return Ok(()),
                cmd = self.rx.recv() => {
                    match cmd {
                        Some(CameraCommand::Capture { reply, .. }) => {
                            let _ = reply.send(Err(CaptureError::Interrupted));
                        }
                        Some(CameraCommand::Download { reply, .. }) => {
                            let _ = reply.send(Err(DownloadError::ActorDisconnected));
                        }
                        Some(CameraCommand::DeleteFile { reply, .. }) => {
                            let _ = reply.send(Err(DeleteError::ActorDisconnected));
                        }
                        None => return Err(ConnectionError::AppQuitting),
                    }
                }
            }
        }
    }

    fn set_status(&self, status: CameraStatus) {
        let _ = self.status_tx.send(status);
    }

    fn set_capabilities(&self, caps: Option<CameraCapabilities>) {
        let _ = self.capabilities_tx.send(caps);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn frame_round_trip_with_blob() {
        let (mut client, mut server) = tokio::io::duplex(4096);
        let req = WorkerRequest::Download {
            folder: "/DCIM".into(),
            filename: "IMG_0001.CR2".into(),
        };
        let payload = vec![0xDE, 0xAD, 0xBE, 0xEF];

        write_frame(&mut client, &req, &payload).await.unwrap();
        let (decoded, blob): (WorkerRequest, Vec<u8>) = read_frame(&mut server).await.unwrap();
        assert!(matches!(
            decoded,
            WorkerRequest::Download { folder, filename } if folder == "/DCIM" && filename == "IMG_0001.CR2"
        ));
        assert_eq!(blob, payload);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn hung_worker_is_killed_on_exchange_timeout() {
        let mut worker =
            WorkerProcess::spawn(&PathBuf::from("/bin/sh"), &["-c".into(), "sleep 60".into()])
                .unwrap();

        let start = std::time::Instant::now();
        let res = worker
            .exchange(&WorkerRequest::Connect, Duration::from_millis(100))
            .await;
        let elapsed = start.elapsed();
        worker.kill().await;

        assert!(res.is_err());
        assert!(elapsed < Duration::from_secs(2));
    }
}
