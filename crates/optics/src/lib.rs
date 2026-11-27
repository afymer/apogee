pub mod state;
pub mod window;

pub use persistence::{
    CameraGear, EyepieceGear, MountGear, MountType, OpticalReceiver, OpticalTrain, OpticsCatalog,
    ResolvedOpticalTrain, ResolvedReceiver, TelescopeGear, format_angle_compact,
};
pub use state::{GlobalOptics, OpticsModel, init, init_with_store};
pub use window::{OpticsManagerWindow, open_optics_manager_window};
