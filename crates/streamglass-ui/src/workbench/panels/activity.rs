//! Activity section: what Streamglass did on the device, newest first, with failures easy to
//! spot and saved files one click away.

use std::time::{Duration, Instant};

use chrono::Local;
use gpui_kit::assets::IconName;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, IntoElement, ParentElement as _, Render, SharedString, Styled as _,
    Subscription, Window, div,
};
use streamglass_platform::device_control::ActivityEntry;

use super::{SectionPanel, Ticker, fetch, scroll_page};
use crate::components::signal::{self, Segment, SignalButton};
use crate::shell::ShellSection;
use crate::state::StoreEvent;
use crate::theme::{
    ActiveStreamglassTheme, PlatformAccent, StreamglassPalette, layout, space, typography,
};
use crate::zoom::px;

const REFRESH: Duration = Duration::from_secs(2);
const LIMIT: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Show {
    Everything,
    Problems,
}

pub struct ActivityPanel {
    entries: Vec<ActivityEntry>,
    error: Option<String>,
    show: Show,
    every_device: bool,
    paused: bool,
    loading: bool,
    fetched: Option<(Option<String>, Instant)>,
    ticker: Ticker,
    _subscription: Subscription,
}

impl ActivityPanel {
    pub fn new(_: &mut Window, cx: &mut Context<Self>) -> Self {
        let store = crate::store(cx);
        let subscription = cx.subscribe(&store, |_, _, event: &StoreEvent, cx| {
            if matches!(event, StoreEvent::Changed) {
                cx.notify();
            }
        });
        Self {
            entries: Vec::new(),
            error: None,
            show: Show::Everything,
            every_device: false,
            paused: false,
            loading: false,
            fetched: None,
            ticker: Ticker::default(),
            _subscription: subscription,
        }
    }

    fn scope(&self, cx: &Context<Self>) -> Option<String> {
        if self.every_device {
            None
        } else {
            crate::store(cx).read(cx).filters.device.clone()
        }
    }

    fn refresh(&mut self, force: bool, cx: &mut Context<Self>) {
        let scope = self.scope(cx);
        let fresh = self
            .fetched
            .as_ref()
            .is_some_and(|(s, at)| *s == scope && at.elapsed() < REFRESH);
        if self.loading || (!force && (fresh || self.paused)) {
            return;
        }
        self.loading = true;
        let query = scope.clone();
        fetch(
            cx,
            move |bridge| bridge.device_activity(query, LIMIT),
            move |this, result, _| {
                this.loading = false;
                this.fetched = Some((scope, Instant::now()));
                match result {
                    Ok(entries) => {
                        this.entries = entries;
                        this.error = None;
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

    fn visible(&self) -> impl Iterator<Item = &ActivityEntry> {
        let problems = self.show == Show::Problems;
        self.entries.iter().filter(move |e| !problems || !e.ok)
    }

    fn render_entry(
        &self,
        entry: &ActivityEntry,
        accent: &PlatformAccent,
        palette: &StreamglassPalette,
        cx: &Context<Self>,
    ) -> AnyElement {
        let (glyph, tone, outcome) = if entry.ok {
            (IconName::CircleCheck, palette.q_ok, "Done")
        } else {
            (IconName::CircleX, palette.danger, "Failed")
        };
        let device = crate::store(cx)
            .read(cx)
            .shell_device_name(&entry.device_id);
        let app = entry
            .bundle_id
            .as_deref()
            .map(|b| super::app_name(&entry.device_id, b, cx));
        let when = entry
            .at
            .with_timezone(&Local)
            .format("%H:%M:%S")
            .to_string();
        let context = [Some(device), app]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" · ");
        let file = entry.file.clone();
        let reveal = entry.file.clone();
        div()
            .w_full()
            .flex()
            .items_start()
            .gap(px(space::LG))
            .py(px(space::LG))
            .border_b_1()
            .border_color(palette.line_subtle.to_hsla())
            .child(div().flex_none().pt(px(1.)).child(crate::components::icon(
                glyph,
                layout::ICON,
                tone,
            )))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(space::XXS))
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(px(space::MD))
                            .child(
                                div()
                                    .text_size(px(typography::BODY))
                                    .text_color(palette.text.to_hsla())
                                    .child(SharedString::from(entry.action.clone())),
                            )
                            .child(signal::status_label(outcome, tone, palette)),
                    )
                    .when(!entry.message.is_empty(), |el| {
                        el.child(
                            div()
                                .text_size(px(typography::LABEL))
                                .text_color(palette.text_secondary.to_hsla())
                                .child(SharedString::from(entry.message.clone())),
                        )
                    })
                    .child(
                        div()
                            .text_size(px(typography::CAPTION))
                            .text_color(palette.muted.to_hsla())
                            .truncate()
                            .child(SharedString::from(context)),
                    ),
            )
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(space::XS))
                    .when_some(file, |el, path| {
                        el.child(
                            SignalButton::new(SharedString::from(format!(
                                "activity-open-{}",
                                entry.seq
                            )))
                            .icon(IconName::ExternalLink)
                            .tool()
                            .accent(*accent)
                            .tooltip("Open the saved file")
                            .on_click(move |_, _, cx| cx.open_with_system(&path)),
                        )
                    })
                    .when_some(reveal, |el, path| {
                        el.child(
                            SignalButton::new(SharedString::from(format!(
                                "activity-reveal-{}",
                                entry.seq
                            )))
                            .icon(IconName::FolderOpen)
                            .tool()
                            .tooltip("Show in Finder")
                            .on_click(move |_, _, cx| cx.reveal_path(&path)),
                        )
                    })
                    .child(
                        div()
                            .w(px(64.))
                            .text_size(px(typography::CAPTION))
                            .text_color(palette.muted.to_hsla())
                            .text_right()
                            .child(SharedString::from(when)),
                    ),
            )
            .into_any_element()
    }
}

