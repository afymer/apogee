use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::error::PersistenceError;
use crate::store::Persistable;

/// Current schema version for the persisted [`OpticsCatalog`] document.
pub const OPTICS_SCHEMA_VERSION: u32 = 1;

fn default_schema_version() -> u32 {
    OPTICS_SCHEMA_VERSION
}

fn default_revision() -> u64 {
    1
}

fn default_focal_modifier() -> f64 {
    1.0
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[inline]
fn sanitize_f64(val: f64, min: f64, max: f64, fallback: f64) -> f64 {
    if val.is_finite() {
        val.clamp(min, max)
    } else {
        fallback
    }
}

#[inline]
fn normalize_rotation_deg(deg: f64) -> f64 {
    if deg.is_finite() {
        let r = deg.rem_euclid(360.0);
        if r >= 360.0 { 0.0 } else { r }
    } else {
        0.0
    }
}

fn sanitize_name(name: &mut String, fallback: &str) {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        *name = fallback.to_string();
    } else if trimmed.len() != name.len() {
        *name = trimmed.to_string();
    }
}

/// Mount tracking geometry, determining how the optical train aligns to the sky.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MountType {
    #[default]
    Equatorial,
    AltAz,
}

impl MountType {
    /// Human-readable label for UI selectors.
    pub fn label(self) -> &'static str {
        match self {
            Self::Equatorial => "Equatorial",
            Self::AltAz => "Alt-Az",
        }
    }
}

/// Persisted telescope mount entry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MountGear {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub mount_type: MountType,
}

impl MountGear {
    pub fn normalize(&mut self) {
        sanitize_name(&mut self.name, "Mount");
    }
}

/// Persisted telescope / objective lens entry.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TelescopeGear {
    pub id: String,
    pub name: String,
    pub aperture_mm: f64,
    pub focal_length_mm: f64,
}

impl TelescopeGear {
    pub fn focal_ratio(&self) -> f64 {
        self.focal_length_mm / self.aperture_mm.max(1.0)
    }

    pub fn normalize(&mut self) {
        sanitize_name(&mut self.name, "Telescope");
        self.aperture_mm = sanitize_f64(self.aperture_mm, 10.0, 5000.0, 80.0);
        self.focal_length_mm = sanitize_f64(self.focal_length_mm, 10.0, 50000.0, 480.0);
    }
}

/// Persisted imaging camera sensor entry.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CameraGear {
    pub id: String,
    pub name: String,
    pub sensor_width_mm: f64,
    pub sensor_height_mm: f64,
    pub pixel_size_um: f64,
}

impl CameraGear {
    pub fn normalize(&mut self) {
        sanitize_name(&mut self.name, "Camera");
        self.sensor_width_mm = sanitize_f64(self.sensor_width_mm, 1.0, 200.0, 22.3);
        self.sensor_height_mm = sanitize_f64(self.sensor_height_mm, 1.0, 200.0, 14.9);
        self.pixel_size_um = sanitize_f64(self.pixel_size_um, 0.5, 50.0, 4.3);
    }
}

/// Persisted visual eyepiece entry.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EyepieceGear {
    pub id: String,
    pub name: String,
    pub focal_length_mm: f64,
    pub apparent_fov_deg: f64,
}

impl EyepieceGear {
    pub fn normalize(&mut self) {
        sanitize_name(&mut self.name, "Eyepiece");
        self.focal_length_mm = sanitize_f64(self.focal_length_mm, 1.0, 100.0, 25.0);
        self.apparent_fov_deg = sanitize_f64(self.apparent_fov_deg, 10.0, 120.0, 52.0);
    }
}

/// Receiver attached at the focal plane of an [`OpticalTrain`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum OpticalReceiver {
    Camera {
        camera_id: String,
        #[serde(default)]
        rotation_deg: f64,
    },
    Eyepiece {
        eyepiece_id: String,
    },
}

impl OpticalReceiver {
    pub fn is_camera(&self) -> bool {
        matches!(self, Self::Camera { .. })
    }

    pub fn normalize(&mut self) {
        if let Self::Camera { rotation_deg, .. } = self {
            *rotation_deg = normalize_rotation_deg(*rotation_deg);
        }
    }
}

