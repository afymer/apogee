use celestial::projection::CameraProjection;
use glam::{DMat3, DVec3};
use gpui::{Bounds, Hsla, PathBuilder, Pixels, Window, point, px, rgb};
use persistence::MountType;

/// Computes an orthonormal `(fwd_cam, right_cam, up_cam)` basis in camera space
/// aligned to Celestial North (Equatorial) or Zenith (Alt-Az) at `fwd_cam`.
pub fn sky_aligned_frame_cam(
    camera_to_icrs: DMat3,
    camera_to_topo: DMat3,
    fwd_cam: DVec3,
    mount_type: MountType,
) -> (DVec3, DVec3, DVec3) {
    let fwd = fwd_cam.normalize_or_zero();
    let ref_cam = match mount_type {
        MountType::Equatorial => camera_to_icrs.transpose() * DVec3::Z,
        MountType::AltAz => camera_to_topo.transpose() * DVec3::Z,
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
pub fn project_camera_fov_edges(
    projection: &CameraProjection,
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
        let (nx, ny) = projection.project_cam_dir(v_cam)?;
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
pub fn project_eyepiece_fov_ring(
    projection: &CameraProjection,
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
        if let Some((nx, ny)) = projection.project_cam_dir(v_cam) {
            pts.push(((nx * 0.5 + 0.5) * bw, (0.5 - ny * 0.5) * bh));
        }
    }
    pts
}

pub fn is_point_near_polyline(px: f64, py: f64, pts: &[(f64, f64)], threshold_px: f64) -> bool {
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

pub fn is_point_near_edges(
    px: f64,
    py: f64,
    edges: &[Vec<(f64, f64)>; 4],
    threshold_px: f64,
) -> bool {
    edges
        .iter()
        .any(|edge| is_point_near_polyline(px, py, edge, threshold_px))
}

#[allow(clippy::too_many_arguments)]
pub fn paint_camera_fov_overlay(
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
        let mut halo = PathBuilder::stroke(px(3.0));
        let mut line = PathBuilder::stroke(px(1.5));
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

    let mut cross = PathBuilder::stroke(px(1.2));
    for (dx, dy) in [(rx, -ry), (-rx, ry), (ux, -uy), (-ux, uy)] {
        cross.move_to(point(px(cx + dx * 6.0), px(cy + dy * 6.0)));
        cross.line_to(point(px(cx + dx * 15.0), px(cy + dy * 15.0)));
    }
    if let Ok(b) = cross.build() {
        window.paint_path(b, accent.opacity(0.65 * opacity));
    }
}

#[allow(clippy::too_many_arguments)]
pub fn paint_eyepiece_fov_overlay(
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

    let mut halo = PathBuilder::stroke(px(3.0));
    let mut circle = PathBuilder::stroke(px(1.5));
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
        let mut ticks = PathBuilder::stroke(px(1.3));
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
