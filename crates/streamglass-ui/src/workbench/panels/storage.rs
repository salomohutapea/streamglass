//! Storage section: the files and saved settings inside an app, browsed one folder at a time,
//! with readable previews for settings, databases, images and text. Read-only by design.

use gpui_kit::assets::IconName;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, Context, InteractiveElement as _, IntoElement, ObjectFit, ParentElement as _,
    Render, SharedString, StatefulInteractiveElement as _, Styled as _, StyledImage as _,
    Subscription, Window, div, img,
};
use streamglass_platform::device_control::{
    Capability, DeviceSummary, FileContents, FileEntry, FilePreview, SqliteTable, StoragePath,
};

use super::{Gate, SectionPanel, app_menu, ensure_apps, fetch, gate, gated_page, scroll_page};
use crate::components::signal::{self, SignalButton};
use crate::components::{TooltipText as _, icon, mono_font};
use crate::shell::ShellSection;
use crate::state::StoreEvent;
use crate::theme::{
    ActiveStreamglassTheme, Color, Platform, PlatformAccent, StreamglassPalette, layout, radii,
    space, typography,
};
use crate::zoom::px;

const PREVIEW_HEIGHT: f32 = 460.;

/// What a folder or file view is showing, tied to the place it was read from so a late answer
/// for another app or folder is dropped.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Place {
    device: String,
    bundle: String,
    path: StoragePath,
}

enum Load<T> {
    Idle,
    Loading,
    Ready(T),
    Failed(String),
}

pub struct StoragePanel {
    picked_app: Option<String>,
    folder: Option<Place>,
    entries: Load<Vec<FileEntry>>,
    file: Option<Place>,
    contents: Load<FileContents>,
    asked_apps: Option<String>,
    _subscription: Subscription,
}

impl StoragePanel {
    pub fn new(_: &mut Window, cx: &mut Context<Self>) -> Self {
        let store = crate::store(cx);
        let subscription = cx.subscribe(&store, |_, _, event: &StoreEvent, cx| {
            if matches!(event, StoreEvent::Changed) {
                cx.notify();
            }
        });
        Self {
            picked_app: None,
            folder: None,
            entries: Load::Idle,
            file: None,
            contents: Load::Idle,
            asked_apps: None,
            _subscription: subscription,
        }
    }

    /// The app to browse: the one picked here, then the app in view, then the first app the
    /// user installed.
    fn target(&self, device: &DeviceSummary, cx: &App) -> Option<String> {
        let entity = crate::store(cx);
        let store = entity.read(cx);
        let apps = store.device_installed_apps.get(&device.id)?;
        let installed = |bundle: &str| apps.iter().any(|a| a.bundle_id == bundle);
        self.picked_app
            .clone()
            .filter(|b| installed(b))
            .or_else(|| {
                store
                    .shell_app_bundle_id()
                    .filter(|b| installed(b))
                    .map(str::to_string)
            })
            .or_else(|| {
                apps.iter()
                    .find(|a| a.user_installed)
                    .map(|a| a.bundle_id.clone())
            })
    }

    fn open_folder(&mut self, place: Place, cx: &mut Context<Self>) {
        self.folder = Some(place.clone());
        self.entries = Load::Loading;
        self.file = None;
        self.contents = Load::Idle;
        let Place {
            device,
            bundle,
            path,
        } = place.clone();
        fetch(
            cx,
            move |bridge| bridge.device_files(device, bundle, path),
            move |this, result, _| {
                if this.folder.as_ref() != Some(&place) {
                    return;
                }
                this.entries = match result {
                    Ok(mut entries) => {
                        entries.sort_by(|a, b| {
                            b.is_dir
                                .cmp(&a.is_dir)
                                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
                        });
                        Load::Ready(entries)
                    }
                    Err(error) => Load::Failed(error.to_string()),
                };
            },
        );
    }

    fn open_file(&mut self, place: Place, cx: &mut Context<Self>) {
        self.file = Some(place.clone());
        self.contents = Load::Loading;
        let Place {
            device,
            bundle,
            path,
        } = place.clone();
        fetch(
            cx,
            move |bridge| bridge.device_read_file(device, bundle, path),
            move |this, result, _| {
                if this.file.as_ref() != Some(&place) {
                    return;
                }
                this.contents = match result {
                    Ok(contents) => Load::Ready(contents),
                    Err(error) => Load::Failed(error.to_string()),
                };
            },
        );
    }

