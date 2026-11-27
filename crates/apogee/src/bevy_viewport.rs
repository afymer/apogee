use std::{
    sync::{Arc, Mutex},
    thread::JoinHandle,
    time::Duration,
};

use celestial::{
    DailyTrajectory, HorizonProfile, TrajectoryPointKind, TrajectorySample,
    compute_equatorial_daily_trajectory, compute_solar_system_window_trajectory,
    coords::{
        Angle, canonical_spherical_to_cartesian, geodetic::GeodeticPosition,
        topocentric_enu_to_spherical,
    },
};
use client::GlobalDaemonState;
use components::{Slider, SliderEvent};
use futures::StreamExt;
use glam::DVec3;
use gpui::{
    AnyElement, App, Bounds, Context, Corners, CursorStyle, Entity, EventEmitter, FocusHandle,
    Focusable, FontWeight, Hsla, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, Pixels, Point, RenderImage, Rgba, ScrollDelta, ScrollWheelEvent,
    Task, WeakEntity, Window, div, point, prelude::*, px, rgb, svg,
};
use horizon::GlobalHorizons;
use observer::{GlobalObserver, ObserverClock, ObserverModel};
use optics::{GlobalOptics, MountType, ResolvedOpticalTrain, ResolvedReceiver};
use planetarium::{
    BevyBridge, DsoRenderParams, DsoSpatialIndex, HorizonImageData, HorizonLayerData,
    ObserverClockSpec, PickedDso, PickedSolarSystemBody, PickedStar, PlanetariumCamera,
    PlanetariumRenderer, PlanetariumViewInfo, StarRenderParams, StarSpatialIndex, TrackingTarget,
    TrajectoryRenderData, ViewMode, pick_solar_system_body, rendered_solar_system_disc_radius_px,
};
use planner::GlobalNightPlan;
use settings::{
    GlobalSettings, LayerPillStyle, OverlayColors, QuickLayer, SnapToDawn, SnapToDusk,
    TimeStepBackward, TimeStepBackwardCoarse, TimeStepBackwardFine, TimeStepForward,
    TimeStepForwardCoarse, TimeStepForwardFine, ToggleViewMode,
};
use status_bar::{
    CursorSkyCoords, GlobalPlanetariumStatus, PlanetariumTelemetry, TelemetryCoordMode,
};
use theme::ActiveTheme;
use ui::{StyledTypography, Tooltip, h_flex, v_flex};
use workspace::{
    WorkspaceKind,
    dock::DockPosition,
    panel::{Panel, PanelEvent},
    workbench::Workbench,
};

use crate::sky_search;
use crate::star_details::{
    GlobalStarSelection, SelectedObject, SelectedObjectId, TargetDayCacheKey, format_local_hour_hm,
    lerp_rgba, paint_disc,
};

const HOVER_PREVIEW_DELAY: Duration = Duration::from_millis(280);
const CLICK_DRAG_THRESHOLD_PX: f32 = 4.0;
const SOLAR_SYSTEM_TRAJ_HALF_WINDOW_HOURS: f64 = 6.0;
const SOLAR_SYSTEM_TRAJ_DURATION_HOURS: f64 = SOLAR_SYSTEM_TRAJ_HALF_WINDOW_HOURS * 2.0;
const TRAJ_EDGE_FADE_FRAC: f32 = 0.22;
const SELECTION_RING_MIN_DIAMETER_PX: f64 = 16.0;
const SELECTION_RING_MAX_DIAMETER_PX: f64 = 96.0;
const SELECTION_RING_MARGIN_PX: f64 = 5.0;
const STARTUP_REVEAL_DURATION: Duration = Duration::from_millis(260);
const STARTUP_ANIM_TICK: Duration = Duration::from_millis(16);

#[inline]
fn ease_out_cubic(t: f32) -> f32 {
    let u = 1.0 - t.clamp(0.0, 1.0);
    1.0 - u * u * u
}

#[inline]
fn linear_to_srgb(c: f32) -> f32 {
    let c = c.clamp(0.0, 1.0);
    if c <= 0.003_130_8 {
        12.92 * c
    } else {
        1.055 * c.powf(1.0 / 2.4) - 0.055
    }
}

#[derive(Clone, Debug, PartialEq)]
struct StartupBackdropKey {
    width: u32,
    height: u32,
    sun_alt_tenths: i32,
    sun_az_tenths: i32,
    atmo_pct: u16,
    ground_pct: u16,
}

struct StartupBackdropCache {
    key: StartupBackdropKey,
    image: Arc<RenderImage>,
}

#[inline]
fn lerp_rgb(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    [
        a[0] + (b[0] - a[0]) * t,
        a[1] + (b[1] - a[1]) * t,
        a[2] + (b[2] - a[2]) * t,
    ]
}

/// CPU mirror of `celestial_sky.wgsl` at initial zenith camera pose, producing an sRGB BGRA
/// `RenderImage` so Frame 0 displays the live day/twilight/night sky and ground before Bevy swaps in.
fn rasterize_startup_sky_backdrop(
    width: u32,
    height: u32,
    sun_enu: DVec3,
    atmo_strength: f32,
    ground_opacity: f32,
) -> Arc<RenderImage> {
    let w = width.max(2);
    let h = height.max(2);
    let aspect = w as f32 / h as f32;

    let initial_camera = PlanetariumCamera::default();
    let cam_to_topo = initial_camera.topocentric_to_camera_matrix().transpose();
    let proj = celestial::projection::CameraProjection::for_fov(initial_camera.fov_y, aspect);

    let sun_dir = sun_enu.normalize_or_zero();
    let sun_alt_deg = sun_dir.z.clamp(-1.0, 1.0).asin().to_degrees() as f32;
    let palette = planetarium::atmosphere::compute_sky_palette(sun_alt_deg);
    let (ground_horizon, ground_nadir) = planetarium::ground::compute_ground_palette(sun_alt_deg);

    let safe_atmo = if atmo_strength.is_finite() {
        atmo_strength.clamp(0.0, 1.0)
    } else {
        1.0
    };
    let effective_atmo = if palette.max_intensity() > 1e-4 {
        safe_atmo
    } else {
        0.0
    };
    let safe_ground = if ground_opacity.is_finite() {
        ground_opacity.clamp(0.0, 1.0)
    } else {
        1.0
    };

    let zenith = [
        palette.zenith_color.x,
        palette.zenith_color.y,
        palette.zenith_color.z,
    ];
    let horizon = [
        palette.horizon_color.x,
        palette.horizon_color.y,
        palette.horizon_color.z,
    ];
    let dusk = [
        palette.dusk_color.x,
        palette.dusk_color.y,
        palette.dusk_color.z,
    ];
    let sun_glow = [
        palette.sun_glow_color.x * palette.sun_glow_weight,
        palette.sun_glow_color.y * palette.sun_glow_weight,
        palette.sun_glow_color.z * palette.sun_glow_weight,
    ];
    let g_horizon = [ground_horizon.x, ground_horizon.y, ground_horizon.z];
    let g_nadir = [ground_nadir.x, ground_nadir.y, ground_nadir.z];
    let ground_aa = (3.0 / h as f32).max(0.002);

    let mut buf = vec![0_u8; (w * h * 4) as usize];
    for py in 0..h {
        let ndc_y = 1.0 - 2.0 * ((f64::from(py) + 0.5) / f64::from(h));
        for px in 0..w {
            let ndc_x = 2.0 * ((f64::from(px) + 0.5) / f64::from(w)) - 1.0;
            let v_cam = proj.unproject_ndc(ndc_x, ndc_y);
            let dir_enu = (cam_to_topo * v_cam).normalize_or_zero();
            let dir_z = dir_enu.z as f32;

            let mut atmo_rgb = [0.0_f32; 3];
            if effective_atmo > 1e-4 {
                let horizon_mask = smoothstep(-0.05, 0.005, dir_z);
                if horizon_mask > 1e-4 {
                    let up = dir_z.clamp(0.0, 1.0);
                    let h_val = 1.0 - up;
                    let h2 = h_val * h_val;
                    let h4 = h2 * h2;
                    let h8 = h4 * h4;
                    let h_mid = h_val.max(1e-5).powf(1.55);
                    let horizon_blend = (0.34 * h_mid + 0.66 * h4).clamp(0.0, 1.0);

                    let cos_theta = dir_enu.dot(sun_dir).clamp(-1.0, 1.0) as f32;
                    let rayleigh_phase = 0.86 + 0.18 * cos_theta * cos_theta;
                    let base = lerp_rgb(zenith, horizon, horizon_blend);

                    let sun_half = f32::midpoint(cos_theta, 1.0);
                    let sun_wide = sun_half * sun_half;
                    let sun_pos = cos_theta.max(0.0);
                    let sun_pos2 = sun_pos * sun_pos;
                    let sun_core = sun_pos2 * sun_pos2;
                    let dusk_term = h8 * (0.35 * sun_wide + 0.85 * sun_core) + h4 * 0.20 * sun_wide;

                    let inv_mie = 1.0 / (1.0 - 0.78 * cos_theta).max(0.04);
                    let mie = (inv_mie * inv_mie) * (0.045 + 0.055 * h4);
                    let aureole = sun_pos.max(1e-5).powf(12.0) * 0.65;
                    let glow_term = mie + aureole;

                    let scale = effective_atmo * horizon_mask;
                    for c in 0..3 {
                        let s = base[c] * rayleigh_phase
                            + dusk[c] * dusk_term
                            + sun_glow[c] * glow_term;
                        let mapped = ((s * (1.0 + s / 5.5225)) / (1.0 + s)).clamp(0.0, 1.0);
                        atmo_rgb[c] = mapped * scale;
                    }
                }
            }

            let mut ground_rgb = [0.0_f32; 3];
            let mut ground_a = 0.0_f32;
            if safe_ground > 1e-4 {
                let mask = 1.0 - smoothstep(-ground_aa, ground_aa, dir_z);
                if mask > 1e-4 {
                    let depth = (-dir_z).clamp(0.0, 1.0);
                    ground_rgb = lerp_rgb(g_horizon, g_nadir, depth);
                    ground_a = mask * safe_ground;
                }
            }

            let r_lin = ground_rgb[0] * ground_a + atmo_rgb[0] * (1.0 - ground_a);
            let g_lin = ground_rgb[1] * ground_a + atmo_rgb[1] * (1.0 - ground_a);
            let b_lin = ground_rgb[2] * ground_a + atmo_rgb[2] * (1.0 - ground_a);

            let idx = ((py * w + px) * 4) as usize;
            buf[idx] = (linear_to_srgb(b_lin) * 255.0).round() as u8;
            buf[idx + 1] = (linear_to_srgb(g_lin) * 255.0).round() as u8;
            buf[idx + 2] = (linear_to_srgb(r_lin) * 255.0).round() as u8;
            buf[idx + 3] = 255;
        }
    }

    let img = image::RgbaImage::from_raw(w, h, buf).expect("buffer dimensions match w * h * 4");
    Arc::new(RenderImage::new(vec![image::Frame::new(img)]))
}

fn startup_loading_badge() -> AnyElement {
    div()
        .bg(rgb(0x000000))
        .text_size(px(11.5))
        .font_weight(FontWeight::MEDIUM)
        .text_color(rgb(0xe2e8f0))
        .child("Preparing sky...")
        .into_any_element()
}

/// Opacity multiplier `[0.0..=1.0]` for the selection reticle ring.
/// Stays `1.0` while the ring fits around the object and smoothly fades out once the
/// object's rendered radius exceeds the ring's maximum radius.
fn selection_ring_fade(object_radius_logical: f64) -> f32 {
    let max_inner_radius = SELECTION_RING_MAX_DIAMETER_PX * 0.5;
    let fade_start = (max_inner_radius - SELECTION_RING_MARGIN_PX) as f32;
    let fade_end = (max_inner_radius + 12.0) as f32;
    1.0 - smoothstep(fade_start, fade_end, object_radius_logical as f32)
}

#[inline]
fn step_observer_time<T: 'static>(delta_minutes: i64, cx: &mut Context<T>) {
    if let Some(observer) = cx.try_global::<GlobalObserver>().map(|g| g.0.clone()) {
        observer.update(cx, |model, cx| model.step_minutes(delta_minutes, cx));
    }
}

fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    let t = ((x - edge0) / (edge1 - edge0).max(1e-6)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

#[inline]
fn trajectory_edge_fade(offset_hour: f64, duration_hours: f64, faded: bool) -> f32 {
    if !faded || duration_hours <= 0.0 {
        return 1.0;
    }
    let u = (offset_hour / duration_hours).clamp(0.0, 1.0) as f32;
    smoothstep(0.0, TRAJ_EDGE_FADE_FRAC, u) * smoothstep(0.0, TRAJ_EDGE_FADE_FRAC, 1.0 - u)
}

const ICON_COORDS_HORIZONTAL: &[u8] = br##"<svg width="24" height="24" viewBox="0 0 24 24" fill="none" xmlns="http://www.w3.org/2000/svg">
  <path d="M2.5 18H21.5" stroke="black" stroke-width="1.6" stroke-linecap="round"/>
  <path d="M4 18A8 8 0 0 1 20 18" stroke="black" stroke-width="1.5" stroke-linecap="round"/>
  <path d="M5.2 13.8H18.8" stroke="black" stroke-width="1.35" stroke-linecap="round"/>
  <path d="M12 10V18" stroke="black" stroke-width="1.35" stroke-linecap="round"/>
  <circle cx="12" cy="6.2" r="1.2" fill="black"/>
</svg>"##;

const ICON_COORDS_EQUATORIAL: &[u8] = br##"<svg width="24" height="24" viewBox="0 0 24 24" fill="none" xmlns="http://www.w3.org/2000/svg">
  <circle cx="12" cy="12" r="7.5" stroke="black" stroke-width="1.5"/>
  <path d="M16.75 3.8L7.25 20.2" stroke="black" stroke-width="1.5" stroke-linecap="round"/>
  <path d="M5.5 8.25Q9.6 16.15 18.5 15.75" stroke="black" stroke-width="1.35" stroke-linecap="round"/>
  <path d="M15.75 5.5Q17.55 15.2 8.25 18.5" stroke="black" stroke-width="1.35" stroke-linecap="round"/>
</svg>"##;

#[derive(Clone, Debug, PartialEq)]
enum HoveredObject {
    Star(PickedStar),
    Dso(PickedDso),
    SolarSystem(PickedSolarSystemBody),
}

impl HoveredObject {
    fn id(&self) -> SelectedObjectId {
        match self {
            Self::Star(s) => SelectedObjectId::Star(s.catalog_index),
            Self::Dso(d) => SelectedObjectId::Dso(d.catalog_index),
            Self::SolarSystem(b) => SelectedObjectId::SolarSystem(b.body),
        }
    }

    fn screen_ndc(&self) -> [f64; 2] {
        match self {
            Self::Star(s) => s.screen_ndc,
            Self::Dso(d) => d.screen_ndc,
            Self::SolarSystem(b) => b.screen_ndc,
        }
    }

    fn rendered_radius_px(&self) -> f32 {
        match self {
            Self::Star(s) => s.rendered_radius_px,
            Self::Dso(d) => d.rendered_radius_px,
            Self::SolarSystem(b) => b.rendered_radius_px,
        }
    }

    fn srgb(&self) -> [f32; 3] {
        match self {
            Self::Star(s) => s.srgb,
            Self::Dso(d) => d.record.kind.srgb(),
            Self::SolarSystem(b) => b.body.srgb(),
        }
    }

    fn title_and_badge(&self) -> (String, String) {
        match self {
            Self::Star(s) => (s.display_title_and_subtitle().0, format!("G {:.2}", s.mag)),
            Self::Dso(d) => (d.record.hover_title(), d.record.mag_label()),
            Self::SolarSystem(b) => match b.ephemeris.lunar_phase {
                Some(phase) => (
                    b.body.name().to_string(),
                    format!(
                        "{} ({:.0}%)",
                        phase.phase_name(),
                        phase.illuminated_fraction * 100.0
                    ),
                ),
                None => (
                    b.body.name().to_string(),
                    b.body.category_label().to_string(),
                ),
            },
        }
    }

    fn to_selected(&self) -> SelectedObject {
        match self {
            Self::Star(s) => SelectedObject::from_picked_star(s),
            Self::Dso(d) => SelectedObject::from_picked_dso(d),
            Self::SolarSystem(b) => SelectedObject::from_picked_solar_system(b),
        }
    }
}

pub fn init(cx: &mut App) {
    cx.observe_new(|workbench: &mut Workbench, window, cx| {
        if let Some(window) = window {
            let scale = window.scale_factor().max(0.25);
            let vp_size = window.viewport_size();
            let vp_w = f32::from(vp_size.width);
            let vp_h = f32::from(vp_size.height);
            let initial_width = if vp_w > 1.0 {
                (vp_w * scale).round().max(1.0) as u32
            } else {
                1024
            };
            let initial_height = if vp_h > 1.0 {
                (vp_h * scale).round().max(1.0) as u32
            } else {
                1024
            };
            let workbench_handle = cx.entity().downgrade();
            let viewport = PlanetariumPanel::build(
                workbench_handle,
                window,
                cx,
                initial_width,
                initial_height,
            );
            cx.observe(&viewport, |_this, _viewport, cx| {
                cx.notify();
            })
            .detach();
            workbench.add_panel(viewport, window, cx);
        }
    })
    .detach();
}

pub struct PlanetariumPanel {
    bridge: BevyBridge,
    cached_texture: Option<Arc<wgpu::TextureView>>,
    renderer_handle: Option<JoinHandle<()>>,
    focus_handle: FocusHandle,
    is_dragging: bool,
    did_drag: bool,
    drag_origin: Option<Point<Pixels>>,
    last_mouse_pos: Option<Point<Pixels>>,
    viewport_bounds: Arc<Mutex<Option<Bounds<Pixels>>>>,
    cursor_position: Option<Point<Pixels>>,
    latest_view_info: PlanetariumViewInfo,
    star_index: Option<Arc<StarSpatialIndex>>,
    dso_index: Option<Arc<DsoSpatialIndex>>,
    hovered_object: Option<HoveredObject>,
    hover_preview_visible: bool,
    hover_preview_target_id: Option<SelectedObjectId>,
    hover_preview_task: Option<Task<()>>,
    last_synced_selection_nonce: Option<u64>,
    trajectory_cache_key: Option<TargetDayCacheKey>,
    cached_trajectory: Option<Arc<DailyTrajectory>>,
    trajectory_window_start_secs: f64,
    trajectory_start_local_hour: f64,
    trajectory_duration_hours: f64,
    trajectory_is_faded: bool,
    last_synced_trajectory: Option<(TargetDayCacheKey, bool)>,
    last_scale_factor: f64,
    active_opacity_layer: Option<QuickLayer>,
    opacity_slider: Entity<Slider>,
    last_synced_observer: Option<(GeodeticPosition, ObserverClockSpec)>,
    last_synced_hips_grid: Option<bool>,
    last_synced_atmosphere_strength: Option<f32>,
    last_synced_clouds_opacity: Option<f32>,
    last_synced_ground_opacity: Option<f32>,
    last_synced_hips_survey_enabled: Option<bool>,
    last_synced_hips_survey_opacity: Option<f32>,
    last_synced_stars_opacity: Option<f32>,
    last_synced_dso_opacity: Option<f32>,
    last_synced_dso_filter: Option<(bool, bool)>,
    last_synced_solar_system_opacity: Option<f32>,
    last_synced_altaz_grid_opacity: Option<f32>,
    last_synced_equatorial_grid_opacity: Option<f32>,
    last_synced_trajectories_opacity: Option<f32>,
    last_synced_horizon_opacity: Option<f32>,
    last_synced_horizon_show_line: Option<bool>,
    last_synced_horizon_key: Option<(String, u64)>,
    last_requested_image_tag: Option<(String, u64)>,
    active_horizon_profile: Option<HorizonProfile>,
    horizon_image_load_gen: u64,
    mount_filtered_radec: Option<(f64, f64)>,
    mount_target_radec: Option<(f64, f64)>,
    mount_filter_task: Option<Task<()>>,
    is_following_mount: bool,
    workbench: WeakEntity<Workbench>,
    last_synced_explore_nonce: Option<u64>,
    first_bevy_frame_at: Option<std::time::Instant>,
    startup_backdrop: Option<StartupBackdropCache>,
    startup_anim_task: Option<Task<()>>,
}

fn tracking_target_for_selected(selected: &SelectedObject) -> TrackingTarget {
    match selected {
        SelectedObject::Star(star) => TrackingTarget::equatorial_deg(star.ra_deg, star.dec_deg),
        SelectedObject::Dso(dso) => {
            TrackingTarget::equatorial_deg(dso.record.ra_deg, dso.record.dec_deg)
        }
        SelectedObject::SolarSystem(body) => TrackingTarget::SolarSystem(*body),
    }
}

fn observer_spec(model: &ObserverModel) -> (GeodeticPosition, ObserverClockSpec) {
    let clock = match model.clock() {
        ObserverClock::Live => ObserverClockSpec::Live,
        ObserverClock::Manual { unix_seconds } => ObserverClockSpec::FixedUnixSeconds(unix_seconds),
    };
    (model.geodetic_position(), clock)
}

impl EventEmitter<PanelEvent> for PlanetariumPanel {}

impl PlanetariumPanel {
    pub fn build(
        workbench: WeakEntity<Workbench>,
        window: &mut Window,
        cx: &mut App,
        initial_width: u32,
        initial_height: u32,
    ) -> Entity<Self> {
        cx.new(|cx| {
            let _build_span = tracing::info_span!("planetarium_panel_build").entered();
            let (tx, mut rx) = futures::channel::mpsc::channel::<()>(1);
            let tx = std::sync::Mutex::new(tx);

            let notify_ui = {
                move || {
                    if let Ok(mut tx) = tx.lock() {
                        let _ = tx.try_send(());
                    }
                }
            };

            let bridge = BevyBridge::new(notify_ui);
            cx.set_global(mount_viewer::SharedPlanetariumBridge(bridge.clone()));
            let observer_entity = cx.try_global::<GlobalObserver>().map(|g| g.0.clone());
            let initial_observer = observer_entity.as_ref().map(|entity| {
                let spec = observer_spec(entity.read(cx));
                bridge.set_observer(spec.0, spec.1);
                spec
            });

            if let Some(entity) = observer_entity {
                cx.observe(&entity, |this: &mut Self, model, cx| {
                    let next = observer_spec(model.read(cx));
                    if this.last_synced_observer != Some(next) {
                        this.last_synced_observer = Some(next);
                        this.bridge.set_observer(next.0, next.1);
                    }
                    this.sync_horizon_to_bridge(cx);
                })
                .detach();
            }

            let horizons_entity = cx.try_global::<GlobalHorizons>().map(|g| g.0.clone());
            if let Some(entity) = horizons_entity {
                cx.observe(&entity, |this: &mut Self, _model, cx| {
                    this.sync_horizon_to_bridge(cx);
                    cx.notify();
                })
                .detach();
            }

            if let Some(optics_entity) = cx.try_global::<GlobalOptics>().map(|g| g.0.clone()) {
                cx.observe(&optics_entity, |_this: &mut Self, _model, cx| {
                    cx.notify();
                })
                .detach();
            }

            if let Some(daemon) = cx.try_global::<GlobalDaemonState>().map(|g| g.0.clone()) {
                cx.observe(&daemon, |this: &mut Self, model, cx| {
                    let next = model
                        .read(cx)
                        .effective_mount_pointing()
                        .map(|(p, _)| (p.ra_deg, p.dec_deg));
                    this.update_mount_target_radec(next, cx);
                    cx.notify();
                })
                .detach();
            }

            if let Some(plan_entity) = cx.try_global::<GlobalNightPlan>().map(|g| g.0.clone()) {
                cx.observe(&plan_entity, |this: &mut Self, model, cx| {
                    if let Some(req) = model.read(cx).explore_request().cloned()
                        && this.last_synced_explore_nonce != Some(req.nonce)
                    {
                        this.last_synced_explore_nonce = Some(req.nonce);
                        if let Some(workbench) = this.workbench.upgrade() {
                            workbench.update(cx, |wb, cx| {
                                if wb.active_workspace_kind() != WorkspaceKind::Explore {
                                    wb.switch_workspace(WorkspaceKind::Explore, cx);
                                }
                            });
                        }
                        this.is_following_mount = false;
                        this.bridge
                            .track_target(Some(TrackingTarget::equatorial_deg(
                                req.ra_deg,
                                req.dec_deg,
                            )));
                        cx.notify();
                    }
                })
                .detach();
            }

            let settings_entity = cx.try_global::<GlobalSettings>().map(|g| g.0.clone());
            let (
                initial_hips_grid,
                initial_atmosphere_strength,
                initial_ground_opacity,
                initial_horizon_opacity,
                initial_horizon_show_line,
                initial_hips_survey_enabled,
                initial_hips_survey_opacity,
                initial_stars_opacity,
                initial_dso_opacity,
                initial_dso_filter,
                initial_solar_system_opacity,
                initial_altaz_grid_opacity,
                initial_equatorial_grid_opacity,
                initial_trajectories_opacity,
            ) = if let Some(entity) = settings_entity.as_ref() {
                let model = entity.read(cx);
                let show_grid = model.show_hips_grid();
                let atmo = model.effective_atmosphere_strength();
                let clouds = model.effective_clouds_opacity();
                let ground = model.effective_ground_opacity();
                let horizon_opacity = model.effective_horizon_opacity();
                let horizon_show_line = model.horizon_show_line();
                let hips_enabled = model.hips_survey_enabled();
                let hips_opacity = model.hips_survey_opacity();
                let stars = model.effective_stars_opacity();
                let dso_opacity = model.effective_dso_opacity();
                let dso_filter = (model.dso_show_messier(), model.dso_show_ngc());
                let solar_system = model.effective_solar_system_opacity();
                let altaz_grid = model.effective_altaz_grid_opacity();
                let eq_grid = model.effective_equatorial_grid_opacity();
                let trajectories = model.effective_trajectories_opacity();
                bridge.set_hips_grid_visible(show_grid);
                bridge.set_atmosphere_strength(atmo);
                bridge.set_clouds_opacity(clouds);
                bridge.set_ground_opacity(ground);
                bridge.set_horizon_opacity(horizon_opacity);
                bridge.set_horizon_line_visible(horizon_show_line);
                bridge.set_hips_survey_visible(hips_enabled);
                bridge.set_hips_survey_opacity(hips_opacity);
                bridge.set_star_opacity(stars);
                bridge.set_dso_opacity(dso_opacity);
                bridge.set_dso_catalog_filter(dso_filter.0, dso_filter.1);
                bridge.set_solar_system_opacity(solar_system);
                bridge.set_altaz_grid_opacity(altaz_grid);
                bridge.set_equatorial_grid_opacity(eq_grid);
                bridge.set_trajectory_opacity(trajectories);
                (
                    Some(show_grid),
                    Some(atmo),
                    Some(ground),
                    Some(horizon_opacity),
                    Some(horizon_show_line),
                    Some(hips_enabled),
                    Some(hips_opacity),
                    Some(stars),
                    Some(dso_opacity),
                    Some(dso_filter),
                    Some(solar_system),
                    Some(altaz_grid),
                    Some(eq_grid),
                    Some(trajectories),
                )
            } else {
                (
                    None, None, None, None, None, None, None, None, None, None, None, None, None,
                    None,
                )
            };

            let opacity_slider = cx.new(|_cx| Slider::new(1.0).default_value(1.0));
            cx.subscribe(
                &opacity_slider,
                |this: &mut Self, _slider, event: &SliderEvent, cx| {
                    let Some(layer) = this.active_opacity_layer else {
                        return;
                    };
                    let Some(settings_entity) =
                        cx.try_global::<GlobalSettings>().map(|g| g.0.clone())
                    else {
                        return;
                    };
                    match *event {
                        SliderEvent::Change(val) => {
                            settings_entity.update(cx, |model, cx| {
                                layer.preview_opacity(model, val, cx);
                            });
                        }
                        SliderEvent::Commit(val) => {
                            settings_entity.update(cx, |model, cx| {
                                layer.commit_opacity(model, val, cx);
                            });
                        }
                    }
                },
            )
            .detach();

            if let Some(meteo) = cx
                .try_global::<crate::meteo_panel::GlobalMeteo>()
                .map(|g| g.0.clone())
            {
                let bridge_for_meteo = bridge.clone();
                let sync_clouds = move |cx: &App| {
                    let unix = cx
                        .try_global::<GlobalObserver>()
                        .map(|g| g.0.read(cx).clock().unix_seconds_or_now())
                        .unwrap_or(0.0);
                    let field = meteo.read(cx).cloud_field_for_unix(unix);
                    bridge_for_meteo.set_cloud_field(field);
                };
                sync_clouds(cx);
                let meteo_for_obs = cx
                    .try_global::<crate::meteo_panel::GlobalMeteo>()
                    .map(|g| g.0.clone());
                if let Some(m) = meteo_for_obs {
                    let bridge_m = bridge.clone();
                    cx.observe(&m, move |_this, model, cx| {
                        let unix = cx
                            .try_global::<GlobalObserver>()
                            .map(|g| g.0.read(cx).clock().unix_seconds_or_now())
                            .unwrap_or(0.0);
                        bridge_m.set_cloud_field(model.read(cx).cloud_field_for_unix(unix));
                    })
                    .detach();
                }
                if let Some(obs) = cx.try_global::<GlobalObserver>().map(|g| g.0.clone()) {
                    let bridge_o = bridge.clone();
                    cx.observe(&obs, move |_this, obs_model, cx| {
                        let unix = obs_model.read(cx).clock().unix_seconds_or_now();
                        let field = cx
                            .try_global::<crate::meteo_panel::GlobalMeteo>()
                            .and_then(|g| g.0.read(cx).cloud_field_for_unix(unix));
                        bridge_o.set_cloud_field(field);
                    })
                    .detach();
                }
            }

            if let Some(entity) = settings_entity {
                cx.observe(&entity, |this: &mut Self, model, cx| {
                    let model_ref = model.read(cx);
                    let next_grid = model_ref.show_hips_grid();
                    if this.last_synced_hips_grid != Some(next_grid) {
                        this.last_synced_hips_grid = Some(next_grid);
                        this.bridge.set_hips_grid_visible(next_grid);
                    }
                    let next_atmo = model_ref.effective_atmosphere_strength();
                    if this
                        .last_synced_atmosphere_strength
                        .map_or(true, |prev| (prev - next_atmo).abs() > 1e-5)
                    {
                        this.last_synced_atmosphere_strength = Some(next_atmo);
                        this.bridge.set_atmosphere_strength(next_atmo);
                    }
                    let next_clouds = model_ref.effective_clouds_opacity();
                    if this
                        .last_synced_clouds_opacity
                        .map_or(true, |prev| (prev - next_clouds).abs() > 1e-5)
                    {
                        this.last_synced_clouds_opacity = Some(next_clouds);
                        this.bridge.set_clouds_opacity(next_clouds);
                    }
                    let next_ground = model_ref.effective_ground_opacity();
                    if this
                        .last_synced_ground_opacity
                        .map_or(true, |prev| (prev - next_ground).abs() > 1e-5)
                    {
                        this.last_synced_ground_opacity = Some(next_ground);
                        this.bridge.set_ground_opacity(next_ground);
                    }
                    let next_horizon_opacity = model_ref.effective_horizon_opacity();
                    if this
                        .last_synced_horizon_opacity
                        .map_or(true, |prev| (prev - next_horizon_opacity).abs() > 1e-5)
                    {
                        this.last_synced_horizon_opacity = Some(next_horizon_opacity);
                        this.bridge.set_horizon_opacity(next_horizon_opacity);
                    }
                    let next_horizon_show_line = model_ref.horizon_show_line();
                    if this.last_synced_horizon_show_line != Some(next_horizon_show_line) {
                        this.last_synced_horizon_show_line = Some(next_horizon_show_line);
                        this.bridge.set_horizon_line_visible(next_horizon_show_line);
                    }
                    let next_hips_enabled = model_ref.hips_survey_enabled();
                    if this.last_synced_hips_survey_enabled != Some(next_hips_enabled) {
                        this.last_synced_hips_survey_enabled = Some(next_hips_enabled);
                        this.bridge.set_hips_survey_visible(next_hips_enabled);
                    }
                    let next_hips_opacity = model_ref.hips_survey_opacity();
                    if this
                        .last_synced_hips_survey_opacity
                        .map_or(true, |prev| (prev - next_hips_opacity).abs() > 1e-5)
                    {
                        this.last_synced_hips_survey_opacity = Some(next_hips_opacity);
                        this.bridge.set_hips_survey_opacity(next_hips_opacity);
                    }
                    let next_stars = model_ref.effective_stars_opacity();
                    if this
                        .last_synced_stars_opacity
                        .map_or(true, |prev| (prev - next_stars).abs() > 1e-5)
                    {
                        this.last_synced_stars_opacity = Some(next_stars);
                        this.bridge.set_star_opacity(next_stars);
                    }
                    let next_dso_opacity = model_ref.effective_dso_opacity();
                    if this
                        .last_synced_dso_opacity
                        .map_or(true, |prev| (prev - next_dso_opacity).abs() > 1e-5)
                    {
                        this.last_synced_dso_opacity = Some(next_dso_opacity);
                        this.bridge.set_dso_opacity(next_dso_opacity);
                    }
                    let next_dso_filter = (model_ref.dso_show_messier(), model_ref.dso_show_ngc());
                    if this.last_synced_dso_filter != Some(next_dso_filter) {
                        this.last_synced_dso_filter = Some(next_dso_filter);
                        this.bridge
                            .set_dso_catalog_filter(next_dso_filter.0, next_dso_filter.1);
                    }
                    let next_solar_system = model_ref.effective_solar_system_opacity();
                    if this
                        .last_synced_solar_system_opacity
                        .map_or(true, |prev| (prev - next_solar_system).abs() > 1e-5)
                    {
                        this.last_synced_solar_system_opacity = Some(next_solar_system);
                        this.bridge.set_solar_system_opacity(next_solar_system);
                    }
                    let next_altaz_grid = model_ref.effective_altaz_grid_opacity();
                    if this
                        .last_synced_altaz_grid_opacity
                        .map_or(true, |prev| (prev - next_altaz_grid).abs() > 1e-5)
                    {
                        this.last_synced_altaz_grid_opacity = Some(next_altaz_grid);
                        this.bridge.set_altaz_grid_opacity(next_altaz_grid);
                    }
                    let next_eq_grid = model_ref.effective_equatorial_grid_opacity();
                    if this
                        .last_synced_equatorial_grid_opacity
                        .map_or(true, |prev| (prev - next_eq_grid).abs() > 1e-5)
                    {
                        this.last_synced_equatorial_grid_opacity = Some(next_eq_grid);
                        this.bridge.set_equatorial_grid_opacity(next_eq_grid);
                    }
                    let next_trajectories = model_ref.effective_trajectories_opacity();
                    if this
                        .last_synced_trajectories_opacity
                        .map_or(true, |prev| (prev - next_trajectories).abs() > 1e-5)
                    {
                        this.last_synced_trajectories_opacity = Some(next_trajectories);
                        this.bridge.set_trajectory_opacity(next_trajectories);
                    }
                    if let Some(layer) = this.active_opacity_layer {
                        let stored = layer.stored_opacity(model_ref);
                        this.opacity_slider.update(cx, |slider, cx| {
                            slider.set_value(stored, cx);
                        });
                    }
                    this.update_hovered_star(cx);
                    cx.notify();
                })
                .detach();
            }

            let device = (*window.wgpu_device().expect("wgpu device not available")).clone();
            let queue = (*window.wgpu_queue().expect("wgpu queue not available")).clone();
            let adapter = (*window.wgpu_adapter().expect("wgpu adapter not available")).clone();
            let instance = (*window.wgpu_instance().expect("wgpu instance not available")).clone();

            let renderer_handle = PlanetariumRenderer::spawn(
                device,
                queue,
                adapter,
                instance,
                initial_width,
                initial_height,
                bridge.clone(),
            )
            .expect("Failed to spawn PlanetariumRenderer thread");

            let initial_view_info = bridge.view_info();
            let initial_star_index = bridge.star_index();
            if let Some(index) = initial_star_index.as_ref() {
                sky_search::publish_star_index(index.clone(), cx);
            }
            let initial_dso_index = bridge.dso_index();
            if let Some(index) = initial_dso_index.as_ref() {
                sky_search::publish_dso_index(index.clone(), cx);
            }
            let initial_scale_factor = f64::from(window.scale_factor());

            let initial_selection_nonce = if let Some(selection_entity) =
                cx.try_global::<GlobalStarSelection>().map(|g| g.0.clone())
            {
                let (initial_target, initial_nonce) = {
                    let model = selection_entity.read(cx);
                    (
                        model
                            .selected_object()
                            .filter(|_| model.center_requested())
                            .map(tracking_target_for_selected),
                        Some(model.center_nonce()),
                    )
                };
                if let Some(target) = initial_target {
                    bridge.track_target(Some(target));
                }
                cx.observe(&selection_entity, |this: &mut Self, model, cx| {
                    let model_ref = model.read(cx);
                    let nonce = model_ref.center_nonce();
                    if this.last_synced_selection_nonce != Some(nonce) {
                        this.last_synced_selection_nonce = Some(nonce);
                        let target = model_ref
                            .selected_object()
                            .filter(|_| model_ref.center_requested())
                            .map(tracking_target_for_selected);
                        if target.is_some() {
                            this.is_following_mount = false;
                        }
                        this.bridge.track_target(target);
                    }
                    cx.notify();
                })
                .detach();
                initial_nonce
            } else {
                None
            };

            cx.spawn(async move |this, cx| {
                while let Some(()) = rx.next().await {
                    if this
                        .update(cx, |this, cx| {
                            this.on_bevy_frame(cx);
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            })
            .detach();

            let mut panel = Self {
                bridge,
                cached_texture: None,
                renderer_handle: Some(renderer_handle),
                focus_handle: cx.focus_handle(),
                is_dragging: false,
                did_drag: false,
                drag_origin: None,
                last_mouse_pos: None,
                viewport_bounds: Arc::new(Mutex::new(None)),
                cursor_position: None,
                latest_view_info: initial_view_info,
                star_index: initial_star_index,
                dso_index: initial_dso_index,
                hovered_object: None,
                hover_preview_visible: false,
                hover_preview_target_id: None,
                hover_preview_task: None,
                last_synced_selection_nonce: initial_selection_nonce,
                trajectory_cache_key: None,
                cached_trajectory: None,
                trajectory_window_start_secs: 0.0,
                trajectory_start_local_hour: 0.0,
                trajectory_duration_hours: 24.0,
                trajectory_is_faded: false,
                last_synced_trajectory: None,
                last_scale_factor: initial_scale_factor,
                active_opacity_layer: None,
                opacity_slider,
                last_synced_observer: initial_observer,
                last_synced_hips_grid: initial_hips_grid,
                last_synced_atmosphere_strength: initial_atmosphere_strength,
                last_synced_clouds_opacity: None,
                last_synced_ground_opacity: initial_ground_opacity,
                last_synced_hips_survey_enabled: initial_hips_survey_enabled,
                last_synced_hips_survey_opacity: initial_hips_survey_opacity,
                last_synced_stars_opacity: initial_stars_opacity,
                last_synced_dso_opacity: initial_dso_opacity,
                last_synced_dso_filter: initial_dso_filter,
                last_synced_solar_system_opacity: initial_solar_system_opacity,
                last_synced_altaz_grid_opacity: initial_altaz_grid_opacity,
                last_synced_equatorial_grid_opacity: initial_equatorial_grid_opacity,
                last_synced_trajectories_opacity: initial_trajectories_opacity,
                last_synced_horizon_opacity: initial_horizon_opacity,
                last_synced_horizon_show_line: initial_horizon_show_line,
                last_synced_horizon_key: None,
                last_requested_image_tag: None,
                active_horizon_profile: None,
                horizon_image_load_gen: 0,
                mount_filtered_radec: None,
                mount_target_radec: None,
                mount_filter_task: None,
                is_following_mount: false,
                workbench,
                last_synced_explore_nonce: None,
                first_bevy_frame_at: None,
                startup_backdrop: None,
                startup_anim_task: None,
            };
            panel.sync_horizon_to_bridge(cx);
            panel.sync_status_bar(cx);
            panel
        })
    }

    fn cursor_ndc(&self) -> Option<(f64, f64)> {
        let pos = self.cursor_position?;
        let bounds = self.viewport_bounds.lock().ok().and_then(|g| *g)?;
        let w = f64::from(f32::from(bounds.size.width));
        let h = f64::from(f32::from(bounds.size.height));
        if w <= 1.0 || h <= 1.0 {
            return None;
        }
        let u = f64::from(f32::from(pos.x - bounds.origin.x)) / w;
        let v = f64::from(f32::from(pos.y - bounds.origin.y)) / h;
        if !(0.0..=1.0).contains(&u) || !(0.0..=1.0).contains(&v) {
            return None;
        }
        Some((2.0 * u - 1.0, 1.0 - 2.0 * v))
    }

    fn sync_status_bar(&self, cx: &mut Context<Self>) {
        let Some(status_entity) = cx
            .try_global::<GlobalPlanetariumStatus>()
            .map(|g| g.0.clone())
        else {
            return;
        };

        let info = self.latest_view_info;
        let mode = match info.view_mode {
            ViewMode::Horizontal => TelemetryCoordMode::Horizontal,
            ViewMode::Equatorial => TelemetryCoordMode::Equatorial,
        };
        let cursor = self.cursor_ndc().map(|(nx, ny)| {
            let c = info.coords_at_ndc(nx, ny);
            CursorSkyCoords {
                az_deg: c.az_deg,
                alt_deg: c.alt_deg,
                ra_deg: c.ra_deg,
                dec_deg: c.dec_deg,
            }
        });

        let telemetry = PlanetariumTelemetry {
            mode,
            fov_deg: info.fov_deg,
            cursor,
        };
        status_entity.update(cx, |model, cx| {
            model.update_telemetry(telemetry, cx);
        });
    }

    fn sync_horizon_to_bridge(&mut self, cx: &mut Context<Self>) {
        let active = cx
            .try_global::<GlobalObserver>()
            .and_then(|g| g.0.read(cx).active_horizon_id().map(str::to_string))
            .and_then(|horizon_id| {
                let horizons = cx.try_global::<GlobalHorizons>()?.0.read(cx);
                let bg = horizons.background(&horizon_id)?.clone();
                Some((horizons.live_generation(), bg))
            });

        let Some((live_gen, bg)) = active else {
            self.active_horizon_profile = None;
            self.last_requested_image_tag = None;
            self.horizon_image_load_gen = self.horizon_image_load_gen.wrapping_add(1);
            if self.last_synced_horizon_key.take().is_some() {
                self.bridge.set_horizon(None);
                self.update_hovered_star(cx);
            }
            return;
        };

        let next_key = (bg.id.clone(), live_gen);
        if self.last_synced_horizon_key.as_ref() == Some(&next_key) {
            return;
        }
        self.last_synced_horizon_key = Some(next_key);
        self.active_horizon_profile = Some(HorizonProfile::from_samples(
            bg.samples_deg.clone(),
            bg.azimuth_offset_deg,
        ));

        let image_tag = bg
            .image_asset
            .as_ref()
            .map(|asset| (format!("{}:{asset}", bg.id), bg.image_revision));

        self.bridge.set_horizon(Some(HorizonLayerData {
            id: bg.id.clone(),
            revision: bg.revision,
            samples_deg: bg.samples_deg.clone(),
            azimuth_offset_deg: bg.azimuth_offset_deg,
            image: None,
            image_tag: image_tag.clone(),
        }));

        if self.last_requested_image_tag != image_tag {
            self.last_requested_image_tag.clone_from(&image_tag);
            self.horizon_image_load_gen = self.horizon_image_load_gen.wrapping_add(1);
            let load_gen = self.horizon_image_load_gen;
            if let Some(expected_tag) = image_tag {
                let bytes = cx
                    .try_global::<GlobalHorizons>()
                    .and_then(|g| g.0.read(cx).load_image_bytes(&bg.id));
                if let Some(bytes) = bytes {
                    let horizon_id = bg.id.clone();
                    cx.spawn(async move |this, cx| {
                        let decoded = cx
                            .background_executor()
                            .spawn(async move { horizon::decode_rgba_for_planetarium(&bytes) })
                            .await;
                        let (width, height, rgba) = match decoded {
                            Ok(img) => img,
                            Err(err) => {
                                tracing::warn!("Failed to decode 360° horizon panorama: {err}");
                                return;
                            }
                        };
                        let _ = this.update(cx, |this, cx| {
                            if this.horizon_image_load_gen != load_gen
                                || this.last_requested_image_tag.as_ref() != Some(&expected_tag)
                            {
                                return;
                            }
                            let current_bg = cx.try_global::<GlobalHorizons>().and_then(|g| {
                                let model = g.0.read(cx);
                                model.background(&horizon_id).cloned()
                            });
                            let Some(current_bg) = current_bg else {
                                return;
                            };
                            let current_tag = current_bg.image_asset.as_ref().map(|asset| {
                                (
                                    format!("{}:{asset}", current_bg.id),
                                    current_bg.image_revision,
                                )
                            });
                            if current_tag.as_ref() != Some(&expected_tag) {
                                return;
                            }
                            this.bridge.set_horizon(Some(HorizonLayerData {
                                id: current_bg.id,
                                revision: current_bg.revision,
                                samples_deg: current_bg.samples_deg,
                                azimuth_offset_deg: current_bg.azimuth_offset_deg,
                                image: Some(Arc::new(HorizonImageData {
                                    width,
                                    height,
                                    rgba,
                                })),
                                image_tag: Some(expected_tag),
                            }));
                        });
                    })
                    .detach();
                }
            }
        }

        self.update_hovered_star(cx);
    }

    fn layer_visibility_flags(&self, cx: &App) -> LayerVisibilityFlags {
        cx.try_global::<GlobalSettings>()
            .map(|g| {
                let m = g.0.read(cx);
                let show_messier = m.dso_show_messier();
                let show_ngc = m.dso_show_ngc();
                LayerVisibilityFlags {
                    stars: m.effective_stars_opacity() > 1e-4,
                    dso_opacity: m.effective_dso_opacity(),
                    dso: m.effective_dso_opacity() > 1e-4 && (show_messier || show_ngc),
                    dso_show_messier: show_messier,
                    dso_show_ngc: show_ngc,
                    solar_system: m.effective_solar_system_opacity() > 1e-4,
                    trajectories_opacity: m.effective_trajectories_opacity(),
                    trajectories: m.effective_trajectories_opacity() > 1e-4,
                    occlude_ground: m.effective_ground_opacity() >= 0.95,
                    occlude_custom_horizon: m.effective_horizon_opacity() >= 0.95,
                }
            })
            .unwrap_or(LayerVisibilityFlags {
                stars: true,
                dso_opacity: 1.0,
                dso: true,
                dso_show_messier: true,
                dso_show_ngc: true,
                solar_system: true,
                trajectories_opacity: 1.0,
                trajectories: true,
                occlude_ground: true,
                occlude_custom_horizon: true,
            })
    }

    fn ensure_star_index(&mut self, cx: &mut App) -> Option<&Arc<StarSpatialIndex>> {
        if self.star_index.is_none() {
            if let Some(index) = self.bridge.star_index() {
                sky_search::publish_star_index(index.clone(), cx);
                self.star_index = Some(index);
            }
        }
        self.star_index.as_ref()
    }

    fn ensure_dso_index(&mut self, cx: &mut App) -> Option<&Arc<DsoSpatialIndex>> {
        if self.dso_index.is_none() {
            if let Some(index) = self.bridge.dso_index() {
                sky_search::publish_dso_index(index.clone(), cx);
                self.dso_index = Some(index);
            }
        }
        self.dso_index.as_ref()
    }

    fn pick_object_at_cursor(&mut self, cx: &mut App) -> Option<HoveredObject> {
        let (ndc, bounds) = (
            self.cursor_ndc()?,
            self.viewport_bounds.lock().ok().and_then(|g| *g)?,
        );
        let flags = self.layer_visibility_flags(cx);
        let w = f64::from(f32::from(bounds.size.width));
        let h = f64::from(f32::from(bounds.size.height));

        if flags.solar_system {
            let horizon_occluder = flags
                .occlude_custom_horizon
                .then_some(self.active_horizon_profile.as_ref())
                .flatten();
            if let Some(body) = pick_solar_system_body(
                &self.latest_view_info,
                ndc,
                (w, h),
                self.last_scale_factor,
                flags.occlude_ground,
                horizon_occluder,
            ) {
                return Some(HoveredObject::SolarSystem(body));
            }
        }

        if !flags.stars && !flags.dso {
            return None;
        }
        let dso_index = flags
            .dso
            .then(|| self.ensure_dso_index(cx).cloned())
            .flatten();
        let star_index = flags
            .stars
            .then(|| self.ensure_star_index(cx).cloned())
            .flatten();
        let horizon_occluder = flags
            .occlude_custom_horizon
            .then_some(self.active_horizon_profile.as_ref())
            .flatten();
        let view_info = self.latest_view_info;
        let scale_factor = self.last_scale_factor;
        let atmo_strength = cx
            .try_global::<GlobalSettings>()
            .map_or(1.0, |g| g.0.read(cx).effective_atmosphere_strength());
        let sun_alt_deg = celestial::solar::solar_altitude_deg(
            view_info.observer.location,
            view_info.observer.epoch,
        ) as f32;
        let fov_y_rad = view_info.projection.fov_y.radians() as f32;

        let picked_dso = dso_index.as_ref().and_then(|index| {
            let dso_params = DsoRenderParams::for_sky(
                sun_alt_deg,
                fov_y_rad,
                atmo_strength,
                flags.dso_show_messier,
                flags.dso_show_ngc,
            );
            index.pick(
                &view_info,
                ndc,
                (w, h),
                scale_factor,
                &dso_params,
                flags.occlude_ground,
                horizon_occluder,
            )
        });

        let picked_star = star_index.as_ref().and_then(|index| {
            let star_params = StarRenderParams::for_sky(sun_alt_deg, fov_y_rad, atmo_strength);
            index.pick(
                &view_info,
                ndc,
                (w, h),
                scale_factor,
                &star_params,
                flags.occlude_ground,
                horizon_occluder,
            )
        });

        match (picked_dso, picked_star) {
            (Some(d), Some(s)) => {
                let star_dx = (s.screen_ndc[0] - ndc.0) * 0.5 * w;
                let star_dy = (s.screen_ndc[1] - ndc.1) * 0.5 * h;
                let star_dist = star_dx.hypot(star_dy);
                if d.hit_on_perimeter || (star_dist < 7.0 && d.center_dist_logical > 14.0) {
                    Some(HoveredObject::Star(s))
                } else {
                    Some(HoveredObject::Dso(d))
                }
            }
            (Some(d), None) => Some(HoveredObject::Dso(d)),
            (None, Some(s)) => Some(HoveredObject::Star(s)),
            (None, None) => None,
        }
    }

    fn compute_hovered_star(&mut self, cx: &mut Context<Self>) -> bool {
        let next = if self.is_dragging {
            None
        } else {
            self.pick_object_at_cursor(cx)
        };
        let next_id = next.as_ref().map(HoveredObject::id);
        let was_visible = self.hover_preview_visible;

        if next_id != self.hover_preview_target_id {
            self.hover_preview_task = None;
            self.hover_preview_visible = false;
            self.hover_preview_target_id = next_id;
            if let Some(target_id) = next_id {
                self.hover_preview_task = Some(cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(HOVER_PREVIEW_DELAY).await;
                    let _ = this.update(cx, |this, cx| {
                        if !this.is_dragging
                            && this.hovered_object.as_ref().map(HoveredObject::id)
                                == Some(target_id)
                        {
                            this.hover_preview_visible = true;
                            cx.notify();
                        }
                    });
                }));
            }
        }

        let moved_on_screen = match (self.hovered_object.as_ref(), next.as_ref()) {
            (Some(prev), Some(curr)) if prev.id() == curr.id() => {
                let bounds_size = self.viewport_bounds.lock().ok().and_then(|g| *g).map(|b| {
                    (
                        f64::from(f32::from(b.size.width)),
                        f64::from(f32::from(b.size.height)),
                    )
                });
                bounds_size.is_some_and(|(w, h)| {
                    let prev_ndc = prev.screen_ndc();
                    let curr_ndc = curr.screen_ndc();
                    let dx = (curr_ndc[0] - prev_ndc[0]) * 0.5 * w;
                    let dy = (curr_ndc[1] - prev_ndc[1]) * 0.5 * h;
                    (dx * dx + dy * dy) > 0.25
                })
            }
            _ => false,
        };

        self.hovered_object = next;
        (was_visible != self.hover_preview_visible)
            || (self.hover_preview_visible && moved_on_screen)
    }

    fn update_hovered_star(&mut self, cx: &mut Context<Self>) {
        if self.compute_hovered_star(cx) {
            cx.notify();
        }
    }

    fn clear_hovered_star(&mut self, cx: &mut Context<Self>) {
        let was_visible = self.hover_preview_visible;
        self.hover_preview_task = None;
        self.hover_preview_target_id = None;
        self.hover_preview_visible = false;
        self.hovered_object = None;
        if was_visible {
            cx.notify();
        }
    }

    fn ensure_trajectory_fresh(
        &mut self,
        selected: Option<&SelectedObject>,
        cx: &App,
    ) -> Option<Arc<DailyTrajectory>> {
        let Some(selected) = selected else {
            self.trajectory_cache_key = None;
            self.cached_trajectory = None;
            return None;
        };

        let (loc, midnight, epoch_secs) = cx
            .try_global::<GlobalObserver>()
            .map(|g| {
                let m = g.0.read(cx);
                (
                    m.geodetic_position(),
                    m.local_midnight_unix_seconds(),
                    m.observation_context().epoch_unix_seconds(),
                )
            })
            .unwrap_or_else(|| {
                let obs = self.latest_view_info.observer;
                let secs = obs.epoch_unix_seconds();
                let midnight = (secs / 86_400.0).floor() * 86_400.0;
                (obs.location, midnight, secs)
            });

        let (window_start_secs, duration_hours, is_faded, cache_time_bucket) = match selected {
            SelectedObject::Star(_) | SelectedObject::Dso(_) => {
                (midnight, 24.0, false, midnight.round() as i64)
            }
            SelectedObject::SolarSystem(_) => {
                let start = epoch_secs - SOLAR_SYSTEM_TRAJ_HALF_WINDOW_HOURS * 3600.0;
                // Quantize to 1-minute steps so the [-6h..+6h] arc tracks smoothly without per-frame rebuilds.
                let bucket = (start / 60.0).round() as i64;
                (
                    bucket as f64 * 60.0,
                    SOLAR_SYSTEM_TRAJ_DURATION_HOURS,
                    true,
                    bucket,
                )
            }
        };

        let next_key = TargetDayCacheKey {
            target_id: selected.id(),
            lat_bits: loc.latitude_deg().to_bits(),
            lon_bits: loc.longitude_deg().to_bits(),
            elev_bits: loc.elevation_m().to_bits(),
            local_midnight_secs: cache_time_bucket,
            horizon_key: self.last_synced_horizon_key.clone(),
        };

        if self.trajectory_cache_key.as_ref() != Some(&next_key) {
            let traj = match selected {
                SelectedObject::Star(star) => compute_equatorial_daily_trajectory(
                    loc,
                    window_start_secs,
                    Angle::from_degrees(star.ra_deg),
                    Angle::from_degrees(star.dec_deg),
                    self.active_horizon_profile.as_ref(),
                    145,
                ),
                SelectedObject::Dso(dso) => compute_equatorial_daily_trajectory(
                    loc,
                    window_start_secs,
                    Angle::from_degrees(dso.record.ra_deg),
                    Angle::from_degrees(dso.record.dec_deg),
                    self.active_horizon_profile.as_ref(),
                    145,
                ),
                SelectedObject::SolarSystem(body) => compute_solar_system_window_trajectory(
                    loc,
                    window_start_secs,
                    duration_hours,
                    *body,
                    self.active_horizon_profile.as_ref(),
                    121,
                ),
            };
            self.cached_trajectory = Some(Arc::new(traj));
            self.trajectory_cache_key = Some(next_key);
            self.trajectory_window_start_secs = window_start_secs;
            self.trajectory_start_local_hour =
                ((window_start_secs - midnight) / 3600.0).rem_euclid(24.0);
            self.trajectory_duration_hours = duration_hours;
            self.trajectory_is_faded = is_faded;
        }

        self.cached_trajectory.clone()
    }

    fn jump_to_trajectory_offset_hour(&self, offset_hour: f64, cx: &mut Context<Self>) {
        let target_unix_secs = self.trajectory_window_start_secs + offset_hour * 3600.0;
        if let Some(observer) = cx.try_global::<GlobalObserver>().map(|g| g.0.clone()) {
            observer.update(cx, |model, cx| {
                model.set_manual_unix_seconds(target_unix_secs, cx);
            });
        }
    }

    fn startup_reveal_opacity(&self) -> (f32, f32) {
        match self.first_bevy_frame_at {
            None => (1.0, 1.0),
            Some(started) => {
                let t = (started.elapsed().as_secs_f32() / STARTUP_REVEAL_DURATION.as_secs_f32())
                    .clamp(0.0, 1.0);
                if t >= 1.0 {
                    (0.0, 0.0)
                } else {
                    let scrim_alpha = 1.0 - ease_out_cubic(t);
                    let badge_alpha = 1.0 - smoothstep(0.0, 0.35, t);
                    (scrim_alpha, badge_alpha)
                }
            }
        }
    }

    fn start_startup_reveal_animation(&mut self, cx: &mut Context<Self>) {
        if self.startup_anim_task.is_some() {
            return;
        }
        self.startup_anim_task = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(STARTUP_ANIM_TICK).await;
                let keep_going = this.update(cx, |this, cx| {
                    let (scrim_alpha, _) = this.startup_reveal_opacity();
                    cx.notify();
                    if scrim_alpha <= 0.0 {
                        this.startup_backdrop = None;
                        this.startup_anim_task = None;
                        false
                    } else {
                        true
                    }
                });
                if !matches!(keep_going, Ok(true)) {
                    break;
                }
            }
        }));
    }

    fn on_bevy_frame(&mut self, cx: &mut Context<Self>) {
        let _ = self.ensure_star_index(cx);
        let _ = self.ensure_dso_index(cx);
        let snapshot = self.bridge.snapshot();
        self.latest_view_info = snapshot.view_info;
        if self.first_bevy_frame_at.is_none()
            && snapshot.texture_view.is_some()
            && !snapshot.is_mount_frame
        {
            self.first_bevy_frame_at = Some(std::time::Instant::now());
            self.start_startup_reveal_animation(cx);
        }
        self.sync_status_bar(cx);
        let _ = self.compute_hovered_star(cx);
        cx.notify();
    }

    fn handle_mouse_down(&mut self, event: &MouseDownEvent, cx: &mut Context<Self>) {
        self.is_dragging = true;
        self.did_drag = false;
        self.drag_origin = Some(event.position);
        self.cursor_position = Some(event.position);
        self.last_mouse_pos = Some(event.position);
        self.clear_hovered_star(cx);
    }

    fn handle_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cursor_position = Some(event.position);
        self.last_scale_factor = f64::from(window.scale_factor());

        if !self.is_dragging {
            self.sync_status_bar(cx);
            self.update_hovered_star(cx);
            return;
        }
        if event.pressed_button != Some(MouseButton::Left) {
            self.handle_mouse_up(false, cx);
            return;
        }

        if !self.did_drag {
            let moved_px = self.drag_origin.map_or(0.0, |origin| {
                let dx = f32::from(event.position.x - origin.x);
                let dy = f32::from(event.position.y - origin.y);
                (dx * dx + dy * dy).sqrt()
            });
            if moved_px <= CLICK_DRAG_THRESHOLD_PX {
                return;
            }
            self.did_drag = true;
        }

        let last_pos = self.last_mouse_pos.unwrap_or(event.position);
        let scale = f64::from(window.scale_factor());
        let dx = f32::from(event.position.x - last_pos.x) as f64 * scale;
        let dy = f32::from(event.position.y - last_pos.y) as f64 * scale;

        // dx > 0 when dragging right
        // dy > 0 when dragging down
        self.is_following_mount = false;
        self.bridge.pan(dx, dy);
        self.last_mouse_pos = Some(event.position);
    }

    fn handle_mouse_up(&mut self, from_outside: bool, cx: &mut Context<Self>) {
        if self.is_dragging {
            let is_click = !from_outside && !self.did_drag;
            self.is_dragging = false;
            self.did_drag = false;
            self.drag_origin = None;
            self.last_mouse_pos = None;
            if is_click {
                if let Some(picked) = self.pick_object_at_cursor(cx) {
                    self.clear_hovered_star(cx);
                    if let Some(selection) =
                        cx.try_global::<GlobalStarSelection>().map(|g| g.0.clone())
                    {
                        selection.update(cx, |model, cx| {
                            model.select_object(picked.to_selected(), cx);
                        });
                    }
                    cx.notify();
                    return;
                }
            }
            let _ = self.compute_hovered_star(cx);
            cx.notify();
        }
    }

    fn handle_scroll_wheel(&mut self, event: &ScrollWheelEvent, cx: &mut Context<Self>) {
        self.cursor_position = Some(event.position);
        let delta_lines = match event.delta {
            ScrollDelta::Lines(pt) => pt.y as f64,
            ScrollDelta::Pixels(pt) => (f32::from(pt.y) / 20.0) as f64,
        };

        if delta_lines.abs() > 1e-4 {
            if let Some(ndc) = self.cursor_ndc() {
                self.bridge.zoom_at(delta_lines, ndc);
            } else {
                self.bridge.zoom(delta_lines);
            }
            self.clear_hovered_star(cx);
        }
    }

    fn set_view_mode(&mut self, mode: ViewMode, cx: &mut Context<Self>) {
        if self.latest_view_info.view_mode != mode {
            self.bridge.set_view_mode(mode);
            self.latest_view_info.view_mode = mode;
            self.sync_status_bar(cx);
            cx.notify();
        }
    }

    fn toggle_quick_layer(&mut self, layer: QuickLayer, cx: &mut Context<Self>) {
        let Some(settings_entity) = cx.try_global::<GlobalSettings>().map(|g| g.0.clone()) else {
            return;
        };
        settings_entity.update(cx, |model, cx| {
            layer.toggle(model, cx);
        });
    }

    fn open_opacity_popover(&mut self, layer: QuickLayer, cx: &mut Context<Self>) {
        if self.active_opacity_layer == Some(layer) {
            self.active_opacity_layer = None;
            cx.notify();
            return;
        }
        let stored_opacity = cx
            .try_global::<GlobalSettings>()
            .map_or(1.0, |g| layer.stored_opacity(g.0.read(cx)));
        self.active_opacity_layer = Some(layer);
        self.opacity_slider.update(cx, |slider, cx| {
            slider.set_value(stored_opacity, cx);
        });
        cx.notify();
    }

    fn render_layer_pill(
        &self,
        pill_id: &'static str,
        layers: &[QuickLayer],
        style: LayerPillStyle,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let states: Vec<(QuickLayer, bool, f32)> = {
            let model = cx.try_global::<GlobalSettings>().map(|g| g.0.read(cx));
            layers
                .iter()
                .copied()
                .map(|layer| {
                    (
                        layer,
                        model.is_none_or(|m| layer.is_visible(m)),
                        model.map_or(1.0, |m| layer.stored_opacity(m)),
                    )
                })
                .collect()
        };
        let active_popover = self.active_opacity_layer;

        h_flex()
            .id(pill_id)
            .items_center()
            .gap_0p5()
            .p_0p5()
            .rounded_full()
            .bg(style.pill_bg)
            .border_1()
            .border_color(style.pill_border)
            .shadow_sm()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
            .on_scroll_wheel(|_, _, cx| cx.stop_propagation())
            .on_mouse_move(|_, _, cx| cx.stop_propagation())
            .on_hover(cx.listener(|this, hovered: &bool, _window, cx| {
                if *hovered {
                    this.cursor_position = None;
                    this.sync_status_bar(cx);
                    this.clear_hovered_star(cx);
                }
            }))
            .children(states.into_iter().map(|(layer, is_visible, stored)| {
                let is_popover_open = active_popover == Some(layer);
                let status_label = if is_visible {
                    format!("{:.0}%", stored * 100.0)
                } else {
                    "Off".to_string()
                };
                let tip = format!(
                    "{} · {} (Right-click for opacity)",
                    layer.title(),
                    status_label
                );

                div()
                    .id(("quick_layer", layer as usize))
                    .w(px(26.0))
                    .h(px(22.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded_full()
                    .cursor_pointer()
                    .when(is_visible, |el| el.bg(style.active_bg))
                    .when(!is_visible, |el| el.hover(|s| s.bg(style.hover_bg)))
                    .when(is_popover_open, |el| {
                        el.border_1().border_color(style.popover_ring)
                    })
                    .tooltip(Tooltip::text(tip))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _event, _window, cx| {
                            cx.stop_propagation();
                            this.toggle_quick_layer(layer, cx);
                        }),
                    )
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, _event, _window, cx| {
                            cx.stop_propagation();
                            this.open_opacity_popover(layer, cx);
                        }),
                    )
                    .child(
                        svg()
                            .data(layer.icon())
                            .size(px(14.0))
                            .flex_none()
                            .text_color(if is_visible {
                                layer.active_icon_color(style.active_icon)
                            } else {
                                style.disabled_icon
                            }),
                    )
            }))
    }
}

