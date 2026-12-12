//! Streamglass design tokens, ported 1-to-1 from the Electron renderer.
//!
//! Sources (read-only reference tree `/Users/salomohutapea/tvlk/streamglass/frontend/src`):
//! - `style.css:44-45` (redesign `:root` that overrides the legacy `:root` at line 1)
//! - `active-states.css:2-32,208-209` (final `--selection` and every selection/state token)
//! - `timing.css`, `editor-window.css:51-54`, `lab.css`, `banner.css`, `monaco-setup.ts:122-129`
//!
//! Spec: `docs/rust-migration/03-ui-design-windows-spec.md` §2 and the discrepancy notes in §M.
//! Where §M flags a conflict, the final working-tree CSS value wins:
//! - M.3 toolbar height is 52px, M.6 main traffic lights are `(16, 20)`,
//! - M.10 traffic rows use `--traffic-selection`, nav/device/domain/tools rows use `--selection`,
//! - M.11 column headings are 11px.

use std::str::FromStr;
use std::sync::Arc;

use crate::zoom::px;
use gpui_kit::component::highlighter::HighlightTheme;
use gpui_kit::component::{Theme, ThemeMode as ComponentThemeMode};
use gpui_kit::{App, Global, Hsla, Pixels, Rgba, Window};
use serde::{Deserialize, Serialize};
use serde_json::json;

// ---------------------------------------------------------------------------
// Theme mode
// ---------------------------------------------------------------------------

/// Persisted appearance (`localStorage.theme`). Streamglass defaults to dark.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemeMode {
    #[default]
    Dark,
    Light,
}

impl ThemeMode {
    /// Return the serialized lowercase mode name.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Dark => "dark",
            Self::Light => "light",
        }
    }

    /// Lenient parse mirroring `localStorage.getItem('theme') || 'dark'` plus the
    /// menu-state normalization `theme === 'light' ? 'light' : 'dark'`.
    #[must_use]
    pub fn parse(value: &str) -> Self {
        if value == "light" {
            Self::Light
        } else {
            Self::Dark
        }
    }

    /// Return the opposite appearance mode.
    #[must_use]
    pub fn toggled(self) -> Self {
        match self {
            Self::Dark => Self::Light,
            Self::Light => Self::Dark,
        }
    }

    /// Return `true` when dark mode is active.
    #[must_use]
    pub fn is_dark(self) -> bool {
        matches!(self, Self::Dark)
    }

    /// Convert to `gpui-component`'s theme mode.
    #[must_use]
    pub fn to_component(self) -> ComponentThemeMode {
        match self {
            Self::Dark => ComponentThemeMode::Dark,
            Self::Light => ComponentThemeMode::Light,
        }
    }

    /// Toolbar theme button label: shows the theme it switches *to* ("Light"/"Dark").
    #[must_use]
    pub fn toggle_label(self) -> &'static str {
        match self {
            Self::Dark => "Light",
            Self::Light => "Dark",
        }
    }
}

impl FromStr for ThemeMode {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "dark" => Ok(Self::Dark),
            "light" => Ok(Self::Light),
            _ => Err(format!("unknown theme mode: {value}")),
        }
    }
}

// ---------------------------------------------------------------------------
// Color primitive
// ---------------------------------------------------------------------------

/// An sRGB color with 8-bit channels, convertible to GPUI [`Hsla`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Color {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Color {
    /// Construct an opaque color from `#rrggbb`.
    #[must_use]
    pub const fn hex(rgb: u32) -> Self {
        Self {
            r: ((rgb >> 16) & 0xff) as u8,
            g: ((rgb >> 8) & 0xff) as u8,
            b: (rgb & 0xff) as u8,
            a: 0xff,
        }
    }

    /// Construct a color from `#rrggbbaa` (CSS 8-digit hex, e.g. `0x337ac022`).
    #[must_use]
    pub const fn hexa(rgba: u32) -> Self {
        Self {
            r: ((rgba >> 24) & 0xff) as u8,
            g: ((rgba >> 16) & 0xff) as u8,
            b: ((rgba >> 8) & 0xff) as u8,
            a: (rgba & 0xff) as u8,
        }
    }

    /// Fully transparent black.
    pub const TRANSPARENT: Self = Self {
        r: 0,
        g: 0,
        b: 0,
        a: 0,
    };
    /// Opaque white (`#ffffff`).
    pub const WHITE: Self = Self::hex(0xffffff);
    /// Opaque black (`#000000`).
    pub const BLACK: Self = Self::hex(0x000000);

    /// Parse `#rgb`, `#rgba`, `#rrggbb` or `#rrggbbaa`.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        let hex = value.strip_prefix('#')?;
        if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let expand = |s: &str| -> String { s.chars().flat_map(|c| [c, c]).collect() };
        let full = match hex.len() {
            3 => format!("{}ff", expand(hex)),
            4 => expand(hex),
            6 => format!("{hex}ff"),
            8 => hex.to_string(),
            _ => return None,
        };
        u32::from_str_radix(&full, 16).ok().map(Self::hexa)
    }

    /// Lowercase `#rrggbb` (or `#rrggbbaa` when not opaque).
    #[must_use]
    pub fn to_hex_string(self) -> String {
        if self.a == 0xff {
            format!("#{:02x}{:02x}{:02x}", self.r, self.g, self.b)
        } else {
            format!("#{:02x}{:02x}{:02x}{:02x}", self.r, self.g, self.b, self.a)
        }
    }

    /// Return a copy of this color with alpha set to `a`.
    #[must_use]
    pub const fn with_alpha(self, a: u8) -> Self {
        Self { a, ..self }
    }

    /// Opacity as a fraction (`0.0..=1.0`), e.g. `opacity(0.13)` for the 13% accent flash.
    #[must_use]
    pub fn opacity(self, fraction: f32) -> Self {
        self.with_alpha((fraction.clamp(0.0, 1.0) * 255.0).round() as u8)
    }

    /// CSS `color-mix(in srgb, self <percent>%, other)` with premultiplied alpha.
    #[must_use]
    pub fn mix(self, other: Self, percent: f32) -> Self {
        let p = (percent / 100.0).clamp(0.0, 1.0);
        let q = 1.0 - p;
        let (a1, a2) = (self.a as f32 / 255.0, other.a as f32 / 255.0);
        let alpha = a1 * p + a2 * q;
        if alpha <= f32::EPSILON {
            return Self::TRANSPARENT;
        }
        let channel = |c1: u8, c2: u8| -> u8 {
            (((c1 as f32 * a1 * p) + (c2 as f32 * a2 * q)) / alpha)
                .round()
                .clamp(0.0, 255.0) as u8
        };
        Self {
            r: channel(self.r, other.r),
            g: channel(self.g, other.g),
            b: channel(self.b, other.b),
            a: (alpha * 255.0).round() as u8,
        }
    }

    /// WCAG relative luminance of the (opaque) color.
    #[must_use]
    pub fn relative_luminance(self) -> f32 {
        let lin = |c: u8| {
            let c = c as f32 / 255.0;
            if c <= 0.04045 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * lin(self.r) + 0.7152 * lin(self.g) + 0.0722 * lin(self.b)
    }

    /// WCAG contrast ratio (1.0..=21.0) between two opaque colors.
    #[must_use]
    pub fn contrast_ratio(self, other: Self) -> f32 {
        let (a, b) = (self.relative_luminance(), other.relative_luminance());
        let (hi, lo) = if a >= b { (a, b) } else { (b, a) };
        (hi + 0.05) / (lo + 0.05)
    }

    /// Convert to GPUI [`Rgba`].
    #[must_use]
    pub fn to_rgba(self) -> Rgba {
        Rgba {
            r: self.r as f32 / 255.0,
            g: self.g as f32 / 255.0,
            b: self.b as f32 / 255.0,
            a: self.a as f32 / 255.0,
        }
    }

    /// Convert to GPUI [`Hsla`].
    #[must_use]
    pub fn to_hsla(self) -> Hsla {
        Hsla::from(self.to_rgba())
    }
}

impl FromStr for Color {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value).ok_or_else(|| format!("invalid hex color: {value}"))
    }
}

impl From<Color> for Hsla {
    fn from(color: Color) -> Self {
        color.to_hsla()
    }
}

// ---------------------------------------------------------------------------
// Palette
// ---------------------------------------------------------------------------

/// Breakpoint stage badge colors (`editor-window.css:51-54`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StageColors {
    pub request: Color,
    pub response: Color,
    pub event: Color,
}

/// Row note highlight fills (`lab.css`). Not applied to selected rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HighlightColors {
    pub blue: Color,
    pub green: Color,
    pub amber: Color,
    pub red: Color,
    pub purple: Color,
}

/// Timing waterfall segment colors (`timing.css:1-3`). `server` is `var(--accent)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimingColors {
    pub connect: Color,
    pub tls: Color,
    pub request: Color,
    pub server: Color,
    pub download: Color,
    pub paused: Color,
}

/// Read-only code viewer syntax colors (`monaco-setup.ts:122-129`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SyntaxColors {
    pub key: Color,
    pub string: Color,
    pub number: Color,
    pub keyword: Color,
    pub delimiter: Color,
}

