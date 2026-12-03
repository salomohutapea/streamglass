# Streamglass Rust + GPUI migration: parity verification

> **Canonical handoff**: See [`MIGRATION_STATUS.md`](MIGRATION_STATUS.md) for the full chronological log (Phases 1–8), Electron <-> Rust interoperability matrix, unverified/missing items, and technical trade-offs.

## Monorepo verification on macOS Apple Silicon

On 2026-12-03, the Rust and Electron implementations were verified from the same checkout at workspace version `1.1.5`.

| Check | Result |
| --- | --- |
| `cargo fmt --all -- --check` and `cargo check --locked --workspace --all-targets --all-features` | Passed |
| `cargo clippy --locked --workspace --all-targets --all-features` | Completed with warnings |
| `cargo test --locked --workspace --all-features --no-fail-fast -- --test-threads=1` | 755 passed, including four performance workloads |
| GPUI off-screen screenshot example | 73 scenes rendered successfully |
| Electron typecheck, UI build, and tests | 241 JavaScript tests, 313 Python tests, and 6 desktop tests passed. Desktop ran with `STREAMGLASS_BACKGROUND=1`. |
| Rust release build and bundle | Built the arm64 `target/bundle/Streamglass.app`. The bundled binary reported `1.1.5`, strict ad-hoc signature verification passed, and the release ZIP matched `SHA256SUMS.txt`. |

The GitHub Actions release workflows and the Linux and Windows CI jobs were checked as configuration. Device setup and operating-system proxy changes were covered by synthetic fixtures and command mocks.

The logo update followed the verification run above. The Rust and Electron PNG and ICNS files matched byte for byte, and Rust formatting and icon-generator syntax checks passed.

## Original Rust worktree verification

Date: 2026-12-03. Worktree: `/Users/salomohutapea/tvlk/streamglass-rust`, branch `feature/flight/rust-gpui-migration`, base `aa74145`, crate version `1.1.5`. Toolchain: rustc/cargo 1.100.0 (`rust-toolchain.toml`), `aarch64-apple-darwin`, macOS 27.2 host.

> **Important (Phase 8 `1.1.5` parity port — not yet built or executed)**: The `677` / `728` test runs, `43 MB` `1.1.4` release binary, `Streamglass.app` bundle, and bidirectional round-trips documented in §1 and §4 were executed **before** the Phase 8 parity additions (`exportIncludeMetadata`, `.sgrules` share/import/drag-drop, `diagnose_connection` + scoped `list_captures` + `initialize` instructions, iOS simulator reboot, macOS `PowerWakeMonitor`, body-first inspector ordering, `scripts/enable-mac-proxy.sh`, version bump to `1.1.5`). Per [`AGENTS.md`](../../AGENTS.md), no `cargo check`, `cargo test`, `cargo build`, or packaging commands were run after the Phase 8 edits; Phase 8 changes were reviewed statically only.

