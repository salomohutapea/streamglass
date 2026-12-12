//! Logs section: messages the device and its apps write, read every second while the section is
//! on screen. Lines are kept in a bounded buffer and filtered here, so changing a filter is
//! instant and never asks the device again.

use std::collections::VecDeque;
use std::ops::Range;
use std::time::Duration;

use gpui_kit::assets::IconName;
use gpui_kit::component::Sizable as _;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, ClickEvent, Context, Entity, InteractiveElement as _,
    IntoElement, ParentElement as _, Render, ScrollStrategy, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, UniformListScrollHandle, Window,
    div, uniform_list,
};
use streamglass_platform::device_control::{Capability, LogLevel, LogLine, LogQuery};

use super::{Gate, SectionPanel, Throttle, Ticker, fetch, gate, gated_page, scroll_page};
use crate::components::signal::{self, Segment, SignalButton};
use crate::components::{icon, mono_font};
use crate::shell::ShellSection;
use crate::state::StoreEvent;
use crate::theme::{
    ActiveStreamglassTheme, Color, PlatformAccent, StreamglassPalette, layout, space, typography,
};
use crate::zoom::px;

const REFRESH: Duration = Duration::from_secs(1);
const BUFFER: usize = 5_000;
const BATCH: usize = 500;
const COLUMNS: [(&str, Option<f32>); 4] = [
    ("Time", Some(96.)),
    ("Level", Some(92.)),
    ("Source", Some(180.)),
    ("Message", None),
];

/// Lowest level shown; each choice includes the more serious levels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Floor {
    Everything,
    Info,
    Warnings,
    Errors,
}

impl Floor {
    fn admits(self, level: LogLevel) -> bool {
        match self {
            Self::Everything => true,
            Self::Info => level != LogLevel::Debug,
            Self::Warnings => {
                matches!(level, LogLevel::Warning | LogLevel::Error | LogLevel::Fault)
            }
            Self::Errors => matches!(level, LogLevel::Error | LogLevel::Fault),
        }
    }
}

pub struct LogsPanel {
    lines: VecDeque<LogLine>,
    shown: Vec<usize>,
    cursor: Option<u64>,
    source: Option<(String, Option<String>)>,
    floor: Floor,
    only_app: bool,
    paused: bool,
    follow: bool,
    streaming: bool,
    loading: bool,
    error: Option<String>,
    selected: Option<u64>,
    search: Entity<InputState>,
    scroll: UniformListScrollHandle,
    ticker: Ticker,
    polls: Throttle,
    _subscriptions: Vec<Subscription>,
}

