use std::time::Duration;

use tracing::{info, warn};

use crate::backend::Clock;

/// Parses a gphoto2 USB port string (`"usb:BBB,DDD"`) into a Linux `/dev/bus/usb/BBB/DDD` path.
pub fn parse_gphoto_usb_devnode(port: &str) -> Option<String> {
    let rest = port.trim().strip_prefix("usb:")?;
    let (bus, dev) = rest.split_once(',')?;
    if bus.len() != 3
        || dev.len() != 3
        || !bus.bytes().all(|b| b.is_ascii_digit())
        || !dev.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    Some(format!("/dev/bus/usb/{bus}/{dev}"))
}

/// Builds a 4-byte LCUS-1/2/4 USB relay command frame (`[0xA0, channel, state, checksum]`).
#[must_use]
pub fn lcus_relay_frame(channel: u8, on: bool) -> [u8; 4] {
    let state = u8::from(on);
    let checksum = 0xA0u8.wrapping_add(channel).wrapping_add(state);
    [0xA0, channel, state, checksum]
}

/// L2 synchronous recovery: Linux `USBDEVFS_RESET` ioctl + optional external USB reset command
/// (`APOGEE_CAMERA_USB_RESET_CMD` or `APOGEE_CAMERA_RESET_CMD`, e.g. `uhubctl`).
pub fn reset_usb_l2_sync(last_usb_port: Option<&str>) {
    #[cfg(target_os = "linux")]
    if let Some(port) = last_usb_port
        && let Some(devnode) = parse_gphoto_usb_devnode(port)
    {
        match usbdevfs_reset(&devnode) {
            Ok(()) => {
                info!("Issued USBDEVFS_RESET on {devnode}; waiting 1.5s for re-enumeration");
                std::thread::sleep(Duration::from_millis(1500));
            }
            Err(err) => warn!("USBDEVFS_RESET on {devnode} failed: {err}"),
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = last_usb_port;

    for var in ["APOGEE_CAMERA_USB_RESET_CMD", "APOGEE_CAMERA_RESET_CMD"] {
        if let Ok(cmd) = std::env::var(var)
            && !cmd.trim().is_empty()
        {
            run_shell_command_sync(var, cmd.trim());
        }
    }
}

/// L3 synchronous recovery: GPIO dummy-battery / LCUS relay power cut (>= 3 s off) +
/// re-enumeration wait.
pub fn power_cut_l3_sync(clock: &dyn Clock) {
    let mut did_cut = false;

    if let Ok(relay_port) = std::env::var("APOGEE_CAMERA_RELAY_PORT")
        && !relay_port.trim().is_empty()
    {
        let channel: u8 = std::env::var("APOGEE_CAMERA_RELAY_CHANNEL")
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(1);
        let off_secs: u64 = std::env::var("APOGEE_CAMERA_RELAY_OFF_SECS")
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(4)
            .max(3);
        let port = relay_port.trim();
        info!("L3 power-cut via LCUS relay on {port} (ch={channel}, off={off_secs}s)");
        if let Err(err) = send_lcus_frame(port, lcus_relay_frame(channel, true)) {
            warn!("Failed to energize LCUS relay on {port}: {err}");
        } else {
            clock.sleep(Duration::from_secs(off_secs));
            if let Err(err) = send_lcus_frame(port, lcus_relay_frame(channel, false)) {
                warn!("Failed to release LCUS relay on {port}: {err}");
            } else {
                did_cut = true;
            }
        }
    }

    if let Ok(gpio_cmd) = std::env::var("APOGEE_CAMERA_GPIO_CMD")
        && !gpio_cmd.trim().is_empty()
    {
        run_shell_command_sync("APOGEE_CAMERA_GPIO_CMD", gpio_cmd.trim());
        clock.sleep(Duration::from_secs(3));
        did_cut = true;
    }

    if did_cut {
        info!("L3 power restored; waiting 2s for USB re-enumeration");
        clock.sleep(Duration::from_secs(2));
    }
}

fn run_shell_command_sync(label: &str, cmd: &str) {
    info!("Running {label}: {cmd}");
    match std::process::Command::new("sh").arg("-c").arg(cmd).status() {
        Ok(status) if status.success() => info!("{label} succeeded"),
        Ok(status) => warn!("{label} exited with {status}"),
        Err(err) => warn!("Failed to spawn {label}: {err}"),
    }
}

/// Performs layered hardware recovery for a wedged camera:
/// 1. Linux `USBDEVFS_RESET` ioctl on the camera's USB device node (if known).
/// 2. Optional LCUS USB relay power-cycle (`APOGEE_CAMERA_RELAY_PORT`).
/// 3. Optional external reset command (`APOGEE_CAMERA_RESET_CMD`, e.g. `uhubctl`).
pub async fn reset_camera_hardware(last_usb_port: Option<&str>) {
    #[cfg(target_os = "linux")]
    if let Some(port) = last_usb_port
        && let Some(devnode) = parse_gphoto_usb_devnode(port)
    {
        let devnode_clone = devnode.clone();
        let res = tokio::task::spawn_blocking(move || usbdevfs_reset(&devnode_clone)).await;
        match res {
            Ok(Ok(())) => info!("Issued USBDEVFS_RESET on {devnode}"),
            Ok(Err(err)) => warn!("USBDEVFS_RESET on {devnode} failed: {err}"),
            Err(err) => warn!("USBDEVFS_RESET task panicked: {err}"),
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = last_usb_port;

    if let Ok(relay_port) = std::env::var("APOGEE_CAMERA_RELAY_PORT")
        && !relay_port.trim().is_empty()
    {
        let channel: u8 = std::env::var("APOGEE_CAMERA_RELAY_CHANNEL")
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(1);
        let off_secs: u64 = std::env::var("APOGEE_CAMERA_RELAY_OFF_SECS")
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(4);
        power_cycle_lcus_relay(relay_port.trim(), channel, Duration::from_secs(off_secs)).await;
    }

    if let Ok(cmd) = std::env::var("APOGEE_CAMERA_RESET_CMD")
        && !cmd.trim().is_empty()
    {
        run_reset_command(cmd.trim()).await;
    }
}

#[cfg(target_os = "linux")]
fn usbdevfs_reset(devnode: &str) -> std::io::Result<()> {
    use std::fs::OpenOptions;
    use std::os::unix::io::AsRawFd;

    const USBDEVFS_RESET: libc::Ioctl = 0x5514 as libc::Ioctl;
    let file = OpenOptions::new().write(true).open(devnode)?;
    // SAFETY: `file.as_raw_fd()` is an open USB device node; `USBDEVFS_RESET` takes no pointer arg.
    let rc = unsafe { libc::ioctl(file.as_raw_fd(), USBDEVFS_RESET, 0) };
    if rc < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

async fn power_cycle_lcus_relay(port: &str, channel: u8, off_duration: Duration) {
    info!("Power-cycling camera via LCUS relay on {port} (ch={channel}, off={off_duration:?})");
    let port_on = port.to_string();
    let on_res = tokio::task::spawn_blocking(move || {
        send_lcus_frame(&port_on, lcus_relay_frame(channel, true))
    })
    .await;
    match on_res {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            warn!("Failed to energize LCUS relay on {port}: {err}");
            return;
        }
        Err(err) => {
            warn!("LCUS relay task panicked: {err}");
            return;
        }
    }

    tokio::time::sleep(off_duration).await;

    let port_off = port.to_string();
    let off_res = tokio::task::spawn_blocking(move || {
        send_lcus_frame(&port_off, lcus_relay_frame(channel, false))
    })
    .await;
    match off_res {
        Ok(Ok(())) => {
            info!("LCUS relay restored camera power on {port}; waiting 2s for boot");
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        Ok(Err(err)) => warn!("Failed to release LCUS relay on {port}: {err}"),
        Err(err) => warn!("LCUS relay release task panicked: {err}"),
    }
}

#[cfg(unix)]
fn send_lcus_frame(port: &str, frame: [u8; 4]) -> std::io::Result<()> {
    use std::fs::OpenOptions;
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::AsRawFd;

    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOCTTY | libc::O_NONBLOCK)
        .open(port)?;
    let fd = file.as_raw_fd();

    // SAFETY: `termios` is initialized by `tcgetattr`.
    unsafe {
        let mut tty: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(fd, &raw mut tty) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        libc::cfmakeraw(&raw mut tty);
        libc::cfsetispeed(&raw mut tty, libc::B9600);
        libc::cfsetospeed(&raw mut tty, libc::B9600);
        tty.c_cflag |= libc::CLOCAL | libc::CREAD | libc::CS8;
        tty.c_cflag &= !(libc::PARENB | libc::CSTOPB | libc::CRTSCTS);
        if libc::tcsetattr(fd, libc::TCSANOW, &raw const tty) != 0 {
            return Err(std::io::Error::last_os_error());
        }
    }

    let deadline = std::time::Instant::now() + Duration::from_millis(1200);
    let mut written = 0usize;
    while written < frame.len() {
        let now = std::time::Instant::now();
        if now >= deadline {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "Timed out writing LCUS relay frame",
            ));
        }
        let rem_ms = deadline
            .saturating_duration_since(now)
            .as_millis()
            .min(i32::MAX as u128) as i32;
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLOUT,
            revents: 0,
        };
        // SAFETY: `pfd` is a valid stack struct for `fd`.
        let rc = unsafe { libc::poll(&raw mut pfd, 1, rem_ms.max(1)) };
        if rc <= 0 {
            continue;
        }
        // SAFETY: `fd` is valid and slice is in-bounds.
        let n = unsafe {
            libc::write(
                fd,
                frame[written..].as_ptr().cast::<libc::c_void>(),
                frame.len() - written,
            )
        };
        if n < 0 {
            let err = std::io::Error::last_os_error();
            if matches!(
                err.kind(),
                std::io::ErrorKind::Interrupted | std::io::ErrorKind::WouldBlock
            ) {
                continue;
            }
            return Err(err);
        }
        written += n as usize;
    }

    Ok(())
}

#[cfg(not(unix))]
fn send_lcus_frame(_port: &str, _frame: [u8; 4]) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "LCUS serial relay is only supported on Unix",
    ))
}

