# Streamglass UI blueprint for the 1-to-1 GPUI migration

I changed nothing and ran no builds or tests. This blueprint is source-derived only: no running UI was observed.

**Path prefix:** `F` = `/Users/salomohutapea/tvlk/streamglass/frontend/src`. `E` = `/Users/salomohutapea/tvlk/streamglass/electron`. `D` = `/Users/salomohutapea/tvlk/streamglass/frontend/DESIGN.md`. Line numbers come from my reads. A bare start line means the symbol or rule starts there.

**Where the blueprint corrects what you asked for**
- The inspector has 5 tabs, not 9. Timing, Codecs, Images and Structured/Raw are sections inside tabs, not tabs (§3.B).
- DESIGN.md is stale on several points (§3.L).

## 1. Uncommitted and untracked frontend files vs HEAD (aa74145)

HEAD only changed `scripts/capture-showcase.mjs`. The working tree has 25 modified and 15 untracked files under `frontend/`.

**Settings and Connect-a-device are now separate windows**
- `F/main.tsx:10` now sends `editor=tools|settings|setup` to `App`, not `EditorWindow`.
- `F/App.tsx:48-53` adds `settingsMode`, `setupMode` and `auxMode`. The settings sections are `['proxy','tls','storage','agent','appearance']`.
- `AuxWindow` is at `F/App.tsx:83`. It replaces the dialog-based `dialog.modal-settings`.
- `F/style.css` replaces `dialog.modal-settings` with `.aux-window` and `.aux-settings` (lines 229-238, 258, 260).
- New `F/aux-window.css` adds `.aux-settings .modal-body>.form`.
- The main process opens Settings at 860×700 and Setup at 860×760 (`E/main.mjs:177,187`). It tells the main window about open utility windows via the `utility-window-state` menu action.

**Agent (MCP) moved from Tools to Settings**
- `LabPanel.tsx` drops the "AI agents" group and the `Bot` icon. The Tools groups are now Traffic, Daily work, Testing and Setup (`F/LabPanel.tsx:35-37`).
- `CommandPalette.tsx` removes `lab-mcp` and adds `agent-settings` ("Settings: Agent (MCP)").
- `McpSettings.tsx` adds **Rotate token**. "Approved redirects" becomes "Previous redirect approvals" and only shows when entries exist.
- The Onboarding note now says Settings → Agent (MCP).

**Connect Device rewritten**
- HEAD was an 86-line three-step wizard (`step===1/2/3`, platform cards, `aria-label="Connection steps"`).
- Now it is 178 lines, in tabs: This Mac, iOS, Android, with a Real device / Simulator-or-Emulator sub-tab.
- New untracked files:
  - Pages: `ThisMacPage.tsx`, `AutomatedPage.tsx`, `RealDevicePage.tsx`, `WifiGuide.tsx`, `DeviceCard.tsx`, `DeviceOptions.tsx`.
  - Shared UI: `device-setup-ui.tsx`, with `AnimatedHeight`, `QrCode`, `Step`, `Segmented`, `SubTabs`, `Callout`, `Section`, `CopyButton`, `Spinner` and `TrustHelp`.
  - Types and view-models, with tests: `device-setup-types.ts`, `device-setup-evidence.mjs`, `device-setup-view.mjs`.
- `connect-device.css` is replaced wholesale with `ds-*` classes.

**Traffic table and inspector**
- `traffic-preferences.mjs:2` changes `defaultColumns` from `['method','request','status','duration']` to `['method','request','time','ssl','device','fields']`. `App.tsx:124` (the catch fallback) and `D:15` still say the old set.
- The new-row flash is now a compositor-only `::after` overlay (`F/style.css:16-22`).
- The SSE live dot pulse is a scaled pseudo-element (`F/timing.css:11-16`).
- Column headers carry their own left padding and the column menu has 2px row gaps (`F/style.css:350-357`).
- The inspector summary shows method and status as pills (`F/style.css:359-365`).
- `.sidebar` gets `scrollbar-gutter:stable both-edges`.
- `JsonViewer.tsx` caches the formatted text of the last body of 256 KiB or more.
- Breakpoint `newRule` defaults stages to `['request','response']` (`F/EditorWindow.tsx:161`).

**Device naming and custom fields**
- `device-labels.mjs` adds `isAddressDevice` and engine-supplied `name` for simulators and emulators. The palette uses `d.name ?? d.id`.
- Custom fields get an optional per-field JavaScript transform (`F/DailyTools.tsx`, `F/custom-fields.mjs:22-33`):
  - `FIELD_SCRIPT_LIMIT=16384`.
  - `FIELD_SCRIPT_TEMPLATE` is `function onCustomField(values, context) { return values; }`.
  - The editor is a lazy `ScriptEditor`, capped at 150px by `F/custom-fields.css`.
  - The Done button is disabled when the script is over the limit.
  - The card shows a "Script · " prefix.

**Approval and LAN prompts**
- Approval `kindLabels` adds `response: 'Changes responses'`.
- Prompts show a `source` `<pre class="approval-source">` (max-height 240px).
- Control characters are rendered as `\uXXXX` via `visibleText`.
- LAN approval TTL text changes from 7 days to 24 hours.
- Network names are labelled "Unverified network name: …".
- The warning reads "Confirm the IP address on your own test device…".

## 2. Visual design system

### 2.1 Which token values win

`F/style.css` first declares an old `:root` (line 1, for example `--bg:#1c1d20`). The redesign `:root` at `F/style.css:44-45` overrides it. `F/active-states.css` loads after and overrides `--selection`, so those are the final values.

**Final dark tokens (`F/style.css:44`, `F/active-states.css:2-16,208`)**

| Token | Dark | Light (`style.css:45`, `active-states.css:19-32,209`) |
|---|---|---|
| `--bg` | `#0f1012` | `#fff` |
| `--sidebar`, `--panel` | `#131417` | `#f8f8fa` |
| `--raised` | `#1a1b1f` | `#f1f1f4` |
| `--hover` | `#1f2126` | `#eaeaef` |
| `--input` | `#14151a` | `#fff` |
| `--line-subtle` | `#1d1f24` | `#ececf1` |
| `--line` | `#292c33` | `#dedee5` |
| `--line-strong` | `#363a43` | `#c6c8d1` |
| `--text` | `#d7d9dd` | `#1f2024` |
| `--text-secondary` | `#a8acb4` | `#4c5058` |
| `--muted` | `#80858e` | `#6b6f78` |
| `--accent` | `#6b8bff` | `#3f5fe0` |
| `--danger` | `#f26d6a` | `#c93a37` |
| `--selection` (final, from `active-states.css`) | `#2b3765` | `#d5ddfa` |
| `--q-get`, `--q-ok` | `#3ecf8e` | `#188a5a` |
| `--q-post`, `--q-warn` | `#e8a23d` | `#a8680f` |
| `--q-put` | `#6b8bff` | `#3f5fe0` |
| `--q-delete` | `#f26d6a` | `#c93a37` |
| `--q-on-accent` | `#fff` | not redefined, so `#fff` |

- The `style.css` values of `--selection` (`#1b2133` dark, `#eef1fd` light) are overridden.

**Selection and state tokens (`active-states.css`)**

| Token | Dark | Light |
|---|---|---|
| `--selection-hover` | `#334277` | `#c8d2f8` |
| `--selection-border` | `#4f66bd` | `#8fa2ea` |
| `--selection-text` | `#f5f8ff` | `#1a2a66` |
| `--selection-muted` | `#aab4d0` | `#4d5b8c` |
| `--selection-icon` | `#93a9ff` | `#3f5fe0` |
| `--selection-get` | `#85e0b3` | `#0b613a` |
| `--selection-post` | `#ffd194` | `#784500` |
| `--selection-put` | `#b7cfff` | `#244b9a` |
| `--selection-danger` | `#ffb4b4` | `#9e2028` |
| `--traffic-selection` (traffic row fill) | `#2c3c72` | `#d0dafa` |
| `--running-ink` | `#7ce0a0` | `#126a37` |
| `--running-surface` | `#143b28` | `#e2f4e8` |
| `--row-a` | `#0f1012` | `#ffffff` |
| `--row-b` | `#151619` | `#f6f6f8` |
| `--row-hover` | `#1d1f24` | `#ececf0` |

