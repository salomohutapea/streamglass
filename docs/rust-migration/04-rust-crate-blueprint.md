# Streamglass Rust/GPUI migration: dependency blueprint

The blueprint below resolves and passes the license audit, but nothing was compiled. In a scratch crate I ran `cargo generate-lockfile`, `cargo metadata` and `cargo tree --offline`. I never ran `cargo build`, `check` or `test`, and nothing in the repo was touched. The scratch crate lives outside the repo, and the registry cache under `~/.cargo` now holds the downloaded crates.

Files for the next agents:
- Verified manifest: `/private/tmp/claude-501/-Users-salomohutapea-tvlk-streamglass/11b023cd-0550-488b-be47-d69a0fbb0ae5/scratchpad/blueprint/Cargo.toml`
- Matching lockfile: `/private/tmp/claude-501/-Users-salomohutapea-tvlk-streamglass/11b023cd-0550-488b-be47-d69a0fbb0ae5/scratchpad/blueprint/Cargo.lock`
- Extracted crate sources used for the API checks: `/private/tmp/claude-501/-Users-salomohutapea-tvlk-streamglass/11b023cd-0550-488b-be47-d69a0fbb0ae5/scratchpad/src/`

All crate versions in this report come from the crates.io API and the lockfile.

## 0. Machine check

| Item | Status |
|---|---|
| rustc / cargo | 1.100.0 stable, `aarch64-apple-darwin`. They are in `~/.cargo/bin`, which was not on my default shell PATH. Agents must run `export PATH=$HOME/.cargo/bin:$PATH`. |
| Xcode | 27.2 (`xcode-select -p` = `/Applications/Xcode.app/Contents/Developer`), `clang` present |
| **Metal Toolchain** | **Not installed.** `xcrun metal` fails with "missing Metal Toolchain". `xcodebuild -showComponent metalToolchain` reports "uninstalled". See §1 for why this does not block the build. |
| cmake, protoc, pkg-config | Missing. None of them is needed (see below). |

The resolved graph contains no cmake, no aws-lc, no openssl and no protobuf. The only C builds are `cc`-driven: `libsqlite3-sys` bundled, `rquickjs-sys`, `zstd-sys` and `tree-sitter`. `clang` is enough for all of them.

## 1. GPUI and component stack

**Use `gpui-kit = "=0.12.0"` with the `gpui-pre` backend.** `gpui-kit` is a facade that pins the whole matched set: `gpui-pre =0.3.15` (a Zed snapshot at a36d485), `gpui-base 0.12.0`, `gpui-component 0.12.0` and `gpui-kit-assets 0.12.0`. All are Apache-2.0.

Official `gpui 0.2.2` (October 2025) is not a viable pairing:
- `gpui-component` 0.5.1 is the last release that depends on `gpui ^0.2.2`.
- From 0.6.0 onward it requires `gpui-pre`. 0.12.0 requires `gpui-pre =0.3.15` through `gpui-base`.
- Official `gpui` 0.2.2 also pulls old `cocoa`, `metal 0.29` and `taffy =0.9.0`, and nothing newer builds on it.
- There is no `gpui_platform` crate on crates.io. The platform crate is `gpui-pre-platform`, renamed to `gpui_platform` inside `gpui-kit`.

Dependency spec:
```toml
gpui-kit = { version = "=0.12.0", default-features = false, features = [
  "gpui-pre", "component", "assets",
  "tree-sitter", "tree-sitter-javascript", "tree-sitter-html", "tree-sitter-css" ] }
```
- There is no `tree-sitter-json` feature. JSON highlighting comes with plain `tree-sitter`.
- A lighter alternative is the `syntect` feature, which avoids compiling the tree-sitter C code.
- The crate is `edition = "2024"`.