/// Every resolved Streamglass color token for one theme mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamglassPalette {
    pub mode: ThemeMode,
    // Surfaces (`style.css:44-45`)
    /// `--bg` canvas.
    pub bg: Color,
    /// `--sidebar` (same value as `--panel`).
    pub sidebar: Color,
    /// `--panel`.
    pub panel: Color,
    /// `--raised` elevated surface.
    pub raised: Color,
    /// `--hover`.
    pub hover: Color,
    /// `--input`.
    pub input: Color,
    // Lines
    pub line_subtle: Color,
    pub line: Color,
    pub line_strong: Color,
    // Text
    pub text: Color,
    pub text_secondary: Color,
    pub muted: Color,
    // Semantic
    pub accent: Color,
    pub danger: Color,
    /// Final `--selection` from `active-states.css` (nav, devices, domains, tools tabs, palette
    /// rows, sorted headers, bulk bar, segmented "pressed"). NOT used for traffic rows (§M.10).
    pub selection: Color,
    pub selection_hover: Color,
    pub selection_border: Color,
    pub selection_text: Color,
    pub selection_muted: Color,
    pub selection_icon: Color,
    pub selection_get: Color,
    pub selection_post: Color,
    pub selection_put: Color,
    pub selection_danger: Color,
    /// `--traffic-selection` traffic row fill (plus `inset 2px 0 accent`).
    pub traffic_selection: Color,
    /// Dimmed traffic row fill when a selected row is shown in an unfocused table.
    pub traffic_selection_inactive: Color,
    pub running_ink: Color,
    pub running_surface: Color,
    pub row_a: Color,
    pub row_b: Color,
    pub row_hover: Color,
    // Method / status quick colors
    pub q_get: Color,
    pub q_ok: Color,
    pub q_post: Color,
    pub q_warn: Color,
    pub q_put: Color,
    pub q_delete: Color,
    pub q_on_accent: Color,
    // Hardcoded colors
    /// `.signal` / `.mcp-indicator.running` online dot.
    pub signal_online: Color,
    /// `.tls-failure-badge` fallback when `--q-warn` is missing.
    pub tls_warning_fallback: Color,
    /// `.event-gap.long` (amber triangle gap).
    pub event_gap_long: Color,
    pub timing: TimingColors,
    pub stage: StageColors,
    /// Stage badge borders use the 45% mix of the *dark* stage colors in both themes.
    pub stage_border_base: StageColors,
    pub highlight: HighlightColors,
    pub assertion_pass: Color,
    pub picker_ok: Color,
    pub picker_warn: Color,
    pub lab_diff_removed: Color,
    pub lab_diff_added: Color,
    pub qr_foreground: Color,
    pub qr_background: Color,
    /// Native window `backgroundColor` (`main.mjs:105`).
    pub window_background: Color,
    pub syntax: SyntaxColors,
    // Shadows / overlays
    pub dialog_backdrop: Color,
    pub dialog_shadow: Color,
    pub toast_shadow: Color,
    pub menu_shadow: Color,
    pub rule_menu_shadow: Color,
    pub walkthrough_shadow: Color,
    /// Walkthrough spotlight dim (46% dark / 30% light).
    pub walkthrough_dim: Color,
}

const DARK_STAGES: StageColors = StageColors {
    request: Color::hex(0x6aa8ff),
    response: Color::hex(0x4fc38a),
    event: Color::hex(0xe2a33b),
};

impl StreamglassPalette {
    /// Return the resolved palette for `mode`.
    #[must_use]
    pub fn for_mode(mode: ThemeMode) -> Self {
        match mode {
            ThemeMode::Dark => Self::dark(),
            ThemeMode::Light => Self::light(),
        }
    }

    /// Return the dark theme palette.
    #[must_use]
    pub fn dark() -> Self {
        let accent = Color::hex(0x6f9bff);
        Self {
            mode: ThemeMode::Dark,
            bg: Color::hex(0x0f1012),
            sidebar: Color::hex(0x15161a),
            panel: Color::hex(0x15161a),
            raised: Color::hex(0x1b1c20),
            hover: Color::hex(0x1c1d22),
            input: Color::hex(0x15161a),
            line_subtle: Color::hex(0x1f2125),
            line: Color::hex(0x25272c),
            line_strong: Color::hex(0x33363c),
            text: Color::hex(0xe4e5e8),
            text_secondary: Color::hex(0xa9adb4),
            muted: Color::hex(0x8b9099),
            accent,
            danger: Color::hex(0xff7a72),
            selection: Color::hex(0x2b3765),
            selection_hover: Color::hex(0x334277),
            selection_border: Color::hex(0x4f66bd),
            selection_text: Color::hex(0xf5f8ff),
            selection_muted: Color::hex(0xaab4d0),
            selection_icon: Color::hex(0x93a9ff),
            selection_get: Color::hex(0x85e0b3),
            selection_post: Color::hex(0xffd194),
            selection_put: Color::hex(0xb7cfff),
            selection_danger: Color::hex(0xffb4b4),
            traffic_selection: Color::hex(0x2c3c72),
            traffic_selection_inactive: Color::hex(0x212329),
            running_ink: Color::hex(0x7ce0a0),
            running_surface: Color::hex(0x143b28),
            row_a: Color::hex(0x0f1012),
            row_b: Color::hex(0x151619),
            row_hover: Color::hex(0x1d1f24),
            q_get: Color::hex(0x53cf8c),
            q_ok: Color::hex(0x53cf8c),
            q_post: Color::hex(0xeeb14f),
            q_warn: Color::hex(0xeeb14f),
            q_put: accent,
            q_delete: Color::hex(0xff7a72),
            q_on_accent: Color::hex(0x0f1012),
            signal_online: Color::hex(0x76bd8b),
            tls_warning_fallback: Color::hex(0xb7791f),
            event_gap_long: Color::hex(0xd9a441),
            timing: TimingColors {
                connect: Color::hex(0x8f8cff),
                tls: Color::hex(0xc58cf0),
                request: Color::hex(0x6fb7a8),
                server: accent,
                download: Color::hex(0x76bd8b),
                paused: Color::hex(0xd9a441),
            },
            stage: DARK_STAGES,
            stage_border_base: DARK_STAGES,
            highlight: HighlightColors {
                blue: Color::hexa(0x337ac022),
                green: Color::hexa(0x3caa7622),
                amber: Color::hexa(0xbd922922),
                red: Color::hexa(0xc8595922),
                purple: Color::hexa(0x956bc522),
            },
            assertion_pass: Color::hex(0x8acba4),
            picker_ok: Color::hex(0x8acba4),
            picker_warn: Color::hex(0xe0b155),
            lab_diff_removed: Color::hex(0xb66969),
            lab_diff_added: Color::hex(0x65a887),
            qr_foreground: Color::BLACK,
            qr_background: Color::WHITE,
            window_background: Color::hex(0x17191e),
            syntax: SyntaxColors {
                key: Color::hex(0x9cdcfe),
                string: Color::hex(0xce9178),
                number: Color::hex(0xb5cea8),
                keyword: Color::hex(0x569cd6),
                delimiter: Color::hex(0xb8bbc3),
            },
            dialog_backdrop: Color::hexa(0x00000077),
            dialog_shadow: Color::hexa(0x00000077),
            toast_shadow: Color::hexa(0x00000066),
            menu_shadow: Color::hexa(0x00000066),
            rule_menu_shadow: Color::hexa(0x00000055),
            walkthrough_shadow: Color::hexa(0x00000077),
            walkthrough_dim: Color::BLACK.opacity(0.46),
        }
    }

    /// Return the light theme palette.
    #[must_use]
    pub fn light() -> Self {
        let accent = Color::hex(0x2f63e6);
        Self {
            mode: ThemeMode::Light,
            bg: Color::hex(0xf6f6f4),
            sidebar: Color::hex(0xf6f6f4),
            panel: Color::hex(0xffffff),
            raised: Color::hex(0xf1f1ee),
            hover: Color::hex(0xf0f0ed),
            input: Color::hex(0xffffff),
            line_subtle: Color::hex(0xecece8),
            line: Color::hex(0xe4e4df),
            line_strong: Color::hex(0xd3d3cd),
            text: Color::hex(0x18191b),
            text_secondary: Color::hex(0x4a4d52),
            muted: Color::hex(0x62666d),
            accent,
            danger: Color::hex(0xc93131),
            selection: Color::hex(0xd5ddfa),
            selection_hover: Color::hex(0xc8d2f8),
            selection_border: Color::hex(0x8fa2ea),
            selection_text: Color::hex(0x1a2a66),
            selection_muted: Color::hex(0x4d5b8c),
            selection_icon: Color::hex(0x3f5fe0),
            selection_get: Color::hex(0x0b613a),
            selection_post: Color::hex(0x784500),
            selection_put: Color::hex(0x244b9a),
            selection_danger: Color::hex(0x9e2028),
            traffic_selection: Color::hex(0xd0dafa),
            traffic_selection_inactive: Color::hex(0xe5e6eb),
            running_ink: Color::hex(0x126a37),
            running_surface: Color::hex(0xe2f4e8),
            row_a: Color::hex(0xffffff),
            row_b: Color::hex(0xf6f6f8),
            row_hover: Color::hex(0xececf0),
            q_get: Color::hex(0x13804b),
            q_ok: Color::hex(0x13804b),
            q_post: Color::hex(0x9a5f00),
            q_warn: Color::hex(0x9a5f00),
            q_put: accent,
            q_delete: Color::hex(0xc93131),
            // `--q-on-accent` is not redefined for light, so it stays #fff.
            q_on_accent: Color::WHITE,
            signal_online: Color::hex(0x76bd8b),
            tls_warning_fallback: Color::hex(0xb7791f),
            event_gap_long: Color::hex(0xd9a441),
            timing: TimingColors {
                connect: Color::hex(0x8f8cff),
                tls: Color::hex(0xc58cf0),
                request: Color::hex(0x6fb7a8),
                server: accent,
                download: Color::hex(0x76bd8b),
                paused: Color::hex(0xd9a441),
            },
            stage: StageColors {
                request: Color::hex(0x1f63c6),
                response: Color::hex(0x1d7f4e),
                event: Color::hex(0x9a6200),
            },
            stage_border_base: DARK_STAGES,
            highlight: HighlightColors {
                blue: Color::hexa(0x337ac022),
                green: Color::hexa(0x3caa7622),
                amber: Color::hexa(0xbd922922),
                red: Color::hexa(0xc8595922),
                purple: Color::hexa(0x956bc522),
            },
            assertion_pass: Color::hex(0x246c40),
            picker_ok: Color::hex(0x8acba4),
            picker_warn: Color::hex(0xe0b155),
            lab_diff_removed: Color::hex(0xb66969),
            lab_diff_added: Color::hex(0x65a887),
            qr_foreground: Color::BLACK,
            qr_background: Color::WHITE,
            window_background: Color::hex(0x17191e),
            syntax: SyntaxColors {
                key: Color::hex(0x0451a5),
                string: Color::hex(0xa31515),
                number: Color::hex(0x098658),
                keyword: Color::hex(0x0000ff),
                delimiter: Color::hex(0x555555),
            },
            dialog_backdrop: Color::hexa(0x00000077),
            dialog_shadow: Color::hexa(0x00000033),
            toast_shadow: Color::hexa(0x00000066),
            menu_shadow: Color::hexa(0x00000066),
            rule_menu_shadow: Color::hexa(0x00000055),
            walkthrough_shadow: Color::hexa(0x00000077),
            walkthrough_dim: Color::BLACK.opacity(0.30),
        }
    }