impl Render for PlanetariumPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let snapshot = self.bridge.snapshot();
        let is_mount_frame = snapshot.is_mount_frame || self.bridge.is_mount_camera_active();
        self.cached_texture = if snapshot.is_mount_frame {
            None
        } else {
            snapshot.texture_view
        };
        if self.first_bevy_frame_at.is_none() && self.cached_texture.is_some() && !is_mount_frame {
            self.first_bevy_frame_at = Some(std::time::Instant::now());
            self.start_startup_reveal_animation(cx);
        }
        let (scrim_alpha, badge_alpha) = self.startup_reveal_opacity();
        self.latest_view_info = snapshot.view_info;
        self.last_scale_factor = f64::from(window.scale_factor());
        let bridge = self.bridge.clone();
        let last_size = snapshot.last_size;
        let texture_size = snapshot.texture_size;
        let view_mode = self.latest_view_info.view_mode;
        let viewport_bounds = self.viewport_bounds.clone();
        let bounds_snapshot = viewport_bounds.lock().ok().and_then(|g| *g);
        let scale_factor = self.last_scale_factor.max(0.25);
        // Project overlays against the rendered texture's logical size (which matches
        // `snapshot.view_info` and `gpui::surface`), falling back to `bounds_snapshot`
        // only before the first texture arrives. This avoids 1-frame jumps on resize
        // (e.g. opening/closing the details panel).
        let proj_size = texture_size
            .map(|(tw, th)| (f64::from(tw) / scale_factor, f64::from(th) / scale_factor))
            .or_else(|| {
                bounds_snapshot.map(|b| {
                    (
                        f64::from(f32::from(b.size.width)),
                        f64::from(f32::from(b.size.height)),
                    )
                })
            });

        let startup_overlay = if scrim_alpha > 0.001 && !is_mount_frame {
            let (target_w, target_h) = proj_size.unwrap_or_else(|| {
                let vs = window.viewport_size();
                (
                    f64::from(f32::from(vs.width)).max(1.0),
                    f64::from(f32::from(vs.height)).max(1.0),
                )
            });
            let fit_scale = (480.0 / target_w.max(1.0))
                .min(270.0 / target_h.max(1.0))
                .min(1.0);
            let img_w = (target_w * fit_scale).round().clamp(64.0, 480.0) as u32;
            let img_h = (target_h * fit_scale).round().clamp(64.0, 270.0) as u32;
            let obs_ctx = cx
                .try_global::<GlobalObserver>()
                .map(|g| g.0.read(cx).observation_context())
                .unwrap_or_default();
            let (atmo_strength, ground_opacity) = cx
                .try_global::<GlobalSettings>()
                .map(|g| {
                    let m = g.0.read(cx);
                    (
                        m.effective_atmosphere_strength(),
                        m.effective_ground_opacity(),
                    )
                })
                .unwrap_or((1.0, 1.0));
            let sun_enu = celestial::solar::solar_topocentric_enu(obs_ctx.location, obs_ctx.epoch);
            let (sun_az, sun_alt) = topocentric_enu_to_spherical(sun_enu);
            let key = StartupBackdropKey {
                width: img_w,
                height: img_h,
                sun_alt_tenths: (sun_alt.degrees() * 10.0).round() as i32,
                sun_az_tenths: (sun_az.degrees() * 10.0).round() as i32,
                atmo_pct: (atmo_strength.clamp(0.0, 1.0) * 100.0).round() as u16,
                ground_pct: (ground_opacity.clamp(0.0, 1.0) * 100.0).round() as u16,
            };
            let cached_hit = self
                .startup_backdrop
                .as_ref()
                .filter(|entry| entry.key == key)
                .map(|entry| entry.image.clone());
            let backdrop_img = cached_hit.unwrap_or_else(|| {
                let img = rasterize_startup_sky_backdrop(
                    img_w,
                    img_h,
                    sun_enu,
                    atmo_strength,
                    ground_opacity,
                );
                self.startup_backdrop = Some(StartupBackdropCache {
                    key,
                    image: img.clone(),
                });
                img
            });
            Some((backdrop_img, scrim_alpha, badge_alpha))
        } else {
            None
        };

        let colors = cx.theme().colors();
        let pill_bg = colors.elevated_surface_background.opacity(0.65);
        let pill_border = colors.border_variant.opacity(0.75);
        let active_bg = colors.element_selected.opacity(0.9);
        let hover_bg = colors.ghost_element_hover.opacity(0.6);
        let active_icon = colors.text;
        let muted_icon = colors.text_muted.opacity(0.75);
        let disabled_layer_icon = colors.text_muted.opacity(0.45);
        let popover_ring_border = colors.text_accent.opacity(0.7);
        let popover_bg = colors.elevated_surface_background.opacity(0.92);
        let popover_border = colors.border;
        let text_color = colors.text;
        let muted_text = colors.text_muted;

        let (selected_object, show_trajectory) = cx
            .try_global::<GlobalStarSelection>()
            .map(|g| {
                let model = g.0.read(cx);
                (model.selected_object().cloned(), model.show_trajectory())
            })
            .unwrap_or((None, true));
        let selected_target_id = selected_object.as_ref().map(SelectedObject::id);

        let flags = self.layer_visibility_flags(cx);
        let occlude_ground = flags.occlude_ground;
        let occlude_custom_horizon = flags.occlude_custom_horizon;
        let selected_layer_visible = match selected_object.as_ref() {
            Some(SelectedObject::Star(_)) => flags.stars,
            Some(SelectedObject::Dso(_)) => flags.dso,
            Some(SelectedObject::SolarSystem(_)) => flags.solar_system,
            None => false,
        };

        let trajectory_active = selected_object.is_some() && show_trajectory;
        let trajectory_snapshot = if trajectory_active {
            let traj = self.ensure_trajectory_fresh(selected_object.as_ref(), cx);
            if let (Some(key), Some(traj_arc), Some(selected)) = (
                self.trajectory_cache_key.as_ref(),
                traj.as_ref(),
                selected_object.as_ref(),
            ) {
                let sync_key = (key.clone(), occlude_ground);
                if self.last_synced_trajectory.as_ref() != Some(&sync_key) {
                    self.last_synced_trajectory = Some(sync_key);
                    let duration_hours = self.trajectory_duration_hours;
                    let is_faded = self.trajectory_is_faded;
                    self.bridge.set_trajectory(Some(TrajectoryRenderData {
                        points: traj_arc
                            .samples
                            .iter()
                            .map(|s| {
                                let fade = trajectory_edge_fade(s.hour, duration_hours, is_faded);
                                (
                                    [
                                        s.topo_enu.x as f32,
                                        s.topo_enu.y as f32,
                                        s.topo_enu.z as f32,
                                    ],
                                    s.above_horizon,
                                    fade,
                                )
                            })
                            .collect(),
                        srgb: selected.srgb(),
                        occlude_ground,
                    }));
                }
            }
            traj.filter(|_| flags.trajectories)
        } else {
            if self.last_synced_trajectory.take().is_some() {
                self.bridge.set_trajectory(None);
            }
            None
        };

        let selected_overlay = selected_object
            .as_ref()
            .filter(|_| selected_layer_visible && show_trajectory)
            .and_then(|selected| {
                let (bw, bh) = proj_size?;
                if bw <= 1.0 || bh <= 1.0 {
                    return None;
                }
                let obs_ctx = self.latest_view_info.observer;
                let fov_y_rad = self.latest_view_info.projection.fov_y.radians() as f32;
                let (dir, rendered_px) = match selected {
                    SelectedObject::Star(star) => (
                        star.icrs_dir(),
                        StarRenderParams::default().rendered_radius_px(star.mag, fov_y_rad),
                    ),
                    SelectedObject::Dso(dso) => {
                        let focal_px = (bh * scale_factor)
                            / (2.0 * (0.5 * f64::from(fov_y_rad)).tan().max(1e-6));
                        let semi_major_rad =
                            0.5 * f64::from(
                                dso.record
                                    .major_arcmin
                                    .filter(|v| v.is_finite() && *v > 0.0)
                                    .unwrap_or(0.0),
                            ) * (std::f64::consts::PI / 10_800.0);
                        let true_a_px = (semi_major_rad * focal_px) as f32;
                        let min_icon_r = if dso.record.is_messier() { 7.5 } else { 6.0 };
                        (dso.icrs_dir(), true_a_px.max(min_icon_r))
                    }
                    SelectedObject::SolarSystem(body) => {
                        let eph = body.ephemeris(obs_ctx.location, obs_ctx.epoch);
                        let px = rendered_solar_system_disc_radius_px(
                            *body,
                            eph.angular_radius_deg,
                            fov_y_rad,
                            (bh * scale_factor) as f32,
                        );
                        (eph.icrs_dir, px)
                    }
                };
                if occlude_ground
                    || (occlude_custom_horizon && self.active_horizon_profile.is_some())
                {
                    let (az_deg, alt_deg) = self.latest_view_info.icrs_to_topocentric_deg(dir);
                    if occlude_ground && alt_deg < 0.0 {
                        return None;
                    }
                    if occlude_custom_horizon {
                        if let Some(horizon) = self.active_horizon_profile.as_ref() {
                            if !horizon.is_visible(az_deg, alt_deg) {
                                return None;
                            }
                        }
                    }
                }
                let (nx, ny) = self.latest_view_info.project_icrs_to_ndc(dir)?;
                if nx.abs() > 1.04 || ny.abs() > 1.04 {
                    return None;
                }
                let sx = (nx * 0.5 + 0.5) * bw;
                let sy = (0.5 - ny * 0.5) * bh;
                let object_radius_logical = f64::from(rendered_px) / scale_factor;
                let ring_fade = selection_ring_fade(object_radius_logical);
                if ring_fade <= 0.01 {
                    return None;
                }
                let inner_d = (object_radius_logical * 2.0 + SELECTION_RING_MARGIN_PX * 2.0).clamp(
                    SELECTION_RING_MIN_DIAMETER_PX,
                    SELECTION_RING_MAX_DIAMETER_PX,
                );
                let outer_d = inner_d + 6.0;
                Some((selected.srgb(), sx, sy, inner_d, outer_d, ring_fade))
            });

        let trajectory_overlay =
            selected_object
                .as_ref()
                .zip(trajectory_snapshot)
                .and_then(|(selected, trajectory)| {
                    let (bw, bh) = proj_size?;
                    if bw <= 2.0 || bh <= 2.0 {
                        return None;
                    }
                    let srgb = selected.srgb();
                    let view_info = self.latest_view_info;
                    let is_circumpolar = trajectory.visibility.circumpolar;

                    let mut event_badges = Vec::with_capacity(trajectory.events.len());
                    for event in &trajectory.events {
                        let show_event = match event.kind {
                            TrajectoryPointKind::Rise
                            | TrajectoryPointKind::Transit
                            | TrajectoryPointKind::Set => event.above_horizon || !occlude_ground,
                            TrajectoryPointKind::LowerTransit => {
                                (is_circumpolar && event.above_horizon) || !occlude_ground
                            }
                        };
                        if !show_event {
                            continue;
                        }
                        let Some((nx, ny)) = view_info.project_topo_to_ndc(event.topo_enu) else {
                            continue;
                        };
                        if nx.abs() > 0.98 || ny.abs() > 0.98 {
                            continue;
                        }
                        let sx = (nx * 0.5 + 0.5) * bw;
                        let sy = (0.5 - ny * 0.5) * bh;
                        event_badges.push((*event, sx, sy));
                    }

                    Some(TrajectoryOverlay {
                        srgb,
                        trajectory,
                        view_info,
                        proj_dims: (bw, bh),
                        occlude_ground,
                        event_badges,
                        start_local_hour: self.trajectory_start_local_hour,
                        duration_hours: self.trajectory_duration_hours,
                        is_faded: self.trajectory_is_faded,
                        opacity: flags.trajectories_opacity,
                    })
                });

        let hovered_id = self
            .hovered_object
            .as_ref()
            .filter(|_| self.hover_preview_visible)
            .map(HoveredObject::id);
        let dso_labels_overlay = self.render_dso_labels(
            flags,
            proj_size,
            selected_target_id,
            hovered_id,
            scale_factor,
            cx,
        );

        let overlay_colors = OverlayColors::current(cx);
        let active_resolved_train = cx
            .try_global::<GlobalObserver>()
            .and_then(|g| g.0.read(cx).active_optical_train_id().map(str::to_string))
            .and_then(|train_id| {
                cx.try_global::<GlobalOptics>()
                    .and_then(|g| g.0.read(cx).resolve_train(&train_id))
            });

        let optics_opacity = cx
            .try_global::<GlobalSettings>()
            .map_or(0.85, |g| g.0.read(cx).effective_optics_overlay_opacity());
        let optical_train_overlay = if optics_opacity > 1e-3
            && let Some((bw, bh)) = proj_size
            && bw > 20.0
            && bh > 20.0
            && let Some(resolved) = active_resolved_train.as_ref()
        {
            Some(self.render_optical_train_overlay(
                resolved,
                &self.latest_view_info,
                (bw, bh),
                optics_opacity,
                overlay_colors.optical_train,
                cx,
            ))
        } else {
            None
        };

        let hovered_overlay = self
            .hovered_object
            .as_ref()
            .filter(|_| self.hover_preview_visible)
            .and_then(|hovered| {
                let (bw, bh) = proj_size?;
                if bw <= 1.0 || bh <= 1.0 {
                    return None;
                }
                let screen_ndc = hovered.screen_ndc();
                let sx = (screen_ndc[0] * 0.5 + 0.5) * bw;
                let sy = (0.5 - screen_ndc[1] * 0.5) * bh;
                let object_radius_logical = f64::from(hovered.rendered_radius_px()) / scale_factor;
                if object_radius_logical > SELECTION_RING_MAX_DIAMETER_PX * 0.5 {
                    return None;
                }
                let reticle_d = (object_radius_logical * 2.0 + SELECTION_RING_MARGIN_PX * 2.0)
                    .clamp(
                        SELECTION_RING_MIN_DIAMETER_PX,
                        SELECTION_RING_MAX_DIAMETER_PX,
                    );
                let reticle_x = sx - reticle_d * 0.5;
                let reticle_y = sy - reticle_d * 0.5;

                let (title, badge_label) = hovered.title_and_badge();
                let est_w = 220.0_f64;
                let pill_h = 28.0_f64;
                let margin = 12.0_f64;
                let gap = reticle_d * 0.5 + 8.0;

                let anchor_right = sx + gap + est_w + margin > bw;
                let anchor_x = if anchor_right {
                    (bw - (sx - gap)).clamp(margin, (bw - margin).max(margin))
                } else {
                    (sx + gap).clamp(margin, (bw - margin).max(margin))
                };

                let mut pill_y = sy - pill_h * 0.5;
                if sx + gap > bw - 310.0 && pill_y < 52.0 {
                    pill_y = 52.0;
                }
                let pill_y = pill_y.clamp(margin, (bh - pill_h - margin).max(margin));

                Some((
                    hovered.id(),
                    hovered.srgb(),
                    badge_label,
                    title,
                    reticle_x,
                    reticle_y,
                    reticle_d,
                    anchor_right,
                    anchor_x,
                    pill_y,
                ))
            });

        let pill_style = LayerPillStyle {
            pill_bg,
            pill_border,
            active_bg,
            hover_bg,
            active_icon,
            disabled_icon: disabled_layer_icon,
            popover_ring: popover_ring_border,
        };

        // Mount pointing overlay: always shown when connected, or at last known position when offline.
        let mount_overlay = cx
            .try_global::<GlobalDaemonState>()
            .and_then(|g| {
                let model = g.0.read(cx);
                let (pointing, is_live) = model.effective_mount_pointing()?;
                let (ra_deg, dec_deg) = self
                    .mount_filtered_radec
                    .unwrap_or((pointing.ra_deg, pointing.dec_deg));
                let (is_slewing, is_parked) = model
                    .state
                    .mount_telemetry
                    .as_ref()
                    .map(|t| (t.is_slewing, t.is_parked))
                    .unwrap_or((false, false));
                Some((ra_deg, dec_deg, is_live, is_slewing, is_parked))
            })
            .and_then(|(ra_deg, dec_deg, is_live, is_slewing, is_parked)| {
                let (bw, bh) = proj_size?;
                if bw <= 2.0 || bh <= 2.0 {
                    return None;
                }
                let v_icrs = canonical_spherical_to_cartesian(
                    Angle::from_degrees(ra_deg),
                    Angle::from_degrees(dec_deg),
                )
                .normalize_or_zero();
                let projected = self.latest_view_info.project_icrs_to_ndc(v_icrs);
                let (sx, sy, on_screen) = if let Some((nx, ny)) = projected {
                    let x = (nx * 0.5 + 0.5) * bw;
                    let y = (0.5 - ny * 0.5) * bh;
                    let inside = nx.abs() <= 1.0 && ny.abs() <= 1.0;
                    (x, y, inside)
                } else {
                    // Behind projection hemisphere: compute edge direction from camera-space vector
                    let v_cam = self.latest_view_info.camera_to_icrs.transpose() * v_icrs;
                    let len = v_cam.x.hypot(v_cam.y).max(1e-6);
                    let dx = v_cam.x / len;
                    let dy = -v_cam.y / len;
                    (bw * 0.5 + dx * bw, bh * 0.5 + dy * bh, false)
                };
                Some((
                    ra_deg, dec_deg, is_live, is_slewing, is_parked, sx, sy, on_screen, bw, bh,
                ))
            });

        let active_popover_state = self.active_opacity_layer.map(|layer| {
            let model = cx.try_global::<GlobalSettings>().map(|g| g.0.read(cx));
            (
                layer,
                model.is_none_or(|m| layer.is_enabled(m)),
                model.map_or(100.0, |m| layer.stored_opacity(m) * 100.0),
            )
        });

        let sky_pill = self.render_layer_pill(
            "layer_quick_toggles",
            &QuickLayer::SKY_LAYERS,
            pill_style,
            cx,
        );
        let overlay_pill = self.render_layer_pill(
            "overlay_quick_toggles",
            &QuickLayer::OVERLAY_LAYERS,
            pill_style,
            cx,
        );

        let coord_options = [
            (
                ViewMode::Horizontal,
                "coord_mode_horizontal",
                ICON_COORDS_HORIZONTAL,
                "Horizontal (Alt/Az)",
            ),
            (
                ViewMode::Equatorial,
                "coord_mode_equatorial",
                ICON_COORDS_EQUATORIAL,
                "Equatorial (RA/Dec)",
            ),
        ];

        div()
            .id("planetarium_viewport")
            .key_context("PlanetariumViewport")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &ToggleViewMode, _window, cx| {
                let next = match this.latest_view_info.view_mode {
                    ViewMode::Horizontal => ViewMode::Equatorial,
                    ViewMode::Equatorial => ViewMode::Horizontal,
                };
                this.set_view_mode(next, cx);
            }))
            .on_action(cx.listener(|_, _: &TimeStepBackward, _, cx| step_observer_time(-10, cx)))
            .on_action(cx.listener(|_, _: &TimeStepForward, _, cx| step_observer_time(10, cx)))
            .on_action(cx.listener(|_, _: &TimeStepBackwardFine, _, cx| step_observer_time(-1, cx)))
            .on_action(cx.listener(|_, _: &TimeStepForwardFine, _, cx| step_observer_time(1, cx)))
            .on_action(
                cx.listener(|_, _: &TimeStepBackwardCoarse, _, cx| step_observer_time(-60, cx)),
            )
            .on_action(
                cx.listener(|_, _: &TimeStepForwardCoarse, _, cx| step_observer_time(60, cx)),
            )
            .on_action(cx.listener(|_, _: &SnapToDawn, _, cx| {
                if let Some(observer) = cx.try_global::<GlobalObserver>().map(|g| g.0.clone()) {
                    observer.update(cx, |model, cx| model.snap_to_dawn(cx));
                }
            }))
            .on_action(cx.listener(|_, _: &SnapToDusk, _, cx| {
                if let Some(observer) = cx.try_global::<GlobalObserver>().map(|g| g.0.clone()) {
                    observer.update(cx, |model, cx| model.snap_to_dusk(cx));
                }
            }))
            .size_full()
            .overflow_hidden()
            .bg(rgb(0x000000))
            .relative()
            .cursor(CursorStyle::Arrow)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _window, cx| {
                if event.keystroke.key == "escape" && this.active_opacity_layer.take().is_some() {
                    cx.stop_propagation();
                    cx.notify();
                }
            }))
            .on_hover(cx.listener(|this, hovered: &bool, _window, cx| {
                if !hovered {
                    this.cursor_position = None;
                    this.sync_status_bar(cx);
                    this.clear_hovered_star(cx);
                }
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                    window.focus(&this.focus_handle, cx);
                    this.handle_mouse_down(event, cx);
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, _event: &MouseDownEvent, window, cx| {
                    window.focus(&this.focus_handle, cx);
                    if let Some(selection) =
                        cx.try_global::<GlobalStarSelection>().map(|g| g.0.clone())
                    {
                        selection.update(cx, |model, cx| {
                            model.hide_trajectory(cx);
                        });
                    }
                }),
            )
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, window, cx| {
                this.handle_mouse_move(event, window, cx);
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _event: &MouseUpEvent, _window, cx| {
                    this.handle_mouse_up(false, cx);
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _event: &MouseUpEvent, _window, cx| {
                    this.handle_mouse_up(true, cx);
                }),
            )
            .on_scroll_wheel(cx.listener(|this, event: &ScrollWheelEvent, _window, cx| {
                this.handle_scroll_wheel(event, cx);
            }))
            .child(
                gpui::canvas(
                    move |bounds, window, _cx| {
                        if let Ok(mut guard) = viewport_bounds.lock() {
                            *guard = Some(bounds);
                        }
                        let scale = window.scale_factor();
                        let width = (f32::from(bounds.size.width) * scale).round() as u32;
                        let height = (f32::from(bounds.size.height) * scale).round() as u32;
                        if width > 0 && height > 0 {
                            if bridge.is_mount_camera_active() {
                                bridge.set_mount_camera_with_size(None, Some((width, height)));
                            } else if last_size != Some((width, height)) {
                                bridge.resize(width, height);
                            }
                        }
                    },
                    |_bounds, _state, _window, _cx| {},
                )
                .size_full()
                .absolute()
                .top_0()
                .left_0(),
            )
            .children(self.cached_texture.as_ref().map(|view| {
                // Draw at the texture's native size (top-left anchored) so a
                // resize snaps instead of stretching the stale frame.
                let surface = gpui::surface(view.clone());
                match texture_size {
                    Some((tw, th)) => {
                        let sc = scale_factor as f32;
                        surface
                            .absolute()
                            .top_0()
                            .left_0()
                            .w(px(tw as f32 / sc))
                            .h(px(th as f32 / sc))
                    }
                    None => surface.size_full(),
                }
            }))
            .child(dso_labels_overlay)
            .when_some(optical_train_overlay, |el, overlay| el.child(overlay))
            .when_some(trajectory_overlay, |el, overlay| {
                let TrajectoryOverlay {
                    srgb,
                    trajectory,
                    view_info,
                    proj_dims,
                    occlude_ground,
                    event_badges,
                    start_local_hour,
                    duration_hours,
                    is_faded,
                    opacity,
                } = overlay;
                let obj_rgb = Rgba {
                    r: srgb[0],
                    g: srgb[1],
                    b: srgb[2],
                    a: 1.0,
                };
                let obj_color: Hsla = obj_rgb.into();
                let badges_for_canvas = event_badges.clone();
                let (bw, bh) = proj_dims;

                el.child(
                    gpui::canvas(
                        |_bounds, _window, _cx| {},
                        move |bounds, (), window, _cx| {
                            let proj_bounds = Bounds::new(
                                bounds.origin,
                                gpui::size(px(bw as f32), px(bh as f32)),
                            );
                            paint_planetarium_trajectory(
                                proj_bounds,
                                &trajectory,
                                &view_info,
                                &badges_for_canvas,
                                obj_rgb,
                                occlude_ground,
                                start_local_hour,
                                duration_hours,
                                is_faded,
                                opacity,
                                window,
                            );
                        },
                    )
                    .size_full()
                    .absolute()
                    .top_0()
                    .left_0(),
                )
                .children(event_badges.into_iter().enumerate().map(
                    |(idx, (event, sx, sy))| {
                        let display_hour = (start_local_hour + event.hour).rem_euclid(24.0);
                        let (icon_glyph, kind_label, detail_text) = match event.kind {
                            TrajectoryPointKind::Transit => (
                                "▲",
                                "Transit",
                                format!(
                                    "{} ({:+.0}°)",
                                    format_local_hour_hm(display_hour),
                                    event.alt_deg
                                ),
                            ),
                            TrajectoryPointKind::Rise => {
                                ("↗", "Rise", format_local_hour_hm(display_hour))
                            }
                            TrajectoryPointKind::Set => {
                                ("↘", "Set", format_local_hour_hm(display_hour))
                            }
                            TrajectoryPointKind::LowerTransit => (
                                "▼",
                                "Low",
                                format!(
                                    "{} ({:+.0}°)",
                                    format_local_hour_hm(display_hour),
                                    event.alt_deg
                                ),
                            ),
                        };

                        let pill_y = match event.kind {
                            TrajectoryPointKind::Transit => (sy - 28.0).max(10.0),
                            TrajectoryPointKind::LowerTransit => (sy + 10.0).min(bh - 30.0),
                            TrajectoryPointKind::Rise | TrajectoryPointKind::Set => {
                                (sy - 24.0).clamp(10.0, (bh - 30.0).max(10.0))
                            }
                        };
                        let pill_x = (sx + 10.0).clamp(10.0, (bw - 148.0).max(10.0));
                        let jump_offset_hour = event.hour;
                        let tip_text = format!(
                            "{} at {} (Az {:.0}°, Alt {:+.1}°) — Click to jump",
                            event.kind.label(),
                            format_local_hour_hm(display_hour),
                            event.az_deg,
                            event.alt_deg
                        );

                        h_flex()
                            .id(("trajectory_event_badge", idx))
                            .absolute()
                            .left(px(pill_x as f32))
                            .top(px(pill_y as f32))
                            .items_center()
                            .gap_1()
                            .px_1p5()
                            .py_0p5()
                            .rounded_md()
                            .bg(popover_bg)
                            .border_1()
                            .border_color(obj_color.opacity(0.55))
                            .shadow_md()
                            .opacity(opacity)
                            .cursor_pointer()
                            .hover(|s| s.border_color(obj_color.opacity(0.95)))
                            .tooltip(Tooltip::text(tip_text))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                cx.stop_propagation();
                            })
                            .on_click(cx.listener(move |this, _event, _window, cx| {
                                this.jump_to_trajectory_offset_hour(jump_offset_hour, cx);
                            }))
                            .child(
                                div()
                                    .text_size(px(9.5))
                                    .text_color(obj_color)
                                    .child(icon_glyph),
                            )
                            .child(
                                div()
                                    .text_size(px(10.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(text_color)
                                    .child(kind_label),
                            )
                            .child(
                                div()
                                    .font_buffer(cx)
                                    .text_size(px(10.0))
                                    .text_color(obj_color)
                                    .child(detail_text),
                            )
                    },
                ))
            })
            .when_some(
                mount_overlay,
                |el, (ra_deg, dec_deg, is_live, is_slewing, is_parked, sx, sy, on_screen, bw, bh)| {
                    let accent = if !is_live {
                        overlay_colors.mount_offline
                    } else if is_slewing {
                        overlay_colors.mount_slewing
                    } else if is_parked {
                        overlay_colors.mount_parked
                    } else {
                        overlay_colors.mount_live
                    };
                    let badge_text = if !is_live {
                        "Mount (last)"
                    } else if is_slewing {
                        "NEQ6 (Slewing)"
                    } else if is_parked {
                        "NEQ6 (Parked)"
                    } else {
                        "NEQ6"
                    };
                    let (ra_fmt, dec_fmt) = status_bar::format_radec(ra_deg, dec_deg);
                    let tip = match active_resolved_train.as_ref() {
                        Some(tr) => format!(
                            "{badge_text} · {} ({ra_fmt}, {dec_fmt}), click to center",
                            tr.train_name
                        ),
                        None => format!("{badge_text} ({ra_fmt}, {dec_fmt}), click to center"),
                    };

                    if on_screen {
                        let opacity = if is_live { 0.95 } else { 0.62 };
                        if let Some(resolved) = active_resolved_train.as_ref() {
                            let v_icrs = canonical_spherical_to_cartesian(
                                Angle::from_degrees(ra_deg),
                                Angle::from_degrees(dec_deg),
                            )
                            .normalize_or_zero();
                            let fwd_cam =
                                (self.latest_view_info.camera_to_icrs.transpose() * v_icrs)
                                    .normalize_or_zero();
                            let (fwd_cam, right_cam, up_cam) = sky_aligned_frame_cam(
                                &self.latest_view_info,
                                fwd_cam,
                                resolved.mount_type,
                            );
                            let hit_d = 24.0_f32;

                            let overlay_canvas = match &resolved.receiver {
                                ResolvedReceiver::Camera {
                                    fov_width_deg,
                                    fov_height_deg,
                                    rotation_deg,
                                    ..
                                } => {
                                    let edges = project_camera_fov_edges(
                                        &self.latest_view_info,
                                        fwd_cam,
                                        right_cam,
                                        up_cam,
                                        *fov_width_deg,
                                        *fov_height_deg,
                                        *rotation_deg,
                                        bw,
                                        bh,
                                    );
                                    let rot_deg = *rotation_deg;
                                    gpui::canvas(
                                        |_bounds, _window, _cx| {},
                                        move |bounds, (), window, _cx| {
                                            paint_camera_fov_overlay(
                                                bounds,
                                                &edges,
                                                (sx, sy),
                                                (right_cam.x, right_cam.y),
                                                (up_cam.x, up_cam.y),
                                                rot_deg,
                                                accent,
                                                opacity,
                                                window,
                                            );
                                        },
                                    )
                                    .size_full()
                                    .absolute()
                                    .top_0()
                                    .left_0()
                                    .into_any_element()
                                }
                                ResolvedReceiver::Eyepiece { true_fov_deg, .. } => {
                                    let ring = project_eyepiece_fov_ring(
                                        &self.latest_view_info,
                                        fwd_cam,
                                        right_cam,
                                        up_cam,
                                        *true_fov_deg,
                                        bw,
                                        bh,
                                    );
                                    gpui::canvas(
                                        |_bounds, _window, _cx| {},
                                        move |bounds, (), window, _cx| {
                                            paint_eyepiece_fov_overlay(
                                                bounds,
                                                &ring,
                                                (sx, sy),
                                                (right_cam.x, right_cam.y),
                                                (up_cam.x, up_cam.y),
                                                accent,
                                                opacity,
                                                window,
                                            );
                                        },
                                    )
                                    .size_full()
                                    .absolute()
                                    .top_0()
                                    .left_0()
                                    .into_any_element()
                                }
                            };

                            el.child(overlay_canvas).child(
                                div()
                                    .id("planetarium_mount_reticle")
                                    .absolute()
                                    .left(px(sx as f32 - hit_d * 0.5))
                                    .top(px(sy as f32 - hit_d * 0.5))
                                    .w(px(hit_d))
                                    .h(px(hit_d))
                                    .cursor_pointer()
                                    .tooltip(Tooltip::text(tip))
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation();
                                    })
                                    .on_click(cx.listener(move |this, _event, _window, cx| {
                                        this.follow_mount(ra_deg, dec_deg, cx);
                                    })),
                            )
                        } else {
                            let ring_d = 26.0_f32;
                            let tick_len = 7.0_f32;
                            let tick_gap = 5.0_f32;
                            let half_box = (ring_d * 0.5).max(tick_gap + tick_len);
                            let box_d = half_box * 2.0;

                            el.child(
                                div()
                                    .id("planetarium_mount_reticle")
                                    .absolute()
                                    .left(px(sx as f32 - half_box))
                                    .top(px(sy as f32 - half_box))
                                    .w(px(box_d))
                                    .h(px(box_d))
                                    .cursor_pointer()
                                    .tooltip(Tooltip::text(tip))
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation();
                                    })
                                    .on_click(cx.listener(move |this, _event, _window, cx| {
                                        this.follow_mount(ra_deg, dec_deg, cx);
                                    }))
                                    .child(
                                        div()
                                            .absolute()
                                            .left(px(half_box - ring_d * 0.5))
                                            .top(px(half_box - ring_d * 0.5))
                                            .w(px(ring_d))
                                            .h(px(ring_d))
                                            .rounded_full()
                                            .border_1()
                                            .border_color(accent.opacity(opacity)),
                                    )
                                    // 4 crisp crosshair ticks
                                    .child(
                                        div()
                                            .absolute()
                                            .left(px(half_box - 0.5))
                                            .top(px(half_box - tick_gap - tick_len))
                                            .w(px(1.5))
                                            .h(px(tick_len))
                                            .bg(accent.opacity(opacity)),
                                    )
                                    .child(
                                        div()
                                            .absolute()
                                            .left(px(half_box - 0.5))
                                            .top(px(half_box + tick_gap))
                                            .w(px(1.5))
                                            .h(px(tick_len))
                                            .bg(accent.opacity(opacity)),
                                    )
                                    .child(
                                        div()
                                            .absolute()
                                            .left(px(half_box - tick_gap - tick_len))
                                            .top(px(half_box - 0.5))
                                            .w(px(tick_len))
                                            .h(px(1.5))
                                            .bg(accent.opacity(opacity)),
                                    )
                                    .child(
                                        div()
                                            .absolute()
                                            .left(px(half_box + tick_gap))
                                            .top(px(half_box - 0.5))
                                            .w(px(tick_len))
                                            .h(px(1.5))
                                            .bg(accent.opacity(opacity)),
                                    ),
                            )
                        }
                    } else {
                        // Subtle, borderless directional chevron arrow along the viewport margin
                        let cx_mid = bw * 0.5;
                        let cy_mid = bh * 0.5;
                        let dx = sx - cx_mid;
                        let dy = sy - cy_mid;
                        let margin = 20.0_f64;
                        let half_w = (cx_mid - margin).max(10.0);
                        let half_h = (cy_mid - margin).max(10.0);
                        let scale = (dx.abs() / half_w).max(dy.abs() / half_h).max(1.0);
                        let arrow_cx = (cx_mid + dx / scale).clamp(margin, (bw - margin).max(margin));
                        let arrow_cy = (cy_mid + dy / scale).clamp(margin, (bh - margin).max(margin));
                        let angle = (dy as f32).atan2(dx as f32);
                        let hit_size = 24.0_f32;
                        let arrow_color = accent.opacity(if is_live { 0.78 } else { 0.42 });

                        el.child(
                            div()
                                .id("planetarium_mount_edge_arrow")
                                .absolute()
                                .left(px(arrow_cx as f32 - hit_size * 0.5))
                                .top(px(arrow_cy as f32 - hit_size * 0.5))
                                .w(px(hit_size))
                                .h(px(hit_size))
                                .cursor_pointer()
                                .tooltip(Tooltip::text(tip))
                                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                    cx.stop_propagation();
                                })
                                .on_click(cx.listener(move |this, _event, _window, cx| {
                                    this.follow_mount(ra_deg, dec_deg, cx);
                                }))
                                .child(
                                    gpui::canvas(
                                        |_bounds, _window, _cx| {},
                                        move |bounds, (), window, _cx| {
                                            paint_directional_mount_arrow(
                                                bounds,
                                                angle,
                                                arrow_color,
                                                window,
                                            );
                                        },
                                    )
                                    .size_full(),
                                ),
                        )
                    }
                },
            )
            .when_some(
                selected_overlay,
                |el, (srgb, sx, sy, inner_d, outer_d, ring_fade)| {
                    let star_color: Hsla = Rgba {
                        r: srgb[0],
                        g: srgb[1],
                        b: srgb[2],
                        a: 1.0,
                    }
                    .into();
                    el.child(
                        div()
                            .absolute()
                            .left(px((sx - outer_d * 0.5) as f32))
                            .top(px((sy - outer_d * 0.5) as f32))
                            .w(px(outer_d as f32))
                            .h(px(outer_d as f32))
                            .rounded_full()
                            .border_1()
                            .border_color(star_color.opacity(0.92 * ring_fade)),
                    )
                    .child(
                        div()
                            .absolute()
                            .left(px((sx - inner_d * 0.5) as f32))
                            .top(px((sy - inner_d * 0.5) as f32))
                            .w(px(inner_d as f32))
                            .h(px(inner_d as f32))
                            .rounded_full()
                            .border_1()
                            .border_color(star_color.opacity(0.45 * ring_fade)),
                    )
                },
            )
            .when_some(
                hovered_overlay,
                |el,
                 (
                    hovered_id,
                    srgb,
                    badge_label,
                    title,
                    reticle_x,
                    reticle_y,
                    reticle_d,
                    anchor_right,
                    anchor_x,
                    pill_y,
                )| {
                    let star_color: Hsla = Rgba {
                        r: srgb[0],
                        g: srgb[1],
                        b: srgb[2],
                        a: 1.0,
                    }
                    .into();
                    let show_hover_reticle = selected_target_id != Some(hovered_id);

                    let preview = h_flex()
                        .absolute()
                        .top(px(pill_y as f32))
                        .when(anchor_right, |el| el.right(px(anchor_x as f32)))
                        .when(!anchor_right, |el| el.left(px(anchor_x as f32)))
                        .max_w(px(240.0))
                        .items_center()
                        .gap_1p5()
                        .px_2()
                        .py_1()
                        .rounded_md()
                        .bg(popover_bg)
                        .border_1()
                        .border_color(popover_border)
                        .shadow_lg()
                        .child(
                            div()
                                .size(px(7.0))
                                .rounded_full()
                                .flex_none()
                                .bg(star_color),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .text_size(px(12.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(text_color)
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .child(title),
                        )
                        .child(
                            div()
                                .flex_none()
                                .text_size(px(11.0))
                                .text_color(muted_text)
                                .child("·"),
                        )
                        .child(
                            div()
                                .flex_none()
                                .font_buffer(cx)
                                .text_size(px(11.0))
                                .text_color(star_color)
                                .child(badge_label),
                        );

                    el.when(show_hover_reticle, |el| {
                        el.child(
                            div()
                                .absolute()
                                .left(px(reticle_x as f32))
                                .top(px(reticle_y as f32))
                                .w(px(reticle_d as f32))
                                .h(px(reticle_d as f32))
                                .rounded_full()
                                .border_1()
                                .border_color(star_color.opacity(0.85)),
                        )
                    })
                    .child(preview)
                },
            )
            .when_some(startup_overlay, |el, (backdrop_img, scrim_alpha, badge_alpha)| {
                el.child(
                    div()
                        .size_full()
                        .absolute()
                        .top_0()
                        .left_0()
                        .opacity(scrim_alpha)
                        .child(
                            gpui::canvas(
                                |_bounds, _window, _cx| {},
                                move |bounds, (), window, _cx| {
                                    let _ = window.paint_image(
                                        bounds,
                                        bounds,
                                        Corners::default(),
                                        backdrop_img,
                                        0,
                                        false,
                                    );
                                },
                            )
                            .size_full(),
                        ),
                )
                .when(badge_alpha > 0.01, |el| {
                    el.child(
                        div()
                            .size_full()
                            .absolute()
                            .top_0()
                            .left_0()
                            .flex()
                            .items_center()
                            .justify_center()
                            .opacity(badge_alpha)
                            .child(startup_loading_badge()),
                    )
                })
            })
            .child(
                v_flex()
                    .id("planetarium_overlay_controls")
                    .absolute()
                    .top_3()
                    .right_3()
                    .items_end()
                    .gap_1p5()
                    .on_mouse_down_out(cx.listener(|this, _event, _window, cx| {
                        if this.active_opacity_layer.is_some()
                            && !this.opacity_slider.read(cx).is_dragging()
                        {
                            this.active_opacity_layer = None;
                            cx.notify();
                        }
                    }))
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1p5()
                            .child(sky_pill)
                            .child(overlay_pill)
                            .child(
                                h_flex()
                                    .id("coord_mode_switch")
                                    .items_center()
                                    .gap_0p5()
                                    .p_0p5()
                                    .rounded_full()
                                    .bg(pill_bg)
                                    .border_1()
                                    .border_color(pill_border)
                                    .shadow_sm()
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation();
                                    })
                                    .on_mouse_down(MouseButton::Right, |_, _, cx| {
                                        cx.stop_propagation();
                                    })
                                    .on_scroll_wheel(|_, _, cx| cx.stop_propagation())
                                    .on_mouse_move(|_, _, cx| cx.stop_propagation())
                                    .on_hover(cx.listener(|this, hovered: &bool, _window, cx| {
                                        if *hovered {
                                            this.cursor_position = None;
                                            this.sync_status_bar(cx);
                                            this.clear_hovered_star(cx);
                                        }
                                    }))
                                    .children(coord_options.into_iter().map(
                                        |(mode, id, icon, tip)| {
                                            let is_active = view_mode == mode;
                                            div()
                                                .id(id)
                                                .w(px(26.0))
                                                .h(px(22.0))
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .rounded_full()
                                                .cursor_pointer()
                                                .when(is_active, |el| el.bg(active_bg))
                                                .when(!is_active, |el| el.hover(|s| s.bg(hover_bg)))
                                                .tooltip(Tooltip::text(tip))
                                                .on_click(cx.listener(
                                                    move |this, _event, _window, cx| {
                                                        this.set_view_mode(mode, cx);
                                                    },
                                                ))
                                                .child(
                                                    svg()
                                                        .data(icon)
                                                        .size(px(14.0))
                                                        .flex_none()
                                                        .text_color(if is_active {
                                                            active_icon
                                                        } else {
                                                            muted_icon
                                                        }),
                                                )
                                        },
                                    )),
                            ),
                    )
                    .when_some(
                        active_popover_state,
                        |el, (layer, is_enabled, stored_pct)| {
                            let value_label = if is_enabled {
                                format!("{stored_pct:.0}%")
                            } else {
                                "Off".to_string()
                            };

                            el.child(
                                v_flex()
                                    .id("quick_layer_opacity_popover")
                                    .w(px(212.0))
                                    .px_3()
                                    .py_2()
                                    .gap_1p5()
                                    .rounded_lg()
                                    .bg(popover_bg)
                                    .border_1()
                                    .border_color(popover_border)
                                    .shadow_lg()
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation();
                                    })
                                    .on_mouse_down(MouseButton::Right, |_, _, cx| {
                                        cx.stop_propagation();
                                    })
                                    .on_scroll_wheel(|_, _, cx| cx.stop_propagation())
                                    .on_mouse_move(|_, _, cx| cx.stop_propagation())
                                    .on_hover(cx.listener(|this, hovered: &bool, _window, cx| {
                                        if *hovered {
                                            this.cursor_position = None;
                                            this.sync_status_bar(cx);
                                            this.clear_hovered_star(cx);
                                        }
                                    }))
                                    .child(
                                        h_flex()
                                            .items_center()
                                            .justify_between()
                                            .gap_2()
                                            .child(
                                                h_flex()
                                                    .items_center()
                                                    .gap_1p5()
                                                    .child(
                                                        svg()
                                                            .data(layer.icon())
                                                            .size(px(13.0))
                                                            .flex_none()
                                                            .text_color(if is_enabled {
                                                                layer.active_icon_color(text_color)
                                                            } else {
                                                                muted_text
                                                            }),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_size(px(12.0))
                                                            .text_color(text_color)
                                                            .child(layer.title()),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .font_buffer(cx)
                                                    .text_size(px(11.5))
                                                    .text_color(if is_enabled {
                                                        text_color
                                                    } else {
                                                        muted_text
                                                    })
                                                    .child(value_label),
                                            ),
                                    )
                                    .child(self.opacity_slider.clone()),
                            )
                        },
                    ),
            )
    }
}

