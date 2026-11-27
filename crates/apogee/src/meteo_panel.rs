use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use components::LogicState;
use gpui::{
    AnyElement, App, AppContext, Context, Entity, EventEmitter, FocusHandle, Focusable, FontWeight,
    Hsla, IntoElement, Render, SharedString, Window, div, prelude::*, px, rgb,
};
use meteo::{
    AstroForecast, ForecastCache, ForecastLocation, HourlyForecast, OpenMeteoProvider,
    WeatherProvider, clearoutside_url, meteoblue_seeing_url,
};
use observer::GlobalObserver;
use planetarium::CloudFieldSnapshot;
use settings::{GlobalSettings, QuickLayer, ToggleMeteo};
use status_bar::{GlobalPlanetariumStatus, MeteoFetchIndicator};
use ui::{
    ActiveTheme, Button, ButtonCommon, ButtonSize, ButtonStyle, Clickable, IconButton, IconName,
    IconSize, LabelSize, Tooltip, h_flex, v_flex,
};
use workspace::{
    WorkspaceKind,
    dock::DockPosition,
    panel::{Panel, PanelEvent},
};

const CACHE_TTL_SECS: i64 = 1800;

#[derive(Clone, Debug, PartialEq)]
pub enum MeteoStatus {
    Idle,
    Loading,
    Ready {
        forecast: Arc<AstroForecast>,
        is_stale_fallback: bool,
    },
    Error(String),
}

#[derive(Clone)]
pub struct GlobalMeteo(pub Entity<MeteoModel>);

impl gpui::Global for GlobalMeteo {}

#[derive(Clone)]
pub struct GlobalMeteoPanel(pub Entity<MeteoPanel>);

impl gpui::Global for GlobalMeteoPanel {}

pub struct MeteoModel {
    status: MeteoStatus,
    last_location: Option<ForecastLocation>,
    provider: Arc<dyn WeatherProvider>,
    cache: ForecastCache,
    in_flight_seq: u64,
}

impl MeteoModel {
    pub fn status(&self) -> &MeteoStatus {
        &self.status
    }

    pub fn forecast(&self) -> Option<&Arc<AstroForecast>> {
        match &self.status {
            MeteoStatus::Ready { forecast, .. } => Some(forecast),
            _ => None,
        }
    }