    /// The accent of the platform in view: blue for Apple, green for Android. Text on
    /// [`PlatformAccent::accent`] uses [`PlatformAccent::on_accent`], which meets WCAG AA.
    #[must_use]
    pub fn platform(&self, platform: Platform) -> PlatformAccent {
        let dark = self.mode.is_dark();
        let accent = match (platform, dark) {
            (Platform::Neutral, _) => self.accent,
            (Platform::Apple, false) => Color::hex(0x2f63e6),
            (Platform::Apple, true) => Color::hex(0x6f9bff),
            (Platform::Android, false) => Color::hex(0x0f7a47),
            (Platform::Android, true) => Color::hex(0x45d38a),
        };
        let on_accent = if accent.contrast_ratio(Color::WHITE) >= 4.5 {
            Color::WHITE
        } else {
            self.bg
        };
        PlatformAccent {
            accent,
            soft: accent.opacity(if dark { 0.14 } else { 0.09 }),
            on_accent,
        }
    }

    /// `.primary:hover` = `color-mix(accent 85%, text)`.
    #[must_use]
    pub fn primary_hover(&self) -> Color {
        self.accent.mix(self.text, 85.0)
    }

    /// Method text color (`style.css:84-92`): GET -> `--q-get`, POST -> `--q-post`,
    /// PUT/PATCH -> `--q-put`, DELETE -> `--q-delete`; OPTIONS, HEAD, CONNECT and any other ->
    /// `--muted`.
    #[must_use]
    pub fn method_color(&self, method: &str) -> Color {
        match HttpMethodTone::from_method(method) {
            HttpMethodTone::Get => self.q_get,
            HttpMethodTone::Post => self.q_post,
            HttpMethodTone::Put => self.q_put,
            HttpMethodTone::Delete => self.q_delete,
            HttpMethodTone::Other => self.muted,
        }
    }

    /// Status text color: first digit 4 -> `--q-warn`, 5 -> `--danger`, otherwise `--text`.
    #[must_use]
    pub fn status_color(&self, status: Option<u16>) -> Color {
        match StatusFamily::from_status(status) {
            Some(StatusFamily::ClientError) => self.q_warn,
            Some(StatusFamily::ServerError) => self.danger,
            _ => self.text,
        }
    }

    /// Resolve the SSE dot color for `tone`.
    #[must_use]
    pub fn sse_dot_color(&self, tone: SseDotTone) -> Color {
        match tone {
            SseDotTone::Live => self.q_get,
            SseDotTone::Pending | SseDotTone::Done => self.muted,
            SseDotTone::Warn => self.q_warn,
            SseDotTone::Bad => self.danger,
        }
    }

    /// Capture state dot in the toolbar status capsule (9px).
    #[must_use]
    pub fn capture_dot_color(&self, recording: bool, paused: bool) -> Color {
        if recording {
            self.q_get
        } else if paused {
            self.q_warn
        } else {
            self.danger
        }
    }

    /// Recording dot 3px ring: `--q-get` at 22%.
    #[must_use]
    pub fn recording_ring(&self) -> Color {
        self.q_get.mix(Color::TRANSPARENT, 22.0)
    }

    /// Accent/semantic color for a banner tone.
    #[must_use]
    pub fn banner_tone(&self, tone: BannerTone) -> Color {
        match tone {
            BannerTone::Info => self.accent,
            BannerTone::Warn => self.q_warn,
            BannerTone::Error => self.danger,
        }
    }

    /// Banner fill: 9% tone mixed with `--bg`.
    #[must_use]
    pub fn banner_fill(&self, tone: BannerTone) -> Color {
        self.banner_tone(tone).mix(self.bg, 9.0)
    }

    /// Banner bottom border: 22% tone mixed with `--line`.
    #[must_use]
    pub fn banner_border(&self, tone: BannerTone) -> Color {
        self.banner_tone(tone).mix(self.line, 22.0)
    }

    /// TLS failure callout fill (10% `--q-warn`).
    #[must_use]
    pub fn tls_callout_fill(&self) -> Color {
        self.q_warn.mix(Color::TRANSPARENT, 10.0)
    }

    /// Active filter bar / extra conditions tint (7% accent).
    #[must_use]
    pub fn filter_active_fill(&self) -> Color {
        self.accent.mix(Color::TRANSPARENT, 7.0)
    }

    /// Domain chip background (24% accent).
    #[must_use]
    pub fn domain_chip_fill(&self) -> Color {
        self.accent.mix(Color::TRANSPARENT, 24.0)
    }

    /// New-row flash overlay (13% accent, 500ms).
    #[must_use]
    pub fn incoming_flash(&self) -> Color {
        self.accent.mix(Color::TRANSPARENT, 13.0)
    }

    /// Sidebar/inspector splitter hover (accent 40% mix with line).
    #[must_use]
    pub fn splitter_hover(&self) -> Color {
        self.accent.mix(self.line, 40.0)
    }

    /// Splitter handle while a drag is in flight: stronger than [`Self::splitter_hover`].
    #[must_use]
    pub fn splitter_active(&self) -> Color {
        self.accent.mix(self.line, 75.0)
    }

    /// Keyboard focus ring color (accent at 55% so it reads on both light and dark surfaces).
    #[must_use]
    pub fn focus_ring(&self) -> Color {
        self.accent.mix(Color::TRANSPARENT, 55.0)
    }

    /// Soft inner top highlight used on glass/raised surfaces (white in dark, white in light).
    #[must_use]
    pub fn glass_highlight(&self) -> Color {
        Color::WHITE.opacity(if self.mode.is_dark() { 0.07 } else { 0.55 })
    }

    /// Hairline border for glass fallback surfaces: legible on both a light and a dark backdrop.
    #[must_use]
    pub fn glass_hairline(&self) -> Color {
        if self.mode.is_dark() {
            Color::WHITE.opacity(0.10)
        } else {
            Color::BLACK.opacity(0.09)
        }
    }

    /// Rule-table folder drop target (16% accent).
    #[must_use]
    pub fn drop_target_fill(&self) -> Color {
        self.accent.mix(Color::TRANSPARENT, 16.0)
    }

    /// Foreground color for a breakpoint stage badge.
    #[must_use]
    pub fn stage_color(&self, stage: BreakpointStage) -> Color {
        match stage {
            BreakpointStage::Request => self.stage.request,
            BreakpointStage::Response => self.stage.response,
            BreakpointStage::Event => self.stage.event,
        }
    }

    /// Stage badge fill: 12% of the stage color.
    #[must_use]
    pub fn stage_fill(&self, stage: BreakpointStage) -> Color {
        self.stage_color(stage).mix(Color::TRANSPARENT, 12.0)
    }

    /// Stage badge border: 45% of the *dark* stage color in both themes.
    #[must_use]
    pub fn stage_border(&self, stage: BreakpointStage) -> Color {
        let base = match stage {
            BreakpointStage::Request => self.stage_border_base.request,
            BreakpointStage::Response => self.stage_border_base.response,
            BreakpointStage::Event => self.stage_border_base.event,
        };
        base.mix(Color::TRANSPARENT, 45.0)
    }

    /// Row highlight fill for `highlight`.
    #[must_use]
    pub fn highlight_color(&self, highlight: RowHighlight) -> Color {
        match highlight {
            RowHighlight::Blue => self.highlight.blue,
            RowHighlight::Green => self.highlight.green,
            RowHighlight::Amber => self.highlight.amber,
            RowHighlight::Red => self.highlight.red,
            RowHighlight::Purple => self.highlight.purple,
        }
    }