/// Named optical train template combining a mount, telescope, focal modifier, and receiver.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OpticalTrain {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mount_id: Option<String>,
    pub telescope_id: String,
    #[serde(default = "default_focal_modifier")]
    pub focal_modifier: f64,
    pub receiver: OpticalReceiver,
    #[serde(default = "default_revision")]
    pub revision: u64,
    #[serde(default)]
    pub updated_at_unix_ms: u64,
}

impl OpticalTrain {
    pub fn normalize(&mut self) {
        sanitize_name(&mut self.name, "Optical Train");
        if let Some(mid) = &mut self.mount_id {
            let trimmed = mid.trim();
            if trimmed.is_empty() {
                self.mount_id = None;
            } else if trimmed.len() != mid.len() {
                *mid = trimmed.to_string();
            }
        }
        self.focal_modifier = sanitize_f64(self.focal_modifier, 0.2, 5.0, 1.0);
        self.receiver.normalize();
        if self.revision == 0 {
            self.revision = 1;
        }
    }
}

/// Resolved receiver geometry & optical metrics for an [`OpticalTrain`].
#[derive(Clone, Debug, PartialEq)]
pub enum ResolvedReceiver {
    Camera {
        camera_name: String,
        fov_width_deg: f64,
        fov_height_deg: f64,
        pixel_scale_arcsec: f64,
        rotation_deg: f64,
    },
    Eyepiece {
        eyepiece_name: String,
        true_fov_deg: f64,
        apparent_fov_deg: f64,
        magnification: f64,
        exit_pupil_mm: f64,
    },
}

/// Fully resolved optical train with computed FOV, focal ratio, and scale/magnification.
#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedOpticalTrain {
    pub train_id: String,
    pub train_name: String,
    pub mount_name: Option<String>,
    pub mount_type: MountType,
    pub telescope_name: String,
    pub aperture_mm: f64,
    pub effective_focal_length_mm: f64,
    pub effective_focal_ratio: f64,
    pub focal_modifier: f64,
    pub receiver: ResolvedReceiver,
}

impl ResolvedOpticalTrain {
    /// Short FOV/magnification summary for dropdowns and template lists.
    pub fn compact_summary(&self) -> String {
        match &self.receiver {
            ResolvedReceiver::Camera {
                fov_width_deg,
                fov_height_deg,
                ..
            } => format!(
                "{} × {}",
                format_angle_compact(*fov_width_deg),
                format_angle_compact(*fov_height_deg)
            ),
            ResolvedReceiver::Eyepiece {
                true_fov_deg,
                magnification,
                ..
            } => format!(
                "{} · {:.0}×",
                format_angle_compact(*true_fov_deg),
                magnification
            ),
        }
    }

    /// Detailed HUD label for the planetarium viewport overlay.
    pub fn hud_detail(&self) -> String {
        match &self.receiver {
            ResolvedReceiver::Camera {
                fov_width_deg,
                fov_height_deg,
                pixel_scale_arcsec,
                rotation_deg,
                ..
            } => format!(
                "{} × {} · {:.2}\"/px · PA {:.0}°",
                format_angle_compact(*fov_width_deg),
                format_angle_compact(*fov_height_deg),
                pixel_scale_arcsec,
                rotation_deg
            ),
            ResolvedReceiver::Eyepiece {
                true_fov_deg,
                magnification,
                exit_pupil_mm,
                ..
            } => format!(
                "TFOV {} · {:.0}× · {:.1} mm",
                format_angle_compact(*true_fov_deg),
                magnification,
                exit_pupil_mm
            ),
        }
    }
}

/// Formats an angular span in degrees as a compact string (e.g. `2°40'`, `42.5'`, `18.2°`).
pub fn format_angle_compact(deg: f64) -> String {
    if !deg.is_finite() || deg <= 0.0 {
        return "0'".to_string();
    }
    if deg >= 10.0 {
        return format!("{deg:.1}°");
    }
    let total_arcmin = deg * 60.0;
    if total_arcmin < 60.0 {
        return format!("{total_arcmin:.1}'");
    }
    let whole_deg = total_arcmin.floor() as u64 / 60;
    let rem_arcmin = (total_arcmin - (whole_deg as f64) * 60.0).round() as u64;
    if rem_arcmin >= 60 {
        format!("{}°00'", whole_deg + 1)
    } else {
        format!("{whole_deg}°{rem_arcmin:02}'")
    }
}

