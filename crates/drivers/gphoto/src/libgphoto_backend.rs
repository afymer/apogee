use std::time::Duration;

use gphoto2::widget::Widget;
use protocol::camera::CameraCapabilities;

use crate::actor::parse_iso_capabilities;
use crate::backend::{
    BackendError, CameraBackend, CameraEvent, ConfigEntry, ConnectInfo, RecoveryLevel, SystemClock,
};
use crate::reset::{power_cut_l3_sync, reset_usb_l2_sync};
use crate::types::CameraFileRef;

/// Maps a `gphoto2::Error` into our normalized `BackendError` taxonomy.
pub fn map_gphoto_error(err: gphoto2::Error) -> BackendError {
    use gphoto2::error::ErrorKind;
    let kind = err.kind();
    let msg = err.to_string();
    match kind {
        ErrorKind::CameraBusy => BackendError::DeviceBusy(msg),
        ErrorKind::Timeout => BackendError::Timeout(msg),
        ErrorKind::NotSupported => BackendError::NotSupported(msg),
        ErrorKind::Io
        | ErrorKind::IoRead
        | ErrorKind::IoWrite
        | ErrorKind::IoUpdate
        | ErrorKind::IoUsbClaim
        | ErrorKind::IoUsbFind
        | ErrorKind::IoUsbClearHalt
        | ErrorKind::IoLock
        | ErrorKind::OsFailure => BackendError::Io(msg),
        _ => BackendError::Protocol(msg),
    }
}

/// Thin synchronous `libgphoto2` session implementing `CameraBackend`.
///
/// Intended to run inside the isolated child worker process (or in-process fallback).
#[derive(Default)]
pub struct GphotoSession {
    camera: Option<gphoto2::Camera>,
    last_usb_port: Option<String>,
}

impl GphotoSession {
    pub fn new() -> Self {
        Self::default()
    }

    fn camera(&self) -> Result<&gphoto2::Camera, BackendError> {
        self.camera.as_ref().ok_or(BackendError::NotConnected)
    }

    fn resolve_widget(camera: &gphoto2::Camera, key: &str) -> Result<Widget, BackendError> {
        match camera.config_key::<Widget>(key).wait() {
            Ok(w) => Ok(w),
            Err(err) if key == "eosviewfinder" => camera
                .config_key::<Widget>("viewfinder")
                .wait()
                .map_err(|_| map_gphoto_error(err)),
            Err(err) => Err(map_gphoto_error(err)),
        }
    }

    fn query_capabilities(camera: &gphoto2::Camera) -> Option<CameraCapabilities> {
        let abilities = camera.abilities();
        let raw_model = abilities.model();
        let trimmed = raw_model.trim();
        let model = (!trimmed.is_empty()).then(|| trimmed.to_string());

        let (iso_choices, supports_auto_iso) = match camera
            .config_key::<gphoto2::widget::RadioWidget>("iso")
            .wait()
        {
            Ok(iso_widget) => {
                let raw: Vec<String> = iso_widget.choices_iter().collect();
                parse_iso_capabilities(raw.iter().map(String::as_str))
            }
            Err(_) => (Vec::new(), true),
        };

        (model.is_some() || !iso_choices.is_empty()).then_some(CameraCapabilities {
            model,
            iso_choices,
            supports_auto_iso,
        })
    }
}

impl CameraBackend for GphotoSession {
    fn connect(&mut self, _timeout: Duration) -> Result<ConnectInfo, BackendError> {
        let ctx = gphoto2::Context::new().map_err(map_gphoto_error)?;
        let camera = ctx.autodetect_camera().wait().map_err(map_gphoto_error)?;
        let usb_port = camera.port_info().ok().map(|p| p.path().clone());
        if usb_port.is_some() {
            self.last_usb_port.clone_from(&usb_port);
        }
        let capabilities = Self::query_capabilities(&camera);
        let model = capabilities.as_ref().and_then(|c| c.model.clone());

        // Defensively release any shutter/half-press left held by an interrupted prior session.
        if let Ok(Widget::Radio(w)) = camera.config_key::<Widget>("eosremoterelease").wait() {
            let choices: Vec<String> = w.choices_iter().collect();
            for release in ["Release Full", "Release Half"] {
                if choices.iter().any(|c| c == release) && w.set_choice(release).is_ok() {
                    let _ = camera.set_config(&w).wait();
                }
            }
        }

        // Defensively drop LiveView if a prior session was killed while viewfinder=1.
        if let Ok(Widget::Toggle(w)) = camera.config_key::<Widget>("viewfinder").wait()
            && w.toggled() == Some(true)
        {
            w.set_toggled(false);
            let _ = camera.set_config(&w).wait();
        }

        self.camera = Some(camera);
        Ok(ConnectInfo {
            model,
            usb_port,
            capabilities,
        })
    }

    fn disconnect(&mut self) -> Result<(), BackendError> {
        self.camera.take();
        Ok(())
    }

    fn get_config(&mut self, key: &str, _timeout: Duration) -> Result<ConfigEntry, BackendError> {
        let camera = self.camera()?;
        let widget = Self::resolve_widget(camera, key)?;
        let (value, choices) = match widget {
            Widget::Radio(w) => (w.choice(), w.choices_iter().collect()),
            Widget::Toggle(w) => {
                let v = match w.toggled() {
                    Some(true) => "1".to_string(),
                    Some(false) | None => "0".to_string(),
                };
                (v, vec!["0".into(), "1".into()])
            }
            Widget::Text(w) => (w.value(), Vec::new()),
            Widget::Range(w) => (w.value().to_string(), Vec::new()),
            Widget::Date(w) => (w.timestamp().to_string(), Vec::new()),
            Widget::Group(_) | Widget::Button(_) => {
                return Err(BackendError::NotSupported(format!(
                    "Widget '{key}' is not a readable value widget"
                )));
            }
        };

        Ok(ConfigEntry {
            key: key.to_string(),
            value,
            choices,
        })
    }

