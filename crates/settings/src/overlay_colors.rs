use gpui::{App, Global, Hsla, rgb};

/// Default accent color for the viewport-centered optical train FOV overlay (purple).
pub const DEFAULT_OPTICAL_TRAIN_HEX: u32 = 0xc084fc;

/// Default accent color for the live mount/instrument overlay (light blue/cyan).
pub const DEFAULT_MOUNT_LIVE_HEX: u32 = 0x3dd9c7;

/// Global color palette for planetarium sky overlays (optical train & mount/instrument).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OverlayColors {
    pub optical_train: Hsla,
    pub mount_live: Hsla,
    pub mount_slewing: Hsla,
    pub mount_parked: Hsla,
    pub mount_offline: Hsla,
}

impl Default for OverlayColors {
    fn default() -> Self {
        Self {
            optical_train: rgb(DEFAULT_OPTICAL_TRAIN_HEX).into(),
            mount_live: rgb(DEFAULT_MOUNT_LIVE_HEX).into(),
            mount_slewing: rgb(0xf7b955).into(),
            mount_parked: rgb(0x8899b0).into(),
            mount_offline: rgb(0xa3aab8).into(),
        }
    }
}

impl OverlayColors {
    /// Returns the active [`OverlayColors`] from [`GlobalOverlayColors`], or [`Default::default()`].
    pub fn current(cx: &App) -> Self {
        cx.try_global::<GlobalOverlayColors>()
            .map_or_else(Self::default, |g| g.0)
    }
}

/// Global GPUI config wrapper for [`OverlayColors`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct GlobalOverlayColors(pub OverlayColors);

impl Global for GlobalOverlayColors {}