/// Paints a crisp, minimal rotated chevron arrow pointing toward the off-screen mount position.
fn paint_directional_mount_arrow(
    bounds: Bounds<Pixels>,
    angle_rad: f32,
    color: Hsla,
    window: &mut Window,
) {
    let cx = f32::from(bounds.origin.x) + f32::from(bounds.size.width) * 0.5;
    let cy = f32::from(bounds.origin.y) + f32::from(bounds.size.height) * 0.5;
    let (sin_a, cos_a) = angle_rad.sin_cos();

    let rot = |lx: f32, ly: f32| -> Point<Pixels> {
        point(
            px(cx + lx * cos_a - ly * sin_a),
            px(cy + lx * sin_a + ly * cos_a),
        )
    };

    // Sleek open chevron arrowhead pointing along +X before rotation
    let mut path = gpui::PathBuilder::fill();
    path.move_to(rot(7.5, 0.0));
    path.line_to(rot(-5.0, -5.8));
    path.line_to(rot(-2.2, 0.0));
    path.line_to(rot(-5.0, 5.8));
    path.close();

    if let Ok(built) = path.build() {
        window.paint_path(built, color);
    }
}

/// Computes an orthonormal `(fwd_cam, right_cam, up_cam)` basis in camera space
/// aligned to Celestial North (Equatorial) or Zenith (Alt-Az) at `fwd_cam`.
fn sky_aligned_frame_cam(
    view_info: &PlanetariumViewInfo,
    fwd_cam: DVec3,
    mount_type: MountType,
) -> (DVec3, DVec3, DVec3) {
    let fwd = fwd_cam.normalize_or_zero();
    let ref_cam = match mount_type {
        MountType::Equatorial => view_info.camera_to_icrs.transpose() * DVec3::Z,
        MountType::AltAz => view_info.camera_to_topo.transpose() * DVec3::Z,
    };
    let up_raw = ref_cam - fwd * ref_cam.dot(fwd);
    let up_cam = if up_raw.length_squared() > 1e-8 {
        up_raw.normalize()
    } else {
        let fallback = if fwd.x.abs() < 0.9 {
            DVec3::X
        } else {
            DVec3::Y
        };
        (fallback - fwd * fallback.dot(fwd)).normalize()
    };
    let right_cam = up_cam.cross(fwd).normalize();
    (fwd, right_cam, up_cam)
}