    /// Code viewer find-match (accent `66`) and other matches (accent `33`).
    #[must_use]
    pub fn find_match(&self, current: bool) -> Color {
        self.accent.with_alpha(if current { 0x66 } else { 0x33 })
    }

    /// Scrollbar slider: muted `33`, hover `55`, active `77`.
    #[must_use]
    pub fn scrollbar_thumb(&self, state: u8) -> Color {
        self.muted.with_alpha(match state {
            0 => 0x33,
            1 => 0x55,
            _ => 0x77,
        })
    }
}

/// Method color buckets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HttpMethodTone {
    Get,
    Post,
    Put,
    Delete,
    Other,
}

impl HttpMethodTone {
    /// Classify an HTTP method string into its palette color bucket.
    #[must_use]
    pub fn from_method(method: &str) -> Self {
        match method.to_ascii_uppercase().as_str() {
            "GET" => Self::Get,
            "POST" => Self::Post,
            "PUT" | "PATCH" => Self::Put,
            "DELETE" => Self::Delete,
            _ => Self::Other,
        }
    }
}

/// HTTP status families (`statusClass`: 100..600 only, tunnels have none).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StatusFamily {
    Informational,
    Success,
    Redirect,
    ClientError,
    ServerError,
}

impl StatusFamily {
    /// Classify an HTTP status code into its 1xx-5xx family.
    #[must_use]
    pub fn from_status(status: Option<u16>) -> Option<Self> {
        match status? {
            100..=199 => Some(Self::Informational),
            200..=299 => Some(Self::Success),
            300..=399 => Some(Self::Redirect),
            400..=499 => Some(Self::ClientError),
            500..=599 => Some(Self::ServerError),
            _ => None,
        }
    }

    /// Leading digit (`1`..=`5`) of this status family.
    #[must_use]
    pub fn digit(self) -> u8 {
        match self {
            Self::Informational => 1,
            Self::Success => 2,
            Self::Redirect => 3,
            Self::ClientError => 4,
            Self::ServerError => 5,
        }
    }
}

/// SSE status dot tones (`timing.css:11-16`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SseDotTone {
    /// `--q-get` with a 1.6s pulse (opacity 1->0, scale 1->2.43).
    Live,
    /// Hollow 1.5px `--muted` ring.
    Pending,
    Done,
    Warn,
    Bad,
}

/// Semantic tone for inline notification banners.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BannerTone {
    Info,
    Warn,
    Error,
}

/// Breakpoint interception stage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BreakpointStage {
    Request,
    Response,
    Event,
}

/// Capture note highlight colors (`validate_annotation`: blue/green/amber/red/purple).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RowHighlight {
    Blue,
    Green,
    Amber,
    Red,
    Purple,
}

impl RowHighlight {
    /// Parse a lowercase highlight color name, returning `None` if unknown.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "blue" => Some(Self::Blue),
            "green" => Some(Self::Green),
            "amber" => Some(Self::Amber),
            "red" => Some(Self::Red),
            "purple" => Some(Self::Purple),
            _ => None,
        }
    }
}

impl FromStr for RowHighlight {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value).ok_or_else(|| format!("unknown row highlight: {value}"))
    }
}

/// Which platform's accent colors the chrome; always shown with an icon and a label too.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Platform {
    #[default]
    Neutral,
    Apple,
    Android,
}

impl Platform {
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Neutral => "",
            Self::Apple => "iOS",
            Self::Android => "Android",
        }
    }
}

/// Accent colors for one platform in one theme mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlatformAccent {
    pub accent: Color,
    /// Quiet fill behind accent icons and selected chips.
    pub soft: Color,
    /// Text and icons drawn on [`Self::accent`].
    pub on_accent: Color,
}

// ---------------------------------------------------------------------------
// Typography
// ---------------------------------------------------------------------------

/// Typography constants matching Electron CSS sizes and font families.
pub mod typography {
    /// `-apple-system,BlinkMacSystemFont,...` maps to GPUI's system UI font.
    pub const UI_FONT_FAMILY: &str = ".SystemUIFont";
    /// `ui-monospace,SFMono-Regular,Menlo,monospace` in preference order. The first installed
    /// family wins (see [`super::resolve_mono_font`]); Menlo always exists on macOS.
    pub const MONO_FONT_CANDIDATES: &[&str] = &["SF Mono", "SFMono-Regular", "Menlo"];
    pub const MONO_FONT_FALLBACK: &str = "Menlo";

    pub const BASE: f32 = 12.0;
    pub const H1: f32 = 19.0;
    pub const H2: f32 = 14.0;
    /// h3: 11px uppercase, 0.06em tracking, `--muted`, margin 20/10.
    pub const H3: f32 = 11.0;
    pub const WINDOW_HEADER_TITLE: f32 = 14.0;
    /// Column headings 11px/400 (§M.11 supersedes DESIGN.md's 10px).
    pub const COLUMN_HEADING: f32 = 11.0;
    pub const CELL_PATH: f32 = 12.0;
    pub const CELL_HOST: f32 = 11.0;
    pub const CELL_METHOD: f32 = 10.0;
    pub const CELL_TIME: f32 = 10.0;
    pub const TOOLBAR_LABEL: f32 = 11.5;
    pub const STATUS_ADDRESS: f32 = 11.0;
    pub const BADGE: f32 = 11.0;
    pub const CONFIRM_TITLE: f32 = 13.0;
    pub const PALETTE_INPUT: f32 = 13.0;
    pub const ONBOARDING_H2: f32 = 17.0;
    pub const INSPECTOR_TAB: f32 = 11.0;
    pub const INSPECTOR_PILL: f32 = 10.0;
    pub const CONTEXT_MENU: f32 = 11.0;
    pub const FOOTER_CHIP: f32 = 10.0;
    pub const BANNER: f32 = 11.0;
    pub const ABOUT_TITLE: f32 = 20.0;
    pub const CODE: f32 = 12.0;
    pub const CODE_LINE_HEIGHT: f32 = 20.0;
    pub const PAGE_TITLE: f32 = 21.0;
    pub const PAGE_SUBTITLE: f32 = 13.0;
    pub const CARD_TITLE: f32 = 15.0;
    pub const GROUP_TITLE: f32 = 12.5;
    pub const BODY: f32 = 13.0;
    pub const LABEL: f32 = 12.0;
    pub const CAPTION: f32 = 11.5;
    pub const STAT: f32 = 26.0;
    pub const RAIL_GROUP: f32 = 11.0;
}

/// Page layout for the device sections: one rhythm for headers, cards and gaps.
pub mod layout {
    pub const PAGE_PAD_X: f32 = 32.0;
    pub const PAGE_PAD_TOP: f32 = 28.0;
    pub const PAGE_PAD_BOTTOM: f32 = 36.0;
    pub const PAGE_GAP: f32 = 20.0;
    pub const PAGE_MAX_WIDTH: f32 = 1680.0;
    pub const CARD_PAD: f32 = 20.0;
    pub const CARD_MIN_WIDTH: f32 = 340.0;
    pub const STAT_MIN_WIDTH: f32 = 160.0;
    pub const CONTROL_HEIGHT: f32 = 32.0;
    pub const CHIP_HEIGHT: f32 = 26.0;
    pub const ICON_CHIP: f32 = 34.0;
    pub const TABLE_ROW_HEIGHT: f32 = 34.0;
    pub const TABLE_HEAD_HEIGHT: f32 = 30.0;
    pub const FOCUS_RING: f32 = 2.0;
    /// Side padding of a control-height button, picker or status pill.
    pub const CONTROL_PAD_X: f32 = super::space::XL;
    /// Side padding of a chip or segment.
    pub const CHIP_PAD_X: f32 = super::space::LG;
    /// Icon size inside a control-height button.
    pub const ICON: f32 = 16.0;
    /// Icon size inside a chip, segment or list row.
    pub const ICON_SM: f32 = 14.0;
    /// Narrowest a text field gets before it wraps under its neighbour.
    pub const FIELD_MIN_WIDTH: f32 = 220.0;
    /// Width of the label column in key and value rows.
    pub const DETAIL_KEY_WIDTH: f32 = 120.0;
}

// ---------------------------------------------------------------------------
// Layout metrics
// ---------------------------------------------------------------------------

/// Layout dimensions and responsive breakpoints in CSS pixels.
pub mod metrics {
    /// Toolbar height `calc(52px/--ui-zoom)` (§M.3): fixed on screen (`zoom::fixed_px`), like
    /// window headers and the traffic-light inset, because macOS draws the traffic lights.
    pub const TOOLBAR_HEIGHT: f32 = 52.0;
    pub const WINDOW_HEADER_HEIGHT: f32 = 46.0;
    pub const PANE_TITLE_HEIGHT: f32 = 38.0;
    pub const FOOTER_HEIGHT: f32 = 26.0;
    pub const COLUMN_HEADING_HEIGHT: f32 = 26.0;
    /// Traffic row: td padding 3px + 12px text, about 26px.
    pub const ROW_HEIGHT: f32 = 26.0;
    pub const RULE_ROW_HEIGHT: f32 = 26.0;
    pub const PAUSED_ROW_HEIGHT: f32 = 34.0;
    pub const NAV_ROW_MIN_HEIGHT: f32 = 28.0;
    pub const DOMAIN_ROW_MIN_HEIGHT: f32 = 28.0;
    /// `domain-tree.css:6` node rows.
    pub const DOMAIN_NODE_MIN_HEIGHT: f32 = 24.0;
    pub const PALETTE_INPUT_HEIGHT: f32 = 42.0;
    pub const PALETTE_ITEM_HEIGHT: f32 = 30.0;
    pub const TOOL_BUTTON_HEIGHT: f32 = 28.0;
    pub const TOOL_BUTTON_MIN_WIDTH: f32 = 30.0;
    pub const CAPTURE_BUTTON_SIZE: f32 = 36.0;
    pub const STATUS_CAPSULE_HEIGHT: f32 = 34.0;
    pub const STATUS_CAPSULE_MAX_WIDTH: f32 = 720.0;
    pub const STATUS_DOT: f32 = 9.0;
    pub const FILTER_CONTROL_HEIGHT: f32 = 32.0;
    pub const ICON_BUTTON: f32 = 27.0;
    pub const ICON: f32 = 16.0;
    pub const CAPTURE_ICON: f32 = 17.0;
    pub const QUICK_FILTER_SCROLL_WIDTH: f32 = 20.0;
    pub const SAVED_FILTER_MAX_WIDTH: f32 = 140.0;
    pub const FILTER_END_MIN_WIDTH: f32 = 100.0;
    pub const FILTER_END_MAX_WIDTH: f32 = 180.0;

