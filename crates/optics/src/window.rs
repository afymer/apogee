use std::f32::consts::TAU;

use components::{Slider, SliderEvent, TextField, TextFieldEvent};
use gpui::{
    AnyElement, App, Bounds, Context, Entity, FocusHandle, Focusable, Hsla, IntoElement,
    KeyDownEvent, PathBuilder, Pixels, Point, Render, TitlebarOptions, Window, WindowBounds,
    WindowOptions, div, point, prelude::*, px, rgb,
};
use persistence::{
    CameraGear, EyepieceGear, MountGear, MountType, OpticalReceiver, OpticalTrain,
    ResolvedOpticalTrain, ResolvedReceiver, TelescopeGear,
};
use ui::{
    ActiveTheme, Button, ButtonCommon, ButtonStyle, Clickable, Color, Disableable, Divider,
    FixedWidth, Label, LabelCommon, LabelSize, StyledTypography, Tooltip, h_flex, v_flex,
};

use crate::state::GlobalOptics;

const SIDEBAR_WIDTH: Pixels = px(264.0);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SidebarTab {
    Templates,
    GearLibrary,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum GearSelection {
    Mount(String),
    Telescope(String),
    Camera(String),
    Eyepiece(String),
}

/// Opens the dedicated Optical Trains manager window, or activates it if already open.
pub fn open_optics_manager_window(initial_selected_id: Option<String>, cx: &mut App) {
    let existing = cx
        .windows()
        .into_iter()
        .find_map(|window| window.downcast::<OpticsManagerWindow>());

    if let Some(existing) = existing {
        let _ = existing.update(cx, |view, window, cx| {
            if let Some(id) = initial_selected_id {
                view.select_train(&id, window, cx);
            }
            window.activate_window();
        });
        return;
    }

    cx.defer(move |cx| {
        let options = WindowOptions {
            titlebar: Some(TitlebarOptions {
                title: Some("Apogee — Optical Trains".into()),
                ..Default::default()
            }),
            focus: true,
            show: true,
            is_movable: true,
            kind: gpui::WindowKind::Normal,
            window_background: cx.theme().window_background_appearance(),
            window_min_size: Some(gpui::Size {
                width: px(760.0),
                height: px(480.0),
            }),
            window_bounds: Some(WindowBounds::centered(gpui::size(px(980.0), px(620.0)), cx)),
            ..Default::default()
        };

        if let Err(err) = cx.open_window(options, |window, cx| {
            cx.new(|cx| OpticsManagerWindow::new(initial_selected_id.as_deref(), window, cx))
        }) {
            tracing::error!("Failed to open optics manager window: {err:?}");
        }
    });
}

/// Dedicated window for managing optical train templates and the underlying gear library.
pub struct OpticsManagerWindow {
    focus_handle: FocusHandle,
    tab: SidebarTab,
    selected_train_id: Option<String>,
    selected_gear: Option<GearSelection>,

    // Template editor inputs
    train_name_input: Entity<TextField>,
    focal_mod_input: Entity<TextField>,
    rotation_slider: Entity<Slider>,
    rotation_input: Entity<TextField>,
    rotation_drag_active: bool,

    // Gear editor inputs
    gear_name_input: Entity<TextField>,
    gear_mount_type: MountType,
    gear_field_a_input: Entity<TextField>, // aperture_mm / sensor_width_mm / eyepiece focal_length_mm
    gear_field_b_input: Entity<TextField>, // focal_length_mm / sensor_height_mm / apparent_fov_deg
    gear_field_c_input: Entity<TextField>, // pixel_size_um

    status_message: Option<String>,
}

impl Focusable for OpticsManagerWindow {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl OpticsManagerWindow {
    pub fn new(
        initial_selected_id: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();

        let (initial_train_id, initial_name, initial_mod, initial_rot) =
            if let Some(optics) = cx.try_global::<GlobalOptics>().map(|g| g.0.read(cx)) {
                let target = initial_selected_id
                    .and_then(|id| optics.train(id))
                    .or_else(|| optics.trains().first());
                if let Some(tr) = target {
                    let rot = match tr.receiver {
                        OpticalReceiver::Camera { rotation_deg, .. } => rotation_deg,
                        OpticalReceiver::Eyepiece { .. } => 0.0,
                    };
                    (
                        Some(tr.id.clone()),
                        tr.name.clone(),
                        format!("{:.2}", tr.focal_modifier),
                        rot,
                    )
                } else {
                    (None, String::new(), "1.00".to_string(), 0.0)
                }
            } else {
                (None, String::new(), "1.00".to_string(), 0.0)
            };

        let train_name_input =
            cx.new(|cx| TextField::new(initial_name, window, cx).placeholder("Template name"));
        let focal_mod_input = cx.new(|cx| {
            TextField::new(initial_mod, window, cx)
                .placeholder("1.0")
                .suffix("×")
                .monospace(true)
        });
        let rotation_slider = cx.new(|_cx| {
            Slider::new((initial_rot / 360.0) as f32)
                .default_value(0.0)
                .accent_color(rgb(0xc084fc).into())
        });
        let rotation_input = cx.new(|cx| {
            TextField::new(format!("{initial_rot:.1}"), window, cx)
                .placeholder("0.0")
                .suffix("°")
                .monospace(true)
        });

        let gear_name_input = cx.new(|cx| TextField::new("", window, cx).placeholder("Gear name"));
        let gear_field_a_input = cx.new(|cx| TextField::new("", window, cx).monospace(true));
        let gear_field_b_input = cx.new(|cx| TextField::new("", window, cx).monospace(true));
        let gear_field_c_input = cx.new(|cx| TextField::new("", window, cx).monospace(true));

        Self::wire_train_name_input(&train_name_input, window, cx);
        Self::wire_focal_mod_input(&focal_mod_input, window, cx);
        Self::wire_rotation_slider(&rotation_slider, cx);
        Self::wire_rotation_input(&rotation_input, window, cx);

        if let Some(optics) = cx.try_global::<GlobalOptics>().map(|g| g.0.clone()) {
            cx.observe_in(&optics, window, |_this, _model, _window, cx| {
                cx.notify();
            })
            .detach();
        }

        Self {
            focus_handle,
            tab: SidebarTab::Templates,
            selected_train_id: initial_train_id,
            selected_gear: None,
            train_name_input,
            focal_mod_input,
            rotation_slider,
            rotation_input,
            rotation_drag_active: false,
            gear_name_input,
            gear_mount_type: MountType::Equatorial,
            gear_field_a_input,
            gear_field_b_input,
            gear_field_c_input,
            status_message: None,
        }
    }

    pub fn select_train(&mut self, id: &str, _window: &mut Window, cx: &mut Context<Self>) {
        let Some(train) = cx
            .try_global::<GlobalOptics>()
            .and_then(|g| g.0.read(cx).train(id).cloned())
        else {
            return;
        };
        self.tab = SidebarTab::Templates;
        self.selected_train_id = Some(train.id.clone());
        self.status_message = None;
        self.sync_train_inputs(&train, cx);
        cx.notify();
    }

    fn sync_train_inputs(&mut self, train: &OpticalTrain, cx: &mut Context<Self>) {
        self.train_name_input.update(cx, |f, cx| {
            f.set_text(train.name.clone(), cx);
            f.set_invalid(false, cx);
        });
        self.focal_mod_input.update(cx, |f, cx| {
            f.set_text(format!("{:.2}", train.focal_modifier), cx);
            f.set_invalid(false, cx);
        });
        let rot = match train.receiver {
            OpticalReceiver::Camera { rotation_deg, .. } => rotation_deg,
            OpticalReceiver::Eyepiece { .. } => 0.0,
        };
        self.rotation_slider.update(cx, |s, cx| {
            s.set_value((rot / 360.0) as f32, cx);
        });
        self.rotation_input.update(cx, |f, cx| {
            f.set_text(format!("{rot:.1}"), cx);
            f.set_invalid(false, cx);
        });
    }

    fn select_gear(&mut self, sel: GearSelection, cx: &mut Context<Self>) {
        let Some(catalog) = cx
            .try_global::<GlobalOptics>()
            .map(|g| g.0.read(cx).catalog().clone())
        else {
            return;
        };
        let optics = &catalog;
        self.tab = SidebarTab::GearLibrary;
        self.status_message = None;
        match &sel {
            GearSelection::Mount(id) => {
                if let Some(m) = optics.mount(id) {
                    self.gear_name_input
                        .update(cx, |f, cx| f.set_text(m.name.clone(), cx));
                    self.gear_mount_type = m.mount_type;
                }
            }
            GearSelection::Telescope(id) => {
                if let Some(t) = optics.telescope(id) {
                    self.gear_name_input
                        .update(cx, |f, cx| f.set_text(t.name.clone(), cx));
                    self.gear_field_a_input
                        .update(cx, |f, cx| f.set_text(format!("{:.1}", t.aperture_mm), cx));
                    self.gear_field_b_input.update(cx, |f, cx| {
                        f.set_text(format!("{:.1}", t.focal_length_mm), cx);
                    });
                }
            }
            GearSelection::Camera(id) => {
                if let Some(c) = optics.camera(id) {
                    self.gear_name_input
                        .update(cx, |f, cx| f.set_text(c.name.clone(), cx));
                    self.gear_field_a_input.update(cx, |f, cx| {
                        f.set_text(format!("{:.2}", c.sensor_width_mm), cx);
                    });
                    self.gear_field_b_input.update(cx, |f, cx| {
                        f.set_text(format!("{:.2}", c.sensor_height_mm), cx);
                    });
                    self.gear_field_c_input.update(cx, |f, cx| {
                        f.set_text(format!("{:.2}", c.pixel_size_um), cx);
                    });
                }
            }
            GearSelection::Eyepiece(id) => {
                if let Some(e) = optics.eyepiece(id) {
                    self.gear_name_input
                        .update(cx, |f, cx| f.set_text(e.name.clone(), cx));
                    self.gear_field_a_input.update(cx, |f, cx| {
                        f.set_text(format!("{:.1}", e.focal_length_mm), cx);
                    });
                    self.gear_field_b_input.update(cx, |f, cx| {
                        f.set_text(format!("{:.1}", e.apparent_fov_deg), cx);
                    });
                }
            }
        }
        self.selected_gear = Some(sel);
        cx.notify();
    }

    fn wire_train_name_input(input: &Entity<TextField>, window: &Window, cx: &mut Context<Self>) {
        cx.subscribe_in(
            input,
            window,
            |this, entity, event: &TextFieldEvent, window, cx| match event {
                TextFieldEvent::Submit(raw) | TextFieldEvent::Blur(raw) => {
                    let Some(id) = this.selected_train_id.clone() else {
                        return;
                    };
                    let trimmed = raw.trim().to_string();
                    if trimmed.is_empty() {
                        return;
                    }
                    let Some(optics) = cx.try_global::<GlobalOptics>().map(|g| g.0.clone()) else {
                        return;
                    };
                    optics.update(cx, |model, cx| {
                        if let Some(tr) = model.train(&id).cloned()
                            && tr.name != trimmed
                        {
                            let _ = model.update_train(
                                &id,
                                &trimmed,
                                tr.mount_id,
                                tr.telescope_id,
                                tr.focal_modifier,
                                tr.receiver,
                                cx,
                            );
                        }
                    });
                    if matches!(event, TextFieldEvent::Submit(_)) {
                        window.focus(&this.focus_handle, cx);
                    }
                    entity.update(cx, |f, cx| f.set_invalid(false, cx));
                }
                TextFieldEvent::Cancel => {
                    if let Some(id) = this.selected_train_id.as_deref()
                        && let Some(tr) = cx
                            .try_global::<GlobalOptics>()
                            .and_then(|g| g.0.read(cx).train(id).cloned())
                    {
                        entity.update(cx, |f, cx| f.set_text(tr.name, cx));
                    }
                    window.focus(&this.focus_handle, cx);
                }
                TextFieldEvent::Change(_) | TextFieldEvent::Step { .. } => {}
            },
        )
        .detach();
    }

    fn wire_focal_mod_input(input: &Entity<TextField>, window: &Window, cx: &mut Context<Self>) {
        cx.subscribe_in(
            input,
            window,
            |this, entity, event: &TextFieldEvent, window, cx| match event {
                TextFieldEvent::Submit(raw) | TextFieldEvent::Blur(raw) => {
                    let Some(id) = this.selected_train_id.clone() else {
                        return;
                    };
                    let cleaned = raw.trim().trim_end_matches(['x', 'X', '×']);
                    if let Ok(val) = cleaned.parse::<f64>()
                        && val.is_finite()
                        && (0.2..=5.0).contains(&val)
                    {
                        let Some(optics) = cx.try_global::<GlobalOptics>().map(|g| g.0.clone())
                        else {
                            return;
                        };
                        optics.update(cx, |model, cx| {
                            if let Some(tr) = model.train(&id).cloned() {
                                let _ = model.update_train(
                                    &id,
                                    &tr.name,
                                    tr.mount_id,
                                    tr.telescope_id,
                                    val,
                                    tr.receiver,
                                    cx,
                                );
                            }
                        });
                        entity.update(cx, |f, cx| {
                            f.set_text(format!("{val:.2}"), cx);
                            f.set_invalid(false, cx);
                        });
                        if matches!(event, TextFieldEvent::Submit(_)) {
                            window.focus(&this.focus_handle, cx);
                        }
                    } else {
                        entity.update(cx, |f, cx| f.set_invalid(true, cx));
                    }
                }
                TextFieldEvent::Cancel => {
                    if let Some(id) = this.selected_train_id.as_deref()
                        && let Some(tr) = cx
                            .try_global::<GlobalOptics>()
                            .and_then(|g| g.0.read(cx).train(id).cloned())
                    {
                        entity.update(cx, |f, cx| {
                            f.set_text(format!("{:.2}", tr.focal_modifier), cx);
                            f.set_invalid(false, cx);
                        });
                    }
                    window.focus(&this.focus_handle, cx);
                }
                TextFieldEvent::Change(_) | TextFieldEvent::Step { .. } => {}
            },
        )
        .detach();
    }

    fn wire_rotation_slider(slider: &Entity<Slider>, cx: &mut Context<Self>) {
        cx.subscribe(slider, |this, _, event: &SliderEvent, cx| {
            let Some(id) = this.selected_train_id.clone() else {
                return;
            };
            let Some(optics) = cx.try_global::<GlobalOptics>().map(|g| g.0.clone()) else {
                return;
            };
            match *event {
                SliderEvent::Change(t) => {
                    this.rotation_drag_active = true;
                    let deg = (f64::from(t) * 360.0).rem_euclid(360.0);
                    optics.update(cx, |model, cx| model.preview_train_rotation(&id, deg, cx));
                    this.rotation_input
                        .update(cx, |f, cx| f.set_text(format!("{deg:.1}"), cx));
                }
                SliderEvent::Commit(t) => {
                    this.rotation_drag_active = false;
                    let deg = (f64::from(t) * 360.0).rem_euclid(360.0);
                    optics.update(cx, |model, cx| model.commit_train_rotation(&id, deg, cx));
                    this.rotation_input
                        .update(cx, |f, cx| f.set_text(format!("{deg:.1}"), cx));
                }
            }
        })
        .detach();
    }

    fn wire_rotation_input(input: &Entity<TextField>, window: &Window, cx: &mut Context<Self>) {
        cx.subscribe_in(
            input,
            window,
            |this, entity, event: &TextFieldEvent, window, cx| match event {
                TextFieldEvent::Submit(raw) | TextFieldEvent::Blur(raw) => {
                    let Some(id) = this.selected_train_id.clone() else {
                        return;
                    };
                    let cleaned = raw.trim().trim_end_matches('°');
                    if let Ok(val) = cleaned.parse::<f64>()
                        && val.is_finite()
                    {
                        let norm = val.rem_euclid(360.0);
                        if let Some(optics) = cx.try_global::<GlobalOptics>().map(|g| g.0.clone()) {
                            optics.update(cx, |model, cx| {
                                model.commit_train_rotation(&id, norm, cx);
                            });
                        }
                        this.rotation_slider
                            .update(cx, |s, cx| s.set_value((norm / 360.0) as f32, cx));
                        entity.update(cx, |f, cx| {
                            f.set_text(format!("{norm:.1}"), cx);
                            f.set_invalid(false, cx);
                        });
                        if matches!(event, TextFieldEvent::Submit(_)) {
                            window.focus(&this.focus_handle, cx);
                        }
                    } else {
                        entity.update(cx, |f, cx| f.set_invalid(true, cx));
                    }
                }
                TextFieldEvent::Cancel => {
                    window.focus(&this.focus_handle, cx);
                }
                TextFieldEvent::Change(_) | TextFieldEvent::Step { .. } => {}
            },
        )
        .detach();
    }

    fn save_gear_editor(&mut self, cx: &mut Context<Self>) {
        let Some(sel) = self.selected_gear.clone() else {
            return;
        };
        let Some(optics) = cx.try_global::<GlobalOptics>().map(|g| g.0.clone()) else {
            return;
        };
        let name = self.gear_name_input.read(cx).text().trim().to_string();
        if name.is_empty() {
            self.gear_name_input
                .update(cx, |f, cx| f.set_invalid(true, cx));
            return;
        }
        self.gear_name_input
            .update(cx, |f, cx| f.set_invalid(false, cx));

        match sel {
            GearSelection::Mount(id) => {
                let mount_type = self.gear_mount_type;
                optics.update(cx, |m, cx| {
                    m.upsert_mount(
                        MountGear {
                            id,
                            name,
                            mount_type,
                        },
                        cx,
                    );
                });
                self.status_message = Some("Mount saved".to_string());
            }
            GearSelection::Telescope(id) => {
                let Ok(aperture_mm) = self
                    .gear_field_a_input
                    .read(cx)
                    .text()
                    .trim()
                    .parse::<f64>()
                else {
                    self.gear_field_a_input
                        .update(cx, |f, cx| f.set_invalid(true, cx));
                    return;
                };
                let Ok(focal_length_mm) = self
                    .gear_field_b_input
                    .read(cx)
                    .text()
                    .trim()
                    .parse::<f64>()
                else {
                    self.gear_field_b_input
                        .update(cx, |f, cx| f.set_invalid(true, cx));
                    return;
                };
                optics.update(cx, |m, cx| {
                    m.upsert_telescope(
                        TelescopeGear {
                            id,
                            name,
                            aperture_mm,
                            focal_length_mm,
                        },
                        cx,
                    );
                });
                self.status_message = Some("Telescope saved".to_string());
            }
            GearSelection::Camera(id) => {
                let Ok(sensor_width_mm) = self
                    .gear_field_a_input
                    .read(cx)
                    .text()
                    .trim()
                    .parse::<f64>()
                else {
                    self.gear_field_a_input
                        .update(cx, |f, cx| f.set_invalid(true, cx));
                    return;
                };
                let Ok(sensor_height_mm) = self
                    .gear_field_b_input
                    .read(cx)
                    .text()
                    .trim()
                    .parse::<f64>()
                else {
                    self.gear_field_b_input
                        .update(cx, |f, cx| f.set_invalid(true, cx));
                    return;
                };
                let Ok(pixel_size_um) = self
                    .gear_field_c_input
                    .read(cx)
                    .text()
                    .trim()
                    .parse::<f64>()
                else {
                    self.gear_field_c_input
                        .update(cx, |f, cx| f.set_invalid(true, cx));
                    return;
                };
                optics.update(cx, |m, cx| {
                    m.upsert_camera(
                        CameraGear {
                            id,
                            name,
                            sensor_width_mm,
                            sensor_height_mm,
                            pixel_size_um,
                        },
                        cx,
                    );
                });
                self.status_message = Some("Camera saved".to_string());
            }
            GearSelection::Eyepiece(id) => {
                let Ok(focal_length_mm) = self
                    .gear_field_a_input
                    .read(cx)
                    .text()
                    .trim()
                    .parse::<f64>()
                else {
                    self.gear_field_a_input
                        .update(cx, |f, cx| f.set_invalid(true, cx));
                    return;
                };
                let Ok(apparent_fov_deg) = self
                    .gear_field_b_input
                    .read(cx)
                    .text()
                    .trim()
                    .parse::<f64>()
                else {
                    self.gear_field_b_input
                        .update(cx, |f, cx| f.set_invalid(true, cx));
                    return;
                };
                optics.update(cx, |m, cx| {
                    m.upsert_eyepiece(
                        EyepieceGear {
                            id,
                            name,
                            focal_length_mm,
                            apparent_fov_deg,
                        },
                        cx,
                    );
                });
                self.status_message = Some("Eyepiece saved".to_string());
            }
        }
        cx.notify();
    }

    fn render_sidebar(&self, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.theme().colors();
        let accent: Hsla = rgb(0xc084fc).into();
        let catalog = cx
            .try_global::<GlobalOptics>()
            .map(|g| g.0.read(cx).catalog().clone())
            .unwrap_or_default();

        let tab_bar = h_flex()
            .w_full()
            .p_1()
            .gap_1()
            .rounded_md()
            .bg(colors.element_background.opacity(0.6))
            .child(
                div()
                    .id("optics_tab_templates")
                    .flex_1()
                    .py_1()
                    .rounded_sm()
                    .cursor_pointer()
                    .text_center()
                    .text_size(px(11.5))
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .bg(if self.tab == SidebarTab::Templates {
                        accent.opacity(0.2)
                    } else {
                        gpui::transparent_black()
                    })
                    .text_color(if self.tab == SidebarTab::Templates {
                        colors.text
                    } else {
                        colors.text_muted
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.tab = SidebarTab::Templates;
                        cx.notify();
                    }))
                    .child("Templates"),
            )
            .child(
                div()
                    .id("optics_tab_gear")
                    .flex_1()
                    .py_1()
                    .rounded_sm()
                    .cursor_pointer()
                    .text_center()
                    .text_size(px(11.5))
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .bg(if self.tab == SidebarTab::GearLibrary {
                        accent.opacity(0.2)
                    } else {
                        gpui::transparent_black()
                    })
                    .text_color(if self.tab == SidebarTab::GearLibrary {
                        colors.text
                    } else {
                        colors.text_muted
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.tab = SidebarTab::GearLibrary;
                        if this.selected_gear.is_none()
                            && let Some(m) = cx
                                .try_global::<GlobalOptics>()
                                .and_then(|g| g.0.read(cx).mounts().first().cloned())
                        {
                            this.select_gear(GearSelection::Mount(m.id), cx);
                        }
                        cx.notify();
                    }))
                    .child("Gear Library"),
            );

        let list_body = if self.tab == SidebarTab::Templates {
            v_flex()
                .w_full()
                .flex_1()
                .gap_1()
                .children(catalog.trains.iter().enumerate().map(|(idx, tr)| {
                    let is_sel = self.selected_train_id.as_deref() == Some(tr.id.as_str());
                    let summary = catalog
                        .resolve_train(&tr.id)
                        .map(|r| r.compact_summary())
                        .unwrap_or_default();
                    let kind_tag = if tr.receiver.is_camera() {
                        "CAM"
                    } else {
                        "EYE"
                    };
                    let tid = tr.id.clone();

                    v_flex()
                        .id(("optics_train_item", idx))
                        .w_full()
                        .px_2()
                        .py_1p5()
                        .gap_0p5()
                        .rounded_md()
                        .cursor_pointer()
                        .bg(if is_sel {
                            accent.opacity(0.16)
                        } else {
                            colors.element_background.opacity(0.4)
                        })
                        .border_1()
                        .border_color(if is_sel {
                            accent.opacity(0.65)
                        } else {
                            colors.border_variant
                        })
                        .hover(|s| s.bg(colors.element_hover))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.select_train(&tid, window, cx);
                        }))
                        .child(
                            h_flex()
                                .w_full()
                                .justify_between()
                                .gap_1()
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .text_size(px(12.0))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(colors.text)
                                        .child(tr.name.clone()),
                                )
                                .child(
                                    div()
                                        .px_1()
                                        .rounded_xs()
                                        .bg(colors.element_background)
                                        .font_buffer(cx)
                                        .text_size(px(9.0))
                                        .text_color(colors.text_muted)
                                        .child(kind_tag),
                                ),
                        )
                        .child(
                            div()
                                .font_buffer(cx)
                                .text_size(px(10.0))
                                .text_color(colors.text_muted)
                                .child(summary),
                        )
                }))
                .child(
                    Button::new("optics_new_template_btn", "+ New Template")
                        .style(ButtonStyle::Subtle)
                        .label_size(LabelSize::Small)
                        .full_width()
                        .on_click(cx.listener(|this, _, window, cx| {
                            let Some(optics) = cx.try_global::<GlobalOptics>().map(|g| g.0.clone())
                            else {
                                return;
                            };
                            let new_id = optics.update(cx, |m, cx| {
                                let scope_id = m
                                    .telescopes()
                                    .first()
                                    .map(|t| t.id.clone())
                                    .unwrap_or_default();
                                let mount_id = m.mounts().first().map(|mt| mt.id.clone());
                                let receiver = if let Some(cam) = m.cameras().first() {
                                    OpticalReceiver::Camera {
                                        camera_id: cam.id.clone(),
                                        rotation_deg: 0.0,
                                    }
                                } else if let Some(ep) = m.eyepieces().first() {
                                    OpticalReceiver::Eyepiece {
                                        eyepiece_id: ep.id.clone(),
                                    }
                                } else {
                                    return String::new();
                                };
                                m.create_train(
                                    "New Optical Train",
                                    mount_id,
                                    scope_id,
                                    1.0,
                                    receiver,
                                    cx,
                                )
                            });
                            if !new_id.is_empty() {
                                this.select_train(&new_id, window, cx);
                            }
                        })),
                )
                .into_any_element()
        } else {
            v_flex()
                .w_full()
                .flex_1()
                .gap_2()
                .child(
                    self.render_gear_group(
                        "Mounts",
                        catalog
                            .mounts
                            .iter()
                            .map(|m| {
                                (
                                    m.id.clone(),
                                    m.name.clone(),
                                    m.mount_type.label().to_string(),
                                )
                            })
                            .collect(),
                        GearSelection::Mount,
                        cx.listener(|this, _, _, cx| {
                            let Some(optics) = cx.try_global::<GlobalOptics>().map(|g| g.0.clone())
                            else {
                                return;
                            };
                            let id = optics.update(cx, |m, cx| {
                                m.upsert_mount(
                                    MountGear {
                                        id: String::new(),
                                        name: "New Mount".to_string(),
                                        mount_type: MountType::Equatorial,
                                    },
                                    cx,
                                )
                            });
                            this.select_gear(GearSelection::Mount(id), cx);
                        }),
                        cx,
                    ),
                )
                .child(
                    self.render_gear_group(
                        "Telescopes",
                        catalog
                            .telescopes
                            .iter()
                            .map(|t| {
                                (
                                    t.id.clone(),
                                    t.name.clone(),
                                    format!("{:.0}/{:.0}mm", t.aperture_mm, t.focal_length_mm),
                                )
                            })
                            .collect(),
                        GearSelection::Telescope,
                        cx.listener(|this, _, _, cx| {
                            let Some(optics) = cx.try_global::<GlobalOptics>().map(|g| g.0.clone())
                            else {
                                return;
                            };
                            let id = optics.update(cx, |m, cx| {
                                m.upsert_telescope(
                                    TelescopeGear {
                                        id: String::new(),
                                        name: "New Telescope".to_string(),
                                        aperture_mm: 80.0,
                                        focal_length_mm: 480.0,
                                    },
                                    cx,
                                )
                            });
                            this.select_gear(GearSelection::Telescope(id), cx);
                        }),
                        cx,
                    ),
                )
                .child(
                    self.render_gear_group(
                        "Cameras",
                        catalog
                            .cameras
                            .iter()
                            .map(|c| {
                                (
                                    c.id.clone(),
                                    c.name.clone(),
                                    format!("{:.1}×{:.1}mm", c.sensor_width_mm, c.sensor_height_mm),
                                )
                            })
                            .collect(),
                        GearSelection::Camera,
                        cx.listener(|this, _, _, cx| {
                            let Some(optics) = cx.try_global::<GlobalOptics>().map(|g| g.0.clone())
                            else {
                                return;
                            };
                            let id = optics.update(cx, |m, cx| {
                                m.upsert_camera(
                                    CameraGear {
                                        id: String::new(),
                                        name: "New Camera".to_string(),
                                        sensor_width_mm: 22.3,
                                        sensor_height_mm: 14.9,
                                        pixel_size_um: 4.3,
                                    },
                                    cx,
                                )
                            });
                            this.select_gear(GearSelection::Camera(id), cx);
                        }),
                        cx,
                    ),
                )
                .child(
                    self.render_gear_group(
                        "Eyepieces",
                        catalog
                            .eyepieces
                            .iter()
                            .map(|e| {
                                (
                                    e.id.clone(),
                                    e.name.clone(),
                                    format!(
                                        "{:.0}mm · {:.0}°",
                                        e.focal_length_mm, e.apparent_fov_deg
                                    ),
                                )
                            })
                            .collect(),
                        GearSelection::Eyepiece,
                        cx.listener(|this, _, _, cx| {
                            let Some(optics) = cx.try_global::<GlobalOptics>().map(|g| g.0.clone())
                            else {
                                return;
                            };
                            let id = optics.update(cx, |m, cx| {
                                m.upsert_eyepiece(
                                    EyepieceGear {
                                        id: String::new(),
                                        name: "New Eyepiece".to_string(),
                                        focal_length_mm: 20.0,
                                        apparent_fov_deg: 52.0,
                                    },
                                    cx,
                                )
                            });
                            this.select_gear(GearSelection::Eyepiece(id), cx);
                        }),
                        cx,
                    ),
                )
                .into_any_element()
        };

        let border_variant = cx.theme().colors().border_variant;
        let surface_bg = cx.theme().colors().surface_background;

        v_flex()
            .w(SIDEBAR_WIDTH)
            .h_full()
            .p_3()
            .gap_3()
            .border_r_1()
            .border_color(border_variant)
            .bg(surface_bg.opacity(0.65))
            .child(tab_bar)
            .child(list_body)
            .into_any_element()
    }

    fn render_gear_group(
        &self,
        title: &'static str,
        items: Vec<(String, String, String)>,
        make_sel: impl Fn(String) -> GearSelection + 'static,
        on_add: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.theme().colors();
        let accent: Hsla = rgb(0xc084fc).into();

        v_flex()
            .w_full()
            .gap_1()
            .child(
                h_flex()
                    .w_full()
                    .justify_between()
                    .items_center()
                    .child(
                        div()
                            .text_size(px(10.0))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(colors.text_muted)
                            .child(title),
                    )
                    .child(
                        Button::new(("optics_add_gear", title.len()), "+ Add")
                            .style(ButtonStyle::Subtle)
                            .label_size(LabelSize::XSmall)
                            .on_click(on_add),
                    ),
            )
            .children(items.into_iter().enumerate().map(|(idx, (id, name, sub))| {
                let sel = make_sel(id.clone());
                let is_sel = self.selected_gear.as_ref() == Some(&sel);
                h_flex()
                    .id(("optics_gear_row", idx * 17 + title.len()))
                    .w_full()
                    .px_2()
                    .py_1()
                    .justify_between()
                    .gap_1()
                    .rounded_sm()
                    .cursor_pointer()
                    .bg(if is_sel {
                        accent.opacity(0.16)
                    } else {
                        colors.element_background.opacity(0.35)
                    })
                    .hover(|s| s.bg(colors.element_hover))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.select_gear(sel.clone(), cx);
                    }))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(11.5))
                            .text_color(colors.text)
                            .child(name),
                    )
                    .child(
                        div()
                            .font_buffer(cx)
                            .text_size(px(9.5))
                            .text_color(colors.text_muted)
                            .child(sub),
                    )
            }))
            .into_any_element()
    }

    fn render_train_editor(&self, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.theme().colors();
        let accent: Hsla = rgb(0xc084fc).into();

        let Some(train_id) = self.selected_train_id.clone() else {
            return v_flex()
                .flex_1()
                .h_full()
                .items_center()
                .justify_center()
                .child(Label::new("Select or create an optical train template").color(Color::Muted))
                .into_any_element();
        };

        let (catalog, train, resolved) = {
            let Some(optics) = cx.try_global::<GlobalOptics>().map(|g| g.0.read(cx)) else {
                return div().into_any_element();
            };
            let Some(tr) = optics.train(&train_id).cloned() else {
                return div().into_any_element();
            };
            let res = optics.resolve_train(&train_id);
            (optics.catalog().clone(), tr, res)
        };

        let is_camera = train.receiver.is_camera();
        let train_for_dup = train.id.clone();
        let train_for_del = train.id.clone();

        let mount_pills = h_flex()
            .w_full()
            .gap_1()
            .flex_wrap()
            .child(self.selector_pill(
                "optics_mount_none",
                "None",
                train.mount_id.is_none(),
                cx.listener({
                    let tr = train.clone();
                    move |_, _, _, cx| {
                        if let Some(optics) = cx.try_global::<GlobalOptics>().map(|g| g.0.clone()) {
                            optics.update(cx, |m, cx| {
                                let _ = m.update_train(
                                    &tr.id,
                                    &tr.name,
                                    None,
                                    tr.telescope_id.clone(),
                                    tr.focal_modifier,
                                    tr.receiver.clone(),
                                    cx,
                                );
                            });
                        }
                    }
                }),
                cx,
            ))
            .children(catalog.mounts.iter().enumerate().map(|(idx, mt)| {
                let selected = train.mount_id.as_deref() == Some(mt.id.as_str());
                let mid = mt.id.clone();
                let tr = train.clone();
                self.selector_pill(
                    ("optics_mount_opt", idx),
                    mt.name.clone(),
                    selected,
                    cx.listener(move |_, _, _, cx| {
                        if let Some(optics) = cx.try_global::<GlobalOptics>().map(|g| g.0.clone()) {
                            optics.update(cx, |m, cx| {
                                let _ = m.update_train(
                                    &tr.id,
                                    &tr.name,
                                    Some(mid.clone()),
                                    tr.telescope_id.clone(),
                                    tr.focal_modifier,
                                    tr.receiver.clone(),
                                    cx,
                                );
                            });
                        }
                    }),
                    cx,
                )
            }));

        let scope_pills = h_flex().w_full().gap_1().flex_wrap().children(
            catalog.telescopes.iter().enumerate().map(|(idx, sc)| {
                let selected = train.telescope_id == sc.id;
                let sid = sc.id.clone();
                let tr = train.clone();
                self.selector_pill(
                    ("optics_scope_opt", idx),
                    format!(
                        "{} ({:.0}/{:.0})",
                        sc.name, sc.aperture_mm, sc.focal_length_mm
                    ),
                    selected,
                    cx.listener(move |_, _, _, cx| {
                        if let Some(optics) = cx.try_global::<GlobalOptics>().map(|g| g.0.clone()) {
                            optics.update(cx, |m, cx| {
                                let _ = m.update_train(
                                    &tr.id,
                                    &tr.name,
                                    tr.mount_id.clone(),
                                    sid.clone(),
                                    tr.focal_modifier,
                                    tr.receiver.clone(),
                                    cx,
                                );
                            });
                        }
                    }),
                    cx,
                )
            }),
        );

        let mod_presets = [0.7_f64, 0.8, 1.0, 1.5, 2.0];
        let modifier_row = h_flex()
            .w_full()
            .gap_1p5()
            .items_center()
            .children(mod_presets.into_iter().enumerate().map(|(idx, val)| {
                let selected = (train.focal_modifier - val).abs() < 1e-3;
                let tr = train.clone();
                self.selector_pill(
                    ("optics_mod_preset", idx),
                    format!("{val:.1}×"),
                    selected,
                    cx.listener(move |this, _, _, cx| {
                        if let Some(optics) = cx.try_global::<GlobalOptics>().map(|g| g.0.clone()) {
                            optics.update(cx, |m, cx| {
                                let _ = m.update_train(
                                    &tr.id,
                                    &tr.name,
                                    tr.mount_id.clone(),
                                    tr.telescope_id.clone(),
                                    val,
                                    tr.receiver.clone(),
                                    cx,
                                );
                            });
                        }
                        this.focal_mod_input
                            .update(cx, |f, cx| f.set_text(format!("{val:.2}"), cx));
                    }),
                    cx,
                )
            }))
            .child(div().w(px(76.0)).child(self.focal_mod_input.clone()));

        let receiver_toggle = h_flex()
            .gap_1p5()
            .child(self.selector_pill(
                "optics_recv_camera",
                "Camera",
                is_camera,
                cx.listener({
                    let tr = train.clone();
                    let cam_id = catalog
                        .cameras
                        .first()
                        .map(|c| c.id.clone())
                        .unwrap_or_default();
                    move |_, _, _, cx| {
                        if tr.receiver.is_camera() || cam_id.is_empty() {
                            return;
                        }
                        if let Some(optics) = cx.try_global::<GlobalOptics>().map(|g| g.0.clone()) {
                            optics.update(cx, |m, cx| {
                                let _ = m.update_train(
                                    &tr.id,
                                    &tr.name,
                                    tr.mount_id.clone(),
                                    tr.telescope_id.clone(),
                                    tr.focal_modifier,
                                    OpticalReceiver::Camera {
                                        camera_id: cam_id.clone(),
                                        rotation_deg: 0.0,
                                    },
                                    cx,
                                );
                            });
                        }
                    }
                }),
                cx,
            ))
            .child(self.selector_pill(
                "optics_recv_eyepiece",
                "Eyepiece",
                !is_camera,
                cx.listener({
                    let tr = train.clone();
                    let ep_id = catalog
                        .eyepieces
                        .first()
                        .map(|e| e.id.clone())
                        .unwrap_or_default();
                    move |_, _, _, cx| {
                        if !tr.receiver.is_camera() || ep_id.is_empty() {
                            return;
                        }
                        if let Some(optics) = cx.try_global::<GlobalOptics>().map(|g| g.0.clone()) {
                            optics.update(cx, |m, cx| {
                                let _ = m.update_train(
                                    &tr.id,
                                    &tr.name,
                                    tr.mount_id.clone(),
                                    tr.telescope_id.clone(),
                                    tr.focal_modifier,
                                    OpticalReceiver::Eyepiece {
                                        eyepiece_id: ep_id.clone(),
                                    },
                                    cx,
                                );
                            });
                        }
                    }
                }),
                cx,
            ));

        let receiver_details = match &train.receiver {
            OpticalReceiver::Camera {
                camera_id,
                rotation_deg: _,
            } => v_flex()
                .w_full()
                .gap_2()
                .child(h_flex().w_full().gap_1().flex_wrap().children(
                    catalog.cameras.iter().enumerate().map(|(idx, cam)| {
                        let selected = camera_id == &cam.id;
                        let cid = cam.id.clone();
                        let tr = train.clone();
                        let rot = match tr.receiver {
                            OpticalReceiver::Camera { rotation_deg, .. } => rotation_deg,
                            _ => 0.0,
                        };
                        self.selector_pill(
                            ("optics_cam_opt", idx),
                            cam.name.clone(),
                            selected,
                            cx.listener(move |_, _, _, cx| {
                                if let Some(optics) =
                                    cx.try_global::<GlobalOptics>().map(|g| g.0.clone())
                                {
                                    optics.update(cx, |m, cx| {
                                        let _ = m.update_train(
                                            &tr.id,
                                            &tr.name,
                                            tr.mount_id.clone(),
                                            tr.telescope_id.clone(),
                                            tr.focal_modifier,
                                            OpticalReceiver::Camera {
                                                camera_id: cid.clone(),
                                                rotation_deg: rot,
                                            },
                                            cx,
                                        );
                                    });
                                }
                            }),
                            cx,
                        )
                    }),
                ))
                .child(
                    h_flex()
                        .w_full()
                        .gap_2()
                        .items_center()
                        .child(
                            div()
                                .text_size(px(11.0))
                                .text_color(colors.text_muted)
                                .child("Rotation (PA)"),
                        )
                        .child(div().flex_1().child(self.rotation_slider.clone()))
                        .child(div().w(px(76.0)).child(self.rotation_input.clone())),
                )
                .into_any_element(),
            OpticalReceiver::Eyepiece { eyepiece_id } => h_flex()
                .w_full()
                .gap_1()
                .flex_wrap()
                .children(catalog.eyepieces.iter().enumerate().map(|(idx, ep)| {
                    let selected = eyepiece_id == &ep.id;
                    let eid = ep.id.clone();
                    let tr = train.clone();
                    self.selector_pill(
                        ("optics_ep_opt", idx),
                        format!(
                            "{} ({:.0}mm · {:.0}°)",
                            ep.name, ep.focal_length_mm, ep.apparent_fov_deg
                        ),
                        selected,
                        cx.listener(move |_, _, _, cx| {
                            if let Some(optics) =
                                cx.try_global::<GlobalOptics>().map(|g| g.0.clone())
                            {
                                optics.update(cx, |m, cx| {
                                    let _ = m.update_train(
                                        &tr.id,
                                        &tr.name,
                                        tr.mount_id.clone(),
                                        tr.telescope_id.clone(),
                                        tr.focal_modifier,
                                        OpticalReceiver::Eyepiece {
                                            eyepiece_id: eid.clone(),
                                        },
                                        cx,
                                    );
                                });
                            }
                        }),
                        cx,
                    )
                }))
                .into_any_element(),
        };

        v_flex()
            .flex_1()
            .h_full()
            .p_4()
            .gap_3()
            .child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .items_center()
                    .child(div().flex_1().child(self.train_name_input.clone()))
                    .child(
                        Button::new("optics_dup_train_btn", "Duplicate")
                            .style(ButtonStyle::Subtle)
                            .label_size(LabelSize::Small)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if let Some(optics) =
                                    cx.try_global::<GlobalOptics>().map(|g| g.0.clone())
                                {
                                    let new_id = optics.update(cx, |m, cx| {
                                        m.duplicate_train(&train_for_dup, cx).ok()
                                    });
                                    if let Some(id) = new_id {
                                        this.select_train(&id, window, cx);
                                    }
                                }
                            })),
                    )
                    .child(
                        Button::new("optics_del_train_btn", "Delete")
                            .style(ButtonStyle::Subtle)
                            .label_size(LabelSize::Small)
                            .color(Color::Error)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if let Some(optics) =
                                    cx.try_global::<GlobalOptics>().map(|g| g.0.clone())
                                {
                                    optics.update(cx, |m, cx| {
                                        m.delete_train(&train_for_del, cx);
                                    });
                                    let next_id =
                                        optics.read(cx).trains().first().map(|t| t.id.clone());
                                    if let Some(id) = next_id {
                                        this.select_train(&id, window, cx);
                                    } else {
                                        this.selected_train_id = None;
                                        cx.notify();
                                    }
                                }
                            })),
                    ),
            )
            .child(Divider::horizontal())
            .child(self.form_row("Mount", mount_pills, cx))
            .child(self.form_row("Telescope", scope_pills, cx))
            .child(self.form_row("Barlow / Reducer", modifier_row, cx))
            .child(self.form_row("Receiver", receiver_toggle, cx))
            .child(receiver_details)
            .when_some(resolved, |el, res| {
                el.child(Divider::horizontal())
                    .child(self.render_train_preview_card(&res, accent, cx))
            })
            .into_any_element()
    }

    fn render_train_preview_card(
        &self,
        resolved: &ResolvedOpticalTrain,
        accent: Hsla,
        cx: &App,
    ) -> AnyElement {
        let colors = cx.theme().colors();
        let summary_line = format!(
            "{:.0} mm · f/{:.1}",
            resolved.effective_focal_length_mm, resolved.effective_focal_ratio
        );
        let detail_line = resolved.hud_detail();
        let receiver_clone = resolved.receiver.clone();

        h_flex()
            .w_full()
            .p_3()
            .gap_4()
            .items_center()
            .rounded_lg()
            .bg(colors.surface_background.opacity(0.65))
            .border_1()
            .border_color(colors.border_variant)
            .child(
                v_flex()
                    .flex_1()
                    .gap_1()
                    .child(
                        div()
                            .text_size(px(10.0))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(colors.text_muted)
                            .child("COMPUTED FIELD OF VIEW"),
                    )
                    .child(
                        div()
                            .font_buffer(cx)
                            .text_size(px(13.0))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(colors.text)
                            .child(summary_line),
                    )
                    .child(
                        div()
                            .font_buffer(cx)
                            .text_size(px(11.5))
                            .text_color(accent)
                            .child(detail_line),
                    )
                    .child(
                        div()
                            .text_size(px(10.5))
                            .text_color(colors.text_muted)
                            .child("Dashed circle = Full Moon (0.52°) for scale"),
                    ),
            )
            .child(
                div()
                    .w(px(160.0))
                    .h(px(120.0))
                    .rounded_md()
                    .bg(rgb(0x090d16))
                    .border_1()
                    .border_color(colors.border_variant)
                    .child(
                        gpui::canvas(
                            |_bounds, _window, _cx| {},
                            move |bounds, (), window, _cx| {
                                paint_schematic_fov(bounds, &receiver_clone, accent, window);
                            },
                        )
                        .size_full(),
                    ),
            )
            .into_any_element()
    }

    fn render_gear_editor(&self, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.theme().colors();
        let Some(sel) = self.selected_gear.clone() else {
            return v_flex()
                .flex_1()
                .h_full()
                .items_center()
                .justify_center()
                .child(Label::new("Select a gear item from the library").color(Color::Muted))
                .into_any_element();
        };

        let ref_count = cx
            .try_global::<GlobalOptics>()
            .map(|g| {
                let cat = g.0.read(cx).catalog();
                match &sel {
                    GearSelection::Mount(id) => cat.trains_referencing_mount(id),
                    GearSelection::Telescope(id) => cat.trains_referencing_telescope(id),
                    GearSelection::Camera(id) => cat.trains_referencing_camera(id),
                    GearSelection::Eyepiece(id) => cat.trains_referencing_eyepiece(id),
                }
            })
            .unwrap_or(0);

        let can_delete = matches!(sel, GearSelection::Mount(_)) || ref_count == 0;
        let sel_for_del = sel.clone();

        let body = match &sel {
            GearSelection::Mount(_) => v_flex()
                .w_full()
                .gap_2()
                .child(self.form_row("Name", self.gear_name_input.clone(), cx))
                .child(
                    self.form_row(
                        "Tracking Geometry",
                        h_flex()
                            .gap_1p5()
                            .child(self.selector_pill(
                                "optics_gear_mt_eq",
                                "Equatorial",
                                self.gear_mount_type == MountType::Equatorial,
                                cx.listener(|this, _, _, cx| {
                                    this.gear_mount_type = MountType::Equatorial;
                                    cx.notify();
                                }),
                                cx,
                            ))
                            .child(self.selector_pill(
                                "optics_gear_mt_altaz",
                                "Alt-Az",
                                self.gear_mount_type == MountType::AltAz,
                                cx.listener(|this, _, _, cx| {
                                    this.gear_mount_type = MountType::AltAz;
                                    cx.notify();
                                }),
                                cx,
                            )),
                        cx,
                    ),
                )
                .into_any_element(),
            GearSelection::Telescope(_) => v_flex()
                .w_full()
                .gap_2()
                .child(self.form_row("Name", self.gear_name_input.clone(), cx))
                .child(self.form_row("Aperture (mm)", self.gear_field_a_input.clone(), cx))
                .child(self.form_row("Focal Length (mm)", self.gear_field_b_input.clone(), cx))
                .into_any_element(),
            GearSelection::Camera(_) => v_flex()
                .w_full()
                .gap_2()
                .child(self.form_row("Name", self.gear_name_input.clone(), cx))
                .child(self.form_row("Sensor Width (mm)", self.gear_field_a_input.clone(), cx))
                .child(self.form_row("Sensor Height (mm)", self.gear_field_b_input.clone(), cx))
                .child(self.form_row("Pixel Size (µm)", self.gear_field_c_input.clone(), cx))
                .into_any_element(),
            GearSelection::Eyepiece(_) => v_flex()
                .w_full()
                .gap_2()
                .child(self.form_row("Name", self.gear_name_input.clone(), cx))
                .child(self.form_row("Focal Length (mm)", self.gear_field_a_input.clone(), cx))
                .child(self.form_row("Apparent FOV (°)", self.gear_field_b_input.clone(), cx))
                .into_any_element(),
        };

        v_flex()
            .flex_1()
            .h_full()
            .p_4()
            .gap_3()
            .child(body)
            .child(
                h_flex()
                    .w_full()
                    .justify_between()
                    .items_center()
                    .child(
                        Button::new("optics_gear_delete_btn", "Delete")
                            .style(ButtonStyle::Subtle)
                            .label_size(LabelSize::Small)
                            .color(Color::Error)
                            .disabled(!can_delete)
                            .when(!can_delete, |b| {
                                b.tooltip(Tooltip::text(format!(
                                    "Used by {ref_count} optical train template(s)"
                                )))
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let Some(optics) =
                                    cx.try_global::<GlobalOptics>().map(|g| g.0.clone())
                                else {
                                    return;
                                };
                                let ok = optics.update(cx, |m, cx| match &sel_for_del {
                                    GearSelection::Mount(id) => m.delete_mount(id, cx),
                                    GearSelection::Telescope(id) => m.delete_telescope(id, cx),
                                    GearSelection::Camera(id) => m.delete_camera(id, cx),
                                    GearSelection::Eyepiece(id) => m.delete_eyepiece(id, cx),
                                });
                                if ok {
                                    this.selected_gear = None;
                                    cx.notify();
                                }
                            })),
                    )
                    .child(
                        Button::new("optics_gear_save_btn", "Save Gear")
                            .style(ButtonStyle::Filled)
                            .label_size(LabelSize::Small)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.save_gear_editor(cx);
                            })),
                    ),
            )
            .when_some(self.status_message.as_ref(), |el, msg| {
                el.child(
                    div()
                        .text_size(px(11.0))
                        .text_color(colors.text_muted)
                        .child(msg.clone()),
                )
            })
            .into_any_element()
    }

    fn form_row(&self, label: &'static str, control: impl IntoElement, cx: &App) -> AnyElement {
        v_flex()
            .w_full()
            .gap_1()
            .child(
                div()
                    .text_size(px(10.5))
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(cx.theme().colors().text_muted)
                    .child(label),
            )
            .child(control)
            .into_any_element()
    }

    fn selector_pill(
        &self,
        id: impl Into<gpui::ElementId>,
        label: impl Into<gpui::SharedString>,
        selected: bool,
        on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
        cx: &App,
    ) -> AnyElement {
        let colors = cx.theme().colors();
        let accent: Hsla = rgb(0xc084fc).into();
        let label: gpui::SharedString = label.into();

        div()
            .id(id)
            .px_2p5()
            .py_1()
            .rounded_md()
            .cursor_pointer()
            .text_size(px(11.5))
            .bg(if selected {
                accent.opacity(0.18)
            } else {
                colors.element_background.opacity(0.55)
            })
            .border_1()
            .border_color(if selected {
                accent.opacity(0.75)
            } else {
                colors.border_variant
            })
            .text_color(if selected {
                colors.text
            } else {
                colors.text_muted
            })
            .hover(|s| s.bg(colors.element_hover))
            .on_click(on_click)
            .child(label)
            .into_any_element()
    }
}