**Hardcoded colors outside tokens**
- `.primary` is `background:var(--accent); color:var(--q-on-accent)`, hover `color-mix(accent 85%, text)` (`style.css:48-49`).
- Online dot: `.signal` and `.mcp-indicator.running` are `#76bd8b`. `.signal.disconnected` is `--danger`.
- Timing waterfall segments (`F/timing.css:1-3`):

  | Segment | Color |
  |---|---|
  | connect | `#8f8cff` |
  | tls | `#c58cf0` |
  | request | `#6fb7a8` |
  | server | `var(--accent)` |
  | download | `#76bd8b` |
  | paused | `#d9a441` |

- `.event-gap.long` is `#d9a441`, with a "▲ " prefix at 8px (`F/timing.css:7-8`).
- Breakpoint stage badges (`F/editor-window.css:51-54`). Light overrides apply only to `color`:

  | Stage | Dark color | Light color | Border |
  |---|---|---|---|
  | request | `#6aa8ff` | `#1f63c6` | 45% mix |
  | response | `#4fc38a` | `#1d7f4e` | 45% mix |
  | event | `#e2a33b` | `#9a6200` | 45% mix |

  - Fill is a 12% mix of the stage color.
  - The border is a 45% mix of the dark stage color in both themes.

- Row note highlights (`F/lab.css`):

  | Highlight | Value |
  |---|---|
  | blue | `#337ac022` |
  | green | `#3caa7622` |
  | amber | `#bd922922` |
  | red | `#c8595922` |
  | purple | `#956bc522` |

  They are not applied to selected rows.
- Assertion pass is `#8acba4`, light `#246c40`.
- Capture-picker status: ok `#8acba4`, warn `#e0b155`, error `--danger`.
- Light-theme `.lab-diffs` borders are `#b66969` and `#65a887`.
- `.ob-*` and `.walk-*` use token mixes.
- QR code is `#000` on `#fff`. Its host has a 6px white border with a 1px `--line` outline.
- Window `backgroundColor` is `#17191e` (`E/main.mjs:105`).
- Monaco syntax (`F/monaco-setup.ts:122-129`):

  | Token | Dark | Light |
  |---|---|---|
  | key | `#9cdcfe` | `#0451a5` |
  | string | `#ce9178` | `#a31515` |
  | number | `#b5cea8` | `#098658` |
  | keyword | `#569cd6` | `#0000ff` |
  | delimiters | `#b8bbc3` | `#555555` |

  - Editor background is `--input`, text is `--text`, and line numbers are `--muted`.
  - Active line highlight and border are transparent.
  - Find match is accent `66`, other matches accent `33`.
  - Scrollbar slider is muted `33`, hover `55`, active `77`.
  - Monaco's selection fill reuses `--selection`.

**Semantic rules**
- **Methods** (`style.css:84-92`, `active-states.css`): GET → `--q-get`, POST → `--q-post`, PUT and PATCH → `--q-put`, DELETE → `--q-delete`. Other methods, including CONNECT, are `--muted`. The CONNECT row path is `--muted`.
- **Status**: first digit 4 → `--q-warn`, first digit 5 → `--danger`, otherwise `--text`. Status and method cells use the mono font.
- **Selected traffic row**: fill `--traffic-selection` plus `box-shadow: inset 2px 0 var(--accent)`. Hover keeps the selection fill. Method and status colors stay the normal `--q-*` values.
- **SSE dot tones**:
  - live: `--q-get` with a 1.6s pulse (opacity 1→0, scale 1→2.43)
  - pending: hollow 1.5px `--muted` ring
  - done: `--muted`
  - warn: `--q-warn`
  - bad: `--danger`
- **TLS failure**: badge `--q-warn` (fallback `#b7791f`), 600 weight, 11px. Callout border is `--q-warn`, fill is a 10% mix, radius 8.
- **Error text** is `--danger`. Warning is `--q-warn`. Info and active use `--accent`.
- **Banners** (`F/banner.css`): tone variable `--banner-tone`, set to accent (info), `--q-warn` (warn) or `--danger` (error).
  - Fill is a 9% mix with `--bg`.
  - Bottom border is a 22% mix with `--line`.
  - The row is 11px text with 6px 15px padding and a 14px icon.

### 2.2 Typography and metrics

**Fonts**
- UI: `-apple-system,BlinkMacSystemFont,"Segoe UI",sans-serif`, 12px, `font-synthesis:none` (`F/style.css:1`).
- Mono: `ui-monospace,SFMono-Regular,Menlo,monospace`. Some places add `Consolas`.
- Monaco: `ui-monospace, SFMono-Regular, Menlo, Consolas, monospace`, 12px, line-height 20, padding 8 top and bottom, scrollbars 10px, line-number min chars 3 (`F/monaco-setup.ts:89,198-216`).
- JSON height auto-sizes up to 560px (`MAX_EDITOR_HEIGHT`). Folding and bracket matching turn off above 2 MiB.

**Type scale**
- h1 19px/600/-0.02em.
- h2 14px/600.
- h3 11px, uppercase, 0.06em tracking, `--muted`, margin 20/10.
- Window header h1/h2 14px/600.
- Column headings 11px/400, height 26. DESIGN.md's "10px" is superseded (`style.css:77`).
- Cells: path 12px, host 11px, method 10px, time 10px.
- Toolbar labels 11.5px/500.
- Dialog titles: confirm 13px, palette input 13px, onboarding h2 17px/500.
- Inspector tabs 11px. `dt` and tabs use `--text-secondary`.

**Sizes**

| Element | Value | Source |
|---|---|---|
| Toolbar | `calc(52px/--ui-zoom)` | `style.css:267` |
| Window header | `calc(46px/--ui-zoom)` | `style.css:131,271` |
| Pane title | 38px | `style.css:97` |
| Footer | 26px | `style.css:101` |
| Column heading | 26px | `style.css:77` |
| Traffic row | about 26px (td padding 3px top and bottom, 12px text) | `active-states.css` |
| Rule row | 26px (`td height 26`) | `rule-list.css` |
| Nav row | min 28px | `style.css:243` |
| Domain row | min 28px | `style.css:253` |
| Palette input | 42px, items 30px | `F/command-palette.css:4-6` |
| Tool capsule button | 28px high, min width 30 | `F/toolbar.css` |
| Capture button | 36px | `F/toolbar.css` |
| Status capsule | 34px | `F/toolbar.css` |
| Filter controls | 28px | `F/toolbar.css` |
| Default `.icon-button` | 27×27 | `style.css:1` |
| Row action icons | 20-24 | various |

**Radii**
- Button: 6. Input: 5.
- `header-search`, `filter-condition`, `sidebar-filter`: 7 (`sidebar-filter` is 999).
- Capsules and pills: 999. Dialog: 12. Toast: 9. Context menu: 7. Domain menu and rule menu: 8.
- Selected nav row and list selection: 7 (`active-states.css:48`).
- Column menu items: 5. Tool button: 999.
- Rule/app badge: 4-5.

**Shadows**

| Element | Shadow |
|---|---|
| Dialog | `0 18px 60px #0007` (light `#0003`) |
| Toast | `0 10px 32px #0006` |
| Context and domain menus | `0 8px 30px #0006` |
| Rule menu | `0 8px 24px #0005` |
| Walkthrough tip | `0 14px 44px #0007` |
| Hover sidebar | `0 8px 30px #0006` |

Dialog backdrop is `#0007`.

**Window chrome (macOS)**
- `titleBarStyle:'hiddenInset'`.
- `trafficLightPosition {x:16, y:20}` on the main window, `{x:16, y:16}` on auxiliary windows, About and the detached inspector (`E/main.mjs:109,214`).
- `document.documentElement.dataset.titlebar='inset'` is set when the user agent matches Mac (`F/main.tsx:12`).
- Toolbar left padding is `calc(84px/--ui-zoom)`. In full screen it is 16px (`data-fullscreen` is set on the root).
- `.window-header` left padding is `calc(84px/--ui-zoom)`. The header is a drag region, and buttons, inputs and `summary` opt out.
- `--ui-zoom` is set on the root from `getUiZoom` and `onUiZoom` (`F/main.tsx:16-31`).

**Window sizes (`E/main.mjs`)**