async fn run_reset_command(cmd: &str) {
    info!("Running custom camera reset command: {cmd}");
    let mut child = match tokio::process::Command::new("sh")
        .arg("-c")
        .arg(cmd)
        .kill_on_drop(true)
        .spawn()
    {
        Ok(c) => c,
        Err(err) => {
            warn!("Failed to spawn APOGEE_CAMERA_RESET_CMD: {err}");
            return;
        }
    };

    match tokio::time::timeout(Duration::from_secs(15), child.wait()).await {
        Ok(Ok(status)) if status.success() => info!("APOGEE_CAMERA_RESET_CMD succeeded"),
        Ok(Ok(status)) => warn!("APOGEE_CAMERA_RESET_CMD exited with {status}"),
        Ok(Err(err)) => warn!("APOGEE_CAMERA_RESET_CMD wait error: {err}"),
        Err(_) => {
            warn!("APOGEE_CAMERA_RESET_CMD timed out after 15s; killing");
            let _ = child.kill().await;
            let _ = child.wait().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_gphoto_usb_devnode_validates_format() {
        assert_eq!(
            parse_gphoto_usb_devnode("usb:001,004").as_deref(),
            Some("/dev/bus/usb/001/004")
        );
        assert_eq!(parse_gphoto_usb_devnode("usb:01,04"), None);
        assert_eq!(parse_gphoto_usb_devnode("usb:../,004"), None);
        assert_eq!(parse_gphoto_usb_devnode("ptpip:192.168.1.1"), None);
    }

    #[test]
    fn lcus_relay_frame_computes_checksum() {
        assert_eq!(lcus_relay_frame(1, true), [0xA0, 0x01, 0x01, 0xA2]);
        assert_eq!(lcus_relay_frame(1, false), [0xA0, 0x01, 0x00, 0xA1]);
        assert_eq!(lcus_relay_frame(2, true), [0xA0, 0x02, 0x01, 0xA3]);
    }
}