/// Projects the 4 edges of a rectangular camera sensor FOV into logical viewport coordinates.
#[allow(clippy::too_many_arguments)]
fn project_camera_fov_edges(
    view_info: &PlanetariumViewInfo,
    fwd_cam: DVec3,
    right_cam: DVec3,
    up_cam: DVec3,
    fov_width_deg: f64,
    fov_height_deg: f64,
    rotation_deg: f64,
    bw: f64,
    bh: f64,
) -> [Vec<(f64, f64)>; 4] {
    let (sin_r, cos_r) = rotation_deg.to_radians().sin_cos();
    let r_rot = right_cam * cos_r + up_cam * sin_r;
    let u_rot = -right_cam * sin_r + up_cam * cos_r;

    let tx = (fov_width_deg.to_radians() * 0.5).tan();
    let ty = (fov_height_deg.to_radians() * 0.5).tan();

    let project_uv = |u: f64, v: f64| -> Option<(f64, f64)> {
        let v_cam = (fwd_cam + r_rot * (u * tx) + u_rot * (v * ty)).normalize();
        let (nx, ny) = view_info.projection.project_cam_dir(v_cam)?;
        Some(((nx * 0.5 + 0.5) * bw, (0.5 - ny * 0.5) * bh))
    };

    const STEPS: usize = 20;
    let mut edges: [Vec<(f64, f64)>; 4] = Default::default();
    let corners = [(-1.0, -1.0), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)];
    for edge_idx in 0..4 {
        let (u0, v0) = corners[edge_idx];
        let (u1, v1) = corners[(edge_idx + 1) % 4];
        for s in 0..=STEPS {
            let t = s as f64 / STEPS as f64;
            let u = u0 + (u1 - u0) * t;
            let v = v0 + (v1 - v0) * t;
            if let Some(pt) = project_uv(u, v) {
                edges[edge_idx].push(pt);
            }
        }
    }
    edges
}