/// Persisted gear library and optical train templates.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OpticsCatalog {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    #[serde(default)]
    pub mounts: Vec<MountGear>,
    #[serde(default)]
    pub telescopes: Vec<TelescopeGear>,
    #[serde(default)]
    pub cameras: Vec<CameraGear>,
    #[serde(default)]
    pub eyepieces: Vec<EyepieceGear>,
    #[serde(default)]
    pub trains: Vec<OpticalTrain>,
}

impl Default for OpticsCatalog {
    fn default() -> Self {
        Self {
            schema_version: OPTICS_SCHEMA_VERSION,
            mounts: vec![MountGear {
                id: "neq6-pro".to_string(),
                name: "Sky-Watcher NEQ6 Pro".to_string(),
                mount_type: MountType::Equatorial,
            }],
            telescopes: vec![TelescopeGear {
                id: "ts-optics-80-480".to_string(),
                name: "TS-Optics 80/480 APO".to_string(),
                aperture_mm: 80.0,
                focal_length_mm: 480.0,
            }],
            cameras: vec![CameraGear {
                id: "canon-eos-7d".to_string(),
                name: "Canon EOS 7D".to_string(),
                sensor_width_mm: 22.3,
                sensor_height_mm: 14.9,
                pixel_size_um: 4.3,
            }],
            eyepieces: vec![
                EyepieceGear {
                    id: "eyepiece-32mm".to_string(),
                    name: "32mm Plössl".to_string(),
                    focal_length_mm: 32.0,
                    apparent_fov_deg: 52.0,
                },
                EyepieceGear {
                    id: "eyepiece-25mm".to_string(),
                    name: "25mm Plössl".to_string(),
                    focal_length_mm: 25.0,
                    apparent_fov_deg: 52.0,
                },
                EyepieceGear {
                    id: "eyepiece-10mm".to_string(),
                    name: "10mm Plössl".to_string(),
                    focal_length_mm: 10.0,
                    apparent_fov_deg: 52.0,
                },
            ],
            trains: vec![
                OpticalTrain {
                    id: "neq6-ts80-eos7d".to_string(),
                    name: "NEQ6 + TS 80/480 + EOS 7D".to_string(),
                    mount_id: Some("neq6-pro".to_string()),
                    telescope_id: "ts-optics-80-480".to_string(),
                    focal_modifier: 1.0,
                    receiver: OpticalReceiver::Camera {
                        camera_id: "canon-eos-7d".to_string(),
                        rotation_deg: 0.0,
                    },
                    revision: 1,
                    updated_at_unix_ms: 0,
                },
                OpticalTrain {
                    id: "neq6-ts80-25mm".to_string(),
                    name: "NEQ6 + TS 80/480 + 25mm".to_string(),
                    mount_id: Some("neq6-pro".to_string()),
                    telescope_id: "ts-optics-80-480".to_string(),
                    focal_modifier: 1.0,
                    receiver: OpticalReceiver::Eyepiece {
                        eyepiece_id: "eyepiece-25mm".to_string(),
                    },
                    revision: 1,
                    updated_at_unix_ms: 0,
                },
                OpticalTrain {
                    id: "neq6-ts80-10mm".to_string(),
                    name: "NEQ6 + TS 80/480 + 10mm".to_string(),
                    mount_id: Some("neq6-pro".to_string()),
                    telescope_id: "ts-optics-80-480".to_string(),
                    focal_modifier: 1.0,
                    receiver: OpticalReceiver::Eyepiece {
                        eyepiece_id: "eyepiece-10mm".to_string(),
                    },
                    revision: 1,
                    updated_at_unix_ms: 0,
                },
            ],
        }
    }
}

impl Persistable for OpticsCatalog {
    const DOCUMENT_KEY: &'static str = "optics";
    const SCHEMA_VERSION: u32 = OPTICS_SCHEMA_VERSION;

    fn schema_version(&self) -> u32 {
        self.schema_version
    }

    fn normalize_after_load(&mut self) {
        self.schema_version = OPTICS_SCHEMA_VERSION;
        for m in &mut self.mounts {
            m.normalize();
        }
        for t in &mut self.telescopes {
            t.normalize();
        }
        for c in &mut self.cameras {
            c.normalize();
        }
        for e in &mut self.eyepieces {
            e.normalize();
        }
        for tr in &mut self.trains {
            tr.normalize();
        }
    }
}