impl Render for OpticsManagerWindow {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let bg = cx.theme().colors().background;
        let main_pane = match self.tab {
            SidebarTab::Templates => self.render_train_editor(cx),
            SidebarTab::GearLibrary => self.render_gear_editor(cx),
        };

        h_flex()
            .id("optics_manager_root")
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(bg)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" {
                    window.focus(&this.focus_handle, cx);
                }
            }))
            .child(self.render_sidebar(cx))
            .child(main_pane)
    }
}

fn paint_schematic_fov(
    bounds: Bounds<Pixels>,
    receiver: &ResolvedReceiver,
    accent: Hsla,
    window: &mut Window,
) {
    let w = f32::from(bounds.size.width);
    let h = f32::from(bounds.size.height);
    if w <= 10.0 || h <= 10.0 {
        return;
    }
    let cx_px = f32::from(bounds.origin.x) + w * 0.5;
    let cy_px = f32::from(bounds.origin.y) + h * 0.5;

    let max_fov_deg = match receiver {
        ResolvedReceiver::Camera {
            fov_width_deg,
            fov_height_deg,
            ..
        } => fov_width_deg.max(*fov_height_deg).max(0.52),
        ResolvedReceiver::Eyepiece { true_fov_deg, .. } => (*true_fov_deg).max(0.52),
    };
    let px_per_deg = ((w.min(h) * 0.74) / (max_fov_deg as f32)).max(1.0);

    // Subtle 0.52° Full Moon reference disc at center
    let moon_r = (0.26_f32 * px_per_deg).max(2.0);
    let mut moon_path = PathBuilder::stroke(px(1.0));
    for i in 0..=48 {
        let a = (i as f32 / 48.0) * TAU;
        let pt = point(px(cx_px + a.cos() * moon_r), px(cy_px + a.sin() * moon_r));
        if i == 0 {
            moon_path.move_to(pt);
        } else {
            moon_path.line_to(pt);
        }
    }
    if let Ok(built) = moon_path.build() {
        window.paint_path(built, rgb(0x94a3b8).alpha(0.35));
    }

    match receiver {
        ResolvedReceiver::Camera {
            fov_width_deg,
            fov_height_deg,
            rotation_deg,
            ..
        } => {
            let hw = (*fov_width_deg as f32) * 0.5 * px_per_deg;
            let hh = (*fov_height_deg as f32) * 0.5 * px_per_deg;
            let (sin_r, cos_r) = (*rotation_deg as f32).to_radians().sin_cos();
            let rot = |lx: f32, ly: f32| -> Point<Pixels> {
                point(
                    px(cx_px + lx * cos_r - ly * sin_r),
                    px(cy_px - (lx * sin_r + ly * cos_r)),
                )
            };
            let mut rect = PathBuilder::stroke(px(1.5));
            rect.move_to(rot(-hw, -hh));
            rect.line_to(rot(hw, -hh));
            rect.line_to(rot(hw, hh));
            rect.line_to(rot(-hw, hh));
            rect.close();
            if let Ok(built) = rect.build() {
                window.paint_path(built, accent.opacity(0.9));
            }
        }
        ResolvedReceiver::Eyepiece { true_fov_deg, .. } => {
            let r = ((*true_fov_deg as f32) * 0.5 * px_per_deg).max(4.0);
            let mut circle = PathBuilder::stroke(px(1.5));
            for i in 0..=64 {
                let a = (i as f32 / 64.0) * TAU;
                let pt = point(px(cx_px + a.cos() * r), px(cy_px + a.sin() * r));
                if i == 0 {
                    circle.move_to(pt);
                } else {
                    circle.line_to(pt);
                }
            }
            if let Ok(built) = circle.build() {
                window.paint_path(built, accent.opacity(0.9));
            }
        }
    }
}