impl LogsPanel {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let store = crate::store(cx);
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search logs"));
        let subscriptions = vec![
            cx.subscribe(&store, |_, _, event: &StoreEvent, cx| {
                if matches!(event, StoreEvent::Changed) {
                    cx.notify();
                }
            }),
            cx.subscribe(&search, |_, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            }),
        ];
        Self {
            lines: VecDeque::new(),
            shown: Vec::new(),
            cursor: None,
            source: None,
            floor: Floor::Everything,
            only_app: true,
            paused: false,
            follow: true,
            streaming: false,
            loading: false,
            error: None,
            selected: None,
            search,
            scroll: UniformListScrollHandle::new(),
            ticker: Ticker::default(),
            polls: Throttle::default(),
            _subscriptions: subscriptions,
        }
    }

    fn clear(&mut self) {
        self.lines.clear();
        self.shown.clear();
        self.selected = None;
    }

    /// Ask the device for lines newer than the last batch. A new device or app starts over.
    fn poll(&mut self, device_id: &str, cx: &mut Context<Self>) {
        let app = self.only_app.then(|| super::app_in_view(cx)).flatten();
        let source = (device_id.to_string(), app.clone());
        if self.source.as_ref() != Some(&source) {
            self.source = Some(source.clone());
            self.cursor = None;
            self.error = None;
            self.polls.reset();
            self.clear();
        }
        if self.loading || self.paused || !self.polls.due(REFRESH) {
            return;
        }
        self.loading = true;
        let query = LogQuery {
            after: self.cursor,
            limit: BATCH,
            min_level: LogLevel::Debug,
            bundle_id: app,
            text: None,
        };
        let device = device_id.to_string();
        fetch(
            cx,
            move |bridge| bridge.device_logs(device, query),
            move |this, result, _| {
                this.loading = false;
                if this.source.as_ref() != Some(&source) {
                    return;
                }
                match result {
                    Ok(batch) => {
                        this.cursor = Some(batch.cursor);
                        this.streaming = batch.streaming;
                        this.error = None;
                        this.lines.extend(batch.lines);
                        let over = this.lines.len().saturating_sub(BUFFER);
                        this.lines.drain(..over);
                    }
                    Err(error) => {
                        this.error = Some(crate::workbench::plain_words::plain_error(
                            &error.to_string(),
                        ))
                    }
                }
            },
        );
    }

    fn refilter(&mut self, cx: &App) {
        let needle = self.search.read(cx).value().trim().to_lowercase();
        let floor = self.floor;
        self.shown = self
            .lines
            .iter()
            .enumerate()
            .filter(|(_, line)| floor.admits(line.level))
            .filter(|(_, line)| {
                needle.is_empty()
                    || line.message.to_lowercase().contains(&needle)
                    || line.tag.to_lowercase().contains(&needle)
                    || line.process.to_lowercase().contains(&needle)
                    || line.pid.is_some_and(|pid| pid.to_string() == needle)
            })
            .map(|(ix, _)| ix)
            .collect();
    }

    fn count(&self, floor: Floor) -> usize {
        self.lines.iter().filter(|l| floor.admits(l.level)).count()
    }

    fn render_rows(
        &mut self,
        range: Range<usize>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let palette = ActiveStreamglassTheme::palette(cx);
        let accent = signal::current_accent(cx);
        let mono = mono_font(cx);
        let weak = cx.entity().downgrade();
        range
            .filter_map(|row| {
                let line = self.lines.get(*self.shown.get(row)?)?;
                let (glyph, tone) = level_style(line.level, &palette);
                let seq = line.seq;
                let weak = weak.clone();
                let source = if line.tag.is_empty() {
                    line.process.clone()
                } else {
                    line.tag.clone()
                };
                Some(
                    signal::table_row(
                        SharedString::from(format!("log-{seq}")),
                        vec![
                            (
                                div()
                                    .truncate()
                                    .font_family(mono.clone())
                                    .text_size(px(typography::CAPTION))
                                    .text_color(palette.muted.to_hsla())
                                    .child(SharedString::from(short_time(&line.time)))
                                    .into_any_element(),
                                COLUMNS[0].1,
                            ),
                            (
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(space::XS))
                                    .text_color(tone.to_hsla())
                                    .child(icon(glyph, 13., tone))
                                    .child(div().truncate().child(line.level.label()))
                                    .into_any_element(),
                                COLUMNS[1].1,
                            ),
                            (
                                div()
                                    .truncate()
                                    .text_color(palette.text_secondary.to_hsla())
                                    .child(SharedString::from(source))
                                    .into_any_element(),
                                COLUMNS[2].1,
                            ),
                            (
                                div()
                                    .truncate()
                                    .font_family(mono.clone())
                                    .text_color(palette.text.to_hsla())
                                    .child(SharedString::from(line.message.clone()))
                                    .into_any_element(),
                                COLUMNS[3].1,
                            ),
                        ],
                        self.selected == Some(seq),
                        &accent,
                        &palette,
                    )
                    .h(px(layout::TABLE_ROW_HEIGHT))
                    .cursor_pointer()
                    .on_click(move |_, _, cx| {
                        let _ = weak.update(cx, |this, cx| {
                            this.selected = (this.selected != Some(seq)).then_some(seq);
                            this.follow = false;
                            cx.notify();
                        });
                    })
                    .into_any_element(),
                )
            })
            .collect()
    }

    fn render_detail(&self, palette: &StreamglassPalette, cx: &App) -> Option<AnyElement> {
        let seq = self.selected?;
        let line = self.lines.iter().find(|l| l.seq == seq)?;
        let message = line.message.clone();
        Some(
            div()
                .flex_none()
                .max_h(px(200.))
                .flex()
                .flex_col()
                .gap(px(space::SM))
                .p(px(layout::CARD_PAD))
                .border_t_1()
                .border_color(palette.line.to_hsla())
                .child(
                    signal::wrap_row()
                        .child(signal::status_label(
                            line.level.label(),
                            level_style(line.level, palette).1,
                            palette,
                        ))
                        .child(
                            div()
                                .text_size(px(typography::LABEL))
                                .text_color(palette.text_secondary.to_hsla())
                                .child(SharedString::from(format!(
                                    "{} · {}{}",
                                    line.time,
                                    line.process,
                                    line.pid.map(|p| format!(" ({p})")).unwrap_or_default()
                                ))),
                        )
                        .child(div().flex_1())
                        .child(
                            SignalButton::new("logs-copy-line")
                                .label("Copy")
                                .icon(IconName::Copy)
                                .tooltip("Copy this message")
                                .on_click(move |_, _, cx| {
                                    cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(
                                        message.clone(),
                                    ));
                                }),
                        ),
                )
                .child(
                    div()
                        .id("logs-detail-text")
                        .flex_1()
                        .min_h_0()
                        .overflow_y_scroll()
                        .font_family(mono_font(cx))
                        .text_size(px(typography::LABEL))
                        .text_color(palette.text.to_hsla())
                        .child(SharedString::from(line.message.clone())),
                )
                .into_any_element(),
        )
    }

    fn render_table(
        &mut self,
        accent: &PlatformAccent,
        palette: &StreamglassPalette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if let Some(error) = &self.error {
            return signal::notice(
                IconName::TriangleAlert,
                "Couldn't read the logs",
                error.clone(),
                None,
                accent,
                palette,
            )
            .into_any_element();
        }
        if self.shown.is_empty() {
            let (title, body) = if self.lines.is_empty() {
                (
                    "Waiting for messages",
                    if self.only_app {
                        "Use the app and its messages show up here. Turn off Only this app to see the whole device."
                    } else {
                        "Messages from the device show up here as they happen."
                    },
                )
            } else {
                (
                    "No messages match",
                    "Try another search or show more levels.",
                )
            };
            return signal::notice(IconName::FileText, title, body, None, accent, palette)
                .into_any_element();
        }
        if self.follow {
            self.scroll
                .scroll_to_item(self.shown.len() - 1, ScrollStrategy::Bottom);
        }
        let count = self.shown.len();
        let mut list = uniform_list("logs-rows", count, cx.processor(Self::render_rows))
            .track_scroll(&self.scroll)
            .flex_1()
            .min_h_0()
            .overflow_hidden()
            .w_full();
        list.style().restrict_scroll_to_axis = Some(true);
        signal::card(palette)
            .flex_1()
            .min_h_0()
            .p(px(0.))
            .gap(px(0.))
            .overflow_hidden()
            .child(signal::table_head(&COLUMNS, palette))
            .child(list)
            .children(self.render_detail(palette, cx))
            .into_any_element()
    }
}