    /// macOS hidden-inset traffic light position for the main window (§M.6).
    pub const TRAFFIC_LIGHT_MAIN: (f32, f32) = (16.0, 20.0);
    /// Aux windows, About and the detached inspector.
    pub const TRAFFIC_LIGHT_AUX: (f32, f32) = (16.0, 16.0);
    /// Toolbar / window-header left padding clearing the traffic lights (`calc(84px/--ui-zoom)`).
    pub const TITLEBAR_INSET_LEFT: f32 = 84.0;
    pub const TITLEBAR_INSET_LEFT_FULLSCREEN: f32 = 16.0;

    // Sidebar (§2.3; §M.2: use 180-420 for both drag and keyboard)
    pub const SIDEBAR_WIDTH_DEFAULT: f32 = 216.0;
    pub const SIDEBAR_WIDTH_MIN: f32 = 180.0;
    pub const SIDEBAR_WIDTH_MAX: f32 = 420.0;
    pub const SIDEBAR_RAIL_WIDTH: f32 = 48.0;
    pub const SIDEBAR_HOVER_WIDTH: f32 = 216.0;
    pub const SIDEBAR_SPLITTER: f32 = 5.0;
    /// Device-first shell: the section rail left of the sidebar.
    pub const SECTION_RAIL_WIDTH: f32 = 46.0;
    /// Square hit area of one rail button.
    pub const RAIL_BUTTON: f32 = 34.0;
    pub const SPLITTER_KEY_STEP: f32 = 10.0;

    // Inspector
    pub const INSPECTOR_WIDTH_DEFAULT: f32 = 440.0;
    pub const INSPECTOR_WIDTH_MIN: f32 = 320.0;
    /// Max width is `window_width - 400`.
    pub const INSPECTOR_WIDTH_WINDOW_RESERVE: f32 = 400.0;
    /// Dragging the right inspector narrower than this hides it (stored width kept).
    pub const INSPECTOR_WIDTH_HIDE_BELOW: f32 = 160.0;
    pub const INSPECTOR_HEIGHT_DEFAULT: f32 = 320.0;
    pub const INSPECTOR_HEIGHT_MIN: f32 = 180.0;
    /// Max height is `window_height - 220`.
    pub const INSPECTOR_HEIGHT_WINDOW_RESERVE: f32 = 220.0;
    pub const INSPECTOR_HEIGHT_HIDE_BELOW: f32 = 90.0;
    pub const INSPECTOR_BELOW_SPLITTER: f32 = 4.0;
    pub const TRAFFIC_MIN_HEIGHT: f32 = 80.0;
    /// `(max-width:860px)` forces the inspector below and disables "Right".
    pub const FORCE_INSPECTOR_BELOW_MAX_WIDTH: f32 = 860.0;
    pub const SHORT_WINDOW_MAX_HEIGHT: f32 = 640.0;

    // Table
    pub const COLUMN_WIDTH_MIN: u32 = 48;
    pub const COLUMN_WIDTH_MAX: u32 = 900;
    pub const REQUEST_COLUMN_MIN: f32 = 320.0;
    pub const ACTIONS_COLUMN_WIDTH: f32 = 62.0;
    pub const COLUMN_RESIZER_WIDTH: f32 = 7.0;
    pub const COLUMN_RESIZE_KEY_STEP: u32 = 10;
    pub const ROW_OVERSCAN: usize = 20;
    pub const COLUMN_MENU_WIDTH: f32 = 255.0;
    pub const CONTEXT_MENU_WIDTH: f32 = 255.0;
    pub const CONTEXT_MENU_VIEWPORT_MARGIN: f32 = 8.0;

    // Toolbar responsive breakpoints (window width, inclusive)
    pub const HIDE_PROXY_ADDRESS_AT: f32 = 1180.0;
    pub const HIDE_BRAND_AT: f32 = 980.0;
    pub const COMPACT_TOOLBAR_AT: f32 = 860.0;
    pub const HIDE_TOUR_THEME_AT: f32 = 760.0;
    pub const HIDE_FIRST_CAPSULE_AT: f32 = 680.0;
    pub const SETTINGS_NAV_HORIZONTAL_AT: f32 = 620.0;

    // Overlays
    pub const PALETTE_WIDTH: f32 = 560.0;
    pub const PALETTE_TOP_VH: f32 = 0.14;
    pub const SHORTCUT_SHEET_WIDTH: f32 = 720.0;
    pub const SHORTCUT_SHEET_TOP_VH: f32 = 0.10;
    pub const SHORTCUT_SHEET_HEADER: f32 = 44.0;
    pub const ONBOARDING_WIDTH: f32 = 640.0;
    pub const ONBOARDING_STAGE_HEIGHT: f32 = 200.0;
    pub const WALKTHROUGH_TIP_WIDTH: f32 = 312.0;
    pub const CONFIRM_WIDTH: f32 = 400.0;
    pub const APPROVAL_WIDTH: f32 = 520.0;
    pub const LAN_PROMPT_WIDTH: f32 = 440.0;
    pub const TOAST_MAX_WIDTH: f32 = 340.0;
    pub const TOAST_INSET: f32 = 16.0;
    pub const OVERLAY_VIEWPORT_GUTTER: f32 = 40.0;
    /// `lab.css:171`: the Tools sidebar is 196px (160px at <=760px) so tool names stay on one line.
    pub const TOOLS_NAV_WIDTH: f32 = 196.0;
    pub const TOOLS_NAV_WIDTH_COMPACT: f32 = 160.0;
    pub const SETTINGS_NAV_WIDTH: f32 = 150.0;
    pub const PAUSED_LIST_WIDTH: f32 = 300.0;
    pub const CODE_VIEW_MAX_HEIGHT: f32 = 560.0;
    pub const BANNER_PADDING: (f32, f32) = (6.0, 15.0);
}

/// Border radii (§2.2 "Radii").
pub mod radii {
    pub const BUTTON: f32 = 7.0;
    /// Buttons, inputs, tools and rail items in the device sections.
    pub const CONTROL: f32 = 7.0;
    pub const CHIP: f32 = 6.0;
    pub const INPUT: f32 = 5.0;
    pub const HEADER_SEARCH: f32 = 7.0;
    pub const FILTER_CONDITION: f32 = 7.0;
    pub const PILL: f32 = 999.0;
    pub const DIALOG: f32 = 12.0;
    pub const TOAST: f32 = 9.0;
    pub const CONTEXT_MENU: f32 = 7.0;
    pub const POPUP_MENU: f32 = 8.0;
    pub const SELECTED_ROW: f32 = 7.0;
    pub const COLUMN_MENU_ITEM: f32 = 5.0;
    pub const BADGE: f32 = 4.0;
    pub const CARD: f32 = 10.0;
    pub const CALLOUT: f32 = 8.0;
    pub const DOMAIN_NODE: f32 = 6.0;
    pub const SPOTLIGHT: f32 = 8.0;
    pub const ABOUT_LOGO: f32 = 20.0;
    pub const ABOUT_LINKS: f32 = 10.0;
    pub const FOOTER_CHIP: f32 = 5.0;
}

/// Animation durations in milliseconds; all are skipped under reduced motion.
pub mod motion {
    pub const DIALOG_IN_MS: u64 = 200;
    pub const TOAST_IN_MS: u64 = 220;
    pub const ROW_FLASH_MS: u64 = 500;
    pub const THEME_SWITCH_MS: u64 = 320;
    pub const INSPECTOR_POSITION_MS: u64 = 260;
    pub const DETAILS_MS: u64 = 220;
    pub const SIDEBAR_MS: u64 = 200;
    pub const SIDEBAR_FADE_MS: u64 = 220;
    pub const SSE_PULSE_MS: u64 = 1600;
    pub const ANIMATED_HEIGHT_MS: u64 = 200;
    pub const TOAST_LIFETIME_MS: u64 = 5000;
    pub const SEARCH_DEBOUNCE_MS: u64 = 250;
    /// Delay after starting a user-initiated search before showing a quiet searching indicator.
    pub const SEARCH_INDICATOR_DELAY_MS: u64 = 250;
    /// Hover / press feedback on small controls.
    pub const FAST_MS: u64 = 120;
    /// Popovers, menus and dropdowns appearing.
    pub const MENU_IN_MS: u64 = 160;
    /// Panel content swaps (tab changes, inspector record changes).
    pub const CONTENT_SWAP_MS: u64 = 180;
    /// Entrance slide distance for menus/popovers (px).
    pub const MENU_SLIDE_PX: f32 = 4.0;
    /// Entrance slide distance for dialogs/toasts (px).
    pub const DIALOG_SLIDE_PX: f32 = 8.0;
    /// Per-item delay for staggered list entrances (capped at [`STAGGER_MAX_ITEMS`] items).
    pub const STAGGER_MS: u64 = 28;
    /// Items beyond this index enter together with the last staggered one.
    pub const STAGGER_MAX_ITEMS: usize = 8;
    /// Exit (fade-out) duration; shorter than the matching entrance so closing feels snappy.
    pub const EXIT_MS: u64 = 120;
}

