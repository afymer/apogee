use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::Duration;

use serde::{Deserialize, Serialize};
#[cfg(test)]
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::backend::{
    BackendError, CameraBackend, CameraEvent, ConfigEntry, ConnectInfo, RecoveryLevel, SystemClock,
};
use crate::libgphoto_backend::GphotoSession;
use crate::reset::{power_cut_l3_sync, reset_usb_l2_sync};
use crate::types::CameraFileRef;

const MAX_JSON_FRAME_BYTES: usize = 1024 * 1024;
const MAX_BLOB_FRAME_BYTES: usize = 256 * 1024 * 1024;

#[derive(Debug, Serialize, Deserialize)]
pub(crate) enum WorkerRequest {
    Connect,
    Disconnect,
    GetConfig { key: String },
    SetConfig { key: String, value: String },
    CaptureImage,
    CapturePreview,
    WaitEvent { poll_timeout_ms: u64 },
    DownloadFile { folder: String, filename: String },
    DeleteFile { folder: String, filename: String },
    Shutdown,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) enum WorkerResponse {
    Connected(ConnectInfo),
    Ok,
    Config(ConfigEntry),
    FileRef(CameraFileRef),
    Blob,
    Event(CameraEvent),
    Error(BackendError),
}

#[cfg(test)]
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

#[cfg(test)]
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

fn write_frame_sync<W: Write, T: Serialize>(
    writer: &mut W,
    msg: &T,
    blob: &[u8],
) -> std::io::Result<()> {
    let json = serde_json::to_vec(msg).map_err(std::io::Error::other)?;
    let json_len = u32::try_from(json.len())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "JSON too large"))?;
    let blob_len = u32::try_from(blob.len())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "Blob too large"))?;

    writer.write_all(&json_len.to_be_bytes())?;
    writer.write_all(&json)?;
    writer.write_all(&blob_len.to_be_bytes())?;
    if !blob.is_empty() {
        writer.write_all(blob)?;
    }
    writer.flush()
}

fn read_frame_sync<R: Read, T: for<'de> Deserialize<'de>>(
    reader: &mut R,
) -> std::io::Result<(T, Vec<u8>)> {
    let mut len_buf = [0u8; 4];
    reader.read_exact(&mut len_buf)?;
    let json_len = u32::from_be_bytes(len_buf) as usize;
    if json_len > MAX_JSON_FRAME_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "JSON frame exceeds limit",
        ));
    }
    let mut json_buf = vec![0u8; json_len];
    reader.read_exact(&mut json_buf)?;
    let msg: T = serde_json::from_slice(&json_buf).map_err(std::io::Error::other)?;

    reader.read_exact(&mut len_buf)?;
    let blob_len = u32::from_be_bytes(len_buf) as usize;
    if blob_len > MAX_BLOB_FRAME_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "Blob frame exceeds limit",
        ));
    }
    let mut blob = vec![0u8; blob_len];
    if blob_len > 0 {
        reader.read_exact(&mut blob)?;
    }
    Ok((msg, blob))
}

#[cfg(unix)]
fn read_exact_with_deadline(
    stdout: &mut ChildStdout,
    buf: &mut [u8],
    deadline: std::time::Instant,
) -> Result<(), BackendError> {
    use std::os::unix::io::AsRawFd;
    let fd = stdout.as_raw_fd();
    let mut offset = 0usize;
    while offset < buf.len() {
        let now = std::time::Instant::now();
        if now >= deadline {
            return Err(BackendError::Timeout("Worker IPC read timed out".into()));
        }
        let rem_ms = deadline
            .saturating_duration_since(now)
            .as_millis()
            .min(i32::MAX as u128) as i32;
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `pfd` is a valid stack struct for `fd`.
        let rc = unsafe { libc::poll(&raw mut pfd, 1, rem_ms.max(1)) };
        if rc == 0 {
            return Err(BackendError::Timeout("Worker IPC poll timed out".into()));
        }
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(BackendError::Io(format!("Worker poll error: {err}")));
        }
        let n = stdout
            .read(&mut buf[offset..])
            .map_err(|e| BackendError::Io(format!("Worker read error: {e}")))?;
        if n == 0 {
            return Err(BackendError::Io("Worker closed stdout unexpectedly".into()));
        }
        offset += n;
    }
    Ok(())
}

#[cfg(not(unix))]
fn read_exact_with_deadline(
    stdout: &mut ChildStdout,
    buf: &mut [u8],
    _deadline: std::time::Instant,
) -> Result<(), BackendError> {
    stdout
        .read_exact(buf)
        .map_err(|e| BackendError::Io(format!("Worker read error: {e}")))
}