| Window | Size | Notes |
|---|---|---|
| Main | 1480×940 | min 900×600 |
| Detached inspector | 1100×940 | min 600×400 |
| Breakpoints / Scripts editor | width 1040 (`:102`) | breakpoints height 760, scripts 820; min 600×400 |
| Paused | 1180×820 | min 600×400 |
| Settings | 860×700 | |
| Setup | 860×760 | |
| Tools | 1100×850 (`:149`) | |
| About | 380×560 | fixed, not minimizable, maximizable or fullscreenable |

### 2.3 Layout metrics, splitters and responsiveness

- **Sidebar**
  - Pinned (default expanded, `localStorage 'streamglass.sidebar.pinned' !== '0'`, `App.tsx:308`): `width var(--sidebar-width)`. The value comes from persisted `streamglass.sidebar.width`, 216 by default, valid range 180-420 (`App.tsx:192`).
  - Unpinned rail: 48px, padding `10px 6px 0`. It expands to 216px over the table on hover or `:focus-visible`, with `margin-right:-168px` and a shadow.
  - Rail hides text and shows only icons: `font-size:0`, centered icons 16px (`style.css:62-64`).
  - Hover/focus expansion width is fixed at 216px; it does not use `--sidebar-width`.
  - Width and margin transition `.2s cubic-bezier(.2,.7,.2,1)`.
  - Sidebar children fade in `.22s`.
- **Sidebar splitter**
  - 5px, transparent, `border-left:1px solid var(--line)`, hover accent 40% mix, `col-resize`.
  - Visible only when pinned.
  - Pointer drag clamps to 180-420 (`App.tsx:404`).
  - Arrow keys: ←/→ by 10, clamped 160-320, with `aria-valuemin 160` and `aria-valuemax 320` (`App.tsx` splitter). **This disagrees with the drag range. Use 180-420 for both.**
- **Inspector right**
  - Width starts at 440. Minimum 320, maximum `innerWidth-400`.
  - Dragging below 160 hides it and keeps the stored width.
- **Inspector below**
  - Height starts at 320. Minimum 180, maximum `innerHeight-220`.
  - Dragging below 90 hides it.
  - Row-resize splitter 4px, bottom border 1px `--line`.
  - Workspace grid: `rows minmax(80px,1fr) 4px minmax(180px,var(--inspector-height))`.
  - At `max-height:640px` the grid is `minmax(100px,1fr) 4px minmax(120px,min(var(--inspector-height),50%))`.
- `(max-width:860px)` forces Below (`App.tsx:164`). The Right button is disabled.
- Detached `.detached` hides the toolbar groups, the header search and the status badges.
- **Hidden inspector**
  - The inspector and its splitter are `display:none`.
  - Below layout rows become `minmax(80px,1fr) 0 0` (`active-states.css`).
- **Toolbar breakpoints** (`F/toolbar.css`, `style.css:256-257`)

  | Width | Change |
  |---|---|
  | ≤1180 | proxy address hidden |
  | ≤980 | brand name and logo hidden |
  | ≤860 | padding 10, gap 6-8 |
  | ≤760 | Tour and Theme buttons hidden; status capsule shows state only |
  | ≤680 | first capsule hidden |

- **Settings nav at 620px**: becomes a horizontal row.
- **Motion**
  - Dialogs open with `dialog-in .2s cubic-bezier(.2,.8,.2,1)`.
  - Toasts use `toast-in .22s`.
  - New-row flash is 500ms at 13% accent.
  - The theme switch uses View Transitions at .32s, only when reduced motion is off. `D`'s `.theme-transition` 400ms is stale.
  - Inspector position transition is 260ms `cubic-bezier(.16,1,.3,1)`.
  - Details panels animate `::details-content` `.22s`.
  - `.tool-label` slides `.22s`.
  - Everything respects `prefers-reduced-motion`.

## 3. Windows and routes

**Route resolution (`F/main.tsx:9-10`)**
1. `?about` → `AboutWindow`.
2. `?editor=paused` → `PausedWindow`.
3. `?editor=breakpoints|scripts` → `EditorWindow`.
4. Otherwise, including `tools`, `settings`, `setup` and `?record=<id>`, → `App`.

### A. Main workbench (`F/App.tsx:525`)

**Toolbar (`F/Toolbar.tsx:39-82`)**

The toolbar is a 3-column grid: `minmax(max-content,1fr) minmax(0,auto) minmax(max-content,1fr)` (`F/toolbar.css:76`). Each icon is 16px. The label is revealed on hover or focus.

- **Left group**
  - Capture button, round 36px, `data-tour="capture"`.
    - `Pause`/`Play` icon (filled, 17px).
    - Label: Start (stopped), Pause (recording), Resume (paused).
    - `aria-label`: "Pause capture and rules", "Resume capture and rules" or "Start capture and rules".
    - `title` is "⌘⇧P".
    - Disabled when busy or disconnected.
    - Not-playing color is `--q-get`.
  - Capsule with Export all captures (ArrowDownToLine, label "Export") and Delete all records (Trash2, label "Clear"). Both are disabled when busy or when there are no records.
- **Center: status capsule** (`data-tour="address"`, max 720, flex 1, `role="status"`)
  - Content: dot (9px; recording = `--q-get` with a 3px 22% ring; paused = `--q-warn`; stopped/disconnected = `--danger`).
  - Then logo 16px, "Streamglass" strong 600.
  - Then `|`, then the address button, a mono 11px bold `127.0.0.1:port` or LAN IP:port (`App.tsx:525`). Clicking opens Proxy settings. Empty when the proxy is stopped.
  - Then `|`, then the state button ("Recording", "Paused", "Stopped", "Disconnected"), which toggles capture.
  - Then badges on the right (11px/600, 3px 10px, pill):
    - `warn`: "No network", with a WifiOff icon, when there are no LAN addresses.
    - `warn`: "N paused", a button that opens Breakpoints.
    - `accent`: "Filtered", a button that toggles the filter.
- **Right group**
  - Capsule 1:
    - Filter requests (Search; label "Filter"; `title` ⌘F; active dot when a filter is active).
    - Command palette (Command; label "Commands"; ⌘K).
  - Capsule 2 (`data-tour="rules"`):
    - Breakpoint rules (ListFilter; "Breakpoints").
    - JavaScript hooks (Code2; "Scripts").
    - Tools (Toolbox; "Tools").
  - Capsule 3 (`data-tour="more"`):
    - Settings (Settings icon; "Settings").
    - Welcome tour (HelpCircle; "Tour").
    - Theme toggle ("Light"/"Dark", Sun or Moon).

**Banners and overlays below the toolbar**
- Connection error: `Banner tone=error`, with Retry or Dismiss.
- Proxy start error: Banner with "Change port".
- `AiApprovalPrompt` and `LanDevicePrompt` render here.
- No update banner shows in the main window (see §3.L).

**Sidebar (`App.tsx:525`)**
- **Pin button** (`PanelLeft`, aria "Keep the sidebar expanded" / "Let the sidebar collapse"). It is a full-width 28px hit target, but the pressed background is only on the icon.
- **Library** heading with 3 rows: All requests (Globe), SSE (Radio), Pinned (Pin). Each shows a count.
- **Paused** section, only when there are pending gates (heading with a count). Each row is a Pause icon, the URL and a stage small label.
- **Favorites**, only when non-empty. Apps, devices and domains each get a row with an Unpin (`PinOff`) button.
- **Applications**: collapsible heading with a chevron.
  - Rows: icon (image, or a colored initials badge via `appBadge`), name, count, and a Pin button on hover.
  - The pin slot hides the count while hovered or pinned.
  - Empty note: "No apps yet."
- **Devices**: collapsible heading plus a `+` button ("Connect a device").
  - "All devices" row (Laptop).
  - A row per device: platform icon (Mac, iOS, Android or generic, tinted by custom color), name, and the id as `<small>` when the name differs.
  - Hover actions: Pin, Customize (Pencil), Delete (Trash2, deletes its records).
  - Empty note "No devices yet." and a "Connect device" button.
- **Domains** tree (`F/DomainTree.tsx:25`).
  - Heading "Domains" is a collapsible toggle. Collapsed state is not persisted.
  - The rail shows only a globe button.
  - Each node: twisty, label, a lock icon (green when inspected) and a count.
  - A hover "⋮" menu on hosts. `domain-tree.css:6` sets `min-height 24` and 6px radius.
  - Host context menu items: Focus, Pin/Unpin to Favorites, Hide, Enable SSL inspection (or "SSL inspection on", disabled), Copy host.
  - Paths: up to two segments, 40 busiest (`DESIGN.md`).
  - A "+N more paths" footnote.
  - Hidden-domains footer: "Hidden domains · N", "Restore all", and a per-host restore (Eye).
  - Notes: "Hosts appear when they send traffic.", "No matching domains.", "All domains are hidden."