    pub fn cloud_field_for_unix(&self, unix_seconds: f64) -> Option<CloudFieldSnapshot> {
        let forecast = self.forecast()?;
        let field = forecast.interpolated_clouds(unix_seconds)?;
        Some(CloudFieldSnapshot {
            cells: field.cells,
            half_extent_km: field.half_extent_km,
            wind_u_kmh: field.wind_u_kmh,
            wind_v_kmh: field.wind_v_kmh,
            phase_hours: field.phase_hours,
        })
    }

    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        if let Some(loc) = self.last_location {
            self.start_fetch(loc, true, cx);
        }
    }

    fn sync_location(&mut self, loc: ForecastLocation, cx: &mut Context<Self>) {
        if self
            .last_location
            .is_some_and(|prev| prev.approx_eq(&loc, 0.01))
        {
            return;
        }
        self.last_location = Some(loc);
        let now = now_unix_secs();
        if let Some(cached) =
            self.cache
                .load_if_fresh(self.provider.cache_key(loc), loc, now, CACHE_TTL_SECS)
        {
            self.status = MeteoStatus::Ready {
                forecast: Arc::new(cached),
                is_stale_fallback: false,
            };
            push_status_feedback(
                LogicState::Valid,
                format!(
                    "Meteo: Cached ({:.2}°, {:.2}°)",
                    loc.latitude_deg, loc.longitude_deg
                ),
                Some(Duration::from_secs(5)),
                cx,
            );
            cx.notify();
            return;
        }
        self.start_fetch(loc, false, cx);
    }

    fn start_fetch(&mut self, loc: ForecastLocation, force_network: bool, cx: &mut Context<Self>) {
        self.in_flight_seq = self.in_flight_seq.wrapping_add(1);
        let seq = self.in_flight_seq;
        if !force_network || self.forecast().is_none() {
            self.status = MeteoStatus::Loading;
            cx.notify();
        }
        push_status_feedback(
            LogicState::Pending,
            format!(
                "Meteo: Fetching ({:.2}°, {:.2}°)…",
                loc.latitude_deg, loc.longitude_deg
            ),
            None,
            cx,
        );

        let provider = self.provider.clone();
        let cache = self.cache.clone();

        cx.spawn(async move |this, cx| {
            let result = tokio::spawn(async move { provider.fetch_forecast(loc).await }).await;
            let _ = this.update(cx, |model: &mut MeteoModel, cx| {
                if model.in_flight_seq != seq {
                    return;
                }
                match result {
                    Ok(Ok(forecast)) => {
                        let cache_clone = cache.clone();
                        let forecast_arc = Arc::new(forecast);
                        let to_save = forecast_arc.clone();
                        tokio::task::spawn_blocking(move || {
                            if let Err(err) = cache_clone.save(&to_save) {
                                tracing::warn!("Failed to save meteo cache: {err}");
                            }
                        });
                        model.status = MeteoStatus::Ready {
                            forecast: forecast_arc,
                            is_stale_fallback: false,
                        };
                        push_status_feedback(
                            LogicState::Valid,
                            format!(
                                "Meteo: Updated ({:.2}°, {:.2}°)",
                                loc.latitude_deg, loc.longitude_deg
                            ),
                            Some(Duration::from_secs(6)),
                            cx,
                        );
                    }
                    Ok(Err(err)) => {
                        tracing::warn!("Meteo fetch failed: {err}");
                        if let Some(stale) = cache.load_any(model.provider.cache_key(loc), loc) {
                            model.status = MeteoStatus::Ready {
                                forecast: Arc::new(stale),
                                is_stale_fallback: true,
                            };
                            push_status_feedback(
                                LogicState::Invalid,
                                "Meteo: Fetch failed (using cache)",
                                Some(Duration::from_secs(8)),
                                cx,
                            );
                        } else {
                            model.status = MeteoStatus::Error(err.to_string());
                            push_status_feedback(
                                LogicState::Invalid,
                                "Meteo: Fetch failed",
                                Some(Duration::from_secs(8)),
                                cx,
                            );
                        }
                    }
                    Err(join_err) => {
                        model.status = MeteoStatus::Error(format!("Task failed: {join_err}"));
                        push_status_feedback(
                            LogicState::Invalid,
                            "Meteo: Fetch failed",
                            Some(Duration::from_secs(8)),
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }
}

pub fn init(cx: &mut App) {
    let observer_entity = cx.try_global::<GlobalObserver>().map(|g| g.0.clone());
    let initial_loc = observer_entity.as_ref().map(|obs| {
        let loc = obs.read(cx).active_location();
        ForecastLocation::new(loc.latitude_deg, loc.longitude_deg)
    });

    let meteo_model = cx.new(|cx| {
        let mut model = MeteoModel {
            status: MeteoStatus::Idle,
            last_location: None,
            provider: Arc::new(OpenMeteoProvider::new()),
            cache: ForecastCache::open_default(),
            in_flight_seq: 0,
        };
        if let Some(loc) = initial_loc {
            model.sync_location(loc, cx);
        }
        if let Some(obs) = observer_entity {
            cx.observe(&obs, |this: &mut MeteoModel, obs, cx| {
                let loc = obs.read(cx).active_location();
                this.sync_location(
                    ForecastLocation::new(loc.latitude_deg, loc.longitude_deg),
                    cx,
                );
            })
            .detach();
        }
        model
    });
    cx.set_global(GlobalMeteo(meteo_model));

    cx.on_action(|_: &ToggleMeteo, cx| {
        if let Some(panel) = cx.try_global::<GlobalMeteoPanel>().map(|g| g.0.clone()) {
            panel.update(cx, |this, cx| {
                this.toggle_panel(cx);
            });
        }
    });

    cx.observe_new(
        |workbench: &mut workspace::workbench::Workbench, window, cx| {
            if let Some(window) = window {
                let panel = MeteoPanel::build(cx);
                cx.set_global(GlobalMeteoPanel(panel.clone()));
                workbench.add_panel(panel, window, cx);
            }
        },
    )
    .detach();
}

#[derive(Clone, Debug, PartialEq)]
struct MeteoObserverSnapshot {
    site_name: String,
    lat_deg: f64,
    lon_deg: f64,
    active_hour_unix: Option<i64>,
}

impl MeteoObserverSnapshot {
    fn same_display_state(&self, other: &Self) -> bool {
        self.site_name == other.site_name
            && self.lat_deg.to_bits() == other.lat_deg.to_bits()
            && self.lon_deg.to_bits() == other.lon_deg.to_bits()
            && self.active_hour_unix == other.active_hour_unix
    }
}

fn read_observer_snapshot(cx: &App) -> MeteoObserverSnapshot {
    let (site_name, lat_deg, lon_deg, active_unix) = cx
        .try_global::<GlobalObserver>()
        .map(|g| {
            let obs = g.0.read(cx);
            let prof = obs.active_profile();
            (
                prof.name.clone(),
                prof.location.latitude_deg,
                prof.location.longitude_deg,
                obs.clock().unix_seconds_or_now(),
            )
        })
        .unwrap_or_else(|| ("Observatory".to_string(), 0.0, 0.0, now_unix_secs() as f64));

    let active_hour_unix = cx.try_global::<GlobalMeteo>().and_then(|g| {
        g.0.read(cx)
            .forecast()
            .and_then(|forecast| forecast.hour_at(active_unix))
            .map(|h| h.unix_seconds)
    });

    MeteoObserverSnapshot {
        site_name,
        lat_deg,
        lon_deg,
        active_hour_unix,
    }
}

pub struct MeteoPanel {
    focus_handle: FocusHandle,
    selected_day_idx: Option<usize>,
    observer_snapshot: MeteoObserverSnapshot,
}

impl EventEmitter<PanelEvent> for MeteoPanel {}

impl Focusable for MeteoPanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl MeteoPanel {
    pub fn build(cx: &mut App) -> Entity<Self> {
        cx.new(|cx| {
            if let Some(meteo) = cx.try_global::<GlobalMeteo>().map(|g| g.0.clone()) {
                cx.observe(&meteo, |this: &mut Self, _m, cx| {
                    this.observer_snapshot = read_observer_snapshot(cx);
                    cx.notify();
                })
                .detach();
            }
            if let Some(obs) = cx.try_global::<GlobalObserver>().map(|g| g.0.clone()) {
                cx.observe(&obs, |this: &mut Self, _o, cx| {
                    let next = read_observer_snapshot(cx);
                    if !this.observer_snapshot.same_display_state(&next) {
                        this.observer_snapshot = next;
                        cx.notify();
                    }
                })
                .detach();
            }
            if let Some(settings) = cx.try_global::<GlobalSettings>().map(|g| g.0.clone()) {
                cx.observe(&settings, |_this, _s, cx| cx.notify()).detach();
            }
            Self {
                focus_handle: cx.focus_handle(),
                selected_day_idx: None,
                observer_snapshot: read_observer_snapshot(cx),
            }
        })
    }

    pub fn toggle_panel(&self, cx: &mut Context<Self>) {
        cx.emit(PanelEvent::Toggle);
    }

    fn render_header(&self, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.theme().colors();
        let site_name = self.observer_snapshot.site_name.clone();
        let lat = self.observer_snapshot.lat_deg;
        let lon = self.observer_snapshot.lon_deg;

        let clouds_active = cx
            .try_global::<GlobalSettings>()
            .is_some_and(|g| QuickLayer::Clouds.is_visible(g.0.read(cx)));

        let (provider_label, is_stale) = cx
            .try_global::<GlobalMeteo>()
            .map(|g| match g.0.read(cx).status() {
                MeteoStatus::Ready {
                    forecast,
                    is_stale_fallback,
                } => (forecast.provider_name.clone(), *is_stale_fallback),
                _ => ("Open-Meteo".to_string(), false),
            })
            .unwrap_or_else(|| ("Open-Meteo".to_string(), false));

        v_flex()
            .w_full()
            .gap_1p5()
            .px_3()
            .py_2()
            .border_b_1()
            .border_color(colors.border_variant)
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1p5()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(colors.text)
                                    .child(site_name),
                            )
                            .child(
                                div()
                                    .px_1p5()
                                    .py_0p5()
                                    .rounded_sm()
                                    .bg(colors.element_background)
                                    .text_xs()
                                    .text_color(colors.text_muted)
                                    .child(if is_stale {
                                        format!("{provider_label} (cached)")
                                    } else {
                                        provider_label
                                    }),
                            ),
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1()
                            .child(
                                IconButton::new("meteo_clouds_toggle", IconName::Eye)
                                    .size(ButtonSize::Compact)
                                    .icon_size(IconSize::Small)
                                    .style(if clouds_active {
                                        ButtonStyle::Filled
                                    } else {
                                        ButtonStyle::Subtle
                                    })
                                    .tooltip(Tooltip::text("Toggle Planetarium Cloud Dome"))
                                    .on_click(|_ev, _win, cx| {
                                        if let Some(settings) =
                                            cx.try_global::<GlobalSettings>().map(|g| g.0.clone())
                                        {
                                            settings.update(cx, |m, cx| {
                                                QuickLayer::Clouds.toggle(m, cx);
                                            });
                                        }
                                    }),
                            )
                            .child(
                                Button::new("meteo_refresh_btn", "Refresh")
                                    .label_size(LabelSize::XSmall)
                                    .style(ButtonStyle::Subtle)
                                    .tooltip(Tooltip::text("Refresh Forecast"))
                                    .on_click(|_ev, _win, cx| {
                                        if let Some(meteo) =
                                            cx.try_global::<GlobalMeteo>().map(|g| g.0.clone())
                                        {
                                            meteo.update(cx, |m, cx| m.refresh(cx));
                                        }
                                    }),
                            ),
                    ),
            )
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_xs()
                            .text_color(colors.text_muted)
                            .child(format!("{lat:.2}°, {lon:.2}°")),
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1()
                            .child(
                                Button::new("meteo_link_clearoutside", "ClearOutside")
                                    .label_size(LabelSize::XSmall)
                                    .style(ButtonStyle::Subtle)
                                    .on_click(move |_ev, _win, cx| {
                                        cx.open_url(&clearoutside_url(lat, lon));
                                    }),
                            )
                            .child(
                                Button::new("meteo_link_meteoblue", "Meteoblue")
                                    .label_size(LabelSize::XSmall)
                                    .style(ButtonStyle::Subtle)
                                    .on_click(move |_ev, _win, cx| {
                                        cx.open_url(&meteoblue_seeing_url(lat, lon));
                                    }),
                            ),
                    ),
            )
            .into_any_element()
    }

    fn render_summary_card(&self, hour: &HourlyForecast, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.theme().colors();
        let score_color = quality_color(hour.quality_score);
        let dew_risk = hour.dew_spread_c < 2.0;

        v_flex()
            .w_full()
            .gap_2()
            .p_2p5()
            .rounded_md()
            .bg(colors.elevated_surface_background)
            .border_1()
            .border_color(colors.border_variant)
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .px_2()
                                    .py_0p5()
                                    .rounded_sm()
                                    .bg(score_color.opacity(0.22))
                                    .border_1()
                                    .border_color(score_color.opacity(0.6))
                                    .text_xs()
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(score_color)
                                    .child(format!("Score {}", hour.quality_score)),
                            )
                            .child(div().text_xs().text_color(colors.text_muted).child(format!(
                                "Clouds {:.0}% (L{:.0}/M{:.0}/H{:.0})",
                                hour.clouds.total * 100.0,
                                hour.clouds.low * 100.0,
                                hour.clouds.mid * 100.0,
                                hour.clouds.high * 100.0,
                            ))),
                    )
                    .when(dew_risk, |el| {
                        el.child(
                            div()
                                .px_1p5()
                                .py_0p5()
                                .rounded_sm()
                                .bg(rgb(0xe05a5a).opacity(0.2))
                                .text_xs()
                                .text_color(rgb(0xf07878))
                                .child("Dew Risk"),
                        )
                    }),
            )
            .child(
                h_flex()
                    .w_full()
                    .justify_between()
                    .gap_2()
                    .child(metric_pill(
                        "Seeing",
                        format!("{:.1}\" ({}/5)", hour.seeing_arcsec, hour.seeing_index),
                        cx,
                    ))
                    .child(metric_pill(
                        "Transp",
                        format!("{}/5", hour.transparency_index),
                        cx,
                    ))
                    .child(metric_pill(
                        "Jet",
                        format!("{:.0} km/h", hour.jet_stream_kmh),
                        cx,
                    ))
                    .child(metric_pill(
                        "Wind",
                        format!("{:.0}/{:.0}", hour.wind_speed_kmh, hour.wind_gusts_kmh),
                        cx,
                    )),
            )
            .child(
                h_flex()
                    .w_full()
                    .justify_between()
                    .gap_2()
                    .child(metric_pill(
                        "Temp",
                        format!("{:.1}°C", hour.temperature_c),
                        cx,
                    ))
                    .child(metric_pill(
                        "Dew",
                        format!("{:.1}°C (Δ{:.1}°)", hour.dew_point_c, hour.dew_spread_c),
                        cx,
                    ))
                    .child(metric_pill(
                        "RH",
                        format!("{:.0}%", hour.relative_humidity_pct),
                        cx,
                    ))
                    .child(metric_pill(
                        "Rain",
                        format!("{:.1} mm", hour.precipitation_mm),
                        cx,
                    )),
            )
            .into_any_element()
    }

    fn render_hourly_matrix(
        &self,
        forecast: &AstroForecast,
        active_hour_unix: Option<i64>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.theme().colors();

        let filtered: Vec<&HourlyForecast> = match self.selected_day_idx {
            Some(day) => forecast.hourly.iter().skip(day * 24).take(24).collect(),
            None => forecast.hourly.iter().take(48).collect(),
        };

        let day_tabs = h_flex()
            .w_full()
            .gap_1()
            .child(
                Button::new("meteo_day_all", "48h")
                    .label_size(LabelSize::XSmall)
                    .style(if self.selected_day_idx.is_none() {
                        ButtonStyle::Filled
                    } else {
                        ButtonStyle::Subtle
                    })
                    .on_click(cx.listener(|this, _ev, _win, cx| {
                        this.selected_day_idx = None;
                        cx.notify();
                    })),
            )
            .children((0..3).map(|d| {
                let active = self.selected_day_idx == Some(d);
                Button::new(("meteo_day_tab", d), format!("Day {}", d + 1))
                    .label_size(LabelSize::XSmall)
                    .style(if active {
                        ButtonStyle::Filled
                    } else {
                        ButtonStyle::Subtle
                    })
                    .on_click(cx.listener(move |this, _ev, _win, cx| {
                        this.selected_day_idx = Some(d);
                        cx.notify();
                    }))
            }));

        let row_labels = v_flex()
            .flex_none()
            .w(px(54.0))
            .border_r_1()
            .border_color(colors.border_variant)
            .child(matrix_label_cell("Hour", cx))
            .child(matrix_label_cell("Score", cx))
            .child(matrix_label_cell("Total", cx))
            .child(matrix_label_cell("Low", cx))
            .child(matrix_label_cell("Mid", cx))
            .child(matrix_label_cell("High", cx))
            .child(matrix_label_cell("See", cx))
            .child(matrix_label_cell("Trn", cx))
            .child(matrix_label_cell("Wind", cx))
            .child(matrix_label_cell("Temp", cx))
            .child(matrix_label_cell("DewΔ", cx))
            .child(matrix_label_cell("RH%", cx));

        let columns = h_flex()
            .id("meteo_hourly_scroll")
            .flex_1()
            .overflow_x_scroll()
            .children(filtered.into_iter().enumerate().map(|(idx, h)| {
                let is_active = active_hour_unix == Some(h.unix_seconds);
                let target_unix = h.unix_seconds as f64;
                let hour_num = ((h.unix_seconds / 3600).rem_euclid(24)) as u32;

                v_flex()
                    .id(("meteo_hour_col", idx))
                    .flex_none()
                    .w(px(34.0))
                    .cursor_pointer()
                    .when(is_active, |el| {
                        el.bg(colors.element_active.opacity(0.45))
                            .border_1()
                            .border_color(colors.border_focused)
                    })
                    .hover(|s| s.bg(colors.element_hover.opacity(0.5)))
                    .on_click(move |_ev, _win, cx| {
                        if let Some(obs) = cx.try_global::<GlobalObserver>().map(|g| g.0.clone()) {
                            obs.update(cx, |m, cx| {
                                m.set_manual_unix_seconds(target_unix, cx);
                            });
                        }
                    })
                    .child(matrix_value_cell(
                        format!("{hour_num:02}h"),
                        colors.text,
                        None,
                    ))
                    .child(matrix_value_cell(
                        format!("{}", h.quality_score),
                        quality_color(h.quality_score),
                        Some(quality_color(h.quality_score).opacity(0.16)),
                    ))
                    .child(cloud_cell(h.clouds.total))
                    .child(cloud_cell(h.clouds.low))
                    .child(cloud_cell(h.clouds.mid))
                    .child(cloud_cell(h.clouds.high))
                    .child(matrix_value_cell(
                        format!("{}", h.seeing_index),
                        index_color(h.seeing_index),
                        None,
                    ))
                    .child(matrix_value_cell(
                        format!("{}", h.transparency_index),
                        index_color(h.transparency_index),
                        None,
                    ))
                    .child(matrix_value_cell(
                        format!("{:.0}", h.wind_speed_kmh),
                        colors.text_muted,
                        None,
                    ))
                    .child(matrix_value_cell(
                        format!("{:.0}°", h.temperature_c),
                        colors.text_muted,
                        None,
                    ))
                    .child(matrix_value_cell(
                        format!("{:.0}°", h.dew_spread_c),
                        if h.dew_spread_c < 2.0 {
                            rgb(0xf07878).into()
                        } else {
                            colors.text_muted
                        },
                        None,
                    ))
                    .child(matrix_value_cell(
                        format!("{:.0}", h.relative_humidity_pct),
                        colors.text_muted,
                        None,
                    ))
            }));

        v_flex()
            .w_full()
            .gap_1p5()
            .child(day_tabs)
            .child(
                h_flex()
                    .w_full()
                    .rounded_md()
                    .border_1()
                    .border_color(colors.border_variant)
                    .bg(colors.surface_background)
                    .child(row_labels)
                    .child(columns),
            )
            .into_any_element()
    }
}