**How Metal is handled.** `gpui-kit` hard-codes `gpui_platform` with `font-kit`, `wayland` and `runtime_shaders`. With `runtime_shaders`, `gpui-pre-apple/build.rs` stitches the shader source and does not call `xcrun metal` or `metallib`. Shaders are compiled at runtime on first launch. So the missing Metal Toolchain does not block the build, and you cannot turn off `runtime_shaders` through `gpui-kit`. If you wanted precompiled shaders, you would need `xcodebuild -downloadComponent MetalToolchain` (needs your approval) and a direct `gpui-component` plus `gpui-pre-platform` dependency set.

**Entry point:**
```rust
extern crate gpui_kit as gpui; // needed so gpui macro output resolves through the facade
use gpui_kit::{component::*, *};
fn main() {
  gpui_kit::application().with_assets(gpui_kit::assets::Assets).run(|cx| {
    gpui_kit::init(cx);                                  // inits theme, input, table, menu, dialogs, etc.
    gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| cx.new(|cx| MyRoot::new(window, cx)))
      .unwrap();                                         // wraps your view in base::Root (same type as component::Root)
  });
}
```
- Use `gpui_kit::actions!(ns, [A, B])`, not `gpui::actions!`.
- `gpui_kit::component` is `gpui_component`.

**Verified API surface in `gpui_component` 0.12.0.** Paths are relative to `gpui_kit::component::`. I checked every signature below in the source.

- **Root.** `Root` (from `gpui_base`) is re-exported at the top level.
- **Dialogs, sheets, notifications.** `use WindowExt` for all of them:
  - `window.open_dialog(cx, |dialog: Dialog, window, cx| dialog.title("x").content(|c: DialogContent, w, cx| c...).on_ok(..).on_cancel(..).w(px(480.)))`
  - `window.open_alert_dialog(cx, |AlertDialog, ..|)`, `close_dialog`, `close_all_dialogs`
  - `window.open_sheet_at(Placement::Right, cx, |Sheet, ..|)`
  - `window.push_notification(Notification::info("..").title("..").autohide(true), cx)`. The other constructors are `success`, `warning` and `error`.
- **Table.**
  - Implement `trait TableDelegate`. Required methods: `columns_count(&self, &App)`, `rows_count`, `column(col_ix, &App) -> Column` and `render_td(row, col, &mut Window, &mut Context<TableState<Self>>) -> impl IntoElement`.
  - Optional methods: `perform_sort`, `render_tr`, `context_menu(row, PopupMenu, ..)`, `move_column`, `fit_column`, `render_empty`, `cell_label`.
  - Build the state with `cx.new(|cx| TableState::new(delegate, window, cx).col_resizable(true).sortable(true).col_movable(true))`, then render `DataTable::new(&state).stripe(true).bordered(false)`.
  - `Column::new(key, name).sortable().width(px(..)).resizable(true).fixed_left()` and `ColumnSort`.
  - `TableState` methods include `set_selected_row`, `selected_row`, `refresh(cx)` and `scroll_to_row`. It emits `TableEvent`.
- **Code editor.** The input types are now split:
  - `InputState` is single-line, `TextareaState` is multi-line, and `EditorState` is the code editor.
  - The views are `Input::new(&Entity<InputState>)`, `Textarea::new(..)` and `Editor::new(&Entity<EditorState>)`.
  - Build with `EditorState::new(window, cx).language("json").line_number(true).soft_wrap(true).folding(true).searchable(true).default_value(..).placeholder(..)`. The setters are `set_value(..)`, `set_soft_wrap` and `set_highlighter`.
  - View modifiers: `.readonly(bool)`, `.disabled()`, `.h(..)`, `.bordered()`, `.context_menu(..)`.
  - The `InputEvent` event type is exported.
  - The old `InputState::new(..).code_editor("json")` form no longer exists.