/// Shared opacity steps so disabled / skeleton / hover states look the same everywhere.
pub mod alpha {
    /// Disabled controls (text + icon).
    pub const DISABLED: f32 = 0.45;
    /// Skeleton placeholder base fill (multiplied into the muted color).
    pub const SKELETON: f32 = 0.14;
    /// Skeleton shimmer peak.
    pub const SKELETON_PEAK: f32 = 0.26;
}

/// 4px-based spacing scale. Use these for padding, gaps and margins instead of ad-hoc literals.
/// Odd values (3, 5, 7, 9, 11, 13) should snap to the nearest step unless they are optical
/// corrections tied to a fixed control height.
pub mod space {
    /// Hairline gap between tightly coupled glyphs (icon + count).
    pub const XXS: f32 = 2.0;
    /// Inside chips/badges, icon-to-label in dense rows.
    pub const XS: f32 = 4.0;
    /// Gap between related controls in a toolbar or row.
    pub const SM: f32 = 6.0;
    /// Default gap between controls; small container padding.
    pub const MD: f32 = 8.0;
    /// Horizontal padding of rows, inputs and list items.
    pub const LG: f32 = 12.0;
    /// Card / panel / pane padding.
    pub const XL: f32 = 16.0;
    /// Section separation inside windows and dialogs.
    pub const XXL: f32 = 20.0;
    /// Dialog / sheet outer padding, empty-state padding.
    pub const XXXL: f32 = 24.0;
}

// ---------------------------------------------------------------------------
// Window specifications (`electron/main.mjs`)
// ---------------------------------------------------------------------------

/// Every top-level window Streamglass opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum WindowKind {
    Main,
    DetachedInspector,
    Breakpoints,
    Scripts,
    Paused,
    Settings,
    ConnectDevice,
    Tools,
    About,
}

/// Size, minimum size and chrome of a window kind.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WindowSpec {
    pub width: f32,
    pub height: f32,
    pub min_size: Option<(f32, f32)>,
    pub traffic_light: (f32, f32),
    pub resizable: bool,
    pub minimizable: bool,
    pub title: &'static str,
}

impl WindowKind {
    /// Return the default dimensions, chrome, and title for this window kind.
    #[must_use]
    pub fn spec(self) -> WindowSpec {
        let aux = |width, height, title| WindowSpec {
            width,
            height,
            min_size: None,
            traffic_light: metrics::TRAFFIC_LIGHT_AUX,
            resizable: true,
            minimizable: true,
            title,
        };
        match self {
            Self::Main => WindowSpec {
                width: 1480.0,
                height: 940.0,
                min_size: Some((900.0, 600.0)),
                traffic_light: metrics::TRAFFIC_LIGHT_MAIN,
                resizable: true,
                minimizable: true,
                title: "Streamglass",
            },
            Self::DetachedInspector => WindowSpec {
                min_size: Some((600.0, 400.0)),
                ..aux(1100.0, 940.0, "Inspector")
            },
            Self::Breakpoints => WindowSpec {
                min_size: Some((600.0, 400.0)),
                ..aux(1040.0, 760.0, "Breakpoint rules")
            },
            Self::Scripts => WindowSpec {
                min_size: Some((600.0, 400.0)),
                ..aux(1040.0, 820.0, "JavaScript rules")
            },
            Self::Paused => WindowSpec {
                min_size: Some((600.0, 400.0)),
                ..aux(1400.0, 900.0, "Breakpoints")
            },
            Self::Settings => aux(860.0, 700.0, "Settings"),
            Self::ConnectDevice => aux(860.0, 760.0, "Connect a device"),
            Self::Tools => aux(1100.0, 850.0, "Tools"),
            Self::About => WindowSpec {
                resizable: false,
                minimizable: false,
                ..aux(380.0, 560.0, "About Streamglass")
            },
        }
    }
}

/// Electron caps the app at 8 BrowserWindows (`main.mjs`).
pub const MAX_OPEN_WINDOWS: usize = 8;

// ---------------------------------------------------------------------------
// GPUI theme sync
// ---------------------------------------------------------------------------

/// Global holding the active Streamglass palette so every window/view reads identical tokens.
#[derive(Debug, Clone, Copy)]
pub struct ActiveStreamglassTheme {
    pub mode: ThemeMode,
    pub palette: StreamglassPalette,
    pub mono_font: &'static str,
}

impl Global for ActiveStreamglassTheme {}

impl ActiveStreamglassTheme {
    /// The active palette, falling back to dark before [`apply_streamglass_theme`] ran.
    #[must_use]
    pub fn palette(cx: &App) -> StreamglassPalette {
        cx.try_global::<Self>()
            .map(|t| t.palette)
            .unwrap_or_else(StreamglassPalette::dark)
    }

    /// Return the active theme mode, defaulting to dark.
    #[must_use]
    pub fn mode(cx: &App) -> ThemeMode {
        cx.try_global::<Self>().map(|t| t.mode).unwrap_or_default()
    }
}

/// Pick the first installed monospace family from [`typography::MONO_FONT_CANDIDATES`].
#[must_use]
pub fn resolve_mono_font(installed: &[String]) -> &'static str {
    typography::MONO_FONT_CANDIDATES
        .iter()
        .copied()
        .find(|candidate| installed.iter().any(|name| name == candidate))
        .unwrap_or(typography::MONO_FONT_FALLBACK)
}

/// Switch gpui-component's [`Theme`] to `mode` and overwrite its colors, fonts and radii with
/// the Streamglass tokens. Call after `gpui_kit::init(cx)`; every open window is refreshed.
pub fn apply_streamglass_theme(mode: ThemeMode, window: Option<&mut Window>, cx: &mut App) {
    let palette = StreamglassPalette::for_mode(mode);
    let mono_font = resolve_mono_font(&cx.text_system().all_font_names());
    // `change` loads the registered base theme for the mode; colors are edited in a second
    // `update` as `Theme::update` documents.
    Theme::change(mode.to_component(), window, cx);
    Theme::update(cx, |theme| {
        sync_component_theme(theme, &palette, mono_font);
    });
    cx.set_global(ActiveStreamglassTheme {
        mode,
        palette,
        mono_font,
    });
}

fn hsla(color: Color) -> Hsla {
    color.to_hsla()
}

/// Build the code-editor syntax theme matching Electron's Monaco scheme (`monaco-setup.ts`).
#[must_use]
pub fn streamglass_highlight_theme(mode: ThemeMode, p: &StreamglassPalette) -> Arc<HighlightTheme> {
    let dark = mode.is_dark();
    let syntax = if dark {
        json!({
            "property": { "color": "#9cdcfe" },
            "string": { "color": "#ce9178" },
            "string.escape": { "color": "#d7ba7d" },
            "string.regex": { "color": "#d16969" },
            "number": { "color": "#b5cea8" },
            "boolean": { "color": "#569cd6" },
            "constant": { "color": "#569cd6" },
            "keyword": { "color": "#569cd6" },
            "punctuation": { "color": "#b8bbc3" },
            "punctuation.bracket": { "color": "#b8bbc3" },
            "punctuation.delimiter": { "color": "#b8bbc3" },
            "comment": { "color": "#6a9955" },
            "comment.doc": { "color": "#6a9955" },
            "function": { "color": "#dcdcaa" },
            "type": { "color": "#4ec9b0" },
            "constructor": { "color": "#4ec9b0" },
            "variable": { "color": "#9cdcfe" },
            "variable.special": { "color": "#569cd6" },
            "operator": { "color": "#d4d4d4" },
            "tag": { "color": "#569cd6" },
            "attribute": { "color": "#9cdcfe" }
        })
    } else {
        json!({
            "property": { "color": "#0451a5" },
            "string": { "color": "#a31515" },
            "string.escape": { "color": "#ee0000" },
            "string.regex": { "color": "#811f3f" },
            "number": { "color": "#098658" },
            "boolean": { "color": "#0000ff" },
            "constant": { "color": "#0000ff" },
            "keyword": { "color": "#0000ff" },
            "punctuation": { "color": "#555555" },
            "punctuation.bracket": { "color": "#555555" },
            "punctuation.delimiter": { "color": "#555555" },
            "comment": { "color": "#008000" },
            "comment.doc": { "color": "#008000" },
            "function": { "color": "#795e26" },
            "type": { "color": "#267f99" },
            "constructor": { "color": "#267f99" },
            "variable": { "color": "#001080" },
            "variable.special": { "color": "#0000ff" },
            "operator": { "color": "#000000" },
            "tag": { "color": "#800000" },
            "attribute": { "color": "#ff0000" }
        })
    };
    let spec = json!({
        "name": if dark { "streamglass-dark" } else { "streamglass-light" },
        "appearance": mode.as_str(),
        "style": {
            "editor.background": p.input.to_hex_string(),
            "editor.foreground": p.text.to_hex_string(),
            "editor.gutter.background": p.input.to_hex_string(),
            "editor.active_line.background": "#00000000",
            "editor.line_number": p.muted.to_hex_string(),
            "editor.active_line_number": p.text.to_hex_string(),
            "syntax": syntax
        }
    });
    match serde_json::from_value::<HighlightTheme>(spec) {
        Ok(theme) => Arc::new(theme),
        Err(_) => {
            if dark {
                HighlightTheme::default_dark()
            } else {
                HighlightTheme::default_light()
            }
        }
    }
}

