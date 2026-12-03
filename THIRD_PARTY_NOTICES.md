# Third-Party Notices

This file records third-party license notices for the Rust workspace dependencies resolved in `Cargo.lock` (see `docs/rust-migration/04-rust-crate-blueprint.md` §5).

## Non-MIT/Apache/BSD/ISC Runtime Notices

- **`option-ext` 0.2.0** — Mozilla Public License 2.0 (`MPL-2.0`). Pulled in transitively by `gpui-pre-apple` -> `zed-font-kit` -> `dirs` 5 -> `dirs-sys`. Unmodified library usage; source form remains available upstream under MPL-2.0.
- **`notify` 9.0.0** — Creative Commons Zero v1.0 Universal (`CC0-1.0`). Pulled in by `gpui-component`.
- **`xxhash-rust` 0.8.21** — Boost Software License 1.0 (`BSL-1.0`). Pulled in by `notify`.
- **`enum-iterator` 2.3.0 / `enum-iterator-derive`** — BSD Zero Clause License (`0BSD`). Pulled in by `gpui-component`.
- **`imgref` 1.12.3** — `CC0-1.0 OR Apache-2.0`. Pulled in by `image`.
- **`ring` 0.17.14** — `Apache-2.0 AND ISC` (plus underlying BoringSSL/OpenSSL permissive notices). Pulled in by `rustls` and `rcgen`.
- **`gpui-kit-assets` 0.12.0** — Apache-2.0 crate wrapping Lucide icons (`ISC`, `LICENSE-LUCIDE`).

## Build-Time Only Notices

- **`cbindgen` 0.28.0** — `MPL-2.0`, build-dependency of `gpui-pre-apple` only (not linked into runtime binaries).