- **Diff.**
  - `DiffFile::parse(&unified_patch) -> Result<Vec<DiffFile>, DiffParseError>`, and `DiffFile::with_language(..)`.
  - `DiffState::new(files, cx).with_mode(DiffMode::..).with_context_lines(Some(3))`, then `Diff::new(&state).line_number(true).syntax_highlight(true).soft_wrap(..)`.
  - `DiffState` also has `set_files`, `expand_unchanged`, `set_file_collapsed` and `scroll_to_line`.
  - It takes unified-diff text, so generate the patch with `similar::TextDiff::from_lines(..).unified_diff().to_string()`.
  - Do not use the `similar 2.7` that gpui-component pulls in. Use `similar 3.2.1` directly.
- **Resizable.** `h_resizable("id")` and `v_resizable("id")` return a `ResizablePanelGroup`. Use `.child(resizable_panel().size(px(..)).child(..))`. `ResizableState`, `ResizablePanelEvent` and `resize_handle` are also exported.
- **TabBar.** `TabBar::new("id").underline()`, with `.pill()`, `.segmented()`, `.folder()` and `.outline()` as the other variants. Then `.selected_index(ix).on_click(|ix, window, cx| ..).child(Tab::new().label("x").icon(..).suffix(..)).prefix(..).suffix(..).context_menu(..)`.
- **Tree.**
  - Build the state with `cx.new(|cx| TreeState::new(cx).items(vec![TreeItem::new(id, label).children(..).expanded(true)]))`.
  - Render with `tree(&state, |ix, entry: &TreeEntry, selected: bool, window, cx| -> ListItem {..})`. This is the legacy callback form.
  - The `gpui_base` `Tree::new(&state).item(..)` takes a different callback: `(usize, &TreeEntry, TreeEntryState, &mut Window, &mut App) -> AnyElement`.
  - Methods: `set_items`, `selected_item`, `reveal_item`, `scroll_to_item`. It emits `TreeEvent`.
- **Menus.**
  - `PopupMenu` has an `Entity<PopupMenu>` builder with `.menu("Label", Box::new(Action))`, `.menu_with_check`, `.menu_with_icon`, `.separator()` and `.submenu(..)`. Items are `PopupMenuItem::new(..)`.
  - `ContextMenuExt::context_menu(|menu, window, cx| menu...)` is implemented for any `Stateful` element.
  - `DropdownMenu::dropdown_menu(..)` is for buttons.
  - `AppMenuBar` and `native_menu::NativeMenu` cover native macOS menus.
- **Popover.** `Popover::new("id").trigger(btn).anchor(Anchor::..).content(|state, window, cx| ..).open(bool).on_open_change(..)`.
- **Tooltip.** `Tooltip::new("text").action(&action, None).build(window, cx)`.
- **Scrollbar.** `scroll::Scrollbar::vertical(&scroll_handle)`. Also available: `ScrollbarMode`, `ScrollbarAxis`, and the `scroll::Scrollable` extension for elements.
- **Theme.** `ActiveTheme` gives `cx.theme()` with colors such as `.border`. The mode switches via `Theme::change(ThemeMode::Dark, Some(window), cx)` or `Theme::sync_system_appearance(..)`. A JSON theme schema also exists.
- **Icons.**
  - `gpui_component::IconName` is a bundled Lucide subset of about 106 icons. The full catalog is `gpui_kit::assets::IconName`, paired with `AllAssets`.
  - Use `Icon::new(IconName::Search)`. `with_assets(Assets)` is mandatory or icons render blank.
  - The icon license is ISC (`LICENSE-LUCIDE`).
- **Other helpers.**
  - `h_flex()`, `v_flex()`, `StyledExt` and `Sizable`.
  - `TitleBar` with `TitleBar::title_bar_options()` for a custom macOS title bar.
  - `VirtualList` and `v_virtual_list`. The list module is `list`.
  - The package also ships a `command` palette, `dock`, `sidebar`, `select` and `combobox`.
- **Dialogs and Root.** There is no separate `Modal`. Dialog is the modal.