fn level_style(level: LogLevel, palette: &StreamglassPalette) -> (IconName, Color) {
    match level {
        LogLevel::Debug => (IconName::Bug, palette.muted),
        LogLevel::Info => (IconName::Info, palette.text_secondary),
        LogLevel::Warning => (IconName::TriangleAlert, palette.q_warn),
        LogLevel::Error | LogLevel::Fault => (IconName::CircleX, palette.danger),
    }
}

/// The clock part of a device timestamp; formats differ between platforms.
fn short_time(raw: &str) -> String {
    raw.split_whitespace()
        .find(|part| part.contains(':'))
        .unwrap_or(raw)
        .chars()
        .take(12)
        .collect()
}

impl SectionPanel for LogsPanel {
    fn header_tools(
        &mut self,
        _: &StreamglassPalette,
        accent: &PlatformAccent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let toggle = |id: &'static str,
                      label: &'static str,
                      glyph: IconName,
                      on: bool,
                      tip: &'static str,
                      apply: fn(&mut Self),
                      cx: &mut Context<Self>| {
            let weak = cx.entity().downgrade();
            SignalButton::new(id)
                .label(label)
                .icon(glyph)
                .tool()
                .selected(on)
                .accent(*accent)
                .tooltip(tip)
                .on_click(move |_, _, cx| {
                    let _ = weak.update(cx, |this, cx| {
                        apply(this);
                        cx.notify();
                    });
                })
                .into_any_element()
        };
        let has_app = super::app_in_view(cx).is_some();
        let mut tools = Vec::new();
        if has_app {
            tools.push(toggle(
                "logs-tool-app",
                "Only this app",
                IconName::AppWindow,
                self.only_app,
                "Show only messages from the app in view",
                |this| this.only_app = !this.only_app,
                cx,
            ));
        }
        tools.push(toggle(
            "logs-tool-follow",
            "Follow",
            IconName::ArrowDown,
            self.follow,
            "Keep the newest message in view",
            |this| this.follow = !this.follow,
            cx,
        ));
        tools.push(toggle(
            "logs-tool-pause",
            if self.paused { "Resume" } else { "Pause" },
            if self.paused {
                IconName::Play
            } else {
                IconName::Pause
            },
            self.paused,
            "Stop reading new messages while you look",
            |this| this.paused = !this.paused,
            cx,
        ));
        tools.push(toggle(
            "logs-tool-clear",
            "Clear",
            IconName::Eraser,
            false,
            "Clear the messages shown here; the device keeps its own copy",
            Self::clear,
            cx,
        ));
        tools
    }
}