- **Footer** (sticky bottom)
  - `sidebar-filter` pill (height 28, radius 999): ListFilter icon, input `aria-label="Filter sidebar"` with placeholder "Filter (⌘⇧F)", and an X clear button. Esc clears it.
  - TLS allowlist link: ShieldCheck, "TLS allowlist", "N domains" and a chevron. It opens Settings → HTTPS / TLS.

**Traffic pane**
1. Domain chip row, when a domain filter is set. The chip is `Domain: host[path]`, 24% accent, with an × button.
2. Quick-filter row (`F/QuickFilters.tsx:6`, `style.css:318-329`). It does not wrap. Left and right chevron scroll buttons are 20px wide.
   - Options: **All**; then groups separated by a 1px left border:
     - Protocol: HTTP, HTTPS, SSE.
     - Content type: JSON, Form, XML, JS, CSS, Document, Media, Other.
     - Status: 1xx, 2xx, 3xx, 4xx, 5xx.
     - TLS errors.
   - OR within a group, AND across groups. The pressed state follows `aria-pressed`.
   - Right fixed group (`traffic-filter-end`, `flex:0 0 auto; min-width:100; max-width:180`):
     - Saved filters select, max 140px, options "Saved filters…", the saved names, and "Save or manage filters…".
     - Columns icon button (Columns3) with a "Columns" label.
     - "Show inspector" button, when the inspector is hidden.
3. Filter bar (`F/FilterBar.tsx:19`), opened with ⌘F.
   - Scope select: URL, Request, Response, SSE events. It is styled as a label (accent, 600) and `aria-label="Search content"`.
   - Match mode select, `aria-label="Match mode"`: Contains, Does not contain, Equals, Starts with, Ends with, Wildcard.
   - Text input with search or spinner icon, `aria-label="Filter requests"`, max 1024 chars. The placeholder follows the scope (`Filter by URL…`, `Search request headers and bodies…`, `Search response headers and bodies…`, `Search SSE event data…`). × clears the text.
   - "+" Add condition (max `MAX_EXTRA_CONDITIONS = 7`, so 8 conditions in total).
   - × "Clear and close (Esc)".
   - Esc clears the text, then closes the bar.
   - Active state: 7% accent background and `inset 3px 0 accent`.
   - Extra conditions block: joiner select (AND/OR, accent, 64px), scope, mode, text, remove. It shares the 7% accent tint.
   - Search runs 250ms after typing via `/api/search`.
4. Filter summary line: `Showing <strong>N</strong> of M · …` listing every active filter, with a "Clear all" button. It is visible when any filter hides requests (see `hasActiveFilters`, `App.tsx:366`).
5. Bulk bar, when 2 or more rows are selected: "N selected", Pin, Export, Delete (danger), Clear selection. Background `--selection`.
6. Table scroll area. Search warning line "search-warning" when present.
7. Empty state. Activity icon (30), h1 "Ready when you are" or "No matching requests" or "Searching…" or "Search unavailable", and a paragraph. The "Connect a device" primary button is shown only when no filter is active.

**Table columns (`App.tsx:123,144`, `F/traffic-preferences.mjs:1-2`)**

| ID | Label | Default width | Default visible | Sort key (`columnValue`) | Cell |
|---|---|---|---|---|---|
| `method` | Method | 104 | yes | method | Colored; adds ` \| SSE` + SSE dot for SSE records |
| `request` | Request | flexible, min 320 | yes | url | Path+query (12px) then host (11px, 8px margin) with markers ` · Note`, ` ⚠ TLS`, ` · N failed checks`; tunnels show `host:port` / "HTTPS connection" |
| `time` | Time | 100 | yes | startedAt ms | `HH:MM:SS.mmm` local; `—` if missing |
| `status` | Status | 85 | no | status code | Mono; `—` if none |
| `duration` | Duration | 85 | no | durationMs | `x.xx ms` or `x.xx s` (≥1000ms) |
| `serverTime` | Server time | 100 | no | serverMs | same format |
| `protocol` | Protocol | 85 | no | HTTP / HTTPS | text |
| `device` | Device | 120 | yes | device id | label name, else host name, else IP |
| `application` | Application | 120 | no | app name | text |
| `host` | Host | 200 | no | URL host | text |
| `path` | Path | 240 | no | pathname+search | text |
| `events` | Events | 85 | no | event count | number |
| `fields` | Custom Fields | 320 | yes | `fieldsColumnValue` | chips (name = value, "+N") |
| `ssl` | SSL | 52 | yes | encrypted/inspected/plain | `Lock` (tunnel), `LockOpen` (decrypted or HTTPS), `—` (plain) |

- Default order is `['method','request','time','ssl','device','fields']` (`traffic-preferences.mjs:2`). The request column is flexible: width is the larger of 320 and (table width − the other columns), unless the user sets one.
- Widths are clamped to 48-900. Plus a filler column and a 62px actions column (pin and delete, hover-revealed).
- Row classes: `selected`, `row-alt` (every other row, counted from the end), `incoming-row`, `row-highlight-<color>`. A tooltip shows the note.
- **Column menu** (`aria-label="Table columns"`, 255px wide): `menuitemcheckbox` items, with a `Check` icon (on) or `Plus` icon (off). The last visible column cannot be unchecked. It opens from the Columns button or by right-clicking the header.
- **Header interactions** (`App.tsx:390`)
  - Click sorts: the first click is ascending, then it toggles. There is no unsorted state.
  - Header glyphs: `↕` (none), `↑`, `↓`.
  - A sorted header gets `--selection` fill.
  - Drag-reorder works, with a 2px accent insertion line, and so does Alt+←/→.
  - Resizer handle (`column-resizer`, 7px wide): drag, ←/→ ±10, double-click resets to the default width.
- **Virtualization**: `ROW_OVERSCAN=20`. Row height is measured from the first row (initial 44). Spacer rows fill the scroll height.

**Context menu on a request row** (`App.tsx:532-544`; width 255, icon 14px, items 7px 9px padding, 11px text)

| # | Item | Icon | Disabled when |
|---|---|---|---|
| 1 | URL line (method + URL, muted) | none | |
| | Notice "Encrypted. Allowlist this host to inspect it." | none | shown only for tunnels or encrypted records |
| 2 | Export cURL | Terminal | tunnel/encrypted |
| 3 | Export request | ArrowUpFromLine | tunnel/encrypted |
| 4 | Export response | ArrowDownToLine | tunnel/encrypted |
| 5 | Export SSE stream | Radio | tunnel/encrypted |
| 6 | Pin request / Unpin request | Pin / PinOff | |
| | divider | | |
| 7 | Note and highlight… | StickyNote | |
| 8 | Add custom field… | Tags | tunnel/encrypted |
| 9 | Compare captures… | GitCompare | |
| 10 | Edit and resend… | Send | tunnel/encrypted |
| 11 | Save as mock… | PackagePlus | tunnel/encrypted |
| 12 | Redacted export… | Share2 | tunnel/encrypted |
| 13 | Add breakpoint… | ListFilter | tunnel/encrypted |
| 14 | Create JavaScript rule… | Code2 | tunnel/encrypted |
| 15 | Enable SSL inspection… / SSL inspection enabled | ShieldCheck | only shown for tunnels and encrypted records; disabled if busy, no host, or already inspected |

The menu follows `RecordContextMenu` (`F/TrafficTable.tsx:53`). Keys: ↑ ↓ Home End, and Esc or Tab closes. It clamps to the viewport with an 8px margin. The first enabled item gets focus, and focus returns to the row on close. It also closes on outside pointer, window resize, or table scroll.

**Selection and mouse behavior** (`App.tsx:424`, `F/table-selection.mjs`)
- Plain click selects one.
- Shift-click selects the range from the anchor.
- ⌘/Ctrl-click toggles.
- The row context menu (right-click, `ContextMenu` key, Shift+F10) selects that row first.
- Enter or Space on a focused row selects it and shows the inspector.