**App-level pitfalls for GPUI:**
- All GPUI entities are main-thread only and use `Entity<T>`, `Context<T>` and `cx.spawn`. Proxy and tokio work must stay on a tokio runtime on separate threads. Bridge into GPUI with channels plus `cx.spawn` and `entity.update`.
- Keep the inspector read-only, as AGENTS.md requires.
- `Application::with_assets(Assets)` must be called before `.run`.
- For file dialogs, GPUI has `cx.prompt_for_paths` and `cx.prompt_for_new_path`. **Drop `rfd`.**

## 2. Proxy, TLS, HTTP and SSE stack

All versions are the latest stable on crates.io, and all of them resolved together.

| Crate | Version | Features | License |
|---|---|---|---|
| tokio | 1.54.1 | rt-multi-thread, net, io-util, sync, time, macros, signal, fs, process | MIT |
| hyper | 1.13.0 | http1, http2, server, client | MIT |
| hyper-util | 0.1.21 | tokio, server-auto, server-graceful, client-legacy, http1, http2 | MIT |
| http | 1.5.0 | none | MIT OR Apache-2.0 |
| http-body-util | 0.1.5 | none | MIT |
| h2 | 0.4.21 | none | MIT |
| httparse | 1 | none | MIT OR Apache-2.0 |
| rustls | 0.23.46 | default-features=false, ring, std, tls12, logging | Apache-2.0 OR ISC OR MIT |
| tokio-rustls | 0.26.6 | default-features=false, ring, tls12, logging | MIT OR Apache-2.0 |
| rustls-pki-types | 1.16.0 | none | MIT OR Apache-2.0 |
| rustls-pemfile | 2.2.0 | none | Apache-2.0 OR ISC OR MIT |
| rustls-native-certs | 0.8.5 | none | Apache-2.0 OR ISC OR MIT |
| rcgen | 0.14.10 | default-features=false, crypto, pem, ring, **x509-parser** | MIT OR Apache-2.0 |
| time | 0.3.55 | none | MIT OR Apache-2.0 |
| flate2 | 1.1.11 | default (pure-Rust miniz_oxide) | MIT OR Apache-2.0 |
| brotli | 9.1.3 | default | BSD-3-Clause AND MIT |
| zstd | 0.14.5 | default-features=false | BSD-3-Clause (zstd-sys is compiled with `cc`) |
| aes-gcm | 0.11.1 | none | Apache-2.0 OR MIT |
| aes | 0.9.4 | none | MIT OR Apache-2.0 |
| cbc | 0.2.1 | none | MIT OR Apache-2.0 |
| base64 | 0.23.1 | none | MIT OR Apache-2.0 |
| bytes | 1.12.2 | none | MIT |
| tokio-tungstenite | 0.30.0 | default-features=false, handshake | MIT |

Related and extra crates, all permissive: sha2 0.11.3, hmac 0.13.0, subtle 2.6.1, socket2 0.6.5, ipnet 2.12.3, tokio-util 0.7.20, futures-util 0.3.34.

Decisions behind these choices:
- **Crypto provider: `ring` only.** `rustls` and `tokio-rustls` default to `aws_lc_rs`, which needs a C and asm toolchain. Setting `default-features = false` with `ring` avoids it, and it matches rcgen's default. Install one provider only.
- **Drop `webpki-roots`.** It is CDLA-Permissive-2.0, which is not on your strict list. Use `rustls-native-certs` (macOS keychain) for upstream trust.
- **`rcgen` needs the `x509-parser` feature.** Without it `Issuer::from_ca_cert_pem` does not exist, and the old `CertificateParams::from_ca_cert_pem` is gone in 0.14.