impl Render for LogsPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = ActiveStreamglassTheme::palette(cx);
        let accent = signal::current_accent(cx);
        let device = match gate(ShellSection::Logs, Capability::Logs, &palette, &accent, cx) {
            Gate::Ready(device) => device,
            blocked => {
                return scroll_page("logs-page", &palette)
                    .child(gated_page(
                        ShellSection::Logs,
                        None,
                        Vec::new(),
                        blocked,
                        |_| Vec::new(),
                        &palette,
                    ))
                    .into_any_element();
            }
        };
        self.poll(&device.id, cx);
        self.ticker.schedule(ShellSection::Logs, REFRESH, cx);
        self.refilter(cx);

        let weak = cx.entity().downgrade();
        let pick = move |floor: Floor| {
            let weak = weak.clone();
            move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
                let _ = weak.update(cx, |this, cx| {
                    this.floor = floor;
                    cx.notify();
                });
            }
        };
        let levels = signal::segmented(
            [
                (Floor::Everything, "Everything", "logs-level-all"),
                (Floor::Info, "Info and up", "logs-level-info"),
                (Floor::Warnings, "Warnings", "logs-level-warn"),
                (Floor::Errors, "Errors", "logs-level-error"),
            ]
            .into_iter()
            .map(|(floor, label, id)| {
                Segment::new(
                    id,
                    format!("{label} · {}", self.count(floor)),
                    self.floor == floor,
                    pick(floor),
                )
            })
            .collect(),
            &accent,
            &palette,
        );
        let subtitle = match &self.source {
            Some((_, Some(bundle))) => format!(
                "Messages from {} on {}.",
                super::app_name(&device.id, bundle, cx),
                device.name
            ),
            _ => format!("Messages from everything running on {}.", device.name),
        };
        let filters = div()
            .w_full()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(space::MD))
            .child(
                div().flex_1().min_w(px(layout::FIELD_MIN_WIDTH)).child(
                    Input::new(&self.search)
                        .small()
                        .cleanable(true)
                        .prefix(icon(IconName::Search, 14., palette.muted)),
                ),
            )
            .child(levels);
        let live = if self.paused {
            signal::status_label("Paused", palette.q_warn, &palette)
        } else if self.streaming {
            signal::status_label("Live", palette.q_ok, &palette)
        } else {
            signal::status_label("Connecting", palette.muted, &palette)
        };
        let table = self.render_table(&accent, &palette, cx);

        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(palette.bg.to_hsla())
            .child(
                div()
                    .w_full()
                    .h_full()
                    .max_w(px(layout::PAGE_MAX_WIDTH + 280.))
                    .mx_auto()
                    .px(px(layout::PAGE_PAD_X))
                    .pt(px(layout::PAGE_PAD_TOP))
                    .pb(px(layout::PAGE_PAD_BOTTOM))
                    .flex()
                    .flex_col()
                    .gap(px(layout::PAGE_GAP))
                    .child(signal::page_header(
                        ShellSection::Logs.label(),
                        Some(subtitle.into()),
                        vec![live.into_any_element()],
                        &palette,
                    ))
                    .child(filters)
                    .child(table)
                    .when(self.lines.len() >= BUFFER, |el| {
                        el.child(
                            div()
                                .text_size(px(typography::CAPTION))
                                .text_color(palette.muted.to_hsla())
                                .child(SharedString::from(format!(
                                    "Showing the newest {BUFFER} messages."
                                ))),
                        )
                    }),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn floors_include_more_serious_levels() {
        assert!(Floor::Everything.admits(LogLevel::Debug));
        assert!(!Floor::Info.admits(LogLevel::Debug));
        assert!(Floor::Info.admits(LogLevel::Info));
        assert!(Floor::Warnings.admits(LogLevel::Fault));
        assert!(!Floor::Warnings.admits(LogLevel::Info));
        assert!(Floor::Errors.admits(LogLevel::Error));
        assert!(!Floor::Errors.admits(LogLevel::Warning));
    }

    #[test]
    fn short_time_keeps_the_clock() {
        assert_eq!(
            short_time("2026-12-11 14:05:21.123456+0700"),
            "14:05:21.123"
        );
        assert_eq!(short_time("12-11 14:05:21.123"), "14:05:21.123");
        assert_eq!(short_time("now"), "now");
    }
}