**Footer (`App.tsx:525`, 26px)**
- Left: status dot, then "Disconnected", "Proxy stopped", "Paused · rules bypassed" or "Recording".
- Middle `active-tools` chips (accent dot, 5px, 10px text, 5px radius), in this order:
  - Custom fields · N
  - Assertions · N
  - Repeating requests
  - Scenarios
  - SSL inspection · N
  - Mac capture
  - "Suspended" label
  - Breakpoints
  - Scripts
  - Map Local · N
  - Network conditioning
- Right: "N requests".

### B. Inspector (`App.tsx:524`)

**Header** ("Inspector", 38px). In order:
- Right (PanelRight)
- Below (PanelBottom)
- Window (ExternalLink, "Detach inspector"; disabled when nothing is selected)
- Export menu (ArrowDownToLine, label "Export"), `<details class="menu">` with: Export cURL, Export request, Export response, Export SSE stream. All are disabled if the selection is encrypted or missing, and the menu is hidden for tunnels.

Re-clicking the active Right/Below button hides the inspector. The Right/Below buttons are hidden in the detached window, which shows `h1 Inspector` in a window header instead.

**Summary**: pills for method (accent, 10px/600, 20px tall) and status. The status pill shows the code, state or "Pending"; tunnels show a lock and "Encrypted" or "Interrupted". Then the URL (12px, wraps anywhere). A `captureWarning` line may follow.

**Tabs** (`role=tablist`, 11px, 2px accent underline, no fill; hover raises color to `--text`): Overview, Request, Response, Events, Console. Only 5 exist. Tunnels show Overview only. The Events tab shows a count chip. ⌘1-5 switch tabs via the menu.

**Tab content**

| Tab | Content |
|---|---|
| Overview | Custom fields section (with a Settings2 edit button); h3 "Connection" with dl: URL, Method, Security ("SSL inspected"), Status, Duration, Application, Device; TLS failure callout; error text; "Headers (N)" disclosure (response headers); Timing section; Applied rules (Map Remote, Rewrite, Block); Sizes (Request body, Response body, Transfer); "Request headers (N)" disclosure |
| Request | Custom fields; Query/Form/Multipart parts tables (Structured) or Body (Raw); Cookies disclosure; "Headers (N)" disclosure |
| Response | Custom fields; Image preview + Set-Cookie table (Structured) or Body (Raw); "Headers (N)" disclosure; `DecodedInspector` (the Codecs UI, `F/CodecPanel.tsx:7`) |
| Events | Custom fields; SSE timeline; event list; empty state with Radio icon "No SSE events in this request." |
| Console | h3 "Script console", then JSON of the logs, or "No script output for this request." |

- **Structured/Raw toggle** (`F/InspectorDetails.tsx:19`, `role=group aria-label="Body view"`, pill-style segmented control, pressed = `--selection`). It appears only when a Structured view exists, and Structured is the default. For requests that means query, form or multipart data; for responses it means an image body or a Set-Cookie header.
- **Tunnel (encrypted) Overview**: lock icon (19), h3 "Encrypted HTTPS connection", dl (Host, Port, Connection, Application, Device), TLS callout, then an action block. The action block holds a note, a "Trust the Streamglass certificate on the client first." line, and two buttons: "Enable SSL inspection…" or "SSL inspection settings", plus "Certificate setup".
- **Paused request** (breakpoint box): Pause icon, "Paused at <stage>", "Paused. Edit it in Breakpoints.", and an "Open breakpoint editor" primary button.
- **Empty** state: Braces icon, "Inspect a request", "Select a request."
- The inspector is read-only. JSON/body panes are Monaco, read-only, 12px, with find and fold (`F/JsonViewer.tsx`).
- **SSE timeline** (`F/SseTimeline.tsx:7`, `F/timing.css:24`)
  - It is a container-query block with a collapsible `<details open>` "SSE timeline".
  - Status pill and `SSE_STATUS` label (9 statuses; see `F/sse-status.tsx:6`).
  - A 4-step track: Connecting → Open → Streaming → end label, with an offset like `+N ms`. A missed step reads "not reached". While live, an "Idle N" line shows.
  - Stat tiles: Headers, First event, Events, Bytes, Total.
  - Gap line: min, avg, p95, max.
  - Events table: #, Type, Received, Gap, Delivery (Forwarded, Suppressed, Unknown), last 100 events.
  - Below 420px container width: the track goes vertical, tiles go 2-up, and the table drops Received and shows only a delivery dot.
  - No events reads "No events yet." (live) or "The stream ended without sending an event."
- **SSE event list** (`F/SseEventList.tsx:14`): newest 500 events, with an "Earlier (N)" button. Each row has an expand chevron, `NNN` number, event name, a gap `+Nms` (amber with ▲ when over 3× the median), a time, and a 3-line preview that expands into Monaco.
- **Timing section** (`F/TimingDetails.tsx:6`): a 10px waterfall bar plus a dl with legend squares. Segments: Connect, TLS, Request, Server wait, Download, Paused. It is hidden when there is no data.
- **Custom fields section** (`F/CustomFields.tsx:24`): a card with 1px `--line` border and 6px radius. Each field shows its name and locations, then copyable values. Objects and arrays render as pretty JSON in a bounded scroll box.

### C. Live Breakpoints window (`PausedWindow`, `F/PausedWindow.tsx:260`)
- Title "Breakpoints". The right-side summary is `N paused` and/or `N disconnected`, or "Nothing paused".
- Left list (`paused-list`, fixed 300px, `--sidebar` background). Each row is 34px: method (mono, 10px), URL path (12px), a compact stage icon and the wait time (`formatWait`) or a "Disconnected" label with an Unplug icon. The selected row uses `--selection`.
- The detail pane is `GateEditor`. The context box shows method, stage badge, "Held" or "Disconnected", the flow id and the URL.
- An ended gate shows a `paused-ended` alert with an `--q-warn` 3px left bar and a message that depends on the stage.
- The request pane (read-only, resizable horizontally) appears for response and event stages: body, "Headers (N)" and `Lock` icon.
- The edit pane has fields by stage: request URL and Method; response Status code; event "Event type". Body editing is Monaco (`JsonBodyEditor`) with a "Format JSON" button.
- Response stage also has "Raw body" / "Decoded body" / "Discard decoded".
- Event stage shows "Previous SSE events" history.
- "Headers (N)" is a JSON-pair textarea.
- Footer: "Drop connection" (red) and **Continue ⌘↵** (primary, `aria-keyshortcuts="Meta+Enter"`). Disabled while busy or while a body replacement is in flight. The footer for an ended gate is "Nothing to continue or drop." plus Dismiss.
- Layout switches to a column at ≤820px; panes stack at ≤650px.
- Gates auto-open this window when a breakpoint is hit (`E/main.mjs:327`).

### D. Breakpoint rules and JS script rules window (`EditorWindow`, `F/EditorWindow.tsx:35`)
- Title: "Breakpoint rules" / "JavaScript rules", or "New breakpoint" / "New JavaScript rule" when opened from a request. A Globe icon marks "Applies to all connected devices".
- Browser view: toolbar with `ListSearch` ("Search breakpoints" or "Search scripts"; placeholders "Search name, URL, method or stage…" / "…or script…") showing `N of M`, plus a "New folder" button.
- `RuleTable` (`F/RuleTable.tsx:24`, `rule-list.css:54`):
  - Columns: Name, Method, Matching rule, Request, Response, SSE, Actions. Widths: name 32%, method 72, each stage 72, actions 60. At ≤640px the stage columns are 22px with no labels and name is 42%.
  - Rows are 26px with zebra on `--row-b`. Folder rows have a twisty (12px), a tri-state checkbox, Folder/FolderOpen icon, name, count, and "+" and "…" actions. Rules have a checkbox, name (or the last URL segment, muted, when unnamed), a method label (`ANY` for `*`), the pattern code and 3 stage dots (7px circles, filled accent when on).
  - Indent is 8px + 18px per depth.
  - Rows drag to reorder, with an accent line above or below. Dropping into a folder highlights it at 16% with a dashed outline.
  - Keys: Alt+↑/↓ moves, → and ← expand or collapse a folder, Enter edits (or toggles a folder), ↑/↓ moves focus.
  - Inline folder form: "Folder name", Cancel, "Create folder" or "Save folder".
  - The row menu (`PopupMenu`, `rule-menu`): Edit… / Add rule here / New folder inside… / Rename…, Move to ▸ (Top level plus folder paths, `menuitemradio` with ✓), Move up ⌥↑, Move down ⌥↓, Delete rule / Delete folder….
  - Sorting is disabled while a search is filtering.
  - Empty: "No breakpoints yet" / "No scripts yet" / "No matching rules. Clear search to show the list."