    fn reload(&mut self, cx: &mut Context<Self>) {
        if let Some(folder) = self.folder.clone() {
            let file = self.file.clone();
            self.open_folder(folder, cx);
            if let Some(file) = file {
                self.open_file(file, cx);
            }
        }
    }

    /// Start at the app's top folder whenever the device or app changes.
    fn sync(&mut self, device: &DeviceSummary, bundle: &str, cx: &mut Context<Self>) {
        let same = self
            .folder
            .as_ref()
            .is_some_and(|f| f.device == device.id && f.bundle == bundle);
        if !same {
            self.open_folder(
                Place {
                    device: device.id.clone(),
                    bundle: bundle.to_string(),
                    path: StoragePath::root(),
                },
                cx,
            );
        }
    }

    fn render_breadcrumb(&self, palette: &StreamglassPalette, cx: &Context<Self>) -> AnyElement {
        let Some(folder) = &self.folder else {
            return div().into_any_element();
        };
        let mut crumbs: Vec<(String, StoragePath)> =
            vec![("App data".to_string(), StoragePath::root())];
        let mut path = StoragePath::root();
        for segment in folder.path.as_str().split('/').filter(|s| !s.is_empty()) {
            if let Some(next) = path.join(segment) {
                path = next;
                crumbs.push((segment.to_string(), path.clone()));
            }
        }
        let last = crumbs.len() - 1;
        let weak = cx.entity().downgrade();
        let mut row = signal::wrap_row().gap(px(space::XS));
        for (ix, (name, path)) in crumbs.into_iter().enumerate() {
            if ix > 0 {
                row = row.child(icon(IconName::ChevronRight, 12., palette.muted));
            }
            let place = Place {
                path,
                ..folder.clone()
            };
            let weak = weak.clone();
            row = row.child(
                SignalButton::new(SharedString::from(format!("storage-crumb-{ix}")))
                    .label(name)
                    .tool()
                    .selected(ix == last)
                    .inert(ix == last)
                    .on_click(move |_, _, cx| {
                        let place = place.clone();
                        let _ = weak.update(cx, |this, cx| this.open_folder(place, cx));
                    }),
            );
        }
        row.into_any_element()
    }