impl SectionPanel for ActivityPanel {
    fn header_tools(
        &mut self,
        _: &StreamglassPalette,
        accent: &PlatformAccent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let weak = cx.entity().downgrade();
        let pause = weak.clone();
        let refresh = weak.clone();
        vec![
            SignalButton::new("activity-tool-scope")
                .label(if self.every_device {
                    "All devices"
                } else {
                    "This device"
                })
                .icon(IconName::Smartphone)
                .tool()
                .selected(self.every_device)
                .accent(*accent)
                .tooltip("Switch between this device and every device")
                .on_click(move |_, _, cx| {
                    let _ = weak.update(cx, |this, cx| {
                        this.every_device = !this.every_device;
                        this.refresh(true, cx);
                        cx.notify();
                    });
                })
                .into_any_element(),
            SignalButton::new("activity-tool-pause")
                .label(if self.paused { "Resume" } else { "Pause" })
                .icon(if self.paused {
                    IconName::Play
                } else {
                    IconName::Pause
                })
                .tool()
                .selected(self.paused)
                .accent(*accent)
                .tooltip(if self.paused {
                    "Show new activity again"
                } else {
                    "Stop adding new activity while you read"
                })
                .on_click(move |_, _, cx| {
                    let _ = pause.update(cx, |this, cx| {
                        this.paused = !this.paused;
                        cx.notify();
                    });
                })
                .into_any_element(),
            SignalButton::new("activity-tool-refresh")
                .icon(IconName::RefreshCw)
                .tool()
                .tooltip("Refresh now")
                .on_click(move |_, _, cx| {
                    let _ = refresh.update(cx, |this, cx| this.refresh(true, cx));
                })
                .into_any_element(),
        ]
    }
}

impl Render for ActivityPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = ActiveStreamglassTheme::palette(cx);
        let accent = signal::current_accent(cx);
        self.refresh(false, cx);
        self.ticker.schedule(ShellSection::Activity, REFRESH, cx);

        let problems = self.entries.iter().filter(|e| !e.ok).count();
        let weak = cx.entity().downgrade();
        let pick = move |show: Show| {
            let weak = weak.clone();
            move |_: &gpui_kit::ClickEvent, _: &mut Window, cx: &mut gpui_kit::App| {
                let _ = weak.update(cx, |this, cx| {
                    this.show = show;
                    cx.notify();
                });
            }
        };
        let filter = signal::segmented(
            vec![
                Segment::new(
                    "activity-show-all",
                    format!("Everything · {}", self.entries.len()),
                    self.show == Show::Everything,
                    pick(Show::Everything),
                ),
                Segment::new(
                    "activity-show-problems",
                    format!("Problems · {problems}"),
                    self.show == Show::Problems,
                    pick(Show::Problems),
                ),
            ],
            &accent,
            &palette,
        );

        let view: &Context<Self> = cx;
        let rows: Vec<AnyElement> = self
            .visible()
            .map(|entry| self.render_entry(entry, &accent, &palette, view))
            .collect();
        let body: AnyElement = if let Some(error) = &self.error {
            signal::notice(
                IconName::TriangleAlert,
                "Couldn't read the activity",
                error.clone(),
                None,
                &accent,
                &palette,
            )
            .into_any_element()
        } else if rows.is_empty() {
            let (title, body) = if self.show == Show::Problems && !self.entries.is_empty() {
                ("No problems", "Everything you did on the device worked.")
            } else {
                (
                    "Nothing here yet",
                    "Screenshots, links you open, app changes and other actions show up here.",
                )
            };
            signal::notice(IconName::Activity, title, body, None, &accent, &palette)
                .into_any_element()
        } else {
            signal::card(&palette)
                .py(px(4.))
                .gap(px(0.))
                .children(rows)
                .into_any_element()
        };

        scroll_page("activity-page", &palette).child(
            signal::page()
                .child(signal::page_header(
                    ShellSection::Activity.label(),
                    Some(ShellSection::Activity.summary().into()),
                    vec![filter.into_any_element()],
                    &palette,
                ))
                .child(body),
        )
    }
}