- Edit form fields: Name, Folder (select), URL wildcard (mono, placeholder `*api.example.com/v1/*`), Method (datalist `* GET POST PUT PATCH DELETE HEAD OPTIONS`), a "Pause at" / "Run hooks at" fieldset (Request, Response, Each SSE event), Enabled. Script rules also show a JavaScript Monaco editor with the template at `F/EditorWindow.tsx:20`. The limit is 100000 characters.
- Footer: browser view has Close and "Add rule" (primary); edit view has Cancel and "Save rule".
- Deleting a folder asks for confirmation: "Its rules and folders move up one level."

### E. Tools window (`App` with `?editor=tools`, `LabPanel standalone`, `F/LabPanel.tsx:35-48`)
- It is a `main.tools-window` that fills the window. Banners are on top, then the panel, with an h2 "Tools" window header (no Close button in standalone) and a footer "Close tools" button.
- Layout: `.lab-layout` grid, `155px | 1fr` (125px at ≤760px). The left column is `ListSearch` ("Search tools…") plus `nav.lab-tabs` with icon + name buttons. Enter opens the first match.
- Groups:

  | Group | Items |
  |---|---|
  | Traffic | Map Local, Map Remote, Rewrite, Block, Network Conditioner |
  | Daily work | Sessions, Journeys, Custom Fields, Assertions, Repeat, Saved filters, Notes |
  | Testing | Compare, Replay, Scenarios, Create mock, Share |
  | Setup | Workspaces, Codecs |

- The selected tool uses `--selection` and `aria-pressed`.
- Tool search matches name, group and aliases (for example "mock", "throttle", "decode"). Empty groups are hidden and "No matching tools." shows.
- **Traffic tools** (`F/TrafficTools.tsx:10`, `F/TrafficRules.tsx:43`)
  - Map Local fieldset "Local response": Name, Method, URL pattern, Status code, "Choose response file…", "Response headers" disclosure, Device ID.
  - Network Conditioner: "Network profile" fieldset, `aria-label="Network presets"` chip row, custom chip dashed.
  - Map Remote, Rewrite and Block rule lists share group, host, port, scheme and path fields. Rewrite adds Action (Set, Remove), Apply to (Request, Response), Find in body, With. Block adds Respond / Close connection, Status code, and Response text.
  - Rule rows are 16px checkbox + chevron + name + pattern + summary chip + move up/down + delete, with an open editor.
- **Daily tools** (`F/DailyTools.tsx:16`): Sessions (archive list and import/export), Journeys (correlate by JSONPath/headers, "Suggested keys"), Custom Fields (cards, location rows, path picker, optional JavaScript, "Preview"), Assertions, Repeat (stats and bars), Saved filters, Notes (note + highlight color).
- **Testing tools** (`F/TestingTools.tsx:13`, `F/CaptureDiff.tsx:14`): Compare (capture picker, "Changed paths", ignore fields, compare-only path), Replay (editable request, body format, headers), Scenarios (4 templates, rule cards), Create mock, Share (redact).
- **Setup**: Workspaces (save, switch, update, rename, delete; "No captures, credentials or keys") and Codecs (`F/CodecPanel.tsx`: Name, URL wildcard, Bundle ID, Format, Key format, Session key, Compression).
- Body tables use zebra; the Tools body scrolls (`lab-body`) with a 14px gap.
- Loading state: a spinner with "Connecting to Streamglass…" (`lab.css`).

### F. Settings window (`F/App.tsx:511`, 860×700)
- `AuxWindow` titled "Settings". Esc closes it if no dialog is open.
- Layout: `150px nav | pane`. Nav buttons (6px 10px padding, 11px) are `aria-pressed`. At ≤620px the nav becomes a horizontal strip.
- Sections (in order):
  1. **Proxy**:
     - "Proxy port" number field (1024-65535, `aria-invalid` and an inline error "Use a whole number from 1024 to 65535.").
     - "Allow devices on the local network" checkbox with its muted text.
     - `LanAccessSettings`:
       - Approved devices (waiting, approved with expiry, refused).
       - "Forget approved devices after 24 hours" toggle (applies immediately).
       - "LAN destinations" textarea (mono, 3 rows, placeholder `staging.example.internal` / `10.20.0.0/16`).
     - A dl: Proxy port, LAN addresses, Backend.
  2. **HTTPS / TLS**: ShieldCheck summary, "TLS domain allowlist" fieldset (one input per row, mono; Enter adds a row; × removes; "Add domain"; placeholders `api.example.com` / `*.example.com`), a "Trust the certificate…" paragraph, and a "Device and certificate setup…" button.
  3. **Storage** (`F/SecurityPrompts.tsx:148`): HardDrive summary "Inspected HTTPS captures — Up to 5000 captures. Oldest unpinned are dropped when full." Select "Keep up to": 256 MiB, 512 MiB, 1 GiB (default), 2 GiB, 4 GiB, with "About N large (5 MB) responses." (N = floor(MiB / 12.4)).
  4. **Agent (MCP)** (`F/McpSettings.tsx:8`): status indicator ("Running"/"Stopped"), warning line, "Enable MCP server"/"Disable MCP server", a read-only URL, a masked bearer token, "Copy config", "Rotate token", and previous redirect approvals with Remove. The feedback line is `aria-live`.
  5. **Appearance**: a Theme select (Dark, Light).
- Footer: Cancel and "Save settings" (primary; shows "Saving…"). Save writes `tlsDomains`, `listenHost`, `lanAllowedDestinations`, `inspectedStorageMiB` and `proxyPort`, then closes the window. The form loads once from the first state received.
- The sidebar TLS link and the "Change port" banner open the TLS and Proxy sections respectively.

### G. Connect a Device window (`F/ConnectDevice.tsx:25`, `F/App.tsx:512`, 860×760)
- `AuxWindow` titled "Connect a device". The body is `.ds-scroll` (padding 20), wrapped in `AnimatedHeight` (200ms height transition, skipped for reduced motion). A sticky bottom bar has "Revert all proxies" (ghost) and Done.
- **Navigation**: a `Segmented` "Platform" control (This Mac | iOS | Android) on the right. iOS and Android also get a `SubTabs` strip, "Real device" then "Simulator" or "Emulator". Mobile opens on Real device. Page keys: `mac`, `iosDevice`, `iosSimulator`, `androidDevice`, `androidEmulator`.
- **This Mac** (`F/ThisMacPage.tsx:39`): a bordered rows list.
  - "Mac capture": status dot, endpoint `127.0.0.1:port`, "Monitor on/off", "Listener stopped". Buttons "Enable capture" (primary, when needed) and "Disable capture".
  - Info note: "Mac capture may need administrator access. Ask Tech Support to enable it if you don’t have access."
  - "Traffic": "Waiting for traffic", "None recorded", or "N requests recorded since opening setup".
  - "HTTPS inspection": certificate status text ("Installed and trusted", "CA certificate missing", …), "Install and trust" / "Trust certificate", "TLS allowlist".
  - "Network": a `<details>` with a "Network service" select ("Automatic active network" + services), "Apply network" and "Refresh networks".
  - "Troubleshooting" `<details>`, with a `ProxyAddress` (IP and port fields, Copy IP, Copy port, Copy IP:port).
  - Feedback lines `ds-mac-notice` (errors in `--danger`).
- **Real device** (`F/RealDevicePage.tsx:14`, `F/WifiGuide.tsx:13`)
  - LAN bar (`ds-lan`): a Wi-Fi icon. When on, boxes "Proxy host <code>" and "Proxy port <code>" plus an "ok" chip "Local network access on". When off, a hint and a "Turn on" button.
  - Two columns: a 128px QR column (certificate-page QR, `ds-qrcap`, "Copy URL", "Setup details" with "Copy PAC URL" and SHA-256 fingerprint) and a guide card of numbered steps:
    1. "Set the Wi-Fi proxy" with the OS-specific instruction, "Copy address", LAN approval rows ("Allow device" / "Deny", or "was refused" with "Allow").
    2. "Install the certificate".
    3. "Verify HTTPS" or "TLS handshake failed" (conditional).
    4. "Metro over Wi-Fi" (conditional).
    5. "Traffic" with a "Filter captures" button.
  - A phone picker appears when more than one phone has traffic.
  - Then "When finished, turn off any manual Wi-Fi proxy on the phone."
  - Android only: a collapsed "Developer shortcuts" section ("Wireless debugging or USB") with "Pair with QR code", device cards, and USB cards.
  - Saved global-proxy rows offer "Revert <name>".