**rcgen 0.14 leaf-signing API** (verified in `examples/sign-leaf-with-ca.rs` and `lib.rs`):
```rust
let ca_key = rcgen::KeyPair::from_pem(&ca_key_pem)?;                 // persisted CA key
let issuer = rcgen::Issuer::from_ca_cert_pem(&ca_cert_pem, ca_key)?; // Issuer<'static, KeyPair>
let mut p = rcgen::CertificateParams::new(vec![host.to_string()])?;  // IP strings become SanType::IpAddress automatically
p.distinguished_name.push(rcgen::DnType::CommonName, host);
p.use_authority_key_identifier_extension = true;
p.key_usages.push(rcgen::KeyUsagePurpose::DigitalSignature);
p.extended_key_usages.push(rcgen::ExtendedKeyUsagePurpose::ServerAuth);
p.not_before = ..; p.not_after = ..;                                 // time::OffsetDateTime
p.serial_number = Some(rcgen::SerialNumber::from(u64));
let leaf_key = rcgen::KeyPair::generate()?;                          // ECDSA P-256
let leaf = p.signed_by(&leaf_key, &issuer)?;                         // leaf.der() / leaf.pem(); leaf_key.serialize_der()
```
- A new CA is `params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained)` plus `params.self_signed(&key)`, then `Issuer::new(params, key)`.
- With `ring`, rcgen cannot generate RSA keys. It can load PKCS#8 RSA CA keys through `from_pkcs8_pem_and_sign_algo`.
- Feed the leaf into rustls with `PrivateKeyDer::try_from(leaf_key.serialize_der())` and a `CertifiedKey` in a resolver. Cache leaves per host.

**Pitfalls for parity with the current mitmproxy 12.2.3 backend:**
1. **HTTP/1 wire fidelity.** hyper's `HeaderMap` does not preserve header order across names. Use `http1::Builder::preserve_header_case(true)` at minimum. If you need exact order or raw bytes, parse HTTP/1 with `httparse` yourself and use hyper or h2 for HTTP/2 only. I included `httparse` in the blueprint for this.
2. **WebSockets.** `tungstenite` has no permessage-deflate. Strip `Sec-WebSocket-Extensions` on the client handshake, or you cannot decode or relay frames the way mitmproxy does. Use `handshake` only, because we do TLS ourselves.
3. **SSE.** Stream bodies with `http_body_util::StreamBody` and never collect them. Set TCP_NODELAY. Capture retention limits must not truncate forwarded data (AGENTS.md).
4. **ALPN and CONNECT.** Use `hyper_util::server::conn::auto::Builder` for h1/h2 sniffing, and `hyper::upgrade::on` for CONNECT and Upgrade tunnels.
5. **`hudsucker` 0.25.0 (MIT OR Apache-2.0)** is an existing Rust MITM crate. I would not use it, because 1:1 interception hooks need custom control.

## 3. API, storage, QuickJS and MCP

| Crate | Version | Features and notes | License |
|---|---|---|---|
| axum | 0.8.9 | default-features=false, http1, http2, json, query, tokio, tracing, matched-path, original-uri, ws | MIT |
| tower-http | 0.7.1 | cors, limit, trace, timeout | MIT |
| rusqlite | 0.43.0 | default-features=false, bundled, cache. Do not use the default (`ffi-sqlite-wasm-rs`). | MIT |
| rquickjs | 0.15.0 | default-features=false, std, loader, futures (optional: `array-buffer`, `bindgen`) | MIT |
| rmcp | 3.12.0 | default-features=false, server, transport-streamable-http-server | Apache-2.0 |
| serde / serde_json | 1.0.229 / 1.0.154 | derive / preserve_order | MIT OR Apache-2.0 |
| uuid | 1.29.3 | v4, v7, serde | Apache-2.0 OR MIT |
| chrono | 0.4.45 | default-features=false, std, clock, serde | MIT OR Apache-2.0 |
| glob / regex | 0.3.4 / 1.13.2 | none | MIT OR Apache-2.0 |
| similar | 3.2.1 | none | Apache-2.0 |
| qrcode | 0.15.0 | default-features=false (add `image` only if you render to a bitmap) | MIT OR Apache-2.0 |
| image | 0.25.10 | default-features=false, png, jpeg, gif, webp | MIT OR Apache-2.0 |
| tracing / tracing-subscriber | 0.1.44 / 0.3.23 | env-filter, fmt | MIT |
| thiserror / anyhow | 2.0.21 / 1.0.105 | none | MIT OR Apache-2.0 |
| rand | 0.10.4 | none | MIT OR Apache-2.0 |
| parking_lot | 0.13.0 | none (MSRV 1.95) | MIT OR Apache-2.0 |