impl Render for MeteoPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (panel_bg, text_muted) = {
            let colors = cx.theme().colors();
            (colors.panel_background, colors.text_muted)
        };
        let active_hour_unix = self.observer_snapshot.active_hour_unix;

        let status = cx
            .try_global::<GlobalMeteo>()
            .map(|g| g.0.read(cx).status().clone())
            .unwrap_or(MeteoStatus::Idle);

        let body: AnyElement = match status {
            MeteoStatus::Idle | MeteoStatus::Loading => v_flex()
                .flex_1()
                .items_center()
                .justify_center()
                .p_4()
                .child(
                    div()
                        .text_sm()
                        .text_color(text_muted)
                        .child("Fetching astronomical forecast…"),
                )
                .into_any_element(),
            MeteoStatus::Error(err) => v_flex()
                .flex_1()
                .items_center()
                .justify_center()
                .gap_2()
                .p_4()
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(0xf07878))
                        .child(format!("Forecast unavailable: {err}")),
                )
                .child(
                    Button::new("meteo_retry_btn", "Retry")
                        .style(ButtonStyle::Filled)
                        .label_size(LabelSize::Small)
                        .on_click(|_ev, _win, cx| {
                            if let Some(meteo) = cx.try_global::<GlobalMeteo>().map(|g| g.0.clone())
                            {
                                meteo.update(cx, |m, cx| m.refresh(cx));
                            }
                        }),
                )
                .into_any_element(),
            MeteoStatus::Ready { forecast, .. } => {
                let active_hour = active_hour_unix
                    .and_then(|ts| forecast.hourly.iter().find(|h| h.unix_seconds == ts))
                    .or_else(|| forecast.hour_at(now_unix_secs() as f64));
                let summary = active_hour.map(|h| self.render_summary_card(h, cx));
                v_flex()
                    .id("meteo_body_scroll")
                    .flex_1()
                    .overflow_y_scroll()
                    .p_2p5()
                    .gap_2p5()
                    .children(summary)
                    .child(self.render_hourly_matrix(
                        &forecast,
                        active_hour.map(|h| h.unix_seconds),
                        cx,
                    ))
                    .into_any_element()
            }
        };

        v_flex()
            .id("meteo_panel")
            .size_full()
            .bg(panel_bg)
            .child(self.render_header(cx))
            .child(body)
    }
}

impl Panel for MeteoPanel {
    fn persistent_name() -> &'static str {
        "meteo_panel"
    }

    fn title(&self, _cx: &App) -> gpui::SharedString {
        "Meteo".into()
    }

    fn position(&self, _cx: &App) -> DockPosition {
        DockPosition::Right
    }

    fn is_enabled_in_workspace(&self, kind: WorkspaceKind, _cx: &App) -> bool {
        matches!(kind, WorkspaceKind::Explore)
    }

    fn starts_open(&self, _cx: &App) -> bool {
        false
    }

    fn default_size(&self, _cx: &App) -> gpui::Pixels {
        px(380.0)
    }

    fn min_size(&self, _cx: &App) -> gpui::Pixels {
        px(300.0)
    }
}

fn metric_pill(label: &'static str, value: String, cx: &App) -> AnyElement {
    let colors = cx.theme().colors();
    v_flex()
        .flex_1()
        .px_1p5()
        .py_1()
        .rounded_sm()
        .bg(colors.surface_background)
        .child(div().text_xs().text_color(colors.text_muted).child(label))
        .child(
            div()
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .text_color(colors.text)
                .child(value),
        )
        .into_any_element()
}

fn matrix_label_cell(label: &'static str, cx: &App) -> AnyElement {
    let colors = cx.theme().colors();
    div()
        .h(px(22.0))
        .px_1p5()
        .flex()
        .items_center()
        .text_xs()
        .text_color(colors.text_muted)
        .child(label)
        .into_any_element()
}

fn matrix_value_cell(text: String, fg: Hsla, bg: Option<Hsla>) -> AnyElement {
    div()
        .h(px(22.0))
        .w_full()
        .flex()
        .items_center()
        .justify_center()
        .text_xs()
        .text_color(fg)
        .when_some(bg, |el, bg| el.bg(bg))
        .child(text)
        .into_any_element()
}

fn cloud_cell(frac: f32) -> AnyElement {
    let pct = (frac * 100.0).round() as u32;
    let color: Hsla = if pct <= 20 {
        rgb(0x4ade80).into()
    } else if pct <= 55 {
        rgb(0xfbbf24).into()
    } else {
        rgb(0xf87171).into()
    };
    matrix_value_cell(format!("{pct}"), color, Some(color.opacity(0.14)))
}

fn quality_color(score: u8) -> Hsla {
    if score >= 70 {
        rgb(0x4ade80).into()
    } else if score >= 40 {
        rgb(0xfbbf24).into()
    } else {
        rgb(0xf87171).into()
    }
}

fn index_color(idx: u8) -> Hsla {
    if idx >= 4 {
        rgb(0x4ade80).into()
    } else if idx == 3 {
        rgb(0xfbbf24).into()
    } else {
        rgb(0xf87171).into()
    }
}

fn push_status_feedback(
    state: LogicState,
    label: impl Into<SharedString>,
    auto_clear: Option<Duration>,
    cx: &mut App,
) {
    if let Some(status) = cx
        .try_global::<GlobalPlanetariumStatus>()
        .map(|g| g.0.clone())
    {
        let label = label.into();
        status.update(cx, |model, cx| {
            model.set_meteo_feedback(Some(MeteoFetchIndicator { state, label }), auto_clear, cx);
        });
    }
}

fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::MeteoObserverSnapshot;

    #[test]
    fn observer_snapshot_equality_ignores_intra_hour_ticks() {
        let base = MeteoObserverSnapshot {
            site_name: "Home".to_string(),
            lat_deg: 48.8566,
            lon_deg: 2.3522,
            active_hour_unix: Some(1_700_000_000),
        };
        assert!(base.same_display_state(&base.clone()));

        let next_hour = MeteoObserverSnapshot {
            active_hour_unix: Some(1_700_003_600),
            ..base.clone()
        };
        assert!(!base.same_display_state(&next_hour));

        let moved_site = MeteoObserverSnapshot {
            lat_deg: 43.6047,
            ..base.clone()
        };
        assert!(!base.same_display_state(&moved_site));

        let renamed_site = MeteoObserverSnapshot {
            site_name: "Dark Site".to_string(),
            ..base.clone()
        };
        assert!(!base.same_display_state(&renamed_site));
    }
}