- **Simulator / Emulator** (`F/AutomatedPage.tsx:7`): a lede, an optional Metro callout, a toolbar with "Connect all" and a pulsing "Watching …" label, and a card per device. An empty state shows "No simulator booted" or "No emulator running", with install hints.
- **Device card** (`F/DeviceCard.tsx:13`): icon 34px, name with chips (Google APIs, root, Simulator, Wireless debugging, USB), subtitle (mono), status pills (Proxy, HTTPS, Metro, Traffic), and a Connect / Prepare certificate / Revert button. Steps are Proxy, HTTPS certificate (varies by cert state), Metro and Traffic. "Retry setup" appears on failure. Card borders are green for connected and `--q-warn` for partial.
- **Options and Troubleshooting** sections (`F/DeviceOptions.tsx:6`): Metro mode (Auto, Always, Off) and 3 checkboxes (Re-apply when an emulator restarts or adb reconnects; Revert proxies set by Streamglass when it quits; Connect new emulators and simulators automatically), plus a troubleshooting list and a "TLS allowlist" button.
- Tokens: step marks (18px circle: ok = check, warn = `!`, run = spinner, num = number), `--ds-ok = --q-ok`, `--ds-warn = --q-warn`, `.ds-sm` button 3px 8px at 11px.
- Inventory is watched only while the window is open.

### H. Detached inspector window (`?record=<id>`, 1100×940)
- The same `App` with `detached=true`: no toolbar, sidebar, footer or approvals. The inspector fills the window under a `.window-header` with `h1 Inspector`.
- Menu items for library and layout are disabled (`menu.mjs:129-140`).

### I. About window (`F/AboutWindow.tsx:8`, `F/about.css:1`, 380×560)
- A drag header with no content. A hero with an 84px logo (20px radius), h1 "Streamglass" (20px/650), "Version <x>" (12px, muted) and "Inspect HTTP, HTTPS and SSE traffic."
- A bordered link list (10px radius, 52px rows): "Report an issue" (Bug), "Contact" (Mail), "Source code" (GitBranch) and "MIT License" (Scale). Each has a bold label and a small hint.
- Footer "© 2026 Salomo Hutapea".

### J. Overlays and modals
- **Command palette** (`F/CommandPalette.tsx:13-87`, `F/command-palette.css:2`)
  - `dialog.command-palette`: `top:14vh`, centered, `min(560px, 100vw-40px)`, 12px radius. The input is 42px, `aria-label="Search commands"`, placeholder "Command…".
  - Rows are 30px with a title, a small group label (or "Recent"), a `kbd` shortcut and `<mark>` match letters in accent. The selected row uses `--selection`.
  - Fuzzy matching and recent ordering are in `F/command-match.mjs` (title matches beat keyword matches). Recent ids are stored as 6 most recent.
  - Keys: ↑/↓ cycle, Enter runs (after closing), a mouse move sets active, and a click runs.
  - Empty row: "No match".
  - Commands, in order:
    - Tools: Map Local, Map Remote, Rewrite, Block, Network Conditioner, Sessions, Journeys, Custom Fields, Assertions, Repeat, Saved filters, Notes, Compare, Replay, Scenarios, Create mock, Share, Workspaces, Codecs ("Tools: <name>").
    - Rules: Breakpoint rules, JavaScript rules.
    - General: Settings, "Settings: Agent (MCP)", Connect device.
    - Setup: "Set up This Mac / iOS Simulator / iOS Device / Android Emulator / Android Device".
    - Capture: Stop/Start proxy, Pause/Resume capture, Clear all requests.
    - View: "Switch to light/dark theme", Inspector on right, Inspector below, Pin/Unpin sidebar.
    - General: Focus search.
    - Help: Show welcome tour, Show walkthrough, Keyboard shortcuts.
    - Dynamic: "Apply saved filter: <name>" and "Filter to device: <name>".
- **Shortcut sheet** (`F/ShortcutSheet.tsx:10,58`): `dialog.shortcut-sheet`, `top:10vh`, `min(720px, 100vw-40px)`, `max-height:80vh`. A header (44px) "Keyboard shortcuts" with an X. A grid `repeat(auto-fit,minmax(280px,1fr))`, gap 18/28, with groups General, Capture, Table, Inspector, Rules, Tools. Each row is a label and a `kbd`.
- **Welcome tour** (`F/Onboarding.tsx:59,71`, `F/onboarding.css:1`)
  - 640px wide dialog. Top bar "N / 5" with "Skip tour". A 200px animated stage, a body, and a footer with dots (active one is 20px wide) and Back / Next.
  - Slides:
    1. Welcome to Streamglass (animated request rows)
    2. Connect
    3. Trust the certificate
    4. Tools (auto-rotating tool tabs: Breakpoints, Scripts, Map Local, Network conditions)
    5. Let your AI drive (animated terminal)
  - The last slide has "Start" and "Show me around" (primary).
  - Shown on first launch (not in editor or record windows), and from the toolbar Tour button or the palette.
  - ←/→ step.
- **Walkthrough** (`F/Walkthrough.tsx:10`, `F/walkthrough-steps.mjs:3`, `F/walkthrough.css:6`): a full-window modal dialog with a spotlight (8px radius, accent 70% 1px ring, 46% dark dim in dark and 30% in light) and a 312px tooltip. 9 stops:
  1. Capture
  2. Proxy address
  3. Devices
  4. Applications and domains
  5. Filters
  6. Requests
  7. Inspector
  8. Change traffic
  9. Everything else

  Stops with no visible target are skipped. Sidebar stops hold the sidebar expanded. The footer has "N of M", "End tour"/"Close", Back and Next/Done. ←/→ step, and Esc or an outside click ends it. The stop text for "Change traffic" still mentions the agent (MCP) server under Tools (stale).
- **Confirm dialog** (`F/confirm-dialog.tsx:8`, `confirm-dialog.css:1`): `role=alertdialog`, 400px wide. A danger icon (18px, `--danger`), a 13px/600 title, a 12px muted message, and a footer on `--sidebar` with Cancel (focused) and a confirm button (primary or tinted "danger-button"). Esc or a backdrop click cancels.
- **Security prompts** (`F/SecurityPrompts.tsx:20,77`, `F/security-prompts.css`)
  - `AiApprovalPrompt` (520px): a Bot icon, a small uppercase `--q-warn` kind label (Sends a request, Redirects traffic, Changes responses, Unlocks HTTPS sites, Runs JavaScript, Replaces configuration) and the title; a body with a warning line, detail list (mono pre-wrap for multi-line) and `source` pre; "+N waiting"; footer "Auto-deny in Ns" (a timer), Deny (focused) and Allow (primary). Esc denies.
  - `LanDevicePrompt` (440px): a Smartphone icon, "New device — A device wants to use this proxy", a device box (IP 15px bold, "Unverified network name: …", "N connections refused so far"), a warning, "Denied devices stay refused until you allow them in Settings → Proxy. An approval lasts 24 hours.", and footer "Refused until you decide", Deny (focused) and "Allow device" (primary). It is suppressed while Settings, Setup, the device editor, the tour or the walkthrough is open.
- **Customize device modal** (`Modal`, `App.tsx:85,530`): a title "Customize device", a close X. A form: id line, Name (max 80), Color (54×32 picker), Icon select (Automatic from captured traffic, Android, iOS, Mac, Generic device), hint "Saved on this Mac for this IP address." Footer "Reset label" and "Save label". It shows an inline error if storage is unavailable.
- **Toasts** (`style.css:176-179`): fixed `right:16; bottom:16; max-width:340`, 9px radius, with an icon (Trash2 for "…deleted", Check for "Copied…", ShieldCheck otherwise), message, an optional action button (accent, 600; "Undo" for deletes) and a dismiss X. It lasts 5s and is held while hovered or focused. A delete commits only when the toast goes away.
- **Banners**: `Banner` (`F/Banner.tsx:10`), described in §2.1.

