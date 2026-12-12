//! The card that says which helper programs are missing and installs one when its button is
//! pressed. It is a view of its own so the Overview and Screen sections can both show it.

use std::collections::HashMap;

use gpui_kit::assets::IconName;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Context, FontWeight, IntoElement, ParentElement as _, Render, SharedString, Styled as _,
    Window, div,
};
use streamglass_platform::tooling::{InstallOutcome, Tool, ToolFamily, ToolReport};

use super::panels::{fetch, fetch_long};
use super::tools_plan::{ButtonAction, Progress, RowTone, ToolRow, finished_message, rows};
use crate::components::signal::{self, SignalButton};
use crate::theme::{ActiveStreamglassTheme, Color, Platform, space, typography};
use crate::workbench::device_control;
use crate::zoom::px;

pub struct ToolsCard {
    wanted: Vec<Tool>,
    reports: Option<Vec<ToolReport>>,
    checking: bool,
    progress: HashMap<Tool, Progress>,
}

impl ToolsCard {
    #[must_use]
    pub fn new(wanted: Vec<Tool>) -> Self {
        Self {
            wanted,
            reports: None,
            checking: false,
            progress: HashMap::new(),
        }
    }

    /// A card already holding what a check and some presses produced, for previews and tests.
    #[must_use]
    pub fn with_state(
        wanted: Vec<Tool>,
        reports: Vec<ToolReport>,
        progress: HashMap<Tool, Progress>,
    ) -> Self {
        Self {
            wanted,
            reports: Some(reports),
            checking: false,
            progress,
        }
    }

    pub fn set_wanted(&mut self, wanted: Vec<Tool>, cx: &mut Context<Self>) {
        if self.wanted != wanted {
            self.wanted = wanted;
            cx.notify();
        }
    }

    /// Looks the tools up once; later checks happen when someone presses a button.
    pub fn ensure_checked(&mut self, cx: &mut Context<Self>) {
        if self.reports.is_none() && !self.checking {
            self.check(cx);
        }
    }

    fn check(&mut self, cx: &mut Context<Self>) {
        self.checking = true;
        fetch(
            cx,
            |bridge| bridge.tool_reports(),
            |this, result, _| {
                this.checking = false;
                if let Ok(reports) = result {
                    this.reports = Some(reports);
                }
            },
        );
    }

    /// Whether the last check found `tool` installed.
    #[must_use]
    pub fn is_ready(&self, tool: Tool) -> bool {
        self.reports.as_deref().is_some_and(|r| {
            r.iter().any(|x| {
                x.tool == tool && x.state == streamglass_platform::tooling::ToolState::Ready
            })
        })
    }

    /// Whether there is anything to show: a missing tool, or news about an install.
    #[must_use]
    pub fn visible(&self) -> bool {
        self.reports
            .as_deref()
            .is_some_and(|r| !rows(r, &self.wanted, &self.progress).is_empty())
    }

    fn press(&mut self, tool: Tool, action: ButtonAction, cx: &mut Context<Self>) {
        if action == ButtonAction::CheckAgain {
            self.progress.remove(&tool);
            self.check(cx);
            cx.notify();
            return;
        }
        self.progress.insert(tool, Progress::Installing);
        cx.notify();
        fetch_long(
            cx,
            move |bridge| bridge.install_tool(tool),
            move |this, result, cx| match result {
                Ok(outcome) => {
                    if let InstallOutcome::OpenPage(url) = &outcome {
                        cx.open_url(url);
                    }
                    let installed = outcome == InstallOutcome::Installed;
                    this.progress
                        .insert(tool, Progress::Finished(finished_message(&outcome)));
                    this.check(cx);
                    if installed {
                        cx.defer(device_control::refresh_catalog);
                    }
                }
                Err(error) => {
                    this.progress
                        .insert(tool, Progress::Failed(error.to_string()));
                }
            },
        );
    }

    fn render_row(
        &self,
        row: &ToolRow,
        palette: &crate::theme::StreamglassPalette,
        cx: &mut Context<Self>,
    ) -> gpui_kit::AnyElement {
        let platform = match row.tool.family() {
            ToolFamily::Android => Platform::Android,
            ToolFamily::Apple => Platform::Apple,
        };
        let accent = palette.platform(platform);
        let (glyph, tone): (IconName, Color) = match row.tone {
            RowTone::Missing => (IconName::Download, palette.muted),
            RowTone::Busy => (IconName::LoaderCircle, accent.accent),
            RowTone::Good => (IconName::CircleCheck, accent.accent),
            RowTone::Bad => (IconName::TriangleAlert, palette.danger),
        };
        let tool = row.tool;
        let button = row.button.map(|button| {
            let (label, action) = (button.label, button.action);
            let weak = cx.entity().downgrade();
            let primary = row.tone != RowTone::Bad;
            let b = SignalButton::new(SharedString::from(format!("tool-{}", tool.id())))
                .label(label)
                .accent(accent)
                .on_click(move |_, _, cx| {
                    let _ = weak.update(cx, |this, cx| this.press(tool, action, cx));
                });
            if primary { b.primary() } else { b }
        });
        div()
            .w_full()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(space::LG))
            .child(signal::icon_chip(glyph, &accent))
            .child(
                div()
                    .flex_1()
                    .min_w(px(220.))
                    .flex()
                    .flex_col()
                    .gap(px(space::XXS))
                    .child(
                        div()
                            .text_size(px(typography::BODY))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(palette.text.to_hsla())
                            .child(SharedString::from(row.tool.label())),
                    )
                    .child(
                        div()
                            .text_size(px(typography::LABEL))
                            .text_color(palette.text_secondary.to_hsla())
                            .child(SharedString::from(row.detail.clone())),
                    )
                    .when(!row.commands.is_empty(), |el| {
                        el.child(command_list(&row.commands, palette))
                    }),
            )
            .child(signal::status_chip(row.status, tone, palette))
            .when_some(button, |el, b| el.child(b))
            .into_any_element()
    }
}

/// The exact commands an install runs, listed before anyone presses the button.
fn command_list(
    commands: &[String],
    palette: &crate::theme::StreamglassPalette,
) -> gpui_kit::AnyElement {
    div()
        .flex()
        .flex_col()
        .gap(px(space::XXS))
        .child(
            div()
                .text_size(px(typography::LABEL))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(palette.text.to_hsla())
                .child("Pressing the button runs:"),
        )
        .children(commands.iter().map(|line| {
            div()
                .text_size(px(typography::LABEL))
                .font_family("Menlo")
                .text_color(palette.text_secondary.to_hsla())
                .child(SharedString::from(line.clone()))
        }))
        .into_any_element()
}

impl Render for ToolsCard {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = ActiveStreamglassTheme::palette(cx);
        let accent = signal::current_accent(cx);
        let shown = self
            .reports
            .as_deref()
            .map(|r| rows(r, &self.wanted, &self.progress))
            .unwrap_or_default();
        let mut card = signal::card(&palette).child(signal::card_header(
            IconName::Wrench,
            "Set up your tools",
            Some("This app needs a little help from other programs. Nothing is installed until you press a button.".into()),
            None,
            &accent,
            &palette,
        ));
        for row in &shown {
            card = card.child(self.render_row(row, &palette, cx));
        }
        card
    }
}
