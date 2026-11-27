#import planetarium::celestial_projection::{CelestialProjectionUniforms, unproject_celestial}

struct CelestialCloudsUniforms {
    camera_to_topo: mat4x4<f32>,
    projection: CelestialProjectionUniforms,
    // xyz = unit topocentric ENU Sun direction, w = effective cloud opacity in [0.0, 1.0]
    sun_dir_and_opacity: vec4<f32>,
    // xyz = unit topocentric ENU Moon direction, w = moon illumination in [0.0, 1.0]
    moon_dir_and_illum: vec4<f32>,
    // x = half_extent_km, y = wind_u_kmh, z = wind_v_kmh, w = phase_hours
    grid_and_wind: vec4<f32>,
    // Row-major 5x5 spatial cloud grid: [low, mid, high, total]
    cells: array<vec4<f32>, 25>,
}

@group(0) @binding(0) var<uniform> uniforms: CelestialCloudsUniforms;

struct VertexOutput {
    @builtin(position) clip_position: vec4<f32>,
    @location(0) ndc: vec2<f32>,
}

@vertex
fn vertex(@builtin(vertex_index) vid: u32) -> VertexOutput {
    let x = f32(i32(vid & 1u) * 4 - 1);
    let y = f32(i32(vid & 2u) * 2 - 1);

    var out: VertexOutput;
    out.clip_position = vec4<f32>(x, y, 0.0, 1.0);
    out.ndc = vec2<f32>(x, y);
    return out;
}

fn hash21(p: vec2<f32>) -> f32 {
    let h = dot(p, vec2<f32>(127.1, 311.7));
    return fract(sin(h) * 43758.5453123);
}

fn value_noise(p: vec2<f32>) -> f32 {
    let i = floor(p);
    let f = fract(p);
    let u = f * f * (3.0 - 2.0 * f);
    let a = hash21(i);
    let b = hash21(i + vec2<f32>(1.0, 0.0));
    let c = hash21(i + vec2<f32>(0.0, 1.0));
    let d = hash21(i + vec2<f32>(1.0, 1.0));
    return mix(mix(a, b, u.x), mix(c, d, u.x), u.y);
}

fn fbm4(p: vec2<f32>) -> f32 {
    var val = 0.0;
    var amp = 0.5;
    var freq = p;
    for (var i = 0; i < 4; i = i + 1) {
        val += amp * value_noise(freq);
        freq = freq * 2.03 + vec2<f32>(17.1, 31.7);
        amp *= 0.5;
    }
    return val;
}

fn sample_grid(pos_km: vec2<f32>) -> vec4<f32> {
    let half_ext = max(uniforms.grid_and_wind.x, 1.0);
    let uv = clamp(pos_km / (2.0 * half_ext) + vec2<f32>(0.5, 0.5), vec2<f32>(0.0), vec2<f32>(1.0));
    let gx = uv.x * 4.0;
    let gy = uv.y * 4.0;
    let x0 = u32(floor(gx));
    let y0 = u32(floor(gy));
    let x1 = min(x0 + 1u, 4u);
    let y1 = min(y0 + 1u, 4u);
    let tx = fract(gx);
    let ty = fract(gy);

    let c00 = uniforms.cells[y0 * 5u + x0];
    let c10 = uniforms.cells[y0 * 5u + x1];
    let c01 = uniforms.cells[y1 * 5u + x0];
    let c11 = uniforms.cells[y1 * 5u + x1];
    return mix(mix(c00, c10, tx), mix(c01, c11, tx), ty);
}

// Intersects a unit topocentric ENU ray with a spherical shell at altitude `h_km` above Earth.
fn intersect_shell_km(dir_enu: vec3<f32>, h_km: f32) -> vec2<f32> {
    let r_earth = 6371.0;
    let z = max(dir_enu.z, 0.015);
    let d = sqrt(r_earth * r_earth * z * z + 2.0 * r_earth * h_km + h_km * h_km) - r_earth * z;
    return dir_enu.xy * d;
}