fn read_frame_with_deadline(
    stdout: &mut ChildStdout,
    deadline: std::time::Instant,
) -> Result<(WorkerResponse, Vec<u8>), BackendError> {
    let mut len_buf = [0u8; 4];
    read_exact_with_deadline(stdout, &mut len_buf, deadline)?;
    let json_len = u32::from_be_bytes(len_buf) as usize;
    if json_len > MAX_JSON_FRAME_BYTES {
        return Err(BackendError::Io("Worker JSON frame exceeds limit".into()));
    }
    let mut json_buf = vec![0u8; json_len];
    read_exact_with_deadline(stdout, &mut json_buf, deadline)?;
    let msg: WorkerResponse = serde_json::from_slice(&json_buf)
        .map_err(|e| BackendError::Io(format!("Worker JSON decode error: {e}")))?;

    read_exact_with_deadline(stdout, &mut len_buf, deadline)?;
    let blob_len = u32::from_be_bytes(len_buf) as usize;
    if blob_len > MAX_BLOB_FRAME_BYTES {
        return Err(BackendError::Io("Worker blob frame exceeds limit".into()));
    }
    let mut blob = vec![0u8; blob_len];
    if blob_len > 0 {
        read_exact_with_deadline(stdout, &mut blob, deadline)?;
    }
    Ok((msg, blob))
}

/// Runs the isolated `libgphoto2` camera worker over stdin/stdout binary-framed IPC.
///
/// All logging in this mode must go to `stderr` so `stdout` remains pure IPC.
pub async fn run_worker_stdio() -> Result<(), Box<dyn std::error::Error>> {
    tokio::task::spawn_blocking(run_worker_stdio_sync)
        .await
        .map_err(|e| format!("Worker task panicked: {e}"))??;
    Ok(())
}

fn run_worker_stdio_sync() -> std::io::Result<()> {
    let mut stdin = std::io::stdin().lock();
    let mut stdout = std::io::stdout().lock();
    let mut session = GphotoSession::new();
    let dummy_timeout = Duration::from_secs(30);

    loop {
        let (req, _) = match read_frame_sync::<_, WorkerRequest>(&mut stdin) {
            Ok(frame) => frame,
            Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(err) => return Err(err),
        };

        let (resp, blob): (WorkerResponse, Vec<u8>) = match req {
            WorkerRequest::Connect => match session.connect(dummy_timeout) {
                Ok(info) => (WorkerResponse::Connected(info), Vec::new()),
                Err(err) => (WorkerResponse::Error(err), Vec::new()),
            },
            WorkerRequest::Disconnect => match session.disconnect() {
                Ok(()) => (WorkerResponse::Ok, Vec::new()),
                Err(err) => (WorkerResponse::Error(err), Vec::new()),
            },
            WorkerRequest::GetConfig { key } => match session.get_config(&key, dummy_timeout) {
                Ok(entry) => (WorkerResponse::Config(entry), Vec::new()),
                Err(err) => (WorkerResponse::Error(err), Vec::new()),
            },
            WorkerRequest::SetConfig { key, value } => {
                match session.set_config(&key, &value, dummy_timeout) {
                    Ok(()) => (WorkerResponse::Ok, Vec::new()),
                    Err(err) => (WorkerResponse::Error(err), Vec::new()),
                }
            }
            WorkerRequest::CaptureImage => match session.capture_image(dummy_timeout) {
                Ok(file_ref) => (WorkerResponse::FileRef(file_ref), Vec::new()),
                Err(err) => (WorkerResponse::Error(err), Vec::new()),
            },
            WorkerRequest::CapturePreview => match session.capture_preview(dummy_timeout) {
                Ok(bytes) => (WorkerResponse::Blob, bytes),
                Err(err) => (WorkerResponse::Error(err), Vec::new()),
            },
            WorkerRequest::WaitEvent { poll_timeout_ms } => {
                match session.wait_event(Duration::from_millis(poll_timeout_ms), dummy_timeout) {
                    Ok(event) => (WorkerResponse::Event(event), Vec::new()),
                    Err(err) => (WorkerResponse::Error(err), Vec::new()),
                }
            }
            WorkerRequest::DownloadFile { folder, filename } => {
                let path = CameraFileRef { folder, filename };
                match session.download_file(&path, dummy_timeout) {
                    Ok(bytes) => (WorkerResponse::Blob, bytes),
                    Err(err) => (WorkerResponse::Error(err), Vec::new()),
                }
            }
            WorkerRequest::DeleteFile { folder, filename } => {
                let path = CameraFileRef { folder, filename };
                match session.delete_file(&path, dummy_timeout) {
                    Ok(()) => (WorkerResponse::Ok, Vec::new()),
                    Err(err) => (WorkerResponse::Error(err), Vec::new()),
                }
            }
            WorkerRequest::Shutdown => break,
        };

        write_frame_sync(&mut stdout, &resp, &blob)?;
    }

    let _ = session.disconnect();
    Ok(())
}

