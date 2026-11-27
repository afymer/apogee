pub mod overlay;
pub mod state;
pub mod window;

pub use overlay::{
    is_point_near_edges, is_point_near_polyline, paint_camera_fov_overlay,
    paint_eyepiece_fov_overlay, project_camera_fov_edges, project_eyepiece_fov_ring,
    sky_aligned_frame_cam,
};

pub use persistence::{
    CameraGear, EyepieceGear, MountGear, MountType, OpticalReceiver, OpticalTrain, OpticsCatalog,
    ResolvedOpticalTrain, ResolvedReceiver, TelescopeGear, format_angle_compact,
};
pub use state::{GlobalOptics, OpticsModel, init, init_with_store};
pub use window::{OpticsManagerWindow, open_optics_manager_window};