fn layer_density(cov: f32, noise: f32) -> f32 {
    if (cov <= 0.005) {
        return 0.0;
    }
    let threshold = 1.0 - cov;
    return smoothstep(threshold - 0.18, threshold + 0.18, noise);
}

@fragment
fn fragment(input: VertexOutput) -> @location(0) vec4<f32> {
    let opacity = uniforms.sun_dir_and_opacity.w;
    if (opacity <= 1e-4) {
        discard;
    }

    let v_cam = unproject_celestial(input.ndc, uniforms.projection);
    let dir_enu = normalize((uniforms.camera_to_topo * vec4<f32>(v_cam, 0.0)).xyz);
    if (dir_enu.z <= -0.02) {
        discard;
    }

    let horizon_mask = smoothstep(-0.005, 0.035, dir_enu.z);
    let wind_kmh = uniforms.grid_and_wind.yz;
    let phase_h = uniforms.grid_and_wind.w;

    // 1. High cirrus (9.0 km)
    let p_high = intersect_shell_km(dir_enu, 9.0);
    let cov_high = sample_grid(p_high).z;
    let n_high = fbm4((p_high - wind_kmh * phase_h * 0.35) * vec2<f32>(0.09, 0.15) + vec2<f32>(3.1, 7.4));
    let a_high = layer_density(cov_high, n_high) * 0.45;

    // 2. Mid altocumulus (4.5 km)
    let p_mid = intersect_shell_km(dir_enu, 4.5);
    let cov_mid = sample_grid(p_mid).y;
    let n_mid = fbm4((p_mid - wind_kmh * phase_h * 0.65) * 0.16 + vec2<f32>(11.3, 2.9));
    let a_mid = layer_density(cov_mid, n_mid) * 0.72;

    // 3. Low stratus / cumulus (1.6 km)
    let p_low = intersect_shell_km(dir_enu, 1.6);
    let cov_low = sample_grid(p_low).x;
    let n_low = fbm4((p_low - wind_kmh * phase_h * 1.0) * 0.28 + vec2<f32>(23.7, 19.2));
    let a_low = layer_density(cov_low, n_low) * 0.92;

    let sun_z = uniforms.sun_dir_and_opacity.z;
    let day_factor = smoothstep(-0.18, 0.08, sun_z);
    let dusk_factor = exp(-pow((sun_z + 0.03) / 0.11, 2.0));
    let cos_sun = clamp(dot(dir_enu, uniforms.sun_dir_and_opacity.xyz), -1.0, 1.0);
    let sun_glow = pow(max(cos_sun, 0.0), 6.0) * 0.35 * day_factor;

    let moon_z = uniforms.moon_dir_and_illum.z;
    let moon_up = smoothstep(-0.02, 0.10, moon_z);
    let moon_glow = moon_up * uniforms.moon_dir_and_illum.w * 0.055;

    let night_color = vec3<f32>(0.025, 0.032, 0.050) + vec3<f32>(0.04, 0.05, 0.08) * moon_glow;
    let day_color = vec3<f32>(0.78, 0.82, 0.88)
        + vec3<f32>(0.35, 0.18, 0.08) * dusk_factor
        + vec3<f32>(0.25, 0.22, 0.18) * sun_glow;

    let c_high = mix(night_color * 1.15, day_color * 1.05, day_factor);
    let c_mid = mix(night_color * 0.95, day_color * 0.92, day_factor);
    let c_low = mix(night_color * 0.78, day_color * 0.82, day_factor);

    // Back-to-front premultiplied alpha composite: High -> Mid -> Low
    var out_rgb = c_high * a_high;
    var out_a = a_high;

    out_rgb = c_mid * a_mid + out_rgb * (1.0 - a_mid);
    out_a = a_mid + out_a * (1.0 - a_mid);

    out_rgb = c_low * a_low + out_rgb * (1.0 - a_low);
    out_a = a_low + out_a * (1.0 - a_low);

    let final_scale = opacity * horizon_mask;
    out_rgb *= final_scale;
    out_a *= final_scale;

    if (out_a <= 1e-4) {
        discard;
    }
    return vec4<f32>(out_rgb, out_a);
}