    fn render_files(
        &self,
        accent: &PlatformAccent,
        palette: &StreamglassPalette,
        cx: &Context<Self>,
    ) -> AnyElement {
        let body: AnyElement = match &self.entries {
            Load::Idle | Load::Loading => muted("Reading this folder…", palette).into_any_element(),
            Load::Failed(error) => muted(error.clone(), palette).into_any_element(),
            Load::Ready(entries) if entries.is_empty() => {
                muted("This folder is empty.", palette).into_any_element()
            }
            Load::Ready(entries) => {
                let weak = cx.entity().downgrade();
                let folder = self.folder.clone();
                let open = self.file.as_ref().map(|f| f.path.clone());
                div()
                    .flex()
                    .flex_col()
                    .gap(px(space::XXS))
                    .children(entries.iter().enumerate().map(|(ix, entry)| {
                        let weak = weak.clone();
                        let selected = open.as_ref() == Some(&entry.path);
                        let place = folder.clone().map(|f| Place {
                            path: entry.path.clone(),
                            ..f
                        });
                        let is_dir = entry.is_dir;
                        let glyph = if is_dir {
                            IconName::Folder
                        } else {
                            file_icon(&entry.name)
                        };
                        let detail = if is_dir {
                            "Folder".to_string()
                        } else {
                            entry.size.map_or_else(String::new, human_size)
                        };
                        div()
                            .id(SharedString::from(format!("storage-entry-{ix}")))
                            .w_full()
                            .h(px(layout::TABLE_ROW_HEIGHT))
                            .flex()
                            .items_center()
                            .gap(px(space::MD))
                            .px(px(space::MD))
                            .rounded(px(radii::CONTROL))
                            .cursor_pointer()
                            .tab_index(0)
                            .when_else(
                                selected,
                                |el| el.bg(accent.soft.to_hsla()),
                                |el| el.hover(|s| s.bg(palette.hover.to_hsla())),
                            )
                            .tooltip_text(if is_dir {
                                format!("Open {}", entry.name)
                            } else {
                                format!("Preview {}", entry.name)
                            })
                            .on_click(move |_, _, cx| {
                                let Some(place) = place.clone() else { return };
                                let _ = weak.update(cx, |this, cx| {
                                    if is_dir {
                                        this.open_folder(place, cx);
                                    } else {
                                        this.open_file(place, cx);
                                    }
                                });
                            })
                            .child(icon(
                                glyph,
                                15.,
                                if selected {
                                    accent.accent
                                } else {
                                    palette.text_secondary
                                },
                            ))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(typography::LABEL))
                                    .text_color(palette.text.to_hsla())
                                    .child(SharedString::from(entry.name.clone())),
                            )
                            .child(
                                div()
                                    .flex_none()
                                    .text_size(px(typography::CAPTION))
                                    .text_color(palette.muted.to_hsla())
                                    .child(SharedString::from(detail)),
                            )
                            .when(is_dir, |el| {
                                el.child(icon(IconName::ChevronRight, 13., palette.muted))
                            })
                    }))
                    .into_any_element()
            }
        };
        signal::card(palette)
            .flex_grow(1.)
            .flex_basis(px(layout::CARD_MIN_WIDTH))
            .min_w(px(layout::CARD_MIN_WIDTH))
            .max_w(px(420.))
            .child(signal::card_header(
                IconName::FolderOpen,
                "Files",
                None,
                None,
                accent,
                palette,
            ))
            .child(self.render_breadcrumb(palette, cx))
            .child(body)
            .into_any_element()
    }

    fn render_preview(
        &self,
        accent: &PlatformAccent,
        palette: &StreamglassPalette,
        cx: &App,
    ) -> AnyElement {
        let card = signal::card(palette)
            .flex_grow(1.)
            .flex_basis(px(420.))
            .min_w(px(layout::CARD_MIN_WIDTH));
        let Some(file) = &self.file else {
            return signal::notice(
                IconName::Eye,
                "Pick a file to look inside",
                "Saved settings, databases, images and text files open here.",
                None,
                accent,
                palette,
            )
            .flex_grow(1.)
            .flex_basis(px(420.))
            .min_w(px(layout::CARD_MIN_WIDTH))
            .into_any_element();
        };
        let name = file.path.name().to_string();
        let (detail, body): (Option<SharedString>, AnyElement) = match &self.contents {
            Load::Idle | Load::Loading => (None, muted("Opening…", palette).into_any_element()),
            Load::Failed(error) => (None, muted(error.clone(), palette).into_any_element()),
            Load::Ready(contents) => (
                Some(
                    format!(
                        "{} · {}",
                        kind_label(&contents.preview),
                        human_size(contents.size)
                    )
                    .into(),
                ),
                render_contents(&contents.preview, palette, cx),
            ),
        };
        card.child(signal::card_header(
            file_icon(&name),
            name,
            detail,
            None,
            accent,
            palette,
        ))
        .child(body)
        .into_any_element()
    }
}

fn muted(text: impl Into<SharedString>, palette: &StreamglassPalette) -> gpui_kit::Div {
    div()
        .text_size(px(typography::LABEL))
        .text_color(palette.text_secondary.to_hsla())
        .child(text.into())
}

fn kind_label(preview: &FilePreview) -> &'static str {
    match preview {
        FilePreview::Text { .. } => "Text",
        FilePreview::Json { .. } => "JSON",
        FilePreview::PropertyList { .. } => "Property list",
        FilePreview::Preferences { .. } => "Saved settings",
        FilePreview::Sqlite { .. } => "Database",
        FilePreview::Image { .. } => "Image",
        FilePreview::Binary { .. } => "Binary",
        FilePreview::Empty => "Empty",
    }
}

fn file_icon(name: &str) -> IconName {
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase());
    match ext.as_deref() {
        Some("png" | "jpg" | "jpeg" | "gif" | "webp" | "heic") => IconName::Image,
        Some("sqlite" | "sqlite3" | "db" | "realm") => IconName::Database,
        Some("plist" | "xml" | "json") => IconName::FileCode,
        Some("txt" | "log" | "md") => IconName::FileText,
        _ => IconName::File,
    }
}

/// Sizes the way Finder shows them.
fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];
    if bytes < 1000 {
        return format!("{bytes} bytes");
    }
    let mut value = bytes as f64 / 1000.;
    let mut unit = 0;
    while value >= 1000. && unit < UNITS.len() - 1 {
        value /= 1000.;
        unit += 1;
    }
    if value < 10. {
        format!("{value:.1} {}", UNITS[unit])
    } else {
        format!("{value:.0} {}", UNITS[unit])
    }
}