What is *not* proven by this report: Phase 8 runtime compilation/test execution (pending user authorization to run `cargo`), and anything that needs a live interactive macOS GUI session or real devices (Metal window rendering, VoiceOver, CJK IME, real `networksetup`/Keychain/`adb`/`simctl`, live Gatekeeper UX). Performance benchmarks in [§6](#6-performance-measured-step-3-baseline) were measured at Step 3 before Phase 4–8 additions. See [§9 Remaining manual checks](#9-remaining-manual-checks-and-known-gaps).

## 1. Verification commands and results (historical pre-Phase 8 baseline + Phase 8 static checks)

All commands ran inside `/Users/salomohutapea/tvlk/streamglass-rust` with `export PATH="$HOME/.cargo/bin:$PATH"`.

| # | Command | Result |
|---|---|---|
| 1 | `cargo check --workspace --tests --all-targets` (cold check after all Phase 1–5 Rust edits) | OK, 0 warnings, 0 errors |
| 2 | `cargo test --workspace` (latest run after all Rust edits) | exit 0; **677 passed, 0 failed, 0 ignored**, 0 warnings |
| 3 | `cargo test -p streamglass-app --test perf_parity -- --nocapture` *(Step 3)* | 4 passed (Step 3 numbers in [§6](#6-performance-measured-step-3-baseline)) |
| 4 | `cargo test --release -p streamglass-app --test perf_parity -- --nocapture --test-threads=1` *(Step 3)* | 4 passed (Step 3 optimized-profile numbers) |
| 5 | `cargo build --release -p streamglass-app` | OK, 0 warnings; latest binary SHA-256 `03f7dec0c753771e710f503de0c8083b46bbb53028ab3925df02f8dfa4111f16` (Step 3 cold timing was 7m 14s) |
| 6 | `ls -lh target/release/streamglass && ./target/release/streamglass --version` | 43 MB (45,135,904 bytes), `streamglass 1.1.4` |
| 7 | `./scripts/bundle-macos-rust.sh` + `codesign --verify --deep --strict --verbose=2 target/bundle/Streamglass.app` | Built `target/bundle/Streamglass.app` (`dev.streamglass.desktop`, ad-hoc signed `-`), `valid on disk`, `satisfies its Designated Requirement` |
| 8 | Synthetic bidirectional Electron <-> Rust round-trips (Direction A & Direction B against bundled `Streamglass.app/Contents/MacOS/streamglass` using throwaway temp dirs) | **PASS** (both directions pass Python `Service` validators + `CertStore.from_store` leaf minting; see [§4](#4-release-binary-and-macos-bundle)) |

### Test counts per crate (`cargo test --workspace`)

| Crate | Unit tests | Integration tests | Total |
|---|---:|---|---:|
| `streamglass-core` | 43 | `parity_suite` 188 | **231** |
| `streamglass-scripts` | 1 | `scripts` 15 | **16** |
| `streamglass-proxy` | 3 | `proxy_deep_parity` 8, `proxy_integration` 7 | **18** |
| `streamglass-api` | 0 | `api_exhaustive_routes` 7, `api_parity` 6 | **13** |
| `streamglass-mcp` | 0 | `mcp_all_75_tools` 2, `mcp_parity` 11 | **13** |
| `streamglass-platform` | 0 | `applications_test` 21, `device_setup_test` 29, `devices_test` 38, `setup_site_test` 13, `workspaces_updater_lock_test` 12 | **113** |
| `streamglass-ui` | 211 | `ui_parity` 53 | **264** |
| `streamglass-app` | 1 | `headless_e2e` 4, `perf_parity` 4 | **9** |
| Doc-tests (8 crates) | | 0 each | 0 |
| **Total** | | | **677** |

## 2. Crate-by-crate file and LOC inventory

Counts are lines of `.rs` (`wc -l` / `find crates -name '*.rs'`) after Phase 8 edits. Current workspace total: **137 Rust files, 116,993 lines** (0 `TODO`/`FIXME`/`unimplemented!` markers).

| Crate | Files | Total LOC |
|---|---:|---:|
| `streamglass-core` | 17 | 22,194 |
| `streamglass-ui` | 60 | 45,977 |
| `streamglass-platform` | 18 | 13,709 |
| `streamglass-proxy` | 12 | 11,595 |
| `streamglass-mcp` | 9 | 10,627 |
| `streamglass-api` | 11 | 6,355 |
| `streamglass-app` | 6 | 4,944 |
| `streamglass-scripts` | 4 | 1,592 |

## 3. 1-to-1 parity matrix

"Evidence" names the automated test(s) that exercise the row. A row marked **(manual)** cannot be proven headlessly and is listed again in §9.

### 3.1 `streamglass-core` (231 tests)

| Area | Parity target | Evidence |
|---|---|---|
| Models and validation | serde shapes keep unknown keys (`Rule.extra`), validation rejects what Python rejected; bidirectional SQLite config + `inspectedStorageMiB`/`inspectedStorageMib` alias & WAL checkpoint | `validation_defaults_and_rejections`, `unknown_rule_keys_are_rejected_like_python`, `persistence_revision_and_legacy_config`, `electron_rust_bidirectional_sqlite_config_roundtrip` |
| SQLite WAL storage | append-only `events` table, record row not rewritten per SSE event, reload restores events and sizes | `events_append_without_rewriting_the_record_row`, `reload_restores_events_and_sizes`, `eviction_and_delete_remove_event_rows`, `discard_captures_empties_memory_and_database_but_keeps_settings` |
| Retention and eviction | allowlisted domains exempt and separately budgeted; pins survive eviction and restart | `allowlisted_domains_are_exempt_from_eviction`, `other_domains_are_still_capped_oldest_first`, `allowlisted_domains_have_their_own_bounded_budget`, `pin_survives_automatic_eviction_and_restart` |
| Archives v1/v2 | v1 = export-all JSON (`storage.rs` writes `version: 1`); v2 = saved-session archives (`version == 2` check on import). v2 CRUD, export/import and validation; saved archives are immutable; raw base64 restored | `archives_v2_crud_export_import_and_validation` (lib unit test), `archive_save_requires_records_and_is_immutable`, `exports_restore_raw_base64`, and the API export/import tests in §3.4 |
| Rules precedence | block > map local > map remote > rewrite; disabled or paused rules never apply; paused flows stay pass-through after resume | `block_responds_without_upstream_and_has_precedence_over_map_local`, `map_local_precedes_remote_and_rewrite_request_and_pause_passes_through`, `rules_do_not_match_or_apply_when_disabled_or_paused`, `flows_started_while_paused_stay_passthrough_after_resume`, `pause_restores_the_original_request_and_drops_unsent_local_response` |
| Rewrite and map | headers/status/body rewrite, bounded decompression, no rewrite of SSE/streamed/oversized bodies, map-remote path rules | `rewrite_request_and_response_headers_status_and_body`, `body_rewrite_skips_sse_streamed_binary_and_oversized_bodies_without_truncating`, `body_rewrite_decodes_compressed_bodies_with_a_bound`, `map_remote_*`, `remap_path_matches_python_remap_path` |
| Revisions and CAS | stale or missing revisions preserve the newer config; workspace loads invalidate drafts | `missing_and_stale_revision_*`, `revision_survives_restart_and_tracks_folder_rule_changes`, `workspace_load_invalidates_stale_traffic_tools_draft` |
| Search and LRU | scoped search, bounded LRU separate from the row cache | `full_cache_is_a_bounded_lru_and_separate_from_the_row_cache`, `unchanged_revision_reuses_cached_results` |
| Codecs | base64/AES/custom-js profiles, keys excluded from exports, session keys preserved | `codecs_exclude_keys_and_preserve_session_keys`, `round_trip_and_validation_before_apply` |
| Custom fields | 16,384-char script limit, locations, bounded/limited merged values, scripted fields publish display values only | `script_field_limit_is_16384_characters_and_empty_is_allowed`, `scripted_field_failures_never_expose_raw_inputs`, `merged_cap_marks_limited_and_full_mode_keeps_long_values`, and the other `*_fields_*` tests |
| Scenarios, assertions, journeys, productivity | assertions never pass on incomplete retention; journeys, saved filters and annotations; productivity revision conflicts | `incomplete_retention_never_passes_missing_assertions`, `assertions_deadline_duplicate_terminal_and_incomplete_unknown`, `journeys_saved_filters_and_annotations`, `productivity_put_clears_full_cache_and_revision_conflicts` |
| SSE parser/decoder | UTF-8/CRLF splitting, BOM/comments, incomplete frames never dispatched, bounded brotli/gzip/deflate, oversized events refused, injection rejected | `split_utf8_crlf_and_multiple_events`, `incomplete_eof_does_not_dispatch`, `brotli_output_per_step_is_bounded`, `oversized_event_rejected`, `injection_rejected`, `huge_retry_is_opaque_metadata_and_does_not_break_forwarding` |
| Timings | connect/TLS/request/server/download/paused breakdown, breakpoint time is not server time, gap stats equal Python | `breakdown_from_epoch_seconds`, `breakpoint_time_is_not_server_time`, `gap_stats_match_python`, `running_gap_stats_match_sorted_stats` |
| LAN guard | off by default; **24 h approval TTL** persisted and restartable; 32-request bound; private/own-address and DNS-rebinding refusal | `approval_expires_after_24_hours_and_persists`, `device_requests_are_bounded_to_32`, `lan_device_cannot_reach_private_or_own_addresses`, `connected_peer_is_checked_again_against_dns_rebinding`, `revocation_expiry_and_device_removal_close_active_clients` |
| HMAC approval stamps and canonical JSON | Python-compatible `json.dumps` canonicalization (including float repr), tamper rejection | `canonical_python_json_matches_python_dumps`, `canonical_python_json_floats_match_python_repr`, `stamp_round_trip_and_tamper_rejection`, `event_and_response_approvals` |
| Token/origin/host security | token and origin checked before state; exact host required; query tokens rejected | `token_and_origin_are_checked_before_state_and_mutation`, `exact_host_required_even_with_valid_token`, `query_tokens_and_dev_origins_rejected_by_default` |

### 3.2 `streamglass-scripts` (16 tests)

| Limit / behaviour | Evidence |
|---|---|
| QuickJS sandbox: no host/runtime APIs, no `process`/`require` | `sandbox_isolation_blocks_all_host_and_runtime_apis`, `guest_has_no_node_process_or_require` |
| 32 MiB memory, stack overflow, uncatchable interrupt and microtask loops terminated cleanly | `memory_bomb_and_stack_overflow_are_rejected_cleanly`, `uncatchable_interrupt_and_microtask_loop_are_terminated`, `infinite_hook_is_terminated` |
| 750 ms hook wall timeout, payload caps, syntax errors | `wall_timeout_payload_size_caps_and_syntax_error_handling` |
| 512 KiB input and 8 MiB output caps | `input_validation_caps_are_enforced`, `output_cap_over_8_mib_is_rejected_cleanly` |
| 4 concurrent script slots + serial `onCustomField` lane with 1.5 s/2 s timeouts | `concurrency_cap_of_4_scripts_and_serial_custom_field_lane`, `serial_custom_field_lane_rejects_concurrent_try_execute_and_enforces_2s_timeout`, `custom_field_hook_transforms_display_values_in_existing_sandbox` |
| Console capture bounds, custom codec encode/decode parity | `console_capture_supports_log_warn_error_and_enforces_bounds`, `custom_codec_encode_and_decode_parity` |

### 3.3 `streamglass-proxy` (18 tests)

| Feature | Evidence |
|---|---|
| HTTP/1.1 and H2 MITM with stream-reset isolation | `h2_mitm_multiplexing_incremental_sse_and_stream_reset_isolation`, `h2_duplicate_host_rejected_before_origin_and_untrusted_upstream_502` |
| TLS failure classification, pinning, opaque tunnels | `tls_failure_classifier_covers_all_reference_cases`, `tls_failure_end_to_end_tunnel_attach_pinning_protocol_paused_and_close_after_handshake`, `https_allowlisted_mitm_vs_opaque_tunnel_and_tls_failures` |
| CA persisted `0600`, DNS+IP SANs, PKCS#1 RSA CA import via PKCS#8 wrapping | `ca_load_or_generate_persists_0600_and_signs_dns_and_ip_sans`, `ca_loads_mitmproxy_pkcs1_rsa_ca_and_signs_leaf`, `der_tlv_encodes_short_and_long_lengths`, `wrap_rsa_pkcs1_as_pkcs8_builds_private_key_info_header` |
| Device routing, Android alias, late attribution | `device_routing_android_alias_late_attribution_and_device_identity` |
| Incremental gzipped SSE, edit, never truncates | `streaming_gzipped_sse_incremental_edit_and_never_truncates` |
| >8 MiB streaming preview, breakpoint on large bodies, 413 for oversized uploads | `large_body_streaming_preview_breakpoint_and_oversized_upload_413` |
| Gates (request/response/event), edited resume, pause restoration | `breakpoint_gate_resolve_edited_response_and_pause_restoration` |
| Network Conditioner delay/throttle, immediate cancel on pause | `network_conditioner_delay_throttle_and_immediate_pause_cancel` |
| Replay/repeat jobs, cancellation, LAN device closure | `replay_repeat_job_cancellation_and_lan_device_closure` |
| Lifecycle: occupied ports, wake, drain, pause with SSE and map-local discard | `proxy_lifecycle_ports_occupied_wake_drain_pause_sse_and_map_local_discard` |
| Rule precedence at the proxy | `plain_http_capture_and_block_map_local_map_remote_rewrite_precedence` |

### 3.4 `streamglass-api` (13 tests)

| Feature | Evidence |
|---|---|
| **69 `(Method, Path)` handlers** in `build_router` (29 GET, 23 POST, 8 PUT, 6 DELETE, 3 PATCH, including Phase 8 `POST /api/rules/import`), counted statically from `crates/streamglass-api/src/lib.rs`. Pre-Phase 8 exhaustive suite passed; Phase 8 `exportIncludeMetadata` & `/api/rules/import` test added in `api_exhaustive_routes` (unrun). There is no literal `== 69` assertion in code (see gap G4). | `api_exhaustive_routes` (8, unrun after Phase 8), `api_parity` (6) |
| Bearer-only `/api/ws`, query tokens rejected, host/origin matrix | `security_host_origin_bearer_and_ws_query_rejection`, `websocket_coalescing_and_4096_byte_message_cap` |
| `ETag`/`If-None-Match` 304, `since` deltas, `compact=1&afterEvent=N` | `state_etag_304_since_delta_compact_records_and_websocket`, `state_etag_if_none_match_and_router_fallbacks` |
| Settings/MCP/TLS baseline conflict, wake, lifecycle; stale-revision (CAS) writes are covered in core (§3.1) and through the rules/folders/tools route tests | `settings_mcp_tls_baseline_conflict_wake_and_lifecycle`, `delete_by_device_rules_folders_traffic_tools_search_fields_sessions_and_lan` |
| HMAC two-step pending approvals, decode, live gate flow | `pending_hmac_approval_two_step_and_live_gate_flow`, `pending_decode_approval_and_resolve_parity` |
| Sessions import/export with lock and size cap | `sessions_import_concurrent_lock_size_cap_and_export_delete_lock` |
| Exports, scripted fields, folders cascade, workspaces, codecs, scenarios, replay jobs | `export_record_all_formats_export_all_and_record_subroutes`, `scripted_custom_fields_endpoint_and_errors`, `folders_cascade_workspaces_codecs_decode_sessions_scenarios_and_replay_jobs`, `remaining_routes_lifecycle_proxy_replay_jobs_tools_and_error_contracts` |

### 3.5 `streamglass-mcp` (13 tests)

| Feature | Evidence |
|---|---|
| Exactly **76 tools** (with workspaces) and **73** (without), over real Streamable HTTP (Phase 8 added `diagnose_connection`, `host`/`since` `list_captures` scoping, `initialize` instructions, and `export_capture` body-only JSON export; unrun after Phase 8) | `tools_list_exact_75_and_72_over_real_http`, `exercise_all_75_tools_over_real_http` |
| Session bounds, pending cap, duplicate request IDs, host/origin/auth matrix | `server_auth_host_origin_matrix_and_session_bounds`, `server_tools_list_sse_notifications_pending_cap_and_duplicate_id` |
| Per-change approvals for traffic rules and group toggles | `traffic_rules_group_toggles_and_per_change_approvals`, `interactive_approval_generation_guard_and_timeout` |
| HMAC two-step `resolve_pending`, JS rules serialization | `resolve_pending_hmac_two_step_with_live_gate`, `js_rules_serialization_order_preservation_and_resolve_pending_hmac` |
| Cursor `watch_sse_events`, SSE diagnostics, pagination, redaction, export | `pagination_redaction_timing_sse_diagnostics_and_export` |
| TLS unlock: broad patterns rejected, CAS, deny-all | `tls_unlock_broad_pattern_rejection_cas_and_deny_all` |
| Config defaults, permissions, token rotation | `config_defaults_permissions_persistence_rotation_and_validation` |

### 3.6 `streamglass-platform` (113 tests; every command goes through `MockCommandRunner`, no live system changes)

| Feature | Evidence |
|---|---|
| macOS network services, proxy snapshot/restore journal, monitor intent, administrator prompts | `devices_test` (38): `enabling_changes_only_chosen_service_and_restores_original_proxy_settings`, `legacy_snapshots_migrate_only_when_system_still_points_to_streamglass`, `automatic_monitor_follows_wifi_to_ethernet_without_device_inventory_or_restart`, `disable_retries_every_saved_network_after_fail`, `macos_rust_os_constant_is_accepted_as_macos_platform`, … |
| Keychain/certificate trust status | `mac_certificate_status_matches_active_ca_and_distinguishes_trust_rejection`, `single_simulator_action_trusts_user_and_sim_certs_and_persists_monitoring` |
| iOS Simulator setup | `simulator_setup_*`, `simulator_connect_uses_keychain_and_existing_mac_proxy_path` |
| Android emulator/device setup, adb reverse, system CA, revert/reapply, reboot handling | `device_setup_test` (29): `connect_and_revert_command_sequence_for_all_fixtures`, `system_ca_script_validates_hash_and_api_34_restores_namespace_mounts`, `revert_all_*`, `reboot_reapply_waits_for_boot_completion_and_retries_failed_connect`, … |
| ADB wireless pairing via mDNS | `adb_pairing_pairs_and_connects_matching_mdns_host`, `mdns_parser_filters_unrelated_services_and_unsafe_endpoints`, `wireless_debugging_endpoints_expose_lan_address` |
| Phone setup site (PEM/DER/mobileconfig/PAC, QR, GET/HEAD only, never a private key) | `setup_site_test` (13): `never_serves_a_private_key`, `allows_only_get_and_head_and_rejects_traversal_and_unknown_paths`, `qr_matrix_and_svg_generation`, … |
| App attribution (lsof tuples, simulator/emulator relays, icons with deadlines) | `applications_test` (21, including `macos_rust_os_constant_resolves_local_app`) |
| Workspaces, updater (cached, 10-minute retry), instance lock | `workspaces_updater_lock_test` (12) |

### 3.7 `streamglass-ui` (264 tests: 211 unit + 53 integration)

GPUI + `gpui-kit =0.12.0`, 9 `WindowKind` variants (up to `MAX_OPEN_WINDOWS = 8`), read-only five-tab inspector, virtualized traffic table, editors, Tools, Settings, Connect Device, overlays (rebuilt 5-slide animated Welcome Tour, Lucide icons, `14.5px` rem component scale), shortcuts, light/dark theme, 18 persisted preferences + bidirectional `ui-zoom.json` sync (`ui_zoom_syncs_bidirectionally_with_electron_file`), keyed-codec bridge hooks.

| Requirement from the Step 3 brief | New `ui_parity.rs` test(s) |
|---|---|
| Read-only inspector invariant | `inspector_sources_never_call_rule_gate_or_traffic_tool_mutations` (source scan: no rule/gate/tool/delete/pin/annotate bridge calls, at least one `readonly(true)` pane), `breakpoint_and_script_editing_lives_only_in_editor_windows` |
| 5 tabs, `BodyMode` | `inspector_has_exactly_five_tabs_in_menu_order`, `inspector_body_mode_defaults_to_structured_and_gate_editor_defaults_to_raw` |
| `RequestStructure` | `request_structure_parses_query_cookies_and_form_bodies` |
| `TimingWaterfall` | `timing_waterfall_segments_are_proportional_and_skip_invalid_values` |
| `PreparedJson` lossless formatting | `prepared_json_formats_with_two_space_indent_and_is_lossless` (big ints, `1.10`, `1E+3`, escapes survive; idempotent), `prepared_json_passes_invalid_and_empty_bodies_through`, `large_bodies_page_by_chars_or_lines` |
| SSE `PAGE = 500` | `sse_pagination_matches_the_renderer_constants` (also `PREVIEW` 600, `LATEST` 100) |
| Column defaults `["method","request","time","ssl","device","fields"]` | `default_columns_and_widths_match_the_electron_defaults` |
| Column resize clamp `48..=900`, request-column fill and 320 floor | `column_resize_clamps_to_48_900`, `request_column_fills_the_remaining_width_with_a_320_floor` |
| Reorder, toggle, header drop side | `column_reorder_toggle_and_header_drop_side` |
| Stable sort, missing values last, no unsorted state | `sorting_is_stable_with_missing_values_last_and_no_unsorted_state` |
| ID-based range/toggle multi-select, survives snapshot shifts and pruning | `id_based_range_toggle_and_keyboard_selection`, `selection_follows_record_ids_across_snapshots`, `delete_hides_rows_with_undo_and_commits_on_the_next_delete` |
| cURL builder | `curl_builder_quotes_and_omits_get_flag` |
| `PausedModel` draft preservation across gate switches and disconnects | `paused_drafts_survive_gate_switches_and_disconnects` |
| Stage edits (request, response, event) | `paused_stage_edits_build_validated_resolutions`, `paused_resolve_goes_through_the_bridge_and_selects_the_next_gate` |
| `can_close_without_prompt` close guard | `paused_close_guard_blocks_only_while_traffic_is_held` |
| Non-focus-stealing breakpoint arrivals | `gate_arrivals_open_the_breakpoints_window_without_stealing_focus`, and the `focus: false` assertions in `window_registry_enforces_singletons_and_the_eight_window_cap` |
| `rule_tree` nesting, reorder, move, drop zones, cascade, lift-on-delete, duplicate | `rule_tree_nests_folders_first_with_counts_and_check_states`, `rule_tree_reorder_move_and_drop_placements`, `rule_tree_cascade_lift_on_delete_and_duplicate` |
| `RuleEditorModel` `409` revision conflict (keep local and reload paths) | `rule_editor_keeps_the_draft_on_409_and_resolves_the_conflict_both_ways`, `rule_editor_validates_before_calling_the_engine`, `new_rule_defaults_and_validation_per_mode` |
| Tools Compare (`unified_patch` + ignored paths) | `compare_honors_ignored_keys_pointers_and_dotted_paths`, `compare_events_are_keyed_by_sequence_or_id`, `unified_patch_and_run_comparison_produce_parseable_diffs`, `tools_window_lists_every_tool_and_filters_by_alias` |
| Settings draft hydration and dirty checks | `settings_draft_hydrates_once_and_tracks_dirty_state` |
| ConnectDevice QR matrix | `connect_device_qr_matrix_is_a_valid_deterministic_symbol` |
| CommandPalette fuzzy search, max-6 recents | `command_palette_fuzzy_search_ranks_and_keeps_six_recents`, `command_palette_commands_are_unique_and_exact_titles_rank_first` |
| Light/dark tokens, `selection` vs `traffic_selection` (§M.10) | `palette_selection_and_traffic_selection_differ_per_m10` (dark `#2b3765`/`#2c3c72`, light `#d5ddfa`/`#d0dafa`) |
| All 18 `UiPreferences` keys and defaults, disk round trip, hostile input | `eighteen_preference_keys_round_trip_with_renderer_defaults`, `preferences_persist_to_disk_and_sanitize_hostile_input`, `preference_helpers_cap_recents_zoom_and_favorites` |
| `MenuState` and `build_native_menus` | `native_menu_bar_follows_menu_state_rules`, `menu_state_is_derived_from_the_store_without_traffic_content` |
| `WindowRegistry` singletons and 8-window cap | `window_registry_enforces_singletons_and_the_eight_window_cap`, `window_specs_match_the_electron_window_table` |
| `lan_prompt_suppressed()` delegation | `lan_prompt_is_suppressed_by_settings_setup_tour_and_device_editor` |
| 74-op bridge, keyed-codec hooks, event coalescing, Phase 8 export metadata & rule bundle checks *(Phase 8 additions unrun)* | `bridge_exposes_exactly_74_operations_including_keyed_codec_hooks`, `codec_decode_payloads_parse_from_engine_json`, `mock_bridge_streams_coalesced_events_and_records_calls`, `mock_bridge_detail_round_trips_through_the_store_for_the_selected_row`, `settings_export_section_and_draft_metadata_roundtrip`, `store_report_rule_import_tracks_notices_and_routes_non_origin_windows`, `mock_bridge_export_include_metadata_and_rules_import` |
| Shortcuts | `shortcuts_and_key_bindings_are_complete_and_parse` (building the bindings validates every key string), `overlay_and_tour_constants_match_the_reference` |

The tests need no display: they use `AppStore`, `MockBridge`, pure models and the registry with plain `u32` handles. All data is synthetic.

### 3.8 `streamglass-app` (9 tests)

| Feature | Evidence |
|---|---|
| `--headless` binary round trip: readiness JSON, API token, MCP initialize and tool list, clean shutdown | `headless_binary_roundtrip_e2e` |
| 74-operation in-process `RealEngineBridge` (all ops execute against `SharedProxyState`/`ProxyRuntime`, no HTTP hop) | `real_engine_bridge_in_process_e2e`, `real_engine_bridge_codec_decode_e2e`; `BRIDGE_OPERATIONS.len() == 74` asserted in `ui_parity` *(Phase 8 unrun)* |
| CLI flags `--headless --data-dir --proxy-port --api-port --mcp-port --enable-mcp --no-instance-lock --version` and LaunchServices `-psn_*` | `cli_flags_parse_cleanly`, `parse_cli_args_ignores_macos_psn_flag` |
| Desktop GUI binary | same binary without `--headless` calls `streamglass_ui::launch_desktop(bridge)` and shows native `osascript` alert on startup error; **(manual)**, see §9 |

## 4. Release binary and macOS bundle

| Item | Value |
|---|---|
| Release binary path | `/Users/salomohutapea/tvlk/streamglass-rust/target/release/streamglass` |
| Release binary size | 45,135,904 bytes (43 MB) |
| Release binary SHA-256 | `03f7dec0c753771e710f503de0c8083b46bbb53028ab3925df02f8dfa4111f16` |
| Format | Mach-O 64-bit executable arm64, links only system frameworks (AppKit, Metal, Security, CoreText, …) |
| `--version` | `streamglass 1.1.4` |
| Profile | `[profile.release]` `lto = "thin"`, `codegen-units = 1`, `strip = true` (Step 3 cold build time: 7m 14s) |
| App bundle | `/Users/salomohutapea/tvlk/streamglass-rust/target/bundle/Streamglass.app` assembled by `scripts/bundle-macos-rust.sh` (`dev.streamglass.desktop`, version `1.1.4`, min macOS `13.0`, entitlements `com.apple.security.network.client` + `com.apple.security.network.server`, ad-hoc signed `-`; bundled Mach-O 44,874,176 bytes, SHA-256 `bc3245a89102926765b6d5164fade80671863d0fa98138b0a5effb1907460943`). Verified with `codesign --verify --deep --strict --verbose=2` (`valid on disk`, `satisfies its Designated Requirement`). |
| Synthetic Electron <-> Rust round-trips | Verified against `Streamglass.app/Contents/MacOS/streamglass` in throwaway temp directories: **Direction A (`Electron -> Rust -> Electron`)** seeded SQLite + PKCS#1 RSA CA + `workspaces.json` (`version: 1`) + `mcp.json` + `ui-zoom.json`, launched with `--headless -psn_0_12345` omitting `--proxy-port` (confirming stored `proxyPort` preserved), updated `inspectedStorageMiB` (`2048` -> `512`) and `tlsDomains` via `PUT /api/settings`, stopped cleanly with `SIGTERM` (`0`), and re-opened cleanly in Python `Service` with all Python validators + `CertStore.from_store` leaf minting passing. **Direction B (`Rust fresh -> Electron`)** initialized fresh with `--headless --enable-mcp`, wrote settings (`inspectedStorageMiB: 1024`), folder, rules, scenarios, codecs, and traffic tools, stopped cleanly with `SIGTERM` (`0`), opened cleanly in Python `Service`, passed all Python validators, verified `mcp.json` (`enabled`, 64-hex `token`, `approvedRedirects`), and minted a leaf cert from Rust's generated ECDSA CA via `CertStore.from_store`. |

## 6. Performance (measured, Step 3 baseline)

Harness: `crates/streamglass-app/tests/perf_parity.rs`, synthetic data only, same workloads as `docs/PERFORMANCE_AUDIT.md`. Measured at Step 3 (prior to Phase 4–5 edits). The required command uses the **debug** test profile; the optimized numbers come from the same test run with `--release` and are the ones that matter for user-facing speed. Apple silicon Mac, one run each (not averaged).

| Workload | Debug profile | Release profile |
|---|---|---|
| 1. Search over 5,000 captures: seed | 8,524.63 ms | 784.09 ms |
| cold snapshot / state delta | 38.67 ms / 5.224 ms | 5.72 ms / 0.114 ms |
| cold search (n=20) p50 / p95 / max | 52.18 / 136.07 / 204.98 ms | **2.24 / 7.69 / 8.30 ms** |
| warm LRU search (n=40) p50 / p95 | 0.019 / 0.128 ms | **0.008 / 0.053 ms** |
| compound AND/OR cold (928 and 14 hits) | 25.97 / 24.83 ms | 2.91 / 2.33 ms |
| compound alternating warm p50 / p95 | 4.142 / 9.325 ms | 0.302 / 0.699 ms |
| 2. 1,500-event SSE burst through the proxy: stream time | 11,718.76 ms (128 events/s) | **399.65 ms (3,753 events/s)** |
| post-EOF recovery | 0.02 ms | 0.00 ms |
| `RecordWriteQueue` commit of 1,500 events | 212.67 ms (0.1418 ms/event) | **22.97 ms (0.0153 ms/event)** |
| `compact=1&afterEvent=N` read (n=5) p50 / p95 | 27.81 / 42.83 ms | **2.49 / 3.63 ms** |
| 3. ~8 MiB retained body (8,387,578 B): proxy forward | 1,958.82 ms | 153.67 ms |
| `get_record_detail` p50 / p95 | 0.787 / 1.571 ms | 0.558 / 0.622 ms |
| >8 MiB streamed body (9,437,178 B → 64 KiB preview, 0 truncated forwarded bytes): proxy forward | 6.25 ms | 3.63 ms |
| `get_record_detail` p50 | 0.003 ms | 0.001 ms |
| 4. Cold `streamglass --headless` ready latency (n=3) p50 / p95 | 168.34 / 2,815.68 ms | **94.11 / 634.29 ms** |
| process RSS p50 / max | 33.39 / 33.58 MiB | **22.95 / 22.98 MiB** |
| clean SIGTERM shutdown p50 | 14.10 ms | 13.39 ms |

The p95 on cold start is the first of three launches (cold disk and page cache); n=3 is too small to call it a tail.

### Rust vs the Electron/Python baseline

Baseline numbers are quoted from `docs/PERFORMANCE_AUDIT.md` (synthetic, idle Apple silicon Mac, measured on the 1.0.6-era Python engine + Electron renderer, `scripts/perf-baseline.mjs`). **The two harnesses do not measure identical things, so treat this as directional.**

| Metric | Python engine + Electron | Rust (release) | Comparable? |
|---|---|---|---|
| Live SSE, added latency per event, 1,500 events | 4 ms (first 100) → 14 ms (last 100), p50 9 ms overall, engine at 46% CPU. After all fixes: 1.1 ms flat, 9% CPU | whole 1,500-event burst forwarded and persisted in 399.65 ms; **SQLite commit 0.0153 ms/event, flat** (one row per event, no whole-record rewrite) | Partly. Rust did not measure per-event latency through a proxy against a paced 50 ev/s stream, nor engine CPU. |
| Renderer recovery after a 1,500-event stream | 11.5 s originally, 16 ms after fixes | no renderer freeze exercised headlessly; post-EOF engine recovery 0.00 ms | **No**, GUI not measured |
| 20 HTTP req/s, added latency p50/p95 | 11/21 ms originally, 4.1/9.2 ms after fixes | not measured | **No**, see gap G2 |
| Memory | Electron "roughly 150–300 MB before any traffic"; renderer 160 MB idle after fixes | headless engine RSS **22.95 MiB**; GUI process RSS not measured | **No**, different scope (headless vs full app) |
| State payload | `/api/state` 5.5 MB with 1,000 rows (0.6 MB after fixes) | cold snapshot of 5,000 captures 5.72 ms; delta 0.114 ms | Directional only |
| Large body | n/a in the audit | 8 MiB body opens in 0.56 ms p50; >8 MiB streams forward byte-exact with a 64 KiB preview | n/a |

## 7. How to try it

**Always pass `--data-dir`** when testing in isolation: without it, both the plain binary and `Streamglass.app` use `~/Library/Application Support/Streamglass` (`resolve_data_dir`), which is the same default location as the Electron app's profile, CA, and settings. A throwaway directory keeps your real data and CA key out of the test.

```sh
BIN=/Users/salomohutapea/tvlk/streamglass-rust/target/release/streamglass
APP=/Users/salomohutapea/tvlk/streamglass-rust/target/bundle/Streamglass.app
TEST_DIR="$HOME/streamglass-rust-trial"        # any empty directory

$BIN --version                                   # streamglass 1.1.4

# Bundled macOS app (isolated profile)
open -n "$APP" --args --data-dir "$TEST_DIR" --proxy-port 9191 --api-port 47999

# Bundled macOS app using the shared default profile (quit Electron first)
open -n "$APP"

# Desktop GUI from plain binary (default ports: proxy 9090, API 47821; MCP is opt-in)
$BIN --data-dir "$TEST_DIR"
#   add --proxy-port 9191 --api-port 47999 if the Electron/Python app is running at the same time
#   add --enable-mcp [--mcp-port N] to start the MCP server (default port 48722)

# Headless engine (no window): prints one JSON readiness line
$BIN --headless --data-dir "$TEST_DIR" --proxy-port 9191 --api-port 47999
#   {"status":"ready","proxyAddr":...,"apiAddr":...,"apiToken":"...","mcpAddr":...,"dataDir":...}
#   stop with Ctrl-C or SIGTERM (clean shutdown measured at ~13 ms)
```

Use different ports (or quit the Electron app) if the current Streamglass is running: two proxies cannot bind the same port. Rust's `streamglass.lock` and Electron's `requestSingleInstanceLock()` do not coordinate across runtimes, so always pass `--data-dir` and distinct ports when running both simultaneously.

To rebuild the ad-hoc signed bundle after release binary updates, run `./scripts/bundle-macos-rust.sh` (requires user authorization).

## 8. Test strategy notes

- `ui_parity.rs` calls only public `streamglass_ui` APIs. The read-only inspector check is a **source scan**. A grep of `src/inspector/` finds exactly five bridge calls: `get_record_detail`, `decode_record`, `export_record`, `snapshot` and the TLS-allowlist `settings_update`. The scan proves nothing is wired in by accident; it cannot catch a future change that routes a write through a helper outside `src/inspector/`.
- All `streamglass-platform` tests run against `MockCommandRunner`. No live `networksetup`, `security`, `adb`, or `simctl` was executed; `codesign --verify` and synthetic Direction A/B Electron <-> Rust round-trips ran against `target/bundle/Streamglass.app` using throwaway temp directories.
- Fixtures are synthetic (`example.test` hosts, generated rules/gates). No real captures, CA keys, credentials or application-data profiles were read.

## 9. Remaining manual checks and known gaps

### Manual macOS checks still needed (cannot be proven in a headless run)

1. **Live Metal rendering**: launch `Streamglass.app` (or the desktop binary) and look at all 9 `WindowKind` windows in light and dark. Check the traffic-light inset, the hidden-inset titlebar, `14.5px` rem component sizing vs `12px` root body text, rebuilt 5-slide animated Welcome Tour, 60 Hz scrolling of the virtualized table with a few thousand rows, resize splitters (sidebar 180–420, inspector 320+), detached inspector, and the About window being fixed-size.
2. **VoiceOver**: row selection announcements, toolbar status label, inspector tab bar, dialogs and the command palette.
3. **CJK IME** (Japanese/Chinese/Korean): composition in the filter bar, rule pattern field, note editor, JSON/script editors; confirm marked text and candidate window placement.
4. **Real system integration**: Set up This Mac (proxy + Keychain prompts), iOS Simulator, Android emulator, physical Android over USB and wireless QR pairing, the LAN phone-setup site. These are covered only by mocked command sequences.
5. **GUI resource use**: measure process RSS/CPU with the table filling during a live SSE stream (the numbers in §6 are Step 3 headless only).
6. **Bundle launch UX**: `target/bundle/Streamglass.app` is built and passes `codesign --verify --deep --strict --verbose=2`; interactive double-click launch and Gatekeeper behaviour on non-dev machines remain to be verified manually.

### Gaps found by this audit

| ID | Gap | Impact |
|---|---|---|
| G1 | No interactive GUI session was available, so rendering, accessibility and IME are unverified. | Listed above. |
| G2 | Performance harness has no equivalent of the audit's "20 HTTP req/s added latency vs direct" or "engine CPU %" scenarios, and no GUI memory/CPU. | The Rust vs Electron table in §6 is directional (and measured at Step 3). Needs a `perf-baseline`-style run against the Rust binary to be like-for-like. |
| G3 | `perf_workload_4` p95 (634 ms release, 2,816 ms debug) comes from the first of only three cold launches. | Re-run with a larger n if startup tail matters. |
| G4 | The API's "69 endpoints" is verified by a static count of handlers in `build_router` and by the exhaustive route tests, but no test asserts the number 69. The MCP 76/73 and bridge 74 counts *are* asserted in code. | Add `assert_eq!(routes.len(), 69)` if a hard guard is wanted. |
| G5 | `headless_e2e` checks `>= 72` MCP tools (loose); the strict 76/73 check lives in `mcp_all_75_tools`. | None once MCP suite runs. |
| G6 | The "read-only inspector" invariant is enforced by a source scan, not by a runtime/behavioural test. | A future refactor that routes writes through a helper outside `src/inspector` would not be caught. |
| G9 | Release distribution stops at an ad-hoc signed `arm64` `.app` bundle (`target/bundle/Streamglass.app`); the pre-existing `1.1.4` bundle has not been rebuilt for `1.1.5`. | Needs rebuild + Apple Developer ID signing, notarization, `.dmg`/installer, universal `x86_64`+`arm64` binary, auto-install updater, and Windows/Linux targets. |

See [`MIGRATION_STATUS.md`](MIGRATION_STATUS.md) for the complete crate map, Phase 1–5 log, and interoperability matrix.