### K. Keyboard shortcuts

**Application menu (`E/menu.mjs`)**

| Shortcut | Action | Line |
|---|---|---|
| ⌘, | Settings | 45 |
| ⌘⇧D | Connect Device | 50 |
| ⌘⇧S | Saved Capture Sessions | 51 |
| ⌘⇧P | Pause/Resume/Start Capture and Rules | 62 |
| ⌘⇧K | Stop/Start Proxy | 63 |
| ⌘1 … ⌘5 | Overview, Request, Response, SSE Events, Script Console | 69-73 |
| ⌘⇧I | Detach Inspector | 74 |
| ⌘F | Find in Captured Traffic (focus search) | 94 |
| ⌘K | Command Palette | 95 |
| ⌘/ | Keyboard Shortcuts (Help menu) | 104 |
| ⌘= or ⌘+ | Zoom In | 98-99 |
| ⌘- | Zoom Out | 100 |
| ⌘0 | Actual Size | 101 |
| Native roles | Undo, Redo, Cut, Copy, Paste, Select All, Close, Hide, Quit, Minimize, Zoom, Fullscreen | |

- Menu items are enabled by state (`menu.mjs:107-141`): most need `ready` (proxy state known and not busy) and no modal. Inspect items need a selection. Library and layout items are disabled in the detached window.
- Items without accelerators: Export Selected, Clear, Rules, Tools, Certificate/Setup, inspector position, All/SSE views, Light/Dark appearance.
- The Tools menu includes "Agent (MCP) Setup…" and the Tools window forwards non-tool commands to its owner window.
- A command received in the Tools window for a tool action is handled locally.

**Renderer shortcuts**

| Shortcut | Behavior | Source |
|---|---|---|
| ⌘K / ⌘/ | Palette / sheet; ignored with Shift or Alt | `F/CommandPalette.tsx:87` |
| ⌘F | Open and focus the filter bar | `App.tsx:289` |
| ⌘⇧F | Focus the sidebar filter | `App.tsx:289` |
| ↑ ↓ Home End | Move selection in the table | `App.tsx:458` |
| Shift+↑/↓ | Extend a range | `App.tsx:460` |
| ⌘A | Select all visible rows | `App.tsx:463` |
| Delete or Backspace | Delete the selected row(s) with a 5s Undo toast | `App.tsx:464` |
| ⌘C | Copy as cURL (skipped when text is selected) | `App.tsx:465` |
| Esc in filter bar | Clear text, then close | `F/FilterBar.tsx` |
| Esc in sidebar filter | Clear | `App.tsx:525` |
| Shift+F10 / ContextMenu | Row menu | `App.tsx:71` |
| Enter / Space on row | Select and show inspector | `App.tsx:71` |
| Alt+←/→ on a column header | Reorder column | `App.tsx:390` |
| ←/→ on a column resizer | Resize ±10px | `App.tsx:390` |
| ←/→ on a splitter | Resize (inspector ±10; sidebar 160-320) | `App.tsx:525` |
| ↑/↓ on a below-inspector splitter | Resize height ±10 | `App.tsx:525` |
| ⌘Enter in Paused window | Continue | `F/PausedWindow.tsx:100,131` |
| ⌘F in a window with `ListSearch` | Focus its search | `F/ListSearch.tsx:6` |
| Esc in `ListSearch` | Clear query | `F/ListSearch.tsx` |
| Enter in `ListSearch` | Open the first match | `F/ListSearch.tsx` |
| Esc in Settings / Setup windows | Close when no dialog is open | `App.tsx:83` |
| ←/→ in tour / walkthrough | Step | `F/Onboarding.tsx`, `F/Walkthrough.tsx` |
| Alt+↑/↓, →/←, Enter, ↑/↓ in rule table | See §3.D | `F/RuleTable.tsx:52` |
| ↑/↓/Home/End/Esc/Tab in context menus | Navigate/close | `F/TrafficTable.tsx:53` |
| Enter in a TLS domain input | Add a row below | `App.tsx:511` |

Table shortcuts apply only after focus or click inside `.table-scroll` or `.bulk-bar`, and not while an input, dialog or context menu has focus (`App.tsx:454-456`). They are disabled in the Tools, aux and detached windows.

**Discrepancy:** the shortcut sheet marks the Table rows (↑ ↓, multi-select, ⌘A, ⌫, ⌘C, Esc) as `planned:true`, but they are implemented. The sheet's "Rules" and "Tools" groups list ⌘K as a placeholder, and it omits ⌘⇧F, zoom keys and the Alt shortcuts. Treat `D:35`, `App.tsx:453-466` and `menu.mjs` as the source of truth.

### L. Persisted local UI preferences

Everything is guarded by try/catch around `localStorage`.

| Key | Value | Default |
|---|---|---|
| `theme` | `dark` or `light` | `dark` |
| `streamglass.sidebar.pinned` | `'1'`/`'0'` | pinned unless `'0'` |
| `streamglass.sidebar.width` | 180-420 | 216 |
| `streamglass.sidebarSections.v1` | `{applications,devices}` booleans | both open |
| `streamglass.sidebar.favorites` | `{apps:[{id,name}], devices:[id], domains:[host]}` | empty |
| `streamglass.domains.hidden` | hidden hosts | none |
| `streamglass.inspector.position` | `right`/`below` | `right` |
| `streamglass.inspector.width` | number | 440 |
| `streamglass.inspector.height` | number | 320 |
| `streamglass.inspector.hidden` | `'1'`/`'0'` | `0` |
| `streamglass.columns.v1` | ordered column ids | `['method','request','time','ssl','device','fields']` |
| `streamglass.columnWidths.v1` | map id → px (48-900) | none |
| `streamglass.sslColumn.v1` | `'shown'` (first-run flag) | |
| `streamglass.fieldsColumn.v1` | `'shown'` (auto-adds Fields column once) | |
| `streamglass.deviceLabels` | map id → `{name,color,icon}` | none |
| `streamglass.palette.recent.v1` | ≤6 command ids | none |
| `streamglass.onboarding.v1` | `'done'` | unseen |
| `streamglass.update.dismissed` | version string | |

- Not persisted: filter text, quick filters, sort, selection, scope and mode, extra conditions, collapsed Domains, filter-bar open state. Saved filters live in the engine (`/api/productivity`).
- Storage events sync theme, sidebar sections and device labels across windows.
- The `theme` is applied as `data-theme` on `<html>`. The root also carries `data-titlebar`, `data-fullscreen` and `data-sidebar-pinned`.

### M. Stale, inconsistent or suspicious items (so you don't port a bug)
1. **Default columns:** `traffic-preferences.mjs:2` (new) is `[method,request,time,ssl,device,fields]`. `App.tsx:124` (catch fallback) and `D:15` say method, request, status, duration. Port the new set.
2. **Sidebar resize range:** drag is 180-420, the keyboard splitter and aria say 160-320.
3. **Toolbar height:** `D:7,15` say 52 and 46. The final CSS is 52 (`style.css:267`).
4. **Sidebar default:** `D:15` says a rail that expands on hover. The code defaults to pinned and expanded (`App.tsx:308`).
5. **Theme switch:** `D:31` says `.theme-transition` for 400ms. The code uses a View Transition at .32s (`App.tsx:299`).
6. **Traffic-light y:** `D:15` says 16,16 in places. Main is 16,20.
7. **Connect Device:** `D:47-49` still describes the old three-step wizard. The working tree is tabbed.
8. **Walkthrough "Change traffic" text** still says Tools has the agent (MCP) server.
9. **Update banner is unreachable:** the update check only runs outside the Tools, aux and detached windows (`App.tsx:140`), but the banner only renders in the Tools window (`App.tsx:523`). Nothing renders it in the main window, so the banner never appears.
10. **Selection fills conflict across files.** The final rules are in `active-states.css`. Traffic rows use `--traffic-selection`. Nav, devices, domains and tools tabs use `--selection`.
11. **Timing waterfall and `th` size:** `D` says 10px column labels. The final size is 11px (`style.css:77`).

I did not read: `McpSettings.css` in full, the JSON viewer's pure helpers beyond `json-viewer.css`, `DailyTools.tsx` and `TestingTools.tsx` bodies beyond labels, `F/CapturePicker.tsx` in full, or `E/preload.cjs`. Anything in the Tools sub-panels beyond labels needs a second pass if you want pixel-level specs there.