**rquickjs on macOS arm64.**
- `rquickjs-sys` ships prebuilt bindings for `aarch64-apple-darwin`, so no bindgen is needed. It compiles the bundled engine with `cc`.
- The vendored engine is QuickJS-ng (CMakeLists, `QJS_VERSION` 0.18.0). The current app uses `quickjs-emscripten` 0.32.0 inside a node worker, so semantics should stay close.
- Runtime APIs, all verified in `rquickjs-core 0.15.0`:
  - `Runtime::new()`
  - `set_memory_limit(usize)`
  - `set_max_stack_size(usize)` (default 256 KiB)
  - `set_interrupt_handler(Option<InterruptHandler>)`, where returning true raises an uncatchable exception
  - `set_gc_threshold`, `run_gc`, `memory_usage`, `is_job_pending`
  - `set_host_promise_rejection_tracker`
- `set_memory_limit` is a no-op if you enable `rust-alloc` or `allocator`. Do not enable them.
- Use a deadline-based interrupt handler plus a dedicated thread per script, mirroring the current `script-worker`.

**MCP recommendation: rmcp 3.12.0 with a hand-written `ServerHandler`, mounted in axum.**
- The current server uses the official TypeScript SDK 1.32.1 over Streamable HTTP with stateful `Mcp-Session-Id` sessions, bound to 127.0.0.1, with about 85 tools declared through zod.
- `StreamableHttpService::new(|| Ok(handler), Arc::new(LocalSessionManager::default()), StreamableHttpServerConfig{ legacy_session_mode: true, allowed_hosts, allowed_origins, sse_keep_alive, .. })` can be mounted with `axum::Router::nest_service("/mcp", svc)`.
- `legacy_session_mode: true` gives the stateful sessions that match today. The new `2026-07-28` protocol version is session-less by design.
- Implement `ServerHandler::{get_info, list_tools, call_tool}` against a static tool table with raw JSON Schemas. Skip the `#[tool]` macro, so descriptions and schemas stay exactly as they are today.
- rmcp's default Host validation (loopback only) and Origin allow-list line up with the current security posture.
- Risks:
  - rmcp is a young 3.x crate with churn, so pin `=3.12.0`.
  - The current server adds a per-session pending-request cap and duplicate-request-id rejection. That would need a tower layer or handler wrapper in rmcp.
- **Fallback:** a hand-rolled axum JSON-RPC handler. It is about 400 lines (initialize, ping, tools/list, tools/call, SSE GET, DELETE) and gives full control. Choose it if the cap and duplicate-id rejection cannot be done cleanly in rmcp.

## 4. Workspace, build and linking pitfalls on Apple Silicon