fn unique_slug_id(name: &str, fallback_stem: &str, existing: impl Fn(&str) -> bool) -> String {
    let mut slug = String::new();
    let mut prev_dash = false;
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !slug.is_empty() {
            slug.push('-');
            prev_dash = true;
        }
    }
    let base = slug.trim_matches('-');
    let stem = if base.is_empty() { fallback_stem } else { base };

    if !existing(stem) {
        return stem.to_string();
    }
    let mut suffix: u32 = 2;
    loop {
        let candidate = format!("{stem}-{suffix}");
        if !existing(&candidate) {
            return candidate;
        }
        suffix = suffix.saturating_add(1);
    }
}

impl OpticsCatalog {
    pub fn mount(&self, id: &str) -> Option<&MountGear> {
        self.mounts.iter().find(|m| m.id == id)
    }

    pub fn telescope(&self, id: &str) -> Option<&TelescopeGear> {
        self.telescopes.iter().find(|t| t.id == id)
    }

    pub fn camera(&self, id: &str) -> Option<&CameraGear> {
        self.cameras.iter().find(|c| c.id == id)
    }

    pub fn eyepiece(&self, id: &str) -> Option<&EyepieceGear> {
        self.eyepieces.iter().find(|e| e.id == id)
    }

    pub fn train(&self, id: &str) -> Option<&OpticalTrain> {
        self.trains.iter().find(|t| t.id == id)
    }

    pub fn unique_mount_id(&self, name: &str) -> String {
        unique_slug_id(name, "mount", |id| self.mount(id).is_some())
    }

    pub fn unique_telescope_id(&self, name: &str) -> String {
        unique_slug_id(name, "telescope", |id| self.telescope(id).is_some())
    }

    pub fn unique_camera_id(&self, name: &str) -> String {
        unique_slug_id(name, "camera", |id| self.camera(id).is_some())
    }

    pub fn unique_eyepiece_id(&self, name: &str) -> String {
        unique_slug_id(name, "eyepiece", |id| self.eyepiece(id).is_some())
    }

    pub fn unique_train_id(&self, name: &str) -> String {
        unique_slug_id(name, "optical-train", |id| self.train(id).is_some())
    }

    /// Resolves an [`OpticalTrain`] into concrete FOV, focal ratio, and scale/magnification.
    pub fn resolve_train(&self, id: &str) -> Option<ResolvedOpticalTrain> {
        let train = self.train(id)?;
        let scope = self.telescope(&train.telescope_id)?;
        let mount = train.mount_id.as_deref().and_then(|mid| self.mount(mid));
        let mount_type = mount.map_or(MountType::Equatorial, |m| m.mount_type);

        let f_mod = sanitize_f64(train.focal_modifier, 0.2, 5.0, 1.0);
        let f_eff = (scope.focal_length_mm * f_mod).max(1.0);
        let f_ratio = f_eff / scope.aperture_mm.max(1.0);

        let receiver = match &train.receiver {
            OpticalReceiver::Camera {
                camera_id,
                rotation_deg,
            } => {
                let cam = self.camera(camera_id)?;
                let fov_width_deg =
                    (2.0 * (cam.sensor_width_mm / (2.0 * f_eff)).atan()).to_degrees();
                let fov_height_deg =
                    (2.0 * (cam.sensor_height_mm / (2.0 * f_eff)).atan()).to_degrees();
                let pixel_scale_arcsec = 206.264_806_247 * cam.pixel_size_um / f_eff;
                ResolvedReceiver::Camera {
                    camera_name: cam.name.clone(),
                    fov_width_deg,
                    fov_height_deg,
                    pixel_scale_arcsec,
                    rotation_deg: normalize_rotation_deg(*rotation_deg),
                }
            }
            OpticalReceiver::Eyepiece { eyepiece_id } => {
                let ep = self.eyepiece(eyepiece_id)?;
                let magnification = f_eff / ep.focal_length_mm.max(0.1);
                let true_fov_deg = ep.apparent_fov_deg / magnification.max(1e-6);
                let exit_pupil_mm = scope.aperture_mm / magnification.max(1e-6);
                ResolvedReceiver::Eyepiece {
                    eyepiece_name: ep.name.clone(),
                    true_fov_deg,
                    apparent_fov_deg: ep.apparent_fov_deg,
                    magnification,
                    exit_pupil_mm,
                }
            }
        };

        Some(ResolvedOpticalTrain {
            train_id: train.id.clone(),
            train_name: train.name.clone(),
            mount_name: mount.map(|m| m.name.clone()),
            mount_type,
            telescope_name: scope.name.clone(),
            aperture_mm: scope.aperture_mm,
            effective_focal_length_mm: f_eff,
            effective_focal_ratio: f_ratio,
            focal_modifier: f_mod,
            receiver,
        })
    }

