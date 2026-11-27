use bevy::{
    ecs::query::QueryItem,
    prelude::*,
    render::{
        extract_component::ExtractComponent,
        render_resource::{
            BindGroupLayoutDescriptor, BindGroupLayoutEntries, BlendState, ColorTargetState,
            ColorWrites, FragmentState, MultisampleState, PrimitiveState, PrimitiveTopology,
            RenderPipelineDescriptor, ShaderStages, ShaderType, SpecializedRenderPipeline,
            TextureFormat, VertexState, binding_types::uniform_buffer,
        },
        sync_component::SyncComponent,
    },
    shader::Shader,
};
use celestial::solar::{lunar_ephemeris, solar_topocentric_enu};
use glam::DMat4;

use crate::{
    ViewportDimensions,
    camera::{PlanetariumCamera, ProjectionParams},
    material::{CelestialPipelineId, CelestialProjectionUniforms},
    viewport::CloudFieldSnapshot,
};

#[derive(Resource, Debug, Clone)]
pub struct CloudsRenderSettings {
    pub opacity: f32,
    pub field: Option<CloudFieldSnapshot>,
}

impl Default for CloudsRenderSettings {
    fn default() -> Self {
        Self {
            opacity: 0.85,
            field: None,
        }
    }
}

#[derive(Clone, Copy, ShaderType, Debug, Component)]
pub struct CelestialCloudsUniforms {
    pub camera_to_topo: Mat4,
    pub projection: CelestialProjectionUniforms,
    /// xyz = unit topocentric ENU Sun direction, w = effective cloud opacity in [0.0, 1.0]
    pub sun_dir_and_opacity: Vec4,
    /// xyz = unit topocentric ENU Moon direction, w = moon illumination in [0.0, 1.0]
    pub moon_dir_and_illum: Vec4,
    /// x = half_extent_km, y = wind_u_kmh, z = wind_v_kmh, w = phase_hours
    pub grid_and_wind: Vec4,
    /// Row-major 5×5 spatial cloud grid (`[low, mid, high, total]` in `0.0..=1.0`).
    pub cells: [Vec4; 25],
}

#[derive(Component, Debug, Clone)]
pub struct CelestialCloudsMaterial {
    pub uniforms: CelestialCloudsUniforms,
}

impl CelestialCloudsMaterial {
    pub fn from_camera_and_settings(
        camera: &PlanetariumCamera,
        projection: ProjectionParams,
        settings: &CloudsRenderSettings,
    ) -> Self {
        let camera_to_topo =
            DMat4::from_mat3(camera.topocentric_to_camera_matrix().transpose()).as_mat4();
        let sun_enu = solar_topocentric_enu(camera.observer.location, camera.observer.epoch);
        let moon = lunar_ephemeris(camera.observer.location, camera.observer.epoch);
        let moon_enu = moon.topo_enu;
        let moon_illum = moon.illuminated_fraction.clamp(0.0, 1.0) as f32;

        let safe_opacity = if settings.opacity.is_finite() {
            settings.opacity.clamp(0.0, 1.0)
        } else {
            0.0
        };

        let (grid_and_wind, cells, has_clouds) = match &settings.field {
            Some(field) => {
                let mut vec_cells = [Vec4::ZERO; 25];
                let mut max_cov = 0.0_f32;
                for (i, c) in field.cells.iter().enumerate() {
                    vec_cells[i] = Vec4::new(c[0], c[1], c[2], c[3]);
                    max_cov = max_cov.max(c[0]).max(c[1]).max(c[2]).max(c[3]);
                }
                let gw = Vec4::new(
                    field.half_extent_km.max(1.0),
                    field.wind_u_kmh,
                    field.wind_v_kmh,
                    field.phase_hours,
                );
                (gw, vec_cells, max_cov > 1e-3)
            }
            None => (Vec4::new(50.0, 0.0, 0.0, 0.0), [Vec4::ZERO; 25], false),
        };

        let effective_opacity = if has_clouds { safe_opacity } else { 0.0 };

        Self {
            uniforms: CelestialCloudsUniforms {
                camera_to_topo,
                projection: projection.into(),
                sun_dir_and_opacity: Vec4::new(
                    sun_enu.x as f32,
                    sun_enu.y as f32,
                    sun_enu.z as f32,
                    effective_opacity,
                ),
                moon_dir_and_illum: Vec4::new(
                    moon_enu.x as f32,
                    moon_enu.y as f32,
                    moon_enu.z as f32,
                    moon_illum,
                ),
                grid_and_wind,
                cells,
            },
        }
    }
}