/// Map Streamglass tokens onto gpui-component's semantic theme fields.
pub fn sync_component_theme(theme: &mut Theme, p: &StreamglassPalette, mono_font: &'static str) {
    theme.font_family = typography::UI_FONT_FAMILY.into();
    // `gpui-component` uses `theme.font_size` as `1rem`; `14.5px` gives Medium controls ~29px
    // height while Streamglass window roots set explicit `typography::BASE` (`12px`) body text.
    theme.font_size = px(14.5);
    theme.mono_font_family = mono_font.into();
    theme.mono_font_size = px(typography::CODE);
    theme.radius = px(radii::BUTTON);
    theme.radius_lg = px(radii::DIALOG);
    theme.shadow = true;
    theme.highlight_theme = streamglass_highlight_theme(
        if theme.is_dark() {
            ThemeMode::Dark
        } else {
            ThemeMode::Light
        },
        p,
    );

    let c = &mut theme.colors;
    c.background = hsla(p.bg);
    c.foreground = hsla(p.text);
    c.border = hsla(p.line);
    c.input = hsla(p.line_strong);
    c.ring = hsla(p.accent);
    c.caret = hsla(p.accent);
    c.selection = hsla(p.selection);
    c.overlay = hsla(p.dialog_backdrop);
    c.window_border = hsla(p.line);

    c.accent = hsla(p.hover);
    c.accent_foreground = hsla(p.text);
    c.muted = hsla(p.raised);
    c.muted_foreground = hsla(p.muted);
    c.popover = hsla(p.panel);
    c.popover_foreground = hsla(p.text);

    c.primary = hsla(p.accent);
    c.primary_hover = hsla(p.primary_hover());
    c.primary_active = hsla(p.primary_hover());
    c.primary_foreground = hsla(p.q_on_accent);
    c.secondary = hsla(p.raised);
    c.secondary_hover = hsla(p.hover);
    c.secondary_active = hsla(p.hover);
    c.secondary_foreground = hsla(p.text);
    c.button_primary = hsla(p.accent);
    c.button_primary_hover = hsla(p.primary_hover());
    c.button_primary_active = hsla(p.primary_hover());
    c.button_primary_foreground = hsla(p.q_on_accent);

    c.danger = hsla(p.danger);
    c.danger_hover = hsla(p.danger.mix(p.text, 85.0));
    c.danger_active = hsla(p.danger.mix(p.text, 85.0));
    c.danger_foreground = hsla(p.q_on_accent);
    c.warning = hsla(p.q_warn);
    c.warning_hover = hsla(p.q_warn.mix(p.text, 85.0));
    c.warning_active = hsla(p.q_warn.mix(p.text, 85.0));
    c.warning_foreground = hsla(p.q_on_accent);
    c.success = hsla(p.q_ok);
    c.success_hover = hsla(p.q_ok.mix(p.text, 85.0));
    c.success_active = hsla(p.q_ok.mix(p.text, 85.0));
    c.success_foreground = hsla(p.q_on_accent);
    c.info = hsla(p.accent);
    c.info_hover = hsla(p.primary_hover());
    c.info_active = hsla(p.primary_hover());
    c.info_foreground = hsla(p.q_on_accent);
    c.link = hsla(p.accent);
    c.link_hover = hsla(p.primary_hover());
    c.link_active = hsla(p.primary_hover());

    c.sidebar = hsla(p.sidebar);
    c.sidebar_foreground = hsla(p.text);
    c.sidebar_border = hsla(p.line);
    c.sidebar_accent = hsla(p.selection);
    c.sidebar_accent_foreground = hsla(p.selection_text);
    c.sidebar_primary = hsla(p.accent);
    c.sidebar_primary_foreground = hsla(p.q_on_accent);

    c.list = hsla(p.bg);
    c.list_even = hsla(p.row_b);
    c.list_hover = hsla(p.row_hover);
    c.list_active = hsla(p.selection);
    c.list_active_border = hsla(p.selection_border);
    c.list_head = hsla(p.panel);
    c.list_highlight_foreground = hsla(p.accent);

    c.table = hsla(p.row_a);
    c.table_even = hsla(p.row_b);
    c.table_hover = hsla(p.row_hover);
    c.table_active = hsla(p.traffic_selection);
    c.table_active_border = hsla(p.accent);
    c.table_head = hsla(p.panel);
    c.table_head_foreground = hsla(p.text_secondary);
    c.table_row_border = hsla(Color::TRANSPARENT);

    c.tab_bar = hsla(p.panel);
    c.tab = hsla(Color::TRANSPARENT);
    c.tab_active = hsla(Color::TRANSPARENT);
    c.tab_foreground = hsla(p.text_secondary);
    c.tab_active_foreground = hsla(p.text);

    c.title_bar = hsla(p.panel);
    c.title_bar_border = hsla(p.line);
    c.status_bar = hsla(p.panel);
    c.status_bar_border = hsla(p.line);

    c.scrollbar = hsla(Color::TRANSPARENT);
    c.scrollbar_thumb = hsla(p.scrollbar_thumb(0));
    c.scrollbar_thumb_hover = hsla(p.scrollbar_thumb(1));
    c.drag_border = hsla(p.accent);
    c.drop_target = hsla(p.drop_target_fill());
    c.switch = hsla(p.line_strong);
    c.progress_bar = hsla(p.accent);
    c.slider_bar = hsla(p.accent);
    c.slider_thumb = hsla(p.q_on_accent);
    c.skeleton = hsla(p.raised);
}