/// Projects a circular eyepiece field stop into a closed logical-pixel polyline around `fwd_cam`.
#[allow(clippy::too_many_arguments)]
fn project_eyepiece_fov_ring(
    view_info: &PlanetariumViewInfo,
    fwd_cam: DVec3,
    right_cam: DVec3,
    up_cam: DVec3,
    true_fov_deg: f64,
    bw: f64,
    bh: f64,
) -> Vec<(f64, f64)> {
    let theta_rad = (true_fov_deg * 0.5).to_radians();
    if !theta_rad.is_finite() || theta_rad <= 0.0 || theta_rad >= std::f64::consts::PI * 0.95 {
        return Vec::new();
    }
    let (sin_t, cos_t) = theta_rad.sin_cos();
    const SEGS: usize = 96;
    let mut pts = Vec::with_capacity(SEGS + 1);
    for i in 0..=SEGS {
        let phi = (i as f64 / SEGS as f64) * std::f64::consts::TAU;
        let (sin_p, cos_p) = phi.sin_cos();
        let v_cam = (fwd_cam * cos_t + (right_cam * cos_p + up_cam * sin_p) * sin_t).normalize();
        if let Some((nx, ny)) = view_info.projection.project_cam_dir(v_cam) {
            pts.push(((nx * 0.5 + 0.5) * bw, (0.5 - ny * 0.5) * bh));
        }
    }
    pts
}