struct WorkerProcess {
    child: Child,
    stdin: ChildStdin,
    stdout: ChildStdout,
}

impl WorkerProcess {
    fn spawn(exe: &PathBuf, args: &[String]) -> Result<Self, BackendError> {
        let mut child = Command::new(exe)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|e| BackendError::Io(format!("Failed to spawn camera worker: {e}")))?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| BackendError::Io("Missing worker stdin".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| BackendError::Io("Missing worker stdout".into()))?;

        Ok(Self {
            child,
            stdin,
            stdout,
        })
    }

    fn exchange(
        &mut self,
        req: &WorkerRequest,
        timeout: Duration,
    ) -> Result<(WorkerResponse, Vec<u8>), BackendError> {
        write_frame_sync(&mut self.stdin, req, &[])
            .map_err(|e| BackendError::Io(format!("Worker write failed: {e}")))?;
        let deadline = std::time::Instant::now() + timeout;
        read_frame_with_deadline(&mut self.stdout, deadline)
    }

    fn kill(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Process-isolated `CameraBackend` executing `libgphoto2` in a killable child worker.
pub struct WorkerBackend {
    exe: PathBuf,
    args: Vec<String>,
    worker: Option<WorkerProcess>,
    last_usb_port: Option<String>,
}

impl WorkerBackend {
    pub fn new(exe: PathBuf, args: Vec<String>) -> Self {
        Self {
            exe,
            args,
            worker: None,
            last_usb_port: None,
        }
    }

    /// Immediately `SIGKILL`s and reaps the child worker process (used by `--hil-chaos`).
    pub fn kill_worker_now(&mut self) {
        if let Some(w) = self.worker.take() {
            w.kill();
        }
    }

    /// Returns the last observed USB port string (e.g. `"usb:001,013"`).
    pub fn last_usb_port(&self) -> Option<&str> {
        self.last_usb_port.as_deref()
    }

    fn exchange(
        &mut self,
        req: &WorkerRequest,
        timeout: Duration,
    ) -> Result<(WorkerResponse, Vec<u8>), BackendError> {
        let worker = self.worker.as_mut().ok_or(BackendError::NotConnected)?;
        match worker.exchange(req, timeout) {
            Ok(res) => Ok(res),
            Err(err) => {
                if let Some(w) = self.worker.take() {
                    w.kill();
                }
                Err(err)
            }
        }
    }
}

impl Drop for WorkerBackend {
    fn drop(&mut self) {
        if let Some(w) = self.worker.take() {
            w.kill();
        }
    }
}

impl CameraBackend for WorkerBackend {
    fn connect(&mut self, timeout: Duration) -> Result<ConnectInfo, BackendError> {
        if let Some(w) = self.worker.take() {
            w.kill();
        }
        let mut worker = WorkerProcess::spawn(&self.exe, &self.args)?;
        match worker.exchange(&WorkerRequest::Connect, timeout) {
            Ok((WorkerResponse::Connected(info), _)) => {
                if info.usb_port.is_some() {
                    self.last_usb_port.clone_from(&info.usb_port);
                }
                self.worker = Some(worker);
                Ok(info)
            }
            Ok((WorkerResponse::Error(err), _)) => {
                worker.kill();
                Err(err)
            }
            Ok(_) => {
                worker.kill();
                Err(BackendError::Io(
                    "Unexpected worker connect response".into(),
                ))
            }
            Err(err) => {
                worker.kill();
                Err(err)
            }
        }
    }

    fn disconnect(&mut self) -> Result<(), BackendError> {
        if let Some(mut w) = self.worker.take() {
            let _ = w.exchange(&WorkerRequest::Disconnect, Duration::from_secs(2));
            let _ = write_frame_sync(&mut w.stdin, &WorkerRequest::Shutdown, &[]);
            w.kill();
        }
        Ok(())
    }

    fn get_config(&mut self, key: &str, timeout: Duration) -> Result<ConfigEntry, BackendError> {
        match self.exchange(
            &WorkerRequest::GetConfig {
                key: key.to_string(),
            },
            timeout,
        )? {
            (WorkerResponse::Config(entry), _) => Ok(entry),
            (WorkerResponse::Error(err), _) => Err(err),
            _ => Err(BackendError::Io(
                "Unexpected worker get_config response".into(),
            )),
        }
    }

    fn set_config(
        &mut self,
        key: &str,
        value: &str,
        timeout: Duration,
    ) -> Result<(), BackendError> {
        match self.exchange(
            &WorkerRequest::SetConfig {
                key: key.to_string(),
                value: value.to_string(),
            },
            timeout,
        )? {
            (WorkerResponse::Ok, _) => Ok(()),
            (WorkerResponse::Error(err), _) => Err(err),
            _ => Err(BackendError::Io(
                "Unexpected worker set_config response".into(),
            )),
        }
    }

    fn capture_image(&mut self, timeout: Duration) -> Result<CameraFileRef, BackendError> {
        match self.exchange(&WorkerRequest::CaptureImage, timeout)? {
            (WorkerResponse::FileRef(file_ref), _) => Ok(file_ref),
            (WorkerResponse::Error(err), _) => Err(err),
            _ => Err(BackendError::Io(
                "Unexpected worker capture_image response".into(),
            )),
        }
    }

    fn capture_preview(&mut self, timeout: Duration) -> Result<Vec<u8>, BackendError> {
        match self.exchange(&WorkerRequest::CapturePreview, timeout)? {
            (WorkerResponse::Blob, bytes) => Ok(bytes),
            (WorkerResponse::Error(err), _) => Err(err),
            _ => Err(BackendError::Io(
                "Unexpected worker capture_preview response".into(),
            )),
        }
    }

    fn wait_event(
        &mut self,
        poll_timeout: Duration,
        hard_deadline: Duration,
    ) -> Result<CameraEvent, BackendError> {
        let poll_timeout_ms = u64::try_from(poll_timeout.as_millis()).unwrap_or(u64::MAX);
        match self.exchange(&WorkerRequest::WaitEvent { poll_timeout_ms }, hard_deadline)? {
            (WorkerResponse::Event(event), _) => Ok(event),
            (WorkerResponse::Error(err), _) => Err(err),
            _ => Err(BackendError::Io(
                "Unexpected worker wait_event response".into(),
            )),
        }
    }

    fn download_file(
        &mut self,
        path: &CameraFileRef,
        timeout: Duration,
    ) -> Result<Vec<u8>, BackendError> {
        match self.exchange(
            &WorkerRequest::DownloadFile {
                folder: path.folder.clone(),
                filename: path.filename.clone(),
            },
            timeout,
        )? {
            (WorkerResponse::Blob, bytes) => Ok(bytes),
            (WorkerResponse::Error(err), _) => Err(err),
            _ => Err(BackendError::Io(
                "Unexpected worker download_file response".into(),
            )),
        }
    }

    fn delete_file(&mut self, path: &CameraFileRef, timeout: Duration) -> Result<(), BackendError> {
        match self.exchange(
            &WorkerRequest::DeleteFile {
                folder: path.folder.clone(),
                filename: path.filename.clone(),
            },
            timeout,
        )? {
            (WorkerResponse::Ok, _) => Ok(()),
            (WorkerResponse::Error(err), _) => Err(err),
            _ => Err(BackendError::Io(
                "Unexpected worker delete_file response".into(),
            )),
        }
    }

    fn recover(&mut self, level: RecoveryLevel) {
        if let Some(w) = self.worker.take() {
            w.kill();
        }
        match level {
            RecoveryLevel::L1RestartWorker => {}
            RecoveryLevel::L2KillAndUsbReset => {
                reset_usb_l2_sync(self.last_usb_port.as_deref());
            }
            RecoveryLevel::L3PowerCut => {
                let clock = SystemClock::new();
                power_cut_l3_sync(&clock);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn frame_round_trip_with_blob() {
        let (mut client, mut server) = tokio::io::duplex(4096);
        let req = WorkerRequest::DownloadFile {
            folder: "/DCIM".into(),
            filename: "IMG_0001.CR2".into(),
        };
        let payload = vec![0xDE, 0xAD, 0xBE, 0xEF];

        write_frame(&mut client, &req, &payload).await.unwrap();
        let (decoded, blob): (WorkerRequest, Vec<u8>) = read_frame(&mut server).await.unwrap();
        assert!(matches!(
            decoded,
            WorkerRequest::DownloadFile { folder, filename } if folder == "/DCIM" && filename == "IMG_0001.CR2"
        ));
        assert_eq!(blob, payload);
    }

    #[cfg(unix)]
    #[test]
    fn hung_worker_is_killed_on_exchange_timeout() {
        let mut worker =
            WorkerProcess::spawn(&PathBuf::from("/bin/sh"), &["-c".into(), "sleep 60".into()])
                .unwrap();

        let start = std::time::Instant::now();
        let res = worker.exchange(&WorkerRequest::Connect, Duration::from_millis(100));
        let elapsed = start.elapsed();
        worker.kill();

        assert!(matches!(res, Err(BackendError::Timeout(_))));
        assert!(elapsed < Duration::from_secs(2));
    }
}