/// Convenience: pixels from a token value.
#[must_use]
pub fn tok(value: f32) -> Pixels {
    px(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dark_is_default_and_parse_is_lenient() {
        assert_eq!(ThemeMode::default(), ThemeMode::Dark);
        assert_eq!(ThemeMode::parse("light"), ThemeMode::Light);
        assert_eq!(ThemeMode::parse(""), ThemeMode::Dark);
        assert_eq!(ThemeMode::parse("solarized"), ThemeMode::Dark);
        assert_eq!("light".parse::<ThemeMode>(), Ok(ThemeMode::Light));
        assert!("solarized".parse::<ThemeMode>().is_err());
        assert_eq!(ThemeMode::Dark.toggled(), ThemeMode::Light);
        assert_eq!(ThemeMode::Dark.toggle_label(), "Light");
    }

    #[test]
    fn muted_text_meets_wcag_aa_on_every_surface_in_both_modes() {
        for p in [StreamglassPalette::dark(), StreamglassPalette::light()] {
            for surface in [
                p.bg,
                p.panel,
                p.sidebar,
                p.raised,
                p.hover,
                p.traffic_selection_inactive,
            ] {
                let ratio = p.muted.contrast_ratio(surface);
                assert!(ratio >= 4.5, "{:?} muted on {surface:?}: {ratio}", p.mode);
            }
            assert_ne!(p.traffic_selection_inactive, p.traffic_selection);
            assert_ne!(p.traffic_selection_inactive, p.row_a);
            assert_ne!(p.traffic_selection_inactive, p.row_b);
            assert_ne!(p.traffic_selection_inactive, p.row_hover);
        }
        assert!((Color::BLACK.contrast_ratio(Color::WHITE) - 21.0).abs() < 0.01);
    }

    #[test]
    fn text_and_accents_meet_wcag_aa_in_both_modes() {
        for p in [StreamglassPalette::dark(), StreamglassPalette::light()] {
            for surface in [p.bg, p.panel] {
                for (name, fg) in [
                    ("text", p.text),
                    ("secondary", p.text_secondary),
                    ("ok", p.q_ok),
                    ("warn", p.q_warn),
                    ("danger", p.danger),
                ] {
                    let ratio = fg.contrast_ratio(surface);
                    assert!(ratio >= 4.5, "{:?} {name} on {surface:?}: {ratio}", p.mode);
                }
                for platform in [Platform::Neutral, Platform::Apple, Platform::Android] {
                    let a = p.platform(platform);
                    assert!(
                        a.accent.contrast_ratio(surface) >= 4.5,
                        "{:?} {platform:?}",
                        p.mode
                    );
                    assert!(
                        a.on_accent.contrast_ratio(a.accent) >= 4.5,
                        "{:?} {platform:?}",
                        p.mode
                    );
                }
            }
            assert!(
                p.q_on_accent.contrast_ratio(p.accent) >= 4.5,
                "{:?}",
                p.mode
            );
            assert_ne!(
                p.platform(Platform::Apple).accent,
                p.platform(Platform::Android).accent
            );
        }
        assert_eq!(Platform::Apple.label(), "iOS");
        assert_eq!(Platform::Android.label(), "Android");
    }

    #[test]
    fn final_dark_tokens_match_css() {
        let p = StreamglassPalette::dark();
        assert_eq!(p.bg.to_hex_string(), "#0f1012");
        assert_eq!(p.sidebar, p.panel);
        assert_eq!(p.raised.to_hex_string(), "#1b1c20");
        assert_eq!(p.line.to_hex_string(), "#25272c");
        assert_eq!(p.text.to_hex_string(), "#e4e5e8");
        assert_eq!(p.muted.to_hex_string(), "#8b9099");
        assert_eq!(p.accent.to_hex_string(), "#6f9bff");
        // active-states.css overrides style.css (#1b2133).
        assert_eq!(p.selection.to_hex_string(), "#2b3765");
        // §M.10: traffic rows use a distinct token.
        assert_eq!(p.traffic_selection.to_hex_string(), "#2c3c72");
        assert_ne!(p.selection, p.traffic_selection);
        assert_eq!(p.window_background.to_hex_string(), "#17191e");
        assert_eq!(p.highlight.blue.to_hex_string(), "#337ac022");
    }

    #[test]
    fn final_light_tokens_match_css() {
        let p = StreamglassPalette::light();
        assert_eq!(p.bg.to_hex_string(), "#f6f6f4");
        assert_eq!(p.panel.to_hex_string(), "#ffffff");
        assert_eq!(p.selection.to_hex_string(), "#d5ddfa");
        assert_eq!(p.traffic_selection.to_hex_string(), "#d0dafa");
        assert_eq!(p.q_on_accent, Color::WHITE);
        assert_eq!(p.stage.request.to_hex_string(), "#1f63c6");
        // Borders keep the dark stage colors in both themes.
        assert_eq!(p.stage_border_base, StreamglassPalette::dark().stage);
        assert_eq!(p.assertion_pass.to_hex_string(), "#246c40");
    }

    #[test]
    fn method_and_status_colors() {
        let p = StreamglassPalette::dark();
        assert_eq!(p.method_color("GET"), p.q_get);
        assert_eq!(p.method_color("post"), p.q_post);
        assert_eq!(p.method_color("PATCH"), p.q_put);
        assert_eq!(p.method_color("PUT"), p.q_put);
        assert_eq!(p.method_color("DELETE"), p.q_delete);
        for other in ["OPTIONS", "HEAD", "CONNECT", "TRACE"] {
            assert_eq!(p.method_color(other), p.muted, "{other}");
        }
        assert_eq!(p.status_color(Some(200)), p.text);
        assert_eq!(p.status_color(Some(302)), p.text);
        assert_eq!(p.status_color(Some(404)), p.q_warn);
        assert_eq!(p.status_color(Some(503)), p.danger);
        assert_eq!(p.status_color(None), p.text);
        assert_eq!(StatusFamily::from_status(Some(600)), None);
        assert_eq!(
            StatusFamily::from_status(Some(101)).map(StatusFamily::digit),
            Some(1)
        );
        assert_eq!(p.sse_dot_color(SseDotTone::Live), p.q_get);
    }

    #[test]
    fn color_parse_and_mix() {
        assert_eq!(Color::parse("#fff"), Some(Color::WHITE));
        assert_eq!("#fff".parse::<Color>(), Ok(Color::WHITE));
        assert_eq!(Color::parse("#0007"), Some(Color::hexa(0x00000077)));
        assert_eq!(Color::parse("#6b8bff"), Some(Color::hex(0x6b8bff)));
        assert_eq!(Color::parse("6b8bff"), None);
        assert!("6b8bff".parse::<Color>().is_err());
        assert_eq!(Color::parse("#zzzzzz"), None);
        let mixed = Color::WHITE.mix(Color::BLACK, 50.0);
        assert_eq!((mixed.r, mixed.a), (128, 255));
        // color-mix against transparent keeps hue and scales alpha.
        let tint = Color::hex(0x6b8bff).mix(Color::TRANSPARENT, 24.0);
        assert_eq!((tint.r, tint.g, tint.b, tint.a), (0x6b, 0x8b, 0xff, 61));
        let hsla = Color::hex(0xffffff).to_hsla();
        assert!((hsla.l - 1.0).abs() < 1e-4);
    }

    #[test]
    fn metrics_and_windows_match_spec() {
        assert_eq!(metrics::TOOLBAR_HEIGHT, 52.0);
        assert_eq!(metrics::TRAFFIC_LIGHT_MAIN, (16.0, 20.0));
        assert_eq!(metrics::SIDEBAR_WIDTH_DEFAULT, 216.0);
        assert_eq!(
            (metrics::SIDEBAR_WIDTH_MIN, metrics::SIDEBAR_WIDTH_MAX),
            (180.0, 420.0)
        );
        assert_eq!(metrics::INSPECTOR_WIDTH_DEFAULT, 440.0);
        assert_eq!(metrics::INSPECTOR_HEIGHT_DEFAULT, 320.0);
        assert_eq!(typography::COLUMN_HEADING, 11.0);
        let main = WindowKind::Main.spec();
        assert_eq!(
            (main.width, main.height, main.min_size),
            (1480.0, 940.0, Some((900.0, 600.0)))
        );
        assert_eq!(WindowKind::Settings.spec().height, 700.0);
        assert_eq!(WindowKind::ConnectDevice.spec().height, 760.0);
        assert_eq!(WindowKind::Tools.spec().width, 1100.0);
        let about = WindowKind::About.spec();
        assert!(!about.resizable && !about.minimizable);
        assert_eq!(about.traffic_light, (16.0, 16.0));
    }

    #[test]
    fn mono_font_resolution_prefers_sf_mono() {
        let installed = vec!["Menlo".to_string(), "SF Mono".to_string()];
        assert_eq!(resolve_mono_font(&installed), "SF Mono");
        assert_eq!(resolve_mono_font(&[]), "Menlo");
    }

    #[test]
    fn derived_mixes_use_spec_percentages() {
        let p = StreamglassPalette::dark();
        assert_eq!(p.banner_fill(BannerTone::Error), p.danger.mix(p.bg, 9.0));
        assert_eq!(p.stage_fill(BreakpointStage::Event).a, 31);
        assert_eq!(p.find_match(true).a, 0x66);
        assert_eq!(RowHighlight::parse("amber"), Some(RowHighlight::Amber));
        assert_eq!("amber".parse::<RowHighlight>(), Ok(RowHighlight::Amber));
        assert_eq!(RowHighlight::parse(""), None);
        assert!("".parse::<RowHighlight>().is_err());
    }

    #[test]
    fn highlight_themes_deserialize_with_electron_tokens() {
        use gpui_kit::component::input::HighlightStyleResolver as _;

        for (mode, expected_name, palette) in [
            (
                ThemeMode::Dark,
                "streamglass-dark",
                StreamglassPalette::dark(),
            ),
            (
                ThemeMode::Light,
                "streamglass-light",
                StreamglassPalette::light(),
            ),
        ] {
            let hl = streamglass_highlight_theme(mode, &palette);
            assert_eq!(hl.name, expected_name);
            assert!(hl.style.editor_background.is_some());
            assert!(hl.style.editor_active_line.is_some());
            for token in ["property", "string", "number", "boolean", "punctuation"] {
                assert!(
                    hl.style(token).and_then(|s| s.color).is_some(),
                    "missing syntax token {token} for {expected_name}"
                );
            }
        }
    }
}

#[cfg(test)]
mod token_tests {
    use super::{alpha, layout, radii, space};

    const SPACING: [f32; 8] = [
        space::XXS,
        space::XS,
        space::SM,
        space::MD,
        space::LG,
        space::XL,
        space::XXL,
        space::XXXL,
    ];

    #[test]
    fn spacing_steps_grow_strictly() {
        assert!(SPACING.windows(2).all(|pair| pair[0] < pair[1]));
    }

    #[test]
    fn spacing_steps_sit_on_the_two_pixel_grid() {
        assert!(SPACING.iter().all(|step| step % 2.0 == 0.0));
    }

    #[test]
    fn page_and_card_padding_come_from_the_scale() {
        for value in [
            layout::PAGE_PAD_X,
            layout::PAGE_PAD_TOP,
            layout::PAGE_PAD_BOTTOM,
            layout::PAGE_GAP,
            layout::CARD_PAD,
        ] {
            assert!(
                SPACING.contains(&value) || value % 4.0 == 0.0,
                "{value} is off the grid"
            );
        }
    }

    #[test]
    fn page_gap_matches_the_gap_inside_a_card() {
        assert_eq!(layout::PAGE_GAP, space::XXL);
        assert_eq!(layout::CARD_PAD, space::XXL);
    }

    #[test]
    fn controls_are_taller_than_chips_and_both_hold_their_icons() {
        assert!(layout::CONTROL_HEIGHT > layout::CHIP_HEIGHT);
        assert!(layout::ICON > layout::ICON_SM);
        assert!(layout::ICON < layout::CHIP_HEIGHT);
        assert!(layout::CONTROL_PAD_X > layout::CHIP_PAD_X);
    }

    #[test]
    fn corners_get_smaller_from_card_to_chip() {
        assert!(radii::CARD > radii::CONTROL);
        assert!(radii::CONTROL >= radii::CHIP);
    }

    #[test]
    fn cards_can_pair_up_in_the_smallest_supported_window() {
        let narrowest_page = 860.0 - 2.0 * layout::PAGE_PAD_X;
        assert!(layout::CARD_MIN_WIDTH <= narrowest_page);
    }

    #[test]
    fn disabled_controls_stay_readable() {
        assert!(alpha::DISABLED >= 0.4 && alpha::DISABLED < 1.0);
    }
}