    fn set_config(
        &mut self,
        key: &str,
        value: &str,
        _timeout: Duration,
    ) -> Result<(), BackendError> {
        let camera = self.camera()?;
        let widget = Self::resolve_widget(camera, key)?;

        let mut release_half_widget: Option<gphoto2::widget::RadioWidget> = None;
        match &widget {
            Widget::Radio(w) => {
                let resolved_value: String = if key == "eosremoterelease" {
                    let choices: Vec<String> = w.choices_iter().collect();
                    if value == "Release Full" && choices.iter().any(|c| c == "Release Half") {
                        release_half_widget = Some(w.clone());
                    }
                    if choices.iter().any(|c| c == value) {
                        value.to_string()
                    } else if matches!(value, "Immediate" | "Press Full") {
                        ["Immediate", "Press Full", "Press Full MF", "Press Full AF"]
                            .into_iter()
                            .find(|cand| choices.iter().any(|c| c == cand))
                            .unwrap_or(value)
                            .to_string()
                    } else if value == "Release Full" {
                        ["Release Full", "Release"]
                            .into_iter()
                            .find(|cand| choices.iter().any(|c| c == cand))
                            .unwrap_or(value)
                            .to_string()
                    } else {
                        value.to_string()
                    }
                } else {
                    value.to_string()
                };
                w.set_choice(&resolved_value).map_err(map_gphoto_error)?;
            }
            Widget::Toggle(w) => {
                let on = matches!(
                    value.trim().to_ascii_lowercase().as_str(),
                    "1" | "true" | "on" | "yes"
                );
                w.set_toggled(on);
            }
            Widget::Text(w) => w.set_value(value).map_err(map_gphoto_error)?,
            Widget::Range(w) => {
                let parsed: f32 = value.trim().parse().map_err(|e| {
                    BackendError::Protocol(format!("Invalid float for '{key}': {e}"))
                })?;
                w.set_value(parsed);
            }
            Widget::Date(w) => {
                let parsed: i32 = value.trim().parse().map_err(|e| {
                    BackendError::Protocol(format!("Invalid timestamp for '{key}': {e}"))
                })?;
                w.set_timestamp(parsed);
            }
            Widget::Group(_) | Widget::Button(_) => {
                return Err(BackendError::NotSupported(format!(
                    "Widget '{key}' is not writable"
                )));
            }
        }

        camera
            .set_config(&widget)
            .wait()
            .map_err(map_gphoto_error)?;
        if let Some(w) = release_half_widget {
            w.set_choice("Release Half").map_err(map_gphoto_error)?;
            camera.set_config(&w).wait().map_err(map_gphoto_error)?;
        }
        Ok(())
    }

    fn capture_image(&mut self, _timeout: Duration) -> Result<CameraFileRef, BackendError> {
        let camera = self.camera()?;
        let path = camera.capture_image().wait().map_err(map_gphoto_error)?;
        Ok(CameraFileRef {
            folder: path.folder().to_string(),
            filename: path.name().to_string(),
        })
    }

    fn capture_preview(&mut self, _timeout: Duration) -> Result<Vec<u8>, BackendError> {
        let camera = self.camera()?;
        let preview = camera.capture_preview().wait().map_err(map_gphoto_error)?;
        let bytes = preview.get_data(camera).wait().map_err(map_gphoto_error)?;
        Ok(bytes.into_vec())
    }

    fn wait_event(
        &mut self,
        poll_timeout: Duration,
        _hard_deadline: Duration,
    ) -> Result<CameraEvent, BackendError> {
        let camera = self.camera()?;
        let event = camera
            .wait_event(poll_timeout)
            .wait()
            .map_err(map_gphoto_error)?;
        Ok(match event {
            gphoto2::camera::CameraEvent::Timeout => CameraEvent::Timeout,
            gphoto2::camera::CameraEvent::NewFile(p) => CameraEvent::FileAdded(CameraFileRef {
                folder: p.folder().to_string(),
                filename: p.name().to_string(),
            }),
            gphoto2::camera::CameraEvent::FileChanged(p) => {
                CameraEvent::FileChanged(CameraFileRef {
                    folder: p.folder().to_string(),
                    filename: p.name().to_string(),
                })
            }
            gphoto2::camera::CameraEvent::NewFolder(p) => CameraEvent::FolderAdded(CameraFileRef {
                folder: p.folder().to_string(),
                filename: p.name().to_string(),
            }),
            gphoto2::camera::CameraEvent::CaptureComplete => CameraEvent::CaptureComplete,
            gphoto2::camera::CameraEvent::Unknown(s) => CameraEvent::Unknown(s),
        })
    }

    fn download_file(
        &mut self,
        path: &CameraFileRef,
        _timeout: Duration,
    ) -> Result<Vec<u8>, BackendError> {
        let camera = self.camera()?;
        let file = camera
            .fs()
            .download(&path.folder, &path.filename)
            .wait()
            .map_err(map_gphoto_error)?;
        let bytes = file.get_data(camera).wait().map_err(map_gphoto_error)?;
        Ok(bytes.into_vec())
    }

    fn delete_file(
        &mut self,
        path: &CameraFileRef,
        _timeout: Duration,
    ) -> Result<(), BackendError> {
        let camera = self.camera()?;
        camera
            .fs()
            .delete_file(&path.folder, &path.filename)
            .wait()
            .map_err(map_gphoto_error)
    }

    fn recover(&mut self, level: RecoveryLevel) {
        self.camera.take();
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