#[derive(Component, Clone, Copy, Debug, Default)]
pub struct CelestialCloudsDraw;

impl SyncComponent for CelestialCloudsMaterial {
    type Target = (
        CelestialCloudsUniforms,
        CelestialCloudsDraw,
        CelestialPipelineId,
    );
}

impl ExtractComponent for CelestialCloudsMaterial {
    type QueryData = &'static Self;
    type QueryFilter = ();
    type Out = (CelestialCloudsUniforms, CelestialCloudsDraw);

    fn extract_component(material: QueryItem<'_, '_, Self::QueryData>) -> Option<Self::Out> {
        if material.uniforms.sun_dir_and_opacity.w <= 1e-4 {
            return None;
        }
        Some((material.uniforms, CelestialCloudsDraw))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CloudsPipelineKey {
    pub format: TextureFormat,
    pub samples: u32,
}

#[derive(Resource)]
pub struct CelestialCloudsPipeline {
    pub layout: BindGroupLayoutDescriptor,
    shader: Handle<Shader>,
}

impl CelestialCloudsPipeline {
    pub fn new(shader: Handle<Shader>) -> Self {
        let layout = BindGroupLayoutDescriptor::new(
            "celestial_clouds_bind_group_layout",
            &BindGroupLayoutEntries::single(
                ShaderStages::VERTEX_FRAGMENT,
                uniform_buffer::<CelestialCloudsUniforms>(true),
            ),
        );
        Self { layout, shader }
    }
}

impl SpecializedRenderPipeline for CelestialCloudsPipeline {
    type Key = CloudsPipelineKey;

    fn specialize(&self, key: Self::Key) -> RenderPipelineDescriptor {
        RenderPipelineDescriptor {
            label: Some("celestial_clouds_pipeline".into()),
            layout: vec![self.layout.clone()],
            vertex: VertexState {
                shader: self.shader.clone(),
                entry_point: Some("vertex".into()),
                ..default()
            },
            fragment: Some(FragmentState {
                shader: self.shader.clone(),
                entry_point: Some("fragment".into()),
                targets: vec![Some(ColorTargetState {
                    format: key.format,
                    blend: Some(BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                    write_mask: ColorWrites::ALL,
                })],
                ..default()
            }),
            primitive: PrimitiveState {
                topology: PrimitiveTopology::TriangleList,
                ..default()
            },
            multisample: MultisampleState {
                count: key.samples,
                mask: !0,
                alpha_to_coverage_enabled: false,
            },
            ..default()
        }
    }
}

#[allow(clippy::needless_pass_by_value)]
pub(crate) fn clouds_system(
    dims: Res<ViewportDimensions>,
    settings: Res<CloudsRenderSettings>,
    cameras: Query<&PlanetariumCamera>,
    mut materials: Query<&mut CelestialCloudsMaterial>,
) {
    let Ok(camera) = cameras.single() else {
        return;
    };
    let aspect_ratio = dims.width as f32 / dims.height.max(1) as f32;
    let projection = camera.projection_params(aspect_ratio);
    let updated = CelestialCloudsMaterial::from_camera_and_settings(camera, projection, &settings);
    for mut mat in &mut materials {
        *mat = updated.clone();
    }
}