    pub fn trains_referencing_mount(&self, mount_id: &str) -> usize {
        self.trains
            .iter()
            .filter(|t| t.mount_id.as_deref() == Some(mount_id))
            .count()
    }

    pub fn trains_referencing_telescope(&self, telescope_id: &str) -> usize {
        self.trains
            .iter()
            .filter(|t| t.telescope_id == telescope_id)
            .count()
    }

    pub fn trains_referencing_camera(&self, camera_id: &str) -> usize {
        self.trains
            .iter()
            .filter(|t| matches!(&t.receiver, OpticalReceiver::Camera { camera_id: cid, .. } if cid == camera_id))
            .count()
    }

    pub fn trains_referencing_eyepiece(&self, eyepiece_id: &str) -> usize {
        self.trains
            .iter()
            .filter(|t| matches!(&t.receiver, OpticalReceiver::Eyepiece { eyepiece_id: eid } if eid == eyepiece_id))
            .count()
    }

    pub fn create_train(
        &mut self,
        name: &str,
        mount_id: Option<String>,
        telescope_id: String,
        focal_modifier: f64,
        receiver: OpticalReceiver,
    ) -> &OpticalTrain {
        let display_name = if name.trim().is_empty() {
            "New Optical Train"
        } else {
            name.trim()
        };
        let id = self.unique_train_id(display_name);
        let mut train = OpticalTrain {
            id,
            name: display_name.to_string(),
            mount_id,
            telescope_id,
            focal_modifier,
            receiver,
            revision: 1,
            updated_at_unix_ms: now_unix_ms(),
        };
        train.normalize();
        self.trains.push(train);
        self.trains.last().expect("trains non-empty after push")
    }

    pub fn update_train(
        &mut self,
        id: &str,
        name: &str,
        mount_id: Option<String>,
        telescope_id: String,
        focal_modifier: f64,
        receiver: OpticalReceiver,
    ) -> Result<&OpticalTrain, PersistenceError> {
        let Some(train) = self.trains.iter_mut().find(|t| t.id == id) else {
            return Err(PersistenceError::OpticsNotFound(id.to_string()));
        };
        if !name.trim().is_empty() {
            train.name = name.trim().to_string();
        }
        train.mount_id = mount_id;
        train.telescope_id = telescope_id;
        train.focal_modifier = focal_modifier;
        train.receiver = receiver;
        train.revision = train.revision.saturating_add(1);
        train.updated_at_unix_ms = now_unix_ms();
        train.normalize();
        Ok(train)
    }

    pub fn duplicate_train(&mut self, id: &str) -> Result<&OpticalTrain, PersistenceError> {
        let Some(src) = self.train(id).cloned() else {
            return Err(PersistenceError::OpticsNotFound(id.to_string()));
        };
        let copy_name = format!("{} Copy", src.name);
        Ok(self.create_train(
            &copy_name,
            src.mount_id,
            src.telescope_id,
            src.focal_modifier,
            src.receiver,
        ))
    }

    pub fn set_train_rotation_in_memory(
        &mut self,
        id: &str,
        rotation_deg: f64,
    ) -> Result<&OpticalTrain, PersistenceError> {
        let Some(train) = self.trains.iter_mut().find(|t| t.id == id) else {
            return Err(PersistenceError::OpticsNotFound(id.to_string()));
        };
        if let OpticalReceiver::Camera {
            rotation_deg: rot, ..
        } = &mut train.receiver
        {
            *rot = normalize_rotation_deg(rotation_deg);
        }
        Ok(train)
    }

    pub fn commit_train_rotation(
        &mut self,
        id: &str,
        rotation_deg: f64,
    ) -> Result<&OpticalTrain, PersistenceError> {
        let Some(train) = self.trains.iter_mut().find(|t| t.id == id) else {
            return Err(PersistenceError::OpticsNotFound(id.to_string()));
        };
        if let OpticalReceiver::Camera {
            rotation_deg: rot, ..
        } = &mut train.receiver
        {
            *rot = normalize_rotation_deg(rotation_deg);
        }
        train.revision = train.revision.saturating_add(1);
        train.updated_at_unix_ms = now_unix_ms();
        Ok(train)
    }