fn is_point_near_polyline(px: f64, py: f64, pts: &[(f64, f64)], threshold_px: f64) -> bool {
    let thresh2 = threshold_px * threshold_px;
    for pair in pts.windows(2) {
        let (x0, y0) = pair[0];
        let (x1, y1) = pair[1];
        let dx = x1 - x0;
        let dy = y1 - y0;
        let len2 = dx * dx + dy * dy;
        let t = if len2 > 1e-12 {
            (((px - x0) * dx + (py - y0) * dy) / len2).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let nx = x0 + t * dx;
        let ny = y0 + t * dy;
        let d2 = (px - nx) * (px - nx) + (py - ny) * (py - ny);
        if d2 <= thresh2 {
            return true;
        }
    }
    false
}

fn is_point_near_edges(px: f64, py: f64, edges: &[Vec<(f64, f64)>; 4], threshold_px: f64) -> bool {
    edges
        .iter()
        .any(|edge| is_point_near_polyline(px, py, edge, threshold_px))
}

#[allow(clippy::too_many_arguments)]
fn paint_camera_fov_overlay(
    bounds: Bounds<Pixels>,
    edges: &[Vec<(f64, f64)>; 4],
    center_px: (f64, f64),
    right_2d: (f64, f64),
    up_2d: (f64, f64),
    rotation_deg: f64,
    accent: Hsla,
    opacity: f32,
    window: &mut Window,
) {
    let ox = f32::from(bounds.origin.x);
    let oy = f32::from(bounds.origin.y);
    let cx = ox + center_px.0 as f32;
    let cy = oy + center_px.1 as f32;

    let halo_color = rgb(0x050811).alpha(0.55 * opacity);
    let stroke_color = accent.opacity(0.92 * opacity);

    for edge in edges {
        if edge.len() < 2 {
            continue;
        }
        let mut halo = gpui::PathBuilder::stroke(px(3.0));
        let mut line = gpui::PathBuilder::stroke(px(1.5));
        for (i, &(x, y)) in edge.iter().enumerate() {
            let pt = point(px(ox + x as f32), px(oy + y as f32));
            if i == 0 {
                halo.move_to(pt);
                line.move_to(pt);
            } else {
                halo.line_to(pt);
                line.line_to(pt);
            }
        }
        if let Ok(b) = halo.build() {
            window.paint_path(b, halo_color);
        }
        if let Ok(b) = line.build() {
            window.paint_path(b, stroke_color);
        }
    }

    // Subtle open center crosshair
    let (sin_r, cos_r) = rotation_deg.to_radians().sin_cos();
    let rx = (right_2d.0 * cos_r + up_2d.0 * sin_r) as f32;
    let ry = (right_2d.1 * cos_r + up_2d.1 * sin_r) as f32;
    let ux = (-right_2d.0 * sin_r + up_2d.0 * cos_r) as f32;
    let uy = (-right_2d.1 * sin_r + up_2d.1 * cos_r) as f32;

    let mut cross = gpui::PathBuilder::stroke(px(1.2));
    for (dx, dy) in [(rx, -ry), (-rx, ry), (ux, -uy), (-ux, uy)] {
        cross.move_to(point(px(cx + dx * 6.0), px(cy + dy * 6.0)));
        cross.line_to(point(px(cx + dx * 15.0), px(cy + dy * 15.0)));
    }
    if let Ok(b) = cross.build() {
        window.paint_path(b, accent.opacity(0.65 * opacity));
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_eyepiece_fov_overlay(
    bounds: Bounds<Pixels>,
    ring: &[(f64, f64)],
    center_px: (f64, f64),
    right_2d: (f64, f64),
    up_2d: (f64, f64),
    accent: Hsla,
    opacity: f32,
    window: &mut Window,
) {
    if ring.len() < 2 {
        return;
    }
    let ox = f32::from(bounds.origin.x);
    let oy = f32::from(bounds.origin.y);
    let cx = ox + center_px.0 as f32;
    let cy = oy + center_px.1 as f32;

    let mut halo = gpui::PathBuilder::stroke(px(3.0));
    let mut circle = gpui::PathBuilder::stroke(px(1.5));
    for (i, &(x, y)) in ring.iter().enumerate() {
        let pt = point(px(ox + x as f32), px(oy + y as f32));
        if i == 0 {
            halo.move_to(pt);
            circle.move_to(pt);
        } else {
            halo.line_to(pt);
            circle.line_to(pt);
        }
    }
    if let Ok(b) = halo.build() {
        window.paint_path(b, rgb(0x050811).alpha(0.55 * opacity));
    }
    if let Ok(b) = circle.build() {
        window.paint_path(b, accent.opacity(0.92 * opacity));
    }

    let r_approx = ring
        .first()
        .map_or(0.0, |&(x, y)| (x - center_px.0).hypot(y - center_px.1)) as f32;
    if r_approx >= 20.0 {
        let mut ticks = gpui::PathBuilder::stroke(px(1.3));
        for (dx, dy) in [
            (right_2d.0 as f32, -right_2d.1 as f32),
            (-right_2d.0 as f32, right_2d.1 as f32),
            (up_2d.0 as f32, -up_2d.1 as f32),
            (-up_2d.0 as f32, up_2d.1 as f32),
        ] {
            ticks.move_to(point(
                px(cx + dx * (r_approx - 7.0)),
                px(cy + dy * (r_approx - 7.0)),
            ));
            ticks.line_to(point(px(cx + dx * r_approx), px(cy + dy * r_approx)));
        }
        if let Ok(b) = ticks.build() {
            window.paint_path(b, accent.opacity(0.75 * opacity));
        }
    }
}

struct TrajectoryOverlay {
    srgb: [f32; 3],
    trajectory: Arc<DailyTrajectory>,
    view_info: PlanetariumViewInfo,
    proj_dims: (f64, f64),
    occlude_ground: bool,
    event_badges: Vec<(celestial::TrajectoryEventPoint, f64, f64)>,
    start_local_hour: f64,
    duration_hours: f64,
    is_faded: bool,
    opacity: f32,
}

#[derive(Clone, Copy)]
struct LayerVisibilityFlags {
    stars: bool,
    dso_opacity: f32,
    dso: bool,
    dso_show_messier: bool,
    dso_show_ngc: bool,
    solar_system: bool,
    trajectories_opacity: f32,
    trajectories: bool,
    occlude_ground: bool,
    occlude_custom_horizon: bool,
}

impl PlanetariumPanel {
    fn render_dso_labels(
        &self,
        flags: LayerVisibilityFlags,
        proj_size: Option<(f64, f64)>,
        selected_id: Option<SelectedObjectId>,
        hovered_id: Option<SelectedObjectId>,
        scale_factor: f64,
        cx: &App,
    ) -> AnyElement {
        if !flags.dso {
            return gpui::Empty.into_any_element();
        }
        let (Some((bw, bh)), Some(dso_index)) = (proj_size, self.dso_index.as_ref()) else {
            return gpui::Empty.into_any_element();
        };
        if bw <= 20.0 || bh <= 20.0 {
            return gpui::Empty.into_any_element();
        }

        let atmo_strength = cx
            .try_global::<GlobalSettings>()
            .map_or(1.0, |g| g.0.read(cx).effective_atmosphere_strength());
        let sun_alt_deg = celestial::solar::solar_altitude_deg(
            self.latest_view_info.observer.location,
            self.latest_view_info.observer.epoch,
        ) as f32;
        let fov_y_rad = self.latest_view_info.projection.fov_y.radians() as f32;
        let dso_params = DsoRenderParams::for_sky(
            sun_alt_deg,
            fov_y_rad,
            atmo_strength,
            flags.dso_show_messier,
            flags.dso_show_ngc,
        );
        let horizon_occluder = if flags.occlude_custom_horizon {
            self.active_horizon_profile.as_ref()
        } else {
            None
        };

        let labels = dso_index.visible_labels(
            &self.latest_view_info,
            (bw, bh),
            scale_factor,
            &dso_params,
            flags.occlude_ground,
            horizon_occluder,
            24,
        );
        if labels.is_empty() {
            return gpui::Empty.into_any_element();
        }

        let safe_scale = scale_factor.max(0.25);
        div()
            .size_full()
            .absolute()
            .top_0()
            .left_0()
            .children(labels.into_iter().filter_map(|label| {
                let dso_id = SelectedObjectId::Dso(label.catalog_index);
                if Some(dso_id) == selected_id || Some(dso_id) == hovered_id {
                    return None;
                }
                let alpha = (label.alpha * flags.dso_opacity).clamp(0.0, 1.0);
                if alpha <= 0.12 {
                    return None;
                }
                let sx = (label.screen_ndc[0] * 0.5 + 0.5) * bw;
                let sy = (0.5 - label.screen_ndc[1] * 0.5) * bh;
                let r_logical = (f64::from(label.rendered_radius_px) / safe_scale).min(48.0);
                let lx = (sx + r_logical + 5.0) as f32;
                let ly = (sy - 7.5) as f32;

                let label_color: Hsla = Rgba {
                    r: label.srgb[0],
                    g: label.srgb[1],
                    b: label.srgb[2],
                    a: (alpha * 0.92).min(0.95),
                }
                .into();

                Some(
                    div()
                        .id(("dso_label", label.catalog_index as usize))
                        .absolute()
                        .left(px(lx))
                        .top(px(ly))
                        .px_1()
                        .py(px(0.5))
                        .rounded_xs()
                        .bg(rgb(0x050811).alpha(0.42 * alpha))
                        .font_buffer(cx)
                        .text_size(px(10.5))
                        .text_color(label_color)
                        .whitespace_nowrap()
                        .child(label.text),
                )
            }))
            .into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn render_optical_train_overlay(
        &self,
        resolved: &ResolvedOpticalTrain,
        view_info: &PlanetariumViewInfo,
        proj_dims: (f64, f64),
        opacity: f32,
        accent: Hsla,
        cx: &App,
    ) -> AnyElement {
        let (bw, bh) = proj_dims;
        let colors = cx.theme().colors();
        let popover_bg = colors.elevated_surface_background.alpha(0.84);
        let popover_border = colors.border.alpha(0.75);
        let text_color = colors.text;

        let (fwd_cam, right_cam, up_cam) =
            sky_aligned_frame_cam(view_info, DVec3::Z, resolved.mount_type);
        let center_px = (bw * 0.5, bh * 0.5);
        let cursor_local = self.cursor_position.and_then(|pos| {
            let bounds = self.viewport_bounds.lock().ok().and_then(|g| *g)?;
            Some((
                f64::from(pos.x - bounds.origin.x),
                f64::from(pos.y - bounds.origin.y),
            ))
        });

        match &resolved.receiver {
            ResolvedReceiver::Camera {
                fov_width_deg,
                fov_height_deg,
                rotation_deg,
                ..
            } => {
                let edges = project_camera_fov_edges(
                    view_info,
                    fwd_cam,
                    right_cam,
                    up_cam,
                    *fov_width_deg,
                    *fov_height_deg,
                    *rotation_deg,
                    bw,
                    bh,
                );
                let hovered_pos = cursor_local
                    .filter(|&(cx_px, cy_px)| is_point_near_edges(cx_px, cy_px, &edges, 8.0));

                let rot_deg = *rotation_deg;
                div()
                    .size_full()
                    .absolute()
                    .top_0()
                    .left_0()
                    .child(
                        gpui::canvas(
                            |_bounds, _window, _cx| {},
                            move |bounds, (), window, _cx| {
                                paint_camera_fov_overlay(
                                    bounds,
                                    &edges,
                                    center_px,
                                    (right_cam.x, right_cam.y),
                                    (up_cam.x, up_cam.y),
                                    rot_deg,
                                    accent,
                                    opacity,
                                    window,
                                );
                            },
                        )
                        .size_full(),
                    )
                    .when_some(hovered_pos, |el, (cx_px, cy_px)| {
                        el.child(
                            h_flex()
                                .absolute()
                                .left(px((cx_px + 12.0).clamp(12.0, (bw - 220.0).max(12.0)) as f32))
                                .top(px((cy_px - 26.0).clamp(12.0, (bh - 34.0).max(12.0)) as f32))
                                .items_center()
                                .gap_1p5()
                                .px_2()
                                .py_0p5()
                                .rounded_md()
                                .bg(popover_bg)
                                .border_1()
                                .border_color(popover_border)
                                .opacity(opacity)
                                .child(div().size(px(6.0)).rounded_full().flex_none().bg(accent))
                                .child(
                                    div()
                                        .font_buffer(cx)
                                        .text_size(px(10.5))
                                        .text_color(text_color)
                                        .whitespace_nowrap()
                                        .child(resolved.train_name.clone()),
                                ),
                        )
                    })
                    .into_any_element()
            }
            ResolvedReceiver::Eyepiece { true_fov_deg, .. } => {
                let ring = project_eyepiece_fov_ring(
                    view_info,
                    fwd_cam,
                    right_cam,
                    up_cam,
                    *true_fov_deg,
                    bw,
                    bh,
                );
                if ring.len() < 2 {
                    return gpui::Empty.into_any_element();
                }
                let hovered_pos = cursor_local
                    .filter(|&(cx_px, cy_px)| is_point_near_polyline(cx_px, cy_px, &ring, 8.0));

                div()
                    .size_full()
                    .absolute()
                    .top_0()
                    .left_0()
                    .child(
                        gpui::canvas(
                            |_bounds, _window, _cx| {},
                            move |bounds, (), window, _cx| {
                                paint_eyepiece_fov_overlay(
                                    bounds,
                                    &ring,
                                    center_px,
                                    (right_cam.x, right_cam.y),
                                    (up_cam.x, up_cam.y),
                                    accent,
                                    opacity,
                                    window,
                                );
                            },
                        )
                        .size_full(),
                    )
                    .when_some(hovered_pos, |el, (cx_px, cy_px)| {
                        el.child(
                            h_flex()
                                .absolute()
                                .left(px((cx_px + 12.0).clamp(12.0, (bw - 220.0).max(12.0)) as f32))
                                .top(px((cy_px - 26.0).clamp(12.0, (bh - 34.0).max(12.0)) as f32))
                                .items_center()
                                .gap_1p5()
                                .px_2()
                                .py_0p5()
                                .rounded_md()
                                .bg(popover_bg)
                                .border_1()
                                .border_color(popover_border)
                                .opacity(opacity)
                                .child(div().size(px(6.0)).rounded_full().flex_none().bg(accent))
                                .child(
                                    div()
                                        .font_buffer(cx)
                                        .text_size(px(10.5))
                                        .text_color(text_color)
                                        .whitespace_nowrap()
                                        .child(resolved.train_name.clone()),
                                ),
                        )
                    })
                    .into_any_element()
            }
        }
    }

    fn follow_mount(&mut self, ra_deg: f64, dec_deg: f64, cx: &mut Context<Self>) {
        self.is_following_mount = true;
        self.bridge
            .track_target(Some(TrackingTarget::equatorial_deg(ra_deg, dec_deg)));
        cx.notify();
    }

    fn update_mount_target_radec(&mut self, next: Option<(f64, f64)>, cx: &mut Context<Self>) {
        self.mount_target_radec = next;
        let Some((tgt_ra, tgt_dec)) = next else {
            self.mount_filtered_radec = None;
            self.mount_filter_task = None;
            self.is_following_mount = false;
            return;
        };
        let Some((cur_ra, cur_dec)) = self.mount_filtered_radec else {
            self.mount_filtered_radec = Some((tgt_ra, tgt_dec));
            if self.is_following_mount {
                self.bridge
                    .track_target(Some(TrackingTarget::equatorial_deg(tgt_ra, tgt_dec)));
            }
            return;
        };
        let dra = ((tgt_ra - cur_ra) + 180.0).rem_euclid(360.0) - 180.0;
        let ddec = tgt_dec - cur_dec;
        if dra.abs().max(ddec.abs()) <= 0.002 {
            self.mount_filtered_radec = Some((tgt_ra, tgt_dec));
            if self.is_following_mount {
                self.bridge
                    .track_target(Some(TrackingTarget::equatorial_deg(tgt_ra, tgt_dec)));
            }
            return;
        }
        if self.mount_filter_task.is_some() {
            return;
        }
        self.mount_filter_task = Some(cx.spawn(async move |this, cx| {
            const DT_SECS: f64 = 0.016;
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(16))
                    .await;
                let keep_going = this
                    .update(cx, |panel, cx| {
                        let (Some((mut cur_ra, mut cur_dec)), Some((tgt_ra, tgt_dec))) =
                            (panel.mount_filtered_radec, panel.mount_target_radec)
                        else {
                            panel.mount_filter_task = None;
                            return false;
                        };
                        let still_moving = mount_viewer::step_angular_lowpass(
                            &mut cur_ra,
                            &mut cur_dec,
                            tgt_ra,
                            tgt_dec,
                            DT_SECS,
                        );
                        panel.mount_filtered_radec = Some((cur_ra, cur_dec));
                        if !still_moving {
                            panel.mount_filter_task = None;
                        }
                        if panel.is_following_mount {
                            panel
                                .bridge
                                .track_target(Some(TrackingTarget::equatorial_deg(
                                    cur_ra, cur_dec,
                                )));
                        }
                        // Avoid waking Explore panel while the Mount workspace owns the viewport.
                        if !panel.bridge.is_mount_camera_active() {
                            cx.notify();
                        }
                        still_moving
                    })
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
        }));
    }
}

impl Focusable for PlanetariumPanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

/// Interpolates a topocentric unit direction and horizon visibility along sorted trajectory
/// samples at an exact window-relative `offset_hour`.
fn sample_trajectory_at_offset(
    samples: &[TrajectorySample],
    offset_hour: f64,
) -> Option<(DVec3, bool)> {
    if samples.is_empty() {
        return None;
    }
    let idx = samples.partition_point(|s| s.hour < offset_hour);
    if idx == 0 {
        let s = &samples[0];
        return ((s.hour - offset_hour).abs() <= 1e-3).then_some((s.topo_enu, s.above_horizon));
    }
    if idx >= samples.len() {
        let s = samples.last()?;
        return ((offset_hour - s.hour).abs() <= 1e-3).then_some((s.topo_enu, s.above_horizon));
    }
    let s0 = &samples[idx - 1];
    let s1 = &samples[idx];
    let span = s1.hour - s0.hour;
    if span <= 1e-9 {
        return Some((s1.topo_enu, s1.above_horizon));
    }
    let t = ((offset_hour - s0.hour) / span).clamp(0.0, 1.0);
    let topo_enu = s0.topo_enu.lerp(s1.topo_enu, t).normalize_or_zero();
    let above_horizon = if s0.above_horizon == s1.above_horizon || t < 0.5 {
        s0.above_horizon
    } else {
        s1.above_horizon
    };
    Some((topo_enu, above_horizon))
}

#[allow(clippy::too_many_arguments)]
fn paint_planetarium_trajectory(
    bounds: Bounds<Pixels>,
    trajectory: &DailyTrajectory,
    view_info: &PlanetariumViewInfo,
    event_badges: &[(celestial::TrajectoryEventPoint, f64, f64)],
    obj_rgb: Rgba,
    occlude_ground: bool,
    start_local_hour: f64,
    duration_hours: f64,
    is_faded: bool,
    opacity: f32,
    window: &mut Window,
) {
    let opacity = opacity.clamp(0.0, 1.0);
    let width = f32::from(bounds.size.width);
    let height = f32::from(bounds.size.height);
    if width <= 2.0 || height <= 2.0 || trajectory.samples.len() < 2 || opacity <= 1e-4 {
        return;
    }

    let origin_x = f32::from(bounds.origin.x);
    let origin_y = f32::from(bounds.origin.y);
    let bw = f64::from(width);
    let bh = f64::from(height);
    let crisp_color = lerp_rgba(obj_rgb, rgb(0xffffff), 0.22).alpha(0.88);

    // 1. Hourly time tick marks anchored to exact integer local clock hours so dots stay
    //    stationary as the current time of day advances (faded near window ends when faded).
    let first_hour = (start_local_hour - 1e-6).ceil() as i32;
    let last_hour = (start_local_hour + duration_hours + 1e-6).floor() as i32;
    for h in first_hour..=last_hour {
        let offset_h = (f64::from(h) - start_local_hour).clamp(0.0, duration_hours);
        if !is_faded && offset_h >= duration_hours - 1e-3 {
            continue;
        }
        let fade = trajectory_edge_fade(offset_h, duration_hours, is_faded);
        if fade <= 0.08 {
            continue;
        }
        let Some((topo_enu, above_horizon)) =
            sample_trajectory_at_offset(&trajectory.samples, offset_h)
        else {
            continue;
        };
        if !above_horizon && occlude_ground {
            continue;
        }
        let Some((nx, ny)) = view_info.project_topo_to_ndc(topo_enu) else {
            continue;
        };
        if nx.abs() > 1.05 || ny.abs() > 1.05 {
            continue;
        }
        let pt = point(
            px(origin_x + ((nx * 0.5 + 0.5) * bw) as f32),
            px(origin_y + ((0.5 - ny * 0.5) * bh) as f32),
        );
        let h_int = h.rem_euclid(24) as u32;
        let r = if h_int.is_multiple_of(6) { 2.7 } else { 1.8 };
        let base_fill = if above_horizon {
            crisp_color
        } else {
            obj_rgb.alpha(0.35)
        };
        let fill_color = Rgba {
            a: base_fill.a * fade * opacity,
            ..base_fill
        };
        let tick_halo = rgb(0x050811).alpha(0.75 * fade * opacity);
        paint_disc(window, pt, r, fill_color, 0.9, tick_halo);
    }

    // 2. Notable event point markers (Transit, Rise, Set, Lower Culmination)
    let dark_ring = rgb(0x060a14);
    let bright_ring = rgb(0xf4f8ff);
    let crisp_event = Rgba {
        a: crisp_color.a * opacity,
        ..crisp_color
    };
    for &(event, sx, sy) in event_badges {
        let pt = point(px(origin_x + sx as f32), px(origin_y + sy as f32));
        match event.kind {
            TrajectoryPointKind::Transit => {
                paint_disc(
                    window,
                    pt,
                    5.0,
                    bright_ring.alpha(0.95 * opacity),
                    1.4,
                    dark_ring.alpha(0.88 * opacity),
                );
                paint_disc(
                    window,
                    pt,
                    3.2,
                    obj_rgb.alpha(opacity),
                    0.0,
                    dark_ring.alpha(0.0),
                );
            }
            TrajectoryPointKind::Rise | TrajectoryPointKind::Set => {
                paint_disc(
                    window,
                    pt,
                    4.1,
                    crisp_event,
                    1.3,
                    dark_ring.alpha(0.85 * opacity),
                );
                paint_disc(
                    window,
                    pt,
                    2.2,
                    dark_ring.alpha(0.9 * opacity),
                    0.0,
                    dark_ring.alpha(0.0),
                );
            }
            TrajectoryPointKind::LowerTransit => {
                paint_disc(
                    window,
                    pt,
                    3.7,
                    obj_rgb.alpha(0.85 * opacity),
                    1.3,
                    dark_ring.alpha(0.82 * opacity),
                );
                paint_disc(
                    window,
                    pt,
                    1.9,
                    bright_ring.alpha(0.9 * opacity),
                    0.0,
                    dark_ring.alpha(0.0),
                );
            }
        }
    }
}

impl Panel for PlanetariumPanel {
    fn persistent_name() -> &'static str {
        "planetarium_panel"
    }

    fn title(&self, _cx: &App) -> gpui::SharedString {
        "Planetarium".into()
    }

    fn position(&self, _cx: &App) -> workspace::dock::DockPosition {
        DockPosition::Center
    }

    fn is_enabled_in_workspace(&self, kind: WorkspaceKind, _cx: &App) -> bool {
        matches!(kind, WorkspaceKind::Explore)
    }
}

impl Drop for PlanetariumPanel {
    fn drop(&mut self) {
        self.cached_texture = None;
        self.bridge.shutdown();
        if let Some(handle) = self.renderer_handle.take() {
            if let Err(e) = handle.join() {
                tracing::error!("Failed to join PlanetariumRenderer thread: {e:?}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use celestial::SolarSystemBody;

    #[test]
    fn solar_system_hourly_dot_position_is_invariant_across_time_of_day() {
        let paris = GeodeticPosition::from_degrees(48.8566, 2.3522, 35.0);
        let midnight = 1_718_928_000.0_f64; // 2024-06-21 00:00:00 UTC
        let target_hour = 13.0_f64;

        let mut dirs = Vec::new();
        for minute_offset in [0_i64, 1, 2, 3, 5, 7, 11, 29] {
            let start_local_hour = 6.0 + minute_offset as f64 / 60.0;
            let start_secs = midnight + start_local_hour * 3600.0;
            let traj = compute_solar_system_window_trajectory(
                paris,
                start_secs,
                SOLAR_SYSTEM_TRAJ_DURATION_HOURS,
                SolarSystemBody::Sun,
                None,
                121,
            );
            let offset_h = target_hour - start_local_hour;
            let (dir, above) = sample_trajectory_at_offset(&traj.samples, offset_h)
                .expect("target integer hour should sample cleanly");
            assert!(above, "Sun at 13:00 in Paris should be above horizon");
            dirs.push(dir);
        }

        let reference = dirs[0];
        for dir in &dirs[1..] {
            let angular_err_arcsec =
                reference.dot(*dir).clamp(-1.0, 1.0).acos().to_degrees() * 3600.0;
            assert!(
                angular_err_arcsec < 1.0,
                "hourly dot jittered by {angular_err_arcsec:.3}\" across window shifts"
            );
        }
    }

    #[test]
    fn selection_ring_fades_out_when_object_exceeds_max_radius() {
        assert_eq!(selection_ring_fade(10.0), 1.0);
        assert_eq!(selection_ring_fade(43.0), 1.0);
        let mid = selection_ring_fade(51.0);
        assert!(
            mid > 0.0 && mid < 1.0,
            "expected partial fade at 51px, got {mid}"
        );
        assert_eq!(selection_ring_fade(60.0), 0.0);
        assert_eq!(selection_ring_fade(200.0), 0.0);
    }

    #[test]
    fn ease_out_cubic_and_linear_to_srgb_curves() {
        assert_eq!(ease_out_cubic(-0.5), 0.0);
        assert_eq!(ease_out_cubic(0.0), 0.0);
        assert!((ease_out_cubic(0.5) - 0.875).abs() < 1e-6);
        assert_eq!(ease_out_cubic(1.0), 1.0);
        assert_eq!(ease_out_cubic(2.0), 1.0);

        assert_eq!(linear_to_srgb(-0.1), 0.0);
        assert_eq!(linear_to_srgb(0.0), 0.0);
        assert!((linear_to_srgb(0.001) - 0.012_92).abs() < 1e-6);
        assert!((linear_to_srgb(0.5) - 0.735_357).abs() < 1e-4);
        assert!((linear_to_srgb(1.0) - 1.0).abs() < 1e-6);
    }

    #[test]
    fn rasterize_startup_sky_backdrop_reflects_day_and_night_conditions() {
        let day_img = rasterize_startup_sky_backdrop(64, 48, DVec3::new(0.0, 0.5, 0.866), 1.0, 1.0);
        let day_bytes = day_img.as_bytes(0).expect("frame 0 bytes");
        assert_eq!(day_bytes.len(), 64 * 48 * 4);
        // Center pixel looks near zenith during daytime: sky blue has B > R and opaque alpha.
        let center_idx = ((24 * 64 + 32) * 4) as usize;
        assert!(
            day_bytes[center_idx] > day_bytes[center_idx + 2],
            "daytime zenith should be sky blue (B={}, R={})",
            day_bytes[center_idx],
            day_bytes[center_idx + 2]
        );
        assert_eq!(day_bytes[center_idx + 3], 255);

        let night_img =
            rasterize_startup_sky_backdrop(64, 48, DVec3::new(0.0, 0.8, -0.6), 1.0, 1.0);
        let night_bytes = night_img.as_bytes(0).expect("frame 0 bytes");
        assert!(night_bytes[center_idx] < day_bytes[center_idx]);
        assert_eq!(night_bytes[center_idx + 3], 255);
    }

    #[test]
    fn optical_train_fov_projection_matches_exact_angular_size() {
        let cam_fov_y_deg = 10.0_f64;
        let aspect = 1.6_f32;
        let view_info = PlanetariumViewInfo {
            fov_deg: cam_fov_y_deg,
            projection: celestial::projection::CameraProjection::for_fov(
                cam_fov_y_deg.to_radians(),
                aspect,
            ),
            ..PlanetariumViewInfo::default()
        };

        let bw = 1600.0;
        let bh = 1000.0;
        let edges = project_camera_fov_edges(
            &view_info,
            DVec3::Z,
            DVec3::X,
            DVec3::Y,
            2.6613,
            1.7784,
            0.0,
            bw,
            bh,
        );
        let top_y = edges[2][0].1;
        let bottom_y = edges[0][0].1;
        let expected_half_h = ((1.7784_f64 * 0.5).to_radians().tan()
            / (cam_fov_y_deg * 0.5).to_radians().tan())
            * (bh * 0.5);
        assert!(((bottom_y - top_y) * 0.5 - expected_half_h).abs() < 0.5);

        let ring =
            project_eyepiece_fov_ring(&view_info, DVec3::Z, DVec3::X, DVec3::Y, 2.7083, bw, bh);
        let r_ep = (ring[0].0 - bw * 0.5).hypot(ring[0].1 - bh * 0.5);
        let expected_r = ((2.7083_f64 * 0.5).to_radians().tan()
            / (cam_fov_y_deg * 0.5).to_radians().tan())
            * (bh * 0.5);
        assert!((r_ep - expected_r).abs() < 0.5);

        assert!(is_point_near_edges(
            edges[0][0].0,
            edges[0][0].1 + 3.0,
            &edges,
            8.0
        ));
        assert!(!is_point_near_edges(bw * 0.5, bh * 0.5, &edges, 8.0));
        assert!(is_point_near_polyline(
            bw * 0.5 + r_ep,
            bh * 0.5,
            &ring,
            8.0
        ));
        assert!(!is_point_near_polyline(bw * 0.5, bh * 0.5, &ring, 8.0));

        // Off-center sky direction (tilted 2° right) projects centered around the off-center point.
        let off_fwd = DVec3::new(2.0_f64.to_radians().sin(), 0.0, 2.0_f64.to_radians().cos());
        let (off_fwd, off_r, off_u) =
            sky_aligned_frame_cam(&view_info, off_fwd, MountType::Equatorial);
        let off_ring = project_eyepiece_fov_ring(&view_info, off_fwd, off_r, off_u, 2.7083, bw, bh);
        let (nx, ny) = view_info.projection.project_cam_dir(off_fwd).unwrap();
        let off_cx = (nx * 0.5 + 0.5) * bw;
        let off_cy = (0.5 - ny * 0.5) * bh;
        let off_r_px = (off_ring[0].0 - off_cx).hypot(off_ring[0].1 - off_cy);
        assert!((off_r_px - expected_r).abs() < 2.0);
    }
}