fn text_block(id: &'static str, text: &str, palette: &StreamglassPalette, cx: &App) -> AnyElement {
    div()
        .id(id)
        .w_full()
        .max_h(px(PREVIEW_HEIGHT))
        .overflow_y_scroll()
        .p(px(space::LG))
        .rounded(px(radii::CONTROL))
        .bg(palette.raised.to_hsla())
        .font_family(mono_font(cx))
        .text_size(px(typography::LABEL))
        .text_color(palette.text.to_hsla())
        .child(SharedString::from(text.to_string()))
        .into_any_element()
}

fn render_contents(preview: &FilePreview, palette: &StreamglassPalette, cx: &App) -> AnyElement {
    match preview {
        FilePreview::Text { text, truncated } => div()
            .flex()
            .flex_col()
            .gap(px(space::SM))
            .child(text_block("storage-text", text, palette, cx))
            .when(*truncated, |el| {
                el.child(muted("Only the start of this file is shown.", palette))
            })
            .into_any_element(),
        FilePreview::Json { text } | FilePreview::PropertyList { text } => {
            text_block("storage-structured", text, palette, cx)
        }
        FilePreview::Binary { hex } => text_block("storage-hex", hex, palette, cx),
        FilePreview::Empty => muted("This file is empty.", palette).into_any_element(),
        FilePreview::Image { file } => div()
            .w_full()
            .h(px(PREVIEW_HEIGHT))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(radii::CONTROL))
            .bg(palette.raised.to_hsla())
            .child(img(file.clone()).size_full().object_fit(ObjectFit::Contain))
            .into_any_element(),
        FilePreview::Preferences { entries } => {
            let columns = [("Setting", None), ("Type", Some(96.)), ("Value", None)];
            div()
                .id("storage-prefs")
                .w_full()
                .max_h(px(PREVIEW_HEIGHT))
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .child(signal::table_head(&columns, palette))
                .children(entries.iter().enumerate().map(|(ix, entry)| {
                    signal::table_row(
                        SharedString::from(format!("storage-pref-{ix}")),
                        vec![
                            (cell(&entry.key, palette.text), columns[0].1),
                            (cell(&entry.kind, palette.muted), columns[1].1),
                            (cell(&entry.value, palette.text_secondary), columns[2].1),
                        ],
                        false,
                        &palette.platform(Platform::Neutral),
                        palette,
                    )
                }))
                .into_any_element()
        }
        FilePreview::Sqlite { tables } => div()
            .id("storage-sqlite")
            .w_full()
            .max_h(px(PREVIEW_HEIGHT))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(px(space::LG))
            .children(tables.iter().map(|t| render_table(t, palette)))
            .into_any_element(),
    }
}

fn cell(text: &str, color: Color) -> AnyElement {
    div()
        .truncate()
        .text_color(color.to_hsla())
        .child(SharedString::from(text.to_string()))
        .into_any_element()
}

fn render_table(table: &SqliteTable, palette: &StreamglassPalette) -> AnyElement {
    let neutral = palette.platform(Platform::Neutral);
    let shown = table.rows.len() as u64;
    let note = if shown < table.row_count {
        format!("{} rows, first {shown} shown", table.row_count)
    } else {
        format!("{} rows", table.row_count)
    };
    div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(space::SM))
        .child(
            signal::wrap_row()
                .child(icon(IconName::Table, 14., palette.text_secondary))
                .child(
                    div()
                        .text_size(px(typography::BODY))
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .child(SharedString::from(table.name.clone())),
                )
                .child(muted(note, palette)),
        )
        .child(
            div()
                .w_full()
                .rounded(px(radii::CONTROL))
                .border_1()
                .border_color(palette.line.to_hsla())
                .overflow_hidden()
                .child(
                    div()
                        .w_full()
                        .flex()
                        .gap(px(space::LG))
                        .px(px(space::LG))
                        .h(px(layout::TABLE_HEAD_HEIGHT))
                        .items_center()
                        .border_b_1()
                        .border_color(palette.line.to_hsla())
                        .text_size(px(typography::RAIL_GROUP))
                        .text_color(palette.muted.to_hsla())
                        .children(table.columns.iter().map(|c| {
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .child(SharedString::from(c.clone()))
                        })),
                )
                .children(table.rows.iter().enumerate().map(|(ix, row)| {
                    signal::table_row(
                        SharedString::from(format!("storage-row-{}-{ix}", table.name)),
                        row.iter()
                            .map(|value| (cell(value, palette.text), None))
                            .collect(),
                        false,
                        &neutral,
                        palette,
                    )
                })),
        )
        .into_any_element()
}

