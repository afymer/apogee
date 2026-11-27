pub mod overlay_colors;
pub mod quick_layers;
pub mod shortcuts;
pub mod state;
pub mod window;

pub use overlay_colors::{
    DEFAULT_MOUNT_LIVE_HEX, DEFAULT_OPTICAL_TRAIN_HEX, GlobalOverlayColors, OverlayColors,
};
pub use quick_layers::{ICON_LAYER_CLOUDS, ICON_LAYER_TRAJECTORIES, LayerPillStyle, QuickLayer};

pub use shortcuts::{
    CenterOnSelection, OpenKeyboardShortcuts, OpenSettings, OpenSkySearch, ShortcutSpec,
    ShortcutsWindow, SnapToDawn, SnapToDusk, TimeStepBackward, TimeStepBackwardCoarse,
    TimeStepBackwardFine, TimeStepForward, TimeStepForwardCoarse, TimeStepForwardFine,
    ToggleFrameProfiler, ToggleLogs, ToggleMeteo, ToggleObjectDetails, ToggleViewMode,
    open_shortcuts_window,
};
pub use state::{GlobalSettings, SettingsModel, init, init_with_store};
pub use window::{
    SettingControl, SettingItem, SettingsCategory, SettingsSection, SettingsWindow,
    open_settings_window,
};