    pub fn delete_train(&mut self, id: &str) -> Result<(), PersistenceError> {
        let Some(idx) = self.trains.iter().position(|t| t.id == id) else {
            return Err(PersistenceError::OpticsNotFound(id.to_string()));
        };
        self.trains.remove(idx);
        Ok(())
    }

    pub fn upsert_mount(&mut self, mut mount: MountGear) -> &MountGear {
        mount.normalize();
        if let Some(pos) = self.mounts.iter().position(|m| m.id == mount.id) {
            self.mounts[pos] = mount;
            &self.mounts[pos]
        } else {
            if mount.id.trim().is_empty() {
                mount.id = self.unique_mount_id(&mount.name);
            }
            self.mounts.push(mount);
            self.mounts.last().expect("mounts non-empty after push")
        }
    }

    pub fn delete_mount(&mut self, id: &str) -> Result<(), PersistenceError> {
        let Some(idx) = self.mounts.iter().position(|m| m.id == id) else {
            return Err(PersistenceError::OpticsNotFound(id.to_string()));
        };
        self.mounts.remove(idx);
        for train in &mut self.trains {
            if train.mount_id.as_deref() == Some(id) {
                train.mount_id = None;
            }
        }
        Ok(())
    }

    pub fn upsert_telescope(&mut self, mut scope: TelescopeGear) -> &TelescopeGear {
        scope.normalize();
        if let Some(pos) = self.telescopes.iter().position(|t| t.id == scope.id) {
            self.telescopes[pos] = scope;
            &self.telescopes[pos]
        } else {
            if scope.id.trim().is_empty() {
                scope.id = self.unique_telescope_id(&scope.name);
            }
            self.telescopes.push(scope);
            self.telescopes
                .last()
                .expect("telescopes non-empty after push")
        }
    }

    pub fn delete_telescope(&mut self, id: &str) -> Result<bool, PersistenceError> {
        if self.trains_referencing_telescope(id) > 0 {
            return Ok(false);
        }
        let Some(idx) = self.telescopes.iter().position(|t| t.id == id) else {
            return Err(PersistenceError::OpticsNotFound(id.to_string()));
        };
        self.telescopes.remove(idx);
        Ok(true)
    }

    pub fn upsert_camera(&mut self, mut cam: CameraGear) -> &CameraGear {
        cam.normalize();
        if let Some(pos) = self.cameras.iter().position(|c| c.id == cam.id) {
            self.cameras[pos] = cam;
            &self.cameras[pos]
        } else {
            if cam.id.trim().is_empty() {
                cam.id = self.unique_camera_id(&cam.name);
            }
            self.cameras.push(cam);
            self.cameras.last().expect("cameras non-empty after push")
        }
    }

    pub fn delete_camera(&mut self, id: &str) -> Result<bool, PersistenceError> {
        if self.trains_referencing_camera(id) > 0 {
            return Ok(false);
        }
        let Some(idx) = self.cameras.iter().position(|c| c.id == id) else {
            return Err(PersistenceError::OpticsNotFound(id.to_string()));
        };
        self.cameras.remove(idx);
        Ok(true)
    }

    pub fn upsert_eyepiece(&mut self, mut ep: EyepieceGear) -> &EyepieceGear {
        ep.normalize();
        if let Some(pos) = self.eyepieces.iter().position(|e| e.id == ep.id) {
            self.eyepieces[pos] = ep;
            &self.eyepieces[pos]
        } else {
            if ep.id.trim().is_empty() {
                ep.id = self.unique_eyepiece_id(&ep.name);
            }
            self.eyepieces.push(ep);
            self.eyepieces
                .last()
                .expect("eyepieces non-empty after push")
        }
    }

    pub fn delete_eyepiece(&mut self, id: &str) -> Result<bool, PersistenceError> {
        if self.trains_referencing_eyepiece(id) > 0 {
            return Ok(false);
        }
        let Some(idx) = self.eyepieces.iter().position(|e| e.id == id) else {
            return Err(PersistenceError::OpticsNotFound(id.to_string()));
        };
        self.eyepieces.remove(idx);
        Ok(true)
    }
}