impl SectionPanel for StoragePanel {
    fn header_tools(
        &mut self,
        _: &StreamglassPalette,
        _: &PlatformAccent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        if self.folder.is_none() {
            return Vec::new();
        }
        let weak = cx.entity().downgrade();
        let up = weak.clone();
        let parent = self.folder.as_ref().and_then(|f| {
            let path = f.path.as_str();
            (!path.is_empty()).then(|| Place {
                path: path
                    .rsplit_once('/')
                    .and_then(|(p, _)| StoragePath::parse(p).ok())
                    .unwrap_or_else(StoragePath::root),
                ..f.clone()
            })
        });
        vec![
            SignalButton::new("storage-tool-up")
                .label("Up")
                .icon(IconName::ArrowUp)
                .tool()
                .enabled(parent.is_some())
                .tooltip("Go to the folder above")
                .on_click(move |_, _, cx| {
                    let Some(place) = parent.clone() else { return };
                    let _ = up.update(cx, |this, cx| this.open_folder(place, cx));
                })
                .into_any_element(),
            SignalButton::new("storage-tool-refresh")
                .label("Refresh")
                .icon(IconName::RefreshCw)
                .tool()
                .tooltip("Read the folder and file again")
                .on_click(move |_, _, cx| {
                    let _ = weak.update(cx, |this, cx| this.reload(cx));
                })
                .into_any_element(),
        ]
    }
}

impl Render for StoragePanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = ActiveStreamglassTheme::palette(cx);
        let accent = signal::current_accent(cx);
        let access = gate(
            ShellSection::Storage,
            Capability::Storage,
            &palette,
            &accent,
            cx,
        );
        if let Gate::Ready(device) = &access {
            ensure_apps(device, &mut self.asked_apps, cx);
        }
        let target = match &access {
            Gate::Ready(device) => self.target(device, cx),
            Gate::Blocked(_) => None,
        };
        if let (Gate::Ready(device), Some(bundle)) = (&access, target.as_deref()) {
            self.sync(device, bundle, cx);
        }
        let picker = match &access {
            Gate::Ready(device) => {
                let weak = cx.entity().downgrade();
                vec![app_menu(
                    "storage-app",
                    &device.id,
                    target.as_deref(),
                    move |bundle, cx| {
                        let _ = weak.update(cx, |this, cx| {
                            this.picked_app = Some(bundle);
                            cx.notify();
                        });
                    },
                    cx,
                )]
            }
            Gate::Blocked(_) => Vec::new(),
        };
        let has_target = target.is_some();
        let files = has_target.then(|| self.render_files(&accent, &palette, cx));
        let preview = has_target.then(|| self.render_preview(&accent, &palette, cx));
        scroll_page("storage-page", &palette).child(gated_page(
            ShellSection::Storage,
            None,
            picker,
            access,
            move |device| {
                let (Some(files), Some(preview)) = (files, preview) else {
                    let known = crate::store(cx)
                        .read(cx)
                        .device_installed_apps
                        .contains_key(&device.id);
                    return vec![
                        signal::notice(
                            IconName::AppWindow,
                            if known {
                                "Pick an app"
                            } else {
                                "Reading apps…"
                            },
                            "Choose the app whose files and saved settings you want to see.",
                            None,
                            &accent,
                            &palette,
                        )
                        .into_any_element(),
                    ];
                };
                vec![
                    signal::card_grid()
                        .items_start()
                        .child(files)
                        .child(preview)
                        .into_any_element(),
                ]
            },
            &palette,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_read_like_finder() {
        assert_eq!(human_size(12), "12 bytes");
        assert_eq!(human_size(1_500), "1.5 KB");
        assert_eq!(human_size(250_000), "250 KB");
        assert_eq!(human_size(3_200_000), "3.2 MB");
    }

    #[test]
    fn files_get_icons_by_kind() {
        assert!(matches!(file_icon("photo.PNG"), IconName::Image));
        assert!(matches!(file_icon("store.sqlite"), IconName::Database));
        assert!(matches!(file_icon("prefs.plist"), IconName::FileCode));
        assert!(matches!(file_icon("README"), IconName::File));
    }
}