- **Edition and MSRV.** Edition 2024. Highest crate MSRV is 1.95 (parking_lot), then `rfd` 1.92 (dropped). Rust 1.100 is fine.
- **Workspace.** I recommend a single workspace with `resolver = "3"` and a committed `Cargo.lock`. Split `sg-engine` (proxy, rules, storage, scripts, MCP) from `sg-ui` (GPUI), so tokio code never depends on GPUI. Use `=0.12.0` and `=0.3.15` pins for the gpui family.
- **`build.rs`.** None needed in the app. `gpui-pre-apple/build.rs` generates `scene.h` with `cbindgen`, a build-dependency only (MPL-2.0, not linked). Its `vendor/gpui` directory means it does not need Zed checkouts.
- **System frameworks.** Linking goes through `objc2-*` crates and `#[link]` attributes: AppKit, Metal, QuartzCore, CoreText, CoreVideo, UniformTypeIdentifiers and UserNotifications. No manual `-framework` flags are needed. Apple Silicon only is fine.
- **Packaging.** Needs `.app` bundling with an Info.plist, ad-hoc codesign (the repo already has `scripts/adhoc-sign.cjs` to port), and an entitlement for network client/server. The cargo-bundle or cargo-packager choice is open.
- **Release profile.** Use `lto = "thin"`, `codegen-units = 1`, `strip = true`. gpui-component's table benchmark assumes optimized builds, so debug profile performance will be poor for large captures.
- **Duplicate crates in the tree.** `tokio-tungstenite` 0.29 (via axum's `ws`) and 0.30, `similar` 2.7 and 3.2, `dirs` 5 and 6, `objc2` 0.5 and 0.6. They are harmless but increase compile time. Drop the axum `ws` feature if you do not need WebSocket endpoints in the API.
- **Build size.** The graph is about 583 packages for darwin, with 655 unique runtime entries, so the first compile is long.
- **UI to engine threading.** GPUI's executor and tokio must be separate. Run tokio on a background thread pool and talk to the UI through channels, because GPUI views are not `Send`.

## 5. License audit

I checked every one of the 583 packages that resolve for aarch64-apple-darwin (`cargo metadata --filter-platform`). There is **no GPL, LGPL or AGPL anywhere**. Items outside your exact list (MIT, Apache-2.0, BSD, ISC, Zlib):

| Crate | License | Pulled in by | Note |
|---|---|---|---|
| cbindgen 0.28.0 | MPL-2.0 | gpui-pre-apple (build-dependency) | Build-time only. `cargo tree -e normal` shows it is not in the runtime graph. |
| option-ext 0.2.0 | MPL-2.0 | `zed-font-kit` → `dirs` 5 → `dirs-sys` 0.4.1 | Linked at runtime. File-level weak copyleft: unmodified use needs only license notices. Forced by `gpui-kit`'s hardcoded `font-kit`. |
| notify 9.0.0 | CC0-1.0 | gpui-component | Public-domain dedication. Not removable. |
| xxhash-rust 0.8.21 | BSL-1.0 | notify | Boost license. |
| enum-iterator 2.3.0 and -derive | 0BSD | gpui-component | Permissive. |
| imgref 1.12.3 | CC0-1.0 OR Apache-2.0 | `image`'s AVIF path (ravif, rav1e BSD-2-Clause) | Dual-licensed, so choose Apache-2.0. |
| ring 0.17.14 | Apache-2.0 AND ISC | rustls and rcgen | Permissive. |

Everything else is MIT, Apache-2.0, BSD, ISC, Zlib, Unicode-3.0 or Unlicense-OR-MIT dual. webpki-roots (CDLA-Permissive-2.0) is excluded from the blueprint.

Your call: if "strictly permissive" must exclude MPL-2.0, `option-ext` is the only runtime blocker, and it comes in through `gpui-pre-apple`'s `zed-font-kit` with no feature switch. Avoiding it would mean a `[patch]` for `dirs`, or a fork of `gpui-pre-apple`. If MPL file-level obligations and CC0, BSL and 0BSD are acceptable, there is nothing to do except ship a third-party notices file.

## 6. Verification limits

- Nothing has been compiled or linked. The resolution check proves the versions and features fit together. It does not prove GPUI renders, or that `runtime_shaders` shader compilation succeeds on Xcode 27.2.
- API signatures come from reading the 0.12.0 sources. Treat `gpui-kit`'s docs and `tests/` as the first stop when a signature differs.
- The first real `cargo build` (needs your authorization per AGENTS.md) is the real test of the GPUI and Xcode 27 combination.