//! Profiler section: how hard the app in view is working on the device. A reading is taken
//! every second or two; the graphs, the words and the memory hint come from
//! [`crate::workbench::profile_plan`], and each platform reads its numbers its own way.

use gpui_kit::assets::IconName;
use gpui_kit::{
    AnyElement, Context, FontWeight, IntoElement, ParentElement as _, Render, SharedString,
    Styled as _, Window, div,
};
use streamglass_platform::device_control::{Capability, DeviceSummary, ProfileSample};

use super::{
    Gate, SectionPanel, Throttle, Ticker, app_in_view, app_name, ensure_apps, fetch, gate,
    gated_page, scroll_page,
};
use crate::components::signal::{self, SignalButton};
use crate::shell::ShellSection;
use crate::theme::{
    ActiveStreamglassTheme, PlatformAccent, StreamglassPalette, radii, space, typography,
};
use crate::workbench::profile_plan::{
    History, ProfileStatus, SMOOTH_NOTE, Snapshot, bars, cpu_top, cpu_word, format_cpu,
    format_memory, memory_hint, memory_top, read_every, since_snapshot,
};
use crate::zoom::px;

const BARS: usize = 60;
const GRAPH_HEIGHT: f32 = 120.;

pub struct ProfilerPanel {
    key: Option<(String, String)>,
    history: History,
    reading: bool,
    failures: u32,
    last_error: Option<String>,
    smooth: Option<f32>,
    snapshot: Option<Snapshot>,
    reads: Throttle,
    ticker: Ticker,
    asked_apps: Option<String>,
    /// Holds fixed readings and never asks the device for more.
    preview: bool,
}

impl ProfilerPanel {
    pub fn new(_: &mut Window, _: &mut Context<Self>) -> Self {
        Self::blank()
    }

    /// A panel already holding readings, for previews and tests.
    #[must_use]
    pub fn with_readings(
        history: History,
        snapshot: Option<Snapshot>,
        smooth: Option<f32>,
        failures: u32,
        last_error: Option<String>,
    ) -> Self {
        Self {
            history,
            snapshot,
            smooth,
            failures,
            last_error,
            preview: true,
            ..Self::blank()
        }
    }

    fn blank() -> Self {
        Self {
            key: None,
            history: History::default(),
            reading: false,
            failures: 0,
            last_error: None,
            smooth: None,
            snapshot: None,
            reads: Throttle::default(),
            ticker: Ticker::default(),
            asked_apps: None,
            preview: false,
        }
    }

    fn reset_for(&mut self, device: &str, app: &str) {
        if self
            .key
            .as_ref()
            .is_some_and(|(d, a)| d == device && a == app)
        {
            return;
        }
        self.key = Some((device.to_string(), app.to_string()));
        if self.preview {
            return;
        }
        self.history.clear();
        self.failures = 0;
        self.last_error = None;
        self.smooth = None;
        self.snapshot = None;
        self.reads.reset();
    }

    fn read(&mut self, cx: &mut Context<Self>) {
        let Some((device, app)) = self.key.clone() else {
            return;
        };
        if self.reading {
            return;
        }
        self.reading = true;
        let asked = (device.clone(), app.clone());
        fetch(
            cx,
            move |bridge| bridge.device_profile(device, app),
            move |this, result, _| {
                this.reading = false;
                if this.key.as_ref() != Some(&asked) {
                    return;
                }
                match result {
                    Ok(sample) => {
                        this.failures = 0;
                        this.last_error = None;
                        this.smooth = sample.smooth_percent.or(this.smooth);
                        this.history.push(sample);
                    }
                    Err(error) => {
                        this.failures += 1;
                        this.last_error = Some(error.to_string());
                    }
                }
            },
        );
    }

    fn take_snapshot(&mut self, cx: &mut Context<Self>) {
        self.snapshot = self.history.latest().map(|s| Snapshot {
            bytes: s.memory_bytes,
        });
        cx.notify();
    }
}

/// A bar graph: newest reading on the right, scaled to `top`.
fn graph(
    values: &[f32],
    top: f32,
    accent: &PlatformAccent,
    palette: &StreamglassPalette,
) -> gpui_kit::Div {
    div()
        .w_full()
        .h(px(GRAPH_HEIGHT))
        .flex()
        .items_end()
        .gap(px(1.))
        .px(px(space::XS))
        .rounded(px(radii::CONTROL))
        .bg(palette.bg.to_hsla())
        .border_1()
        .border_color(palette.line_subtle.to_hsla())
        .children(bars(values, top, BARS).into_iter().map(|fraction| {
            div()
                .flex_1()
                .h(px((fraction * (GRAPH_HEIGHT - 2.)).max(1.)))
                .rounded_t(px(1.))
                .bg(if fraction > 0. {
                    accent.accent.to_hsla()
                } else {
                    palette.line_subtle.to_hsla()
                })
        }))
}

fn big_number(text: String, palette: &StreamglassPalette) -> gpui_kit::Div {
    div()
        .text_size(px(typography::STAT))
        .font_weight(FontWeight::MEDIUM)
        .text_color(palette.text.to_hsla())
        .child(SharedString::from(text))
}

fn caption(text: impl Into<SharedString>, palette: &StreamglassPalette) -> gpui_kit::Div {
    div()
        .text_size(px(typography::LABEL))
        .text_color(palette.text_secondary.to_hsla())
        .child(text.into())
}

impl ProfilerPanel {
    fn render_body(
        &self,
        device: &DeviceSummary,
        app: &str,
        accent: &PlatformAccent,
        palette: &StreamglassPalette,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let every = read_every(device.kind);
        let status = ProfileStatus::of(
            !self.history.is_empty(),
            self.failures,
            self.last_error.as_deref(),
        );
        let latest: Option<ProfileSample> = self.history.latest();
        let tone = match status {
            ProfileStatus::Live => accent.accent,
            ProfileStatus::Starting => palette.muted,
            ProfileStatus::Trouble(_) => palette.danger,
        };
        let name = app_name(&device.id, app, cx);
        let header = signal::card_header(
            IconName::Cpu,
            name,
            Some(format!("On {}", device.name).into()),
            Some(signal::status_chip(status.label(), tone, palette).into_any_element()),
            accent,
            palette,
        );
        let mut out: Vec<AnyElement> = Vec::new();
        out.push(signal::card(palette).child(header).into_any_element());
        if let ProfileStatus::Trouble(reason) = &status {
            out.push(
                signal::notice(
                    IconName::TriangleAlert,
                    "Can't read this app right now",
                    reason.clone(),
                    None,
                    accent,
                    palette,
                )
                .into_any_element(),
            );
            return out;
        }
        let cpu = self.history.cpu();
        let memory = self.history.memory();
        let cpu_card = signal::grid_card(palette)
            .child(signal::card_header(
                IconName::Cpu,
                "Processor",
                Some("How hard the app is working right now.".into()),
                latest.map(|s| {
                    signal::status_chip(cpu_word(s.cpu_percent), accent.accent, palette)
                        .into_any_element()
                }),
                accent,
                palette,
            ))
            .child(big_number(
                latest.map_or_else(|| "Waiting".into(), |s| format_cpu(s.cpu_percent)),
                palette,
            ))
            .child(graph(&cpu, cpu_top(&cpu), accent, palette))
            .child(caption(
                format!(
                    "Graph goes up to {}. Newest reading is on the right.",
                    format_cpu(cpu_top(&cpu))
                ),
                palette,
            ));
        let mut memory_card = signal::grid_card(palette)
            .child(signal::card_header(
                IconName::MemoryStick,
                "Memory",
                Some("How much memory the app is holding on to.".into()),
                None,
                accent,
                palette,
            ))
            .child(big_number(
                latest.map_or_else(|| "Waiting".into(), |s| format_memory(s.memory_bytes)),
                palette,
            ))
            .child(graph(&memory, memory_top(&memory), accent, palette))
            .child(caption(
                format!(
                    "Graph goes up to {}. Newest reading is on the right.",
                    format_memory(memory_top(&memory) as u64)
                ),
                palette,
            ));
        if let (Some(snapshot), Some(now)) = (self.snapshot, latest) {
            memory_card =
                memory_card.child(caption(since_snapshot(snapshot, now.memory_bytes), palette));
        }
        let mut grid = signal::card_grid().child(cpu_card).child(memory_card);
        if let Some(percent) = self.smooth {
            grid = grid.child(
                signal::grid_card(palette)
                    .child(signal::card_header(
                        IconName::Gauge,
                        "Smoothness",
                        Some("How steadily the screen is drawn.".into()),
                        None,
                        accent,
                        palette,
                    ))
                    .child(big_number(format_cpu(percent), palette))
                    .child(caption(SMOOTH_NOTE, palette)),
            );
        }
        out.push(grid.into_any_element());
        if let Some(hint) = memory_hint(&self.history, every) {
            out.push(
                signal::card(palette)
                    .child(signal::card_header(
                        IconName::TriangleAlert,
                        hint.title,
                        Some(hint.body.into()),
                        None,
                        accent,
                        palette,
                    ))
                    .into_any_element(),
            );
        }
        out
    }
}

impl SectionPanel for ProfilerPanel {
    fn header_tools(
        &mut self,
        _: &StreamglassPalette,
        _: &PlatformAccent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        if self.history.is_empty() {
            return Vec::new();
        }
        let weak = cx.entity().downgrade();
        vec![
            SignalButton::new("profiler-tool-snapshot")
                .label("Take memory snapshot")
                .icon(IconName::Camera)
                .tool()
                .on_click(move |_, _, cx| {
                    let _ = weak.update(cx, |this, cx| this.take_snapshot(cx));
                })
                .into_any_element(),
        ]
    }
}

impl Render for ProfilerPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = ActiveStreamglassTheme::palette(cx);
        let accent = signal::current_accent(cx);
        let access = gate(
            ShellSection::Profiler,
            Capability::Profiler,
            &palette,
            &accent,
            cx,
        );
        let app = app_in_view(cx);
        let ready = match (&access, &app) {
            (Gate::Ready(device), Some(app)) => Some((device.clone(), app.clone())),
            _ => None,
        };
        let Some((device, app)) = ready else {
            let access = match (access, &app) {
                (Gate::Ready(device), None) => {
                    ensure_apps(&device, &mut self.asked_apps, cx);
                    Gate::Blocked(
                        signal::notice(
                            IconName::Cpu,
                            "Pick an app to measure",
                            "Open the app list at the top and choose the app you want to watch. Make sure it is open on the device.",
                            None,
                            &accent,
                            &palette,
                        )
                        .into_any_element(),
                    )
                }
                (other, _) => other,
            };
            self.key = None;
            return scroll_page("profiler-page", &palette)
                .child(gated_page(
                    ShellSection::Profiler,
                    None,
                    Vec::new(),
                    access,
                    |_| Vec::new(),
                    &palette,
                ))
                .into_any_element();
        };
        self.reset_for(&device.id, &app);
        let every = read_every(device.kind);
        if !self.preview && self.reads.due(every) {
            self.read(cx);
        }
        self.ticker.schedule(ShellSection::Profiler, every, cx);
        let body = self.render_body(&device, &app, &accent, &palette, cx);
        scroll_page("profiler-page", &palette)
            .child(
                signal::page()
                    .child(signal::page_header(
                        ShellSection::Profiler.label(),
                        Some(ShellSection::Profiler.summary().into()),
                        Vec::new(),
                        &palette,
                    ))
                    .children(body),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::{BARS, GRAPH_HEIGHT};

    #[test]
    fn the_graph_is_a_fixed_size() {
        assert_eq!(BARS, 60);
        assert!(GRAPH_HEIGHT >= 100.);
    }
}
