# Streamglass backend spec for the Rust + GPUI port (read-only, working tree as of 2026-12-01)

I read every file under `backend/` and `docs/FEATURE_CONTRACTS.md`. I did not run anything, spawn anything, or touch captures, keys or profiles.

Path shorthand: `B` = `/Users/salomohutapea/tvlk/streamglass/backend`, `T` = `B/tests`, `D` = `/Users/salomohutapea/tvlk/streamglass/docs`.

I read test names and line numbers for every file, and the bodies of the tests changed in the working tree. I did not read the bodies of unchanged tests. Section 5's descriptions of those come from test names plus the code they exercise.

---

## 0. Executive summary

- **The working tree is the spec, not HEAD `aa74145`.** It adds about 989 lines and removes 128 across 14 `backend/*.py` and test files, plus one new untracked test file, `T/test_device_routing.py`.
- **The rule order you listed is not what the code does.**
  - Request stage: user rules in `service.rules` (scripts, then a breakpoint gate) run first, at `B/service.py:1025`.
  - After that comes Block → Map Local → Map Remote → request Rewrite → scenario `http-error-once` (`B/service.py:1029-1041`).
  - Response stage: Rewrite headers and body run first, then scripts and the breakpoint gate (`B/service.py:1276-1304`).
  - `D/FEATURE_CONTRACTS.md:77` states only "Block, Map Local, Map Remote, request Rewrite, upstream, response Rewrite".
- **Two things in the Python backend are not portable and need native reimplementation.**
  - **mitmproxy:** the proxy is a patched mitmproxy (`12.2.3+streamglass.2`, `B/engine.py:10`; pinned in `pyproject.toml:6`).
  - **Script worker:** scripts and codecs go to an external QuickJS service at `STREAMGLASS_SCRIPT_URL` (not in `backend/`). Its endpoints are `/execute`, `/application`, `/application-icon` and `/custom-field`.

---

## 1. Working tree vs HEAD (`git diff HEAD -- backend`)

| File | What the working tree adds |
|---|---|
| `B/api.py` | Dev origins (`:5173`) are allowed only when `allow_dev_origin` is set (env `STREAMGLASS_ALLOW_DEV_ORIGIN=1`), at `:24-26`. |
| | The WebSocket `?token=` query auth is removed; Bearer header only (`:41-44`). |
| | Settings accepts `mcpTlsBaseline`, a compare-and-swap on `tlsDomains` that returns 409 `revision_conflict` (`:118-123`). |
| | New `POST /api/wake` (`:188`) and `POST /api/pending/{token}/approval` (`:440`). |
| | MCP-edited breakpoints need an HMAC proof; otherwise 403 `approval_required` (`:469-478`). |
| | `DELETE /api/records?device=` keys on `deviceId` first, then `device` (`:485`). |
| | Removing LAN devices closes their live connections (`:184`). |
| | `GET /api/records/{id}/fields` uses `evaluate_full(..., notify=True)` and supports scripted fields (`:296`). |
| `B/__main__.py:23-25` | Pops `STREAMGLASS_MCP_APPROVAL_KEY` from the environment and passes it to `create_app`. |
| `B/capture_sessions.py:16-17,66-68` | Session list rows add `deviceId` and `deviceName`. Validation allows `deviceId`, `deviceName` and `deviceKind` as strings of at most 256 characters. |
| `B/custom_fields.py` | Per-field `script` (hook `onCustomField`) through the worker's `/custom-field` endpoint with a 2 s timeout. |
| | New `evaluate_full`, `field_script_lock`, and a worker that handles scripted fields serially, newest first. |
| `B/productivity.py:131-133` | Optional field `script`, at most 16384 characters, empty allowed. |
| `B/lan_guard.py` | Approval TTL 7 days → **24 h**; pending-request TTL 5 min (`REQUEST_TTL_SECONDS`). |
| | A hard "this Mac" boundary: `DEV_SERVER_PORTS`, `is_this_mac` (bind probe), NAT64/translation prefixes, site-local `fec0::/10`. |
| | `check_flow` for HTTP and CONNECT even while paused; `close_devices`; an expiry timer; a `requests` map of at most 32 entries with fairer eviction. |
| | `server_connect` also handles the Android `10.0.2.2` alias; `server_connected` rechecks the device approval. |
| `B/service.py` | Device identity for loopback clients (`device_value`, `DEVICE_KINDS`, `NO_DEVICE`; `deviceId`/`deviceName`/`deviceKind` on records and rows). |
| | Retention index is now a sorted `evictable` list (bisect) with a pinned `order=None` entry. |
| | `state_rows_dirty` plus `changed(record_id)` serialise only dirty rows for delta polls. |
| | Application lookup refactored into `start_application_lookup`; `android_alias_route`. |
| | `stop_proxy`, `recover_after_wake`, `WAKE_RESET_REASON`. |
| | `http_connect` and `requestheaders` call LAN-guard `check_flow`. |
| | Edited URLs reject userinfo, backslashes, whitespace and control characters (`:175-178`). |
| | `request()` skips re-saving unless rules or Map Local could change it (`may_change`); `response()` reuses the `captured` value. |
| New and changed tests | New `T/test_device_routing.py` (untracked). |
| | Changed: `test_applications` (+136), `test_custom_fields`, `test_event_storage`, `test_lan_guard`, `test_proxy_lifecycle`, `test_security`, `test_service`. |
| | `test_lan_guard.py:61` still says "seven days" but asserts 24 h behaviour. |

---

## 2. HTTP and WebSocket API (`B/api.py`, plus `lab`, `codecs`, `productivity`, `capture_sessions`, `repeat_replay`)

### 2.1 Common boundary (`B/api.py:21-50`)

- **Listener and size limit:** the management API binds `127.0.0.1:{--port, default 47821}` (`B/__main__.py:27,73`). `client_max_size` is 48 MiB (`:52`).
- **Order of checks (no CORS headers on the Host and Origin denials):**
  1. `Host` must be exactly `127.0.0.1:{port}` or `localhost:{port}`. Otherwise 403 `{"error":{"code":"host_denied","message":"Invalid management host"}}`.
  2. If an `Origin` header is present it must be `app://streamglass`, `http://127.0.0.1:{port}` or `http://localhost:{port}`. The two `:5173` dev origins are added only with the dev flag. Otherwise 403 `origin_denied`.
  3. `OPTIONS` returns 204 with CORS headers, with no auth.
  4. Bearer token: `Authorization: Bearer <token>`, compared constant-time against `--token` (at least 24 characters, or env `STREAMGLASS_TOKEN`; `B/__main__.py:77`). Otherwise 401 `unauthorized`. A WebSocket `?token=` does not authorize.
- **Response headers:** `Cache-Control: no-store` always. With an `Origin` it also sends `Access-Control-Allow-Origin: <origin>`, `Vary: Origin`, `Access-Control-Allow-Headers: Authorization, Content-Type`, and `Access-Control-Allow-Methods: GET, PUT, POST, PATCH, DELETE, OPTIONS`.
- **Error mapping:**
  - Any `aiohttp` HTTP exception becomes `{"error":{"code":"http_error","message":<reason>}}` with that status. The reason is the default HTTP reason (for example "Not Found"). Custom `text=` is dropped, and `reason=` is used when given (409 conflicts).
  - `ValueError`, `KeyError`, `TypeError` and `UnicodeError` (including JSON decode errors) become 400 `invalid_request` with `str(exc)` as the message.

### 2.2 Revision and etag semantics

- **`service.revision`:** a process-lifetime counter bumped by every `changed()` (`B/service.py:570-577`). `service.instance` is `uuid4().hex[:8]`.
- **State etag:** `"{instance}-{revision}-{crc32(summary_json):08x}"` (`B/service.py:558`). The summary is `json.dumps(state_summary(), separators=(",",":"))`.
- **`since`:** the form `"{instance}:{revision}"` (`:561-562`).
- **`rulesRevision` and `trafficToolsRevision`:** persisted ints. They increment only when `rules != self.rules` or `traffic_tools != self.traffic_tools` inside `persist_config` (`:312-313`).
- **`productivity_revision`:** in-memory only, resets to 0 on launch. It is bumped on a productivity PUT and on a workspace PUT.
- **Per-record `rev`:** `record_revs[id]` is set to `service.revision` on each `save()`. It appears in rows and in `/fields`.

### 2.3 Route table

Every route needs the Bearer token. The error shapes are those in 2.1.

| Method and path | Query / body | Success response | Notes and errors |
|---|---|---|---|
| **GET `/api/state`** (`:54-59`) | `since`, `etag` | Full snapshot, or a delta, or `{"unchanged":true,"etag":…}` when `etag` equals the current etag. | See 2.4. |
| **GET `/api/pending`** (`:61`) | – | `{"capturePaused":bool,"pending":[gate…]}` | Gate fields: `token, recordId, stage, value, url, method, matchedRules[], pausedAt(ms int)`. `future` and `original` are excluded (`B/service.py:519-520`). |
| **GET `/api/records/{id}`** (`:64-78`) | `afterEvent=int`, `compact=1` | Full record plus `isSSE` and `sseStatus` (SSE only). With `compact=1` or `afterEvent`, also `events` (sliced) and `eventsFrom`. | 404 if unknown. `compact` strips `raw` and `rawBase64` from events. An out-of-range `afterEvent` resets to 0. A non-integer gives 400. |
| **GET `/api/records/{id}/fields`** (`:290-296`) | – | `{"id","rev","fields":[…]}` | Values up to 64 KiB; scripted fields are evaluated. 404 if unknown. |
| **POST `/api/records/{id}/pin`** (`:102-111`) | Body must be exactly `{"pinned":bool}` | `{"id","pinned"}` | 404 if unknown. 400 if the pinned limit is hit (see 3.5). |
| **DELETE `/api/records`**, **DELETE `/api/records/{id}`** (`:483-490`) | `device` filter, matched against `deviceId or device` | `{"deleted":n}` | Explicit delete removes pinned records too. It calls `forget_record`, commits, then `changed()`. |
| **GET `/api/search`** (`:113`) | `scope` (default `url`), `q`, `mode` (default `contains`) | `{"ids":[…],"incomplete":bool,"warning":str|null}` | See 4.6. |
| **PUT `/api/settings`** (`:116-186`) | See 2.5 | `{...settings, proxyRunning, proxyError, interruptedConnections}` | |
| **POST `/api/wake`** (`:188`) | – | `{"closedConnections":n,"restartedListener":bool}` | See 4.9. |
| **POST `/api/lan-devices`** (`:80-86`) | Exactly `{"address":str,"allow":bool}` | `{"lanDevices":[…],"lanRequests":[…]}` | An invalid address gives 400. |
| **PUT `/api/rules`** (`:221-233`) | Exactly `{"revision":int≥0,"rules":[…]}` | `{"rules","revision"}` | Missing `revision` gives **428** `revision_required`. A mismatch gives **409** `revision_conflict` with `rulesRevision`. Rules are stored in folder-tree order. |
| **POST `/api/folders`** (`:298-353`) | `{name, kind, parentId?, enabled?, expanded?, order?}` | 201 + folder | See 2.6. |
| **PATCH `/api/folders/{id}`** | Any of `name, parentId, enabled, expanded, order`; `{}` is rejected | 200 + folder | 404 if unknown. |
| **DELETE `/api/folders/{id}`** | – | `{"ok":true}` | Children and rules lift one level; nothing is deleted. |
| **GET and PUT `/api/traffic-tools`** (`:88-100`) | PUT: exactly `{"revision":int,"config":{…}}` | `{"config","revision"}` | 428 or 409 as for rules (409 carries `trafficToolsRevision`). |
| **GET and PUT `/api/workspace-config`** (`:235-288`) | PUT body keys: required `tlsDomains, rules, folders, trafficTools, scenarios{rules}, codecs`; optional `productivity` | Snapshot `{tlsDomains, rules, folders, trafficTools, scenarios:{rules}, codecs, productivity}` | The whole thing validates before applying. On failure it rolls back and re-raises. On success it interrupts newly inspected tunnels, clears analysis and field caches, and bumps `productivity_revision`. It has no revision check (the MCP layer handles that). |
| **POST `/api/pending/{token}/approval`** (`:440-447`) | Edited `value` | `{"approval":null}` or `{"approval":{kind, …, stamp}}` | Stale gate gives 409 `stale_gate`. Needs a live flow, else 409 "Breakpoint connection is no longer active". |
| **POST `/api/pending/{token}`** (`:449-481`) | `{action:"continue"|"drop", value?, decoded?, mcp?, approval?}` | `{"ok":true}` | See 2.7. |
| **GET `/api/export/{id}`** (`:492-521`) | `format=request` (default), `response`, `events`, `curl` | Attachment | See 2.8. |
| **GET `/api/export-all`** (`:523-542`) | – | Streamed JSON attachment | See 2.8. |
| **GET `/api/certificate`** (`:544-548`) | – | PEM file `{data}/mitmproxy/mitmproxy-ca-cert.pem` | Download name `streamglass-ca.pem`. 404 "CA is not ready". |
| **GET `/api/ws`** (`:550-560`) | Bearer header | WebSocket | See 2.9. |
| **GET and PUT `/api/scenarios`** (`B/lab.py:143-148`) | PUT: `{"rules":[…]}` | `{"rules":[…]}` | PUT clears `scenario_used` and persists. |
| **POST `/api/records/{id}/fixture`** (`:150-160`) | `{name?, timedSse?}` | 201 + the new (disabled) Map Local rule | It appends to `traffic_tools.mapLocalRules`, revalidates (MAX 100 rules, 32 MiB), then persists. |
| **POST `/api/replay`** (`:162-167`) | `{url, method, headers, bodyBase64}` (exactly these) | 202 `{"id":flow.id}` | See 4.8. |
| **GET and PUT `/api/codecs`** (`B/codecs.py:168-173`) | PUT is a list of profiles | The list | PUT persists and prunes `codec_keys` for removed ids. |
| **POST `/api/codecs/{id}/key`** (`:175-188`) | Exactly `{"key":str ≤1024}` | `{"configured":bool}` | AES codecs only. An empty key removes it. Keys live in memory only. |
| **POST `/api/records/{id}/decode`** and **POST `/api/pending/{token}/decode`** (`:190-211`) | `{codecId?}` | `{codecId, body, editable, warning}` | The gate variant is response stage only. Stale gate gives 409 "Breakpoint is no longer pending". |
| **GET and PUT `/api/productivity`** (`B/productivity.py:365-384`) | PUT: exactly `{"revision":int,"config":{…}}` | `{"revision","config"}` | A mismatch gives 409 "Tools changed elsewhere. Reload before saving." |
| **GET `/api/analysis`** (`:386-397`) | `offset` (≥0), `limit` (1..100, default 50), `recordId` | `{rows,total,offset,nextOffset|null}` | Newest first. |
| **PATCH `/api/records/{id}/annotation`** (`:399-414`) | Exactly `{"note","color"}` | The annotation | `color` ∈ `""|blue|green|amber|red|purple`; note ≤ 8000 characters. It saves, and rolls back in memory on failure. |
| **GET and POST `/api/sessions`** (`B/capture_sessions.py:119-138`) | POST: exactly `{"name"}` | GET `{"sessions":[{id,name,createdAt,recordCount,bytes}]}`; POST 201 + that object | See 2.8. |
| **POST `/api/sessions/import`** | NDJSON stream body | 201 + session object | |
| **GET and DELETE `/api/sessions/{session}`** | – | GET `{...info, records:[FIELDS subset], readOnly:true}`; DELETE `{"deleted":id}` | 404 "Saved session not found". DELETE gives 409 while that session is being exported. |
| **GET `/api/sessions/{session}/export`** | – | NDJSON stream | 409 if that session is already being exported. |
| **GET `/api/sessions/{session}/records/{record}`** | – | The record payload plus `archiveSnapshot:true` | |
| **GET and POST `/api/replay-jobs`** (`B/repeat_replay.py:100-116`) | POST: exactly `{request, count 1..100, intervalMs 0..60000, timeoutMs 1000..60000, stopOnError:bool, confirmSend:true}` | GET `{"jobs":[…newest first]}`; POST 202 + job | POST gives 400 "Start the proxy before sending repeated requests" with no proxy; 409 if a job is already running. Only the last 19 jobs plus the new one are kept. |
| **POST `/api/replay-jobs/{job}/cancel`** (`:118-127`) | – | The job | 404 if unknown. |

Job shape: `{id,state(running|complete|stopped|cancelled|error),startedAt,endedAt,url,method,count,intervalMs,timeoutMs,stopOnError,results:[{iteration,recordId,statusCode,durationMs,error,eventCount}],error}`.

### 2.4 `/api/state` payload (`B/service.py:513-568`)

- **Summary object:**
  - `settings`: all settings plus `proxyRunning` and `proxyError`.
  - `lanRequests`: `[{address, firstSeen, lastSeen, attempts, denied}]`.
  - `lanDeviceTtlSeconds` (86400).
  - `rules`, `rulesRevision`, `folders`.
  - `trafficTools`: with each Map Local rule's `bodyBase64` replaced by `bodySize`.
  - `trafficToolsRevision`.
  - `pending`.
  - `productivity: {revision, fields: <count>, assertions: <enabled count>, replayRunning}`.
- **Added to the summary:** `etag`, `instance`, `revision`.
- **Full snapshot:** also carries `records` (newest first) and `applicationIcons`.
- **Delta:** when `since` has this instance and a revision ≤ current, the body carries `"delta":true`, `rows` (changed rows only), and `ids` (the full order). It carries `applicationIcons` only if the icons changed after `since`.
- **Row keys:** `id, url, method, statusCode, device, startedAt, endedAt, durationMs, state, eventCount, error, interruptionReason, kind, isEncrypted, sslInspected, host, port, application (no icon), clientIsLocal, pinned, annotation, tlsFailure, deviceId, deviceName`.
- **Derived row keys:**
  - `isSSE`, `serverMs`, `devicePlatform`, `sseStatus` (SSE only), `assertionSummary`, `rev`.
  - `requestContentType` and `responseContentType`: the media type before `;`, lowercased, at most 256 characters.
  - `hasJsonEvents` (SSE only; see 4.7).
  - `fields`: only when the cached results match the current field config. When any field has a script, the row uses the script-transformed `display`.

### 2.5 `PUT /api/settings` validation (`:116-186`)

- **Aliases and baseline:** `running` is renamed to `proxyEnabled`. `mcpTlsBaseline` (a list of strings) is popped first and must equal the current `tlsDomains` as a set, else 409.
- **Allowed keys:** `capturePaused, proxyEnabled, proxyPort, listenHost, tlsDomains, lanDevices, lanDeviceExpiry, lanAllowedDestinations, inspectedStorageMiB`. Anything else gives 400 "Unknown settings".
- **Per-key rules:**
  - `proxyPort`: an int in 1024..65535 that is not the management port.
  - `listenHost`: `127.0.0.1` or `0.0.0.0`.
  - `tlsDomains`: a list of at most 1000 entries, each non-empty, at most 255 characters, from `[A-Za-z0-9.*-_:]`.
  - `lanDevices`: see 4.4.
  - `lanAllowedDestinations`: see 4.4.
  - `inspectedStorageMiB`: an int in 256..4096.
  - `lanDeviceExpiry`, `proxyEnabled`, `capturePaused`: booleans.
- **Behaviour when settings change:**
  - A listener change (port or host) while `proxyEnabled` and flows are active gives 400 "Wait for active flows to finish…".
  - Turning `lanDeviceExpiry` on again clears `lanDeviceApprovals`; each device's window restarts when it is next seen.
  - A listener or `proxyEnabled` change calls `stop_proxy` and `start_proxy`. If the start fails, settings are restored, the old listener is restarted, and the error is "…; previous settings restored.".
  - Otherwise `allow_hosts` is updated live, and a `tlsDomains` change interrupts newly inspected tunnels.
  - A `capturePaused` change goes through `set_capture_paused` (see 4.2).
  - A shrunk `inspectedStorageMiB` evicts immediately.

### 2.6 Rule, folder and traffic-tool validation (what the API enforces)

- **`PUT /api/rules` rules (`:192-219`):** at most 500. Each has a unique string `id`; `pattern` is a non-empty string of at most 4096 characters; `stages` is a non-empty subset of `{request,response,event}`; `script` is at most 100000 characters; `method` is a string; `breakpoint` and `enabled` are booleans; `order` is a finite number with `|x|≤1e12` (not a bool).
- **Unknown keys:** other keys, such as `name`, are not rejected.
- **`folderId`:** must reference a folder of the rule's kind. Kind is `scripts` if `breakpoint is False`, else `breakpoints`.
- **Folders (`B/rule_folders.py`):**
  - At most 500 folders, depth at most 8, and no cycles.
  - Names are 1..128 characters, trimmed, and unique per `(kind, parent, casefold(name))`.
  - `parentId` must reference a folder of the same kind. IDs are strings of at most 256 characters.
  - `FOLDER_KEYS = {id,name,kind,parentId,enabled,expanded,order}`.
  - PATCH `enabled` cascades to all descendant folders and to rules whose `folderId` is in the descendants plus self.
  - New folder ids are `uuid4`.
- **Stored order (`ordered_rules`, `:70-95`):**
  - Rules and folders sort by `order`; items without one keep their stored position, with folders first.
  - Breakpoint rules and script rules keep their own slots, so a breakpoint never swaps with a script.
- **Traffic tools (`B/traffic_tools.py:14-69`, `B/traffic_rules.py:65-119`):**
  - Map Local: at most 100 rules; every field listed in the validator.
    - Status is 200..599; headers are valid pairs; bodies are base64, at most 32 MiB in total.
    - `eventDelaysMs` has at most 10000 entries, each 0..60000.
  - Map Remote, Rewrite and Block: at most 100 each, with the extra keys listed in `traffic_rules.py:15-17`.
    - `scheme` ∈ http/https; `host` matches `\[v6\]|[A-Za-z0-9._-]+`, at most 253 characters; `port` 0..65535.
    - `pathFrom` and `pathTo` start with `/` and have no `?`, `#` or control characters.
    - `headerOps` has at most 50 entries; `op` ∈ set/remove; names must be tokens and not in `RESERVED_HEADERS`.
    - Rewrite `phase` ∈ request/response. A request-phase rewrite supports header operations only. A rewrite that changes nothing is rejected.
    - Block `action` ∈ respond/close; `statusCode` 400..599; `body` at most 4096 characters.
  - Network: exactly the keys `enabled, delayMs, downloadKbps, uploadKbps, hostPattern, deviceId`. `delayMs` is 0..60000; the Kbps values are 0..10,000,000; `hostPattern` is non-empty.

### 2.7 Breakpoint resume and approval (`B/api.py:355-481`)

1. `pending_gate(token)` returns nothing if the gate is missing or its future is done. The response is then 409 `stale_gate`.
2. **Drop:** `flow.kill()`, then the future raises `ConnectionError("Dropped by user")`.
3. **Continue:**
   - `value` defaults to the gate's value and must be an object.
   - If `decoded:{codecId,body}` is present, `prepare_decoded` re-encodes it through the codec and verifies the inverse. The gate is re-checked afterwards.
   - `checked_gate_edit` dry-runs `apply_message` on a deep copy. It rejects body edits when `bodyUnavailable`. Event gates are validated with `serialize`.
4. **MCP continue:** `mcp:true` with a `value` requires a live flow and recomputes the approval.
   - If the approval is non-null, `approval` must equal `HMAC-SHA256(key=mcp_approval_key, msg=stamp_hex).hexdigest()` (64 hex characters, constant-time compare). Otherwise 403 `approval_required`.
   - With no key configured, `expected` is `""`, so any edit that needs approval is refused.
5. **Approval kinds (`gate_approval`, `:413-438`):**
   - `event` when the serialised event bytes differ.
   - `redirect` when the request scheme, host or port changes, with `sourceServer` and `server` as `scheme://[host]:port`.
   - `response` when the status, header fields or `raw_content` differ.
   - Otherwise `null`.
6. **Stamp:** `sha256(json.dumps([token, detail, value], sort_keys=True, separators=(",",":")))`.
   - Python's `ensure_ascii` default is on, so non-ASCII characters become `\uXXXX`.
   - Rust must reproduce this canonical form byte for byte.
7. **Response preview (`:392-411`):**
   - The body summary carries `bytes`, `sha256`, `textPreview` (first 4096 bytes decoded, cut to 1000 characters; null if it contains NUL or U+FFFD), and `previewTruncated`.
   - `changes` is `{status:[old,new], headers (at most 12, location and refresh first; values cut to 512, at most 2 per header), omittedHeaders, body: summary|"unchanged"}`.

### 2.8 Exports and archives

- **`format=request|response`:** a JSON attachment named `{id}-{fmt}.json`, `ensure_ascii=False`, indent 2.
- **`format=events`:** the `exported(record)` events, with `rawBase64` always present.
- **`format=curl`:** `{id}.sh`. It is `curl -X <method> <url>` with `-H` for every header except `content-length`, `host` and `transfer-encoding`.
  - A binary or non-UTF-8 body becomes `printf %s <b64> | base64 --decode | curl … --data-binary @-`.
  - A text body becomes `--data-binary <quoted>`. Quoting is `shlex.quote`.
- **Export errors:** a tunnel record gives 400 "SSL inspection is required…". A `bodyUnavailable` message gives 400.
- **`/api/export-all`:**
  - It writes `{"format":"streamglass-session","version":1,"exportedAt":iso,"recordCount":n, "records": [\n`, then each record via `exported()` (`ensure_ascii=False`), separated by `,\n`, then `\n]}\n`, in 64 KiB writes.
  - Order is `startedAt` ascending.
  - **This version-1 file cannot be imported.** Import accepts version 2 only.
- **Saved sessions (`B/capture_sessions.py`):**
  - Limits: 64 archives, 256 MiB per archive, 1 GiB total, at most 1000 records per archive, 32 MiB per record (`:12-14`).
  - A save serialises the retained records from memory with `exported()`, sorted by `(startedAt, id)`. Zero or more than 1000 records gives 400.
  - **Export (v2 NDJSON):** the header line is `{"format":"streamglass-session","version":2,"name","recordCount"}`, then one record per line (64 KiB writes).
  - **Import:** streamed, at most 256 MiB + 64 KiB on the wire. Each line is at most 32 MiB. The header is validated (`recordCount` 1..1000, name 1..100 characters). Each record goes through `validate_record` (`:47-113`).
  - **Import validation highlights:** unique ids; `id` at most 128, `url` at most 16384, `method` at most 64, `device` at most 256; `state` ∈ pending, streaming, complete, error, interrupted, paused, active, connected; at most 1000 headers; at most 10000 events; status 100..599; `application.icon` is popped.
  - **Import atomicity:** the count must equal `recordCount`. Capacity is checked, then one transaction inserts everything. Concurrent imports give 409.

### 2.9 WebSocket `/api/ws` (`:550-560`, `B/service.py:579-590`)

- **Settings:** heartbeat 30 s, `max_msg_size` 4096. Client messages are ignored.
- **On connect:** it sends `{"type":"state","data":<full state() = summary + all records + applicationIcons>}`.
- **Broadcast loop:** every 150 ms, if `dirty` and there are sockets, it clears `dirty` and sends the full state. There is no delta on this channel.
- **Send errors:** a 1 s send timeout. A failing socket is dropped.

---

## 3. SQLite schema and persistence

### 3.1 Database and PRAGMAs

- **File:** `{data-dir}/captures.sqlite3`. The directory is created with mode 0700 and chmodded 0700 (`B/service.py:225-226`).
- **PRAGMAs:** `journal_mode=WAL` and `synchronous=NORMAL` (`:229-231`). The comment says captures are deleted on every start and stop, so losing the last writes after a crash is acceptable.
- **Indexes:** none beyond the primary keys.

### 3.2 Tables (`B/service.py:232-235`, `B/capture_sessions.py:21-24`)

```sql
config(key TEXT PRIMARY KEY, value TEXT NOT NULL)
records(id TEXT PRIMARY KEY, started REAL, payload TEXT)
events(record TEXT NOT NULL, seq INTEGER NOT NULL, payload TEXT NOT NULL, PRIMARY KEY(record, seq))
capture_sessions(id TEXT PRIMARY KEY, name TEXT NOT NULL, created REAL NOT NULL, count INTEGER NOT NULL, bytes INTEGER NOT NULL)
session_records(session TEXT NOT NULL, id TEXT NOT NULL, ordinal INTEGER NOT NULL, payload TEXT NOT NULL, PRIMARY KEY(session, id))
```

### 3.3 Config keys

`persist_config` rewrites all nine keys, with `INSERT OR REPLACE` inside one transaction (`:307-320`). Values are `json.dumps` (`ensure_ascii=True`).

| Key | Content |
|---|---|
| `settings` | The settings object. |
| `rules` | The rule list. |
| `rulesRevision` | Revision as a decimal string. |
| `folders` | The folder list. |
| `trafficTools` | Map Local, Map Remote, Rewrite, Block rules and the network profile. |
| `trafficToolsRevision` | Revision as a decimal string. |
| `scenarios` | The scenario rule list. |
| `codecs` | Profiles; AES keys are never stored. |
| `productivity` | Fields, assertions, views and the journey config. |

- **Defaults (`:238-239`):**
  - `capturePaused:false, proxyEnabled:true, proxyPort:STREAMGLASS_PROXY_PORT|9090, listenHost:"127.0.0.1", tlsDomains:[], lanDevices:[], lanDeviceApprovals:{}, lanDeviceExpiry:true, lanAllowedDestinations:[], inspectedStorageMiB:1024`.
  - Stored settings override these keywise. `capturePaused` therefore persists across restarts.
- **Legacy migrations:**
  - `migrate()` turns `watches` into `fields`.
  - A flat field (pattern, method, source, path) becomes one with `locations:[…]`.
  - Missing `mapRemoteRules`, `rewriteRules` and `blockRules` default to `[]`.
  - Missing folders default to `[]`.

### 3.4 Startup, load and shutdown

- **Startup:** `Service.__init__` loads the 1000 newest `records` rows (`ORDER BY started DESC LIMIT 1000`).
  - `record_sizes` come from `length(CAST(payload AS BLOB))`, plus event bytes.
  - Per-record events are rebuilt with `ORDER BY seq`; `event_rows[id] = (count, bytes)`.
  - Legacy tunnel records whose `error == SSL_INTERRUPTION_REASON` are migrated to `state:"interrupted"` with `interruptionReason`.
- **Startup discard (`B/__main__.py:19-20`):** unless `STREAMGLASS_KEEP_CAPTURES=1`, `discard_captures()` runs.
  - It deletes `records` and `events`, commits, runs `VACUUM`, and clears all in-memory caches.
  - Config and saved sessions are untouched.
- **Startup order:**
  1. `patch_engine`.
  2. Create the HTTP client (10 s total timeout).
  3. Start the management app.
  4. `start_proxy`. A `ValueError` is swallowed and `proxy_error` is reported through state.
  5. Start the background tasks: broadcast, icon refresh, assertion monitor, field worker.
  6. Print `{"type":"ready","port":N}` on stdout.
- **Shutdown (SIGINT or SIGTERM):**
  1. Cancel replay tasks.
  2. Cancel every flow with "Proxy shutting down".
  3. Shut down the proxy master.
  4. Cancel the background tasks.
  5. Close the HTTP client and the runner.
  6. `discard_captures()` again, unless `STREAMGLASS_KEEP_CAPTURES`.
  7. Close the database.

### 3.5 Live capture record and retention (`B/service.py:322-378,394-455`)

- **Per-save size:** `payload_size = len(payload JSON bytes) + persisted event bytes`. Above `MAX_CAPTURE` (32 MiB) it raises `ValueError`.
- **Pinned limit:** more than 1000 pinned records, or more than 256 MiB of pinned size, raises "Pinned capture storage limit reached…".
- **Record row:** `INSERT OR REPLACE INTO records VALUES (id, startedAt, payload)`.
  - The payload is `json.dumps({**record,"events":[]}, ensure_ascii=False)` when the record has an `events` key.
  - Rows are shaped by the event storage rule in 3.6.
- **Retention groups:**
  - `limited` has 1000 records and 256 MiB.
  - `inspected` has 5000 records and `inspectedStorageMiB` MiB.
  - A record is `inspected` if `sslInspected` is true, or if `urlsplit(url).netloc` (else `host:port`) matches a TLS pattern.
  - A pattern is `^` + `re.escape(domain)` with `\*` → `.*` + `(?::\d+)?$`, case-insensitive. An empty allowlist becomes `(?!)`.
  - Eviction removes the oldest unpinned records first, ordered by `(startedAt, id)`. Pinned records count toward the totals but are never evicted.
  - `remove_from_retention` and `forget_record` delete rows from both tables.
  - Retention never truncates forwarded data.
- **Record fields:**
  - **Identity and timing:** `id` (the mitmproxy flow id, a UUID), `kind` (`request`|`tunnel`), `isEncrypted`, `sslInspected`, `host`, `port`, `url`, `method`, `device` (client IP), `startedAt`, `endedAt`, `durationMs`.
  - **State:** `state`, `eventCount`, `events[]`, `error`, `interruptionReason`, `tlsFailure{side,reason,at,likelyCause}`, `captureWarning`, `logs`, `appliedRules[{type,id,name,detail?}]`.
  - **Messages:** `request`, `response`, `timings`, `requestSize`/`responseSize` plus `…Encoded`.
  - **Device and application:** `application{id,name,kind,pid,bundleId?,platform?,icon?}`, `clientIsLocal`, `deviceId`, `deviceName`, `deviceKind`.
  - **User data and SSE:** `annotation{note,color}`, `pinned`, `isSSE`, `sseDiagnostics{headersAt,firstEventAt,lastEventAt,eventCount,eventBytes,gapStats,endReason,endDetail,endedAt}`.
  - `endedAt` and `durationMs` are set once when `state` is complete, error or interrupted.
- **Message value (`message_value`, `:109-132`):** `{headers:[[n,v]…] (multi), body (decoded text), bodyBase64 (raw wire bytes; "" if raw > 8 MiB), url,method | statusCode, size, encodedSize}`.
  - Optional keys: `bodyUnavailable`, `bodyUnavailableReason`, `bodyPreview` (at most 64 KiB), `bodyBytes`, `bodyPreviewBytes`, `bodyPreviewEncoding:"raw-utf8"`.
  - A decoded size above 8 MiB gives `body:""` plus a bounded preview.

### 3.6 SSE event rows (`events` table)

- **One row per event:** `(record, seq = 0-based index, payload = json.dumps(event, ensure_ascii=False))`.
- **Event object:** `{event, data, id, retry, raw, dispatch, sequence (1-based), receivedAt, gapMs?, forwarded, processedAt, timingDeferred, rawBase64? (only when raw does not round-trip UTF-8)}`.
- **Append-only:** only events past the persisted count are written.
  - A shorter in-memory list triggers `DELETE FROM events WHERE record=?` and a full rewrite.
  - On the wire, `exported()` always adds `rawBase64` (`B/sse.py:100-109`).

---

## 4. Proxy, TLS, SSE and rules contract

### 4.1 Proxy engine configuration (`B/service.py:1430-1459`)

- **Options:** `listen_host`, `listen_port`, `confdir = {data}/mitmproxy` (the CA is generated there), `ssl_insecure=False`, `allow_hosts` = the TLS patterns, `body_size_limit=None`, `stream_large_bodies="8m"`, `connection_strategy="lazy"`.
- **Allowlist semantics:** only hosts matching `allow_hosts` get TLS interception ("SSL inspection"). Everything else is an opaque CONNECT tunnel.
- **Startup wait:** the listener must be ready within 10 s.
  - Failure clears `master` and sets `proxy_error` to "Could not listen on port N. Another app (for example Proxyman or Charles) is probably using it. Choose a different port in Settings → Proxy."
  - It then raises `ValueError`.
- **Proxy master lifecycle:** `stop_proxy` (`:1385-1399`) first stops replay jobs. It then kills and cancels every flow, clears `streams` and `flows`, clears the listener servers, shuts the master down, and gathers the proxy task.
- **Hook lifecycle (names the Rust pipeline must emulate):**
  - `client_connected` / `client_disconnected`
  - `http_connect`, `http_connected`, `http_connect_error`
  - `server_connect`, `server_connected`, `server_connect_error`
  - `tls_established_client`, `tls_failed_client`, `tls_failed_server`
  - `requestheaders`, `request`, `responseheaders`, `response`, `error`, `done`
  - `streamglass_responsechunk`, `streamglass_sseevent`, `streamglass_responsestream`, `streamglass_transfer`
- **Engine patches in `B/engine.py` (all must be reimplemented natively):**
  - **Chunk and event hooks (`:17-45`, `:72-111`):** `HttpResponseChunkHook` and `HttpSseEventHook` are injected into the response-streaming state, so SSE events pass through a hook one at a time.
  - **Early body capture (`:48-59`):** `check_body_size` is patched so that when `streamglass_map_buffer` is set and not pass-through, requests are buffered up to 8 MiB. Above that, the request errors with "Map Local requires request uploads of at most 8 MiB; no upstream request was sent.".
  - **Synthetic response handling (`:187-210`):** `send_response` and the consume-body path support a hook that clears `flow.response` to continue upstream.
  - **Throttle and timed frames (`:112-160`):** a `HttpTransferHook` throttles transfer at 16 KiB steps. Timed frames come from `streamglass_timed_frames` (delays per event). A disconnect-after-send is supported.
  - **Paused queue (`:218-232`):** a paused stream's queued data is capped at 8 MiB or 4096 events. Beyond that the flow is killed with "Paused stream exceeded 8 MiB queue limit". A peer protocol error while paused calls `cancel` with "Peer disconnected while paused".
  - **Version gate (`:10-11`):** the patch is refused unless mitmproxy is exactly `12.2.3+streamglass.2`.

### 4.2 Pause and pass-through invariants

- `bypass_rules(flow)` is true when `capturePaused` or `flow.metadata["streamglass_passthrough"]` (`B/service.py:610-611`). In that state nothing applies: no rules, scripts, gates, Map Local, Remote, Rewrite, Block, network profile, scenarios or fixtures.
- **Flows started while paused:** they carry the pass-through flag until completion.
- **`set_capture_paused(True)` (`:613-625`):**
  1. Bump `capture_epoch`.
  2. Mark every live flow pass-through.
  3. Restore an unsent Map Local request from `streamglass_original_request`.
  4. Wake the pause event, which cancels network waits.
  5. Resolve every pending gate with a deep copy of its **original** value.
- **`process()` (`:627-646`):** races the rule work against the pause event. If pause or an epoch mismatch occurs, it returns the original value. A late script result after pause is discarded. See `T/test_pause.py:44,68`.
- **Never-truncate invariant:** every capture limit applies to retention only. Forwarded bytes are never truncated (`D/FEATURE_CONTRACTS.md:23-24`).
- **Always active, even when paused:** the LAN guard (`check_flow` gives 403), Android `10.0.2.2` routing, and tunnel and CONNECT bookkeeping. Application lookup is skipped except for Android alias routing.
- **Paused response path (`B/service.py:1266-1275`):** a response is saved with `bodyUnavailable` and "Capture was paused; the complete response body was not retained.". An unsent Map Local response is dropped (`flow.response=None`), so the origin is contacted.

### 4.3 Rule processing order, as implemented

**Request stage (`B/service.py:998-1051`):**
1. Pop the tunnel record.
   - If the matching CONNECT record is pinned, it becomes `complete`.
   - Otherwise it is forgotten.
2. Pass-through short-circuit.
3. Build and save the pending record (the original request).
4. `process(flow,"request")` runs `service.rules` matching `stage=="request"`. See 4.5.
5. Apply the edited message with `apply_message` (validated).
6. **Block:** the first matching enabled rule.
   - `close`: record `appliedRules`, then `fail("Connection closed by Block rule <name>")`.
   - `respond`: a synthetic response (`text/plain; charset=utf-8`, empty body for HEAD) with `streamglass_map_local="block:<id>"`.
7. If not blocked, **Map Local** (`traffic_tools.map_response`): the first enabled match supplies a synthetic response; the status, headers and body come from the rule.
   - `content-length` and `transfer-encoding` headers are dropped.
   - The body is empty for HEAD, 204 and 304.
   - Sets `streamglass_map_local=<id>`, and `streamglass_fixture_delays` if the rule has `eventDelaysMs`.
8. If there is still no response, **Map Remote** (the first enabled match).
   - It stores the original URL in `streamglass_rule_url`, so later rules and the response phase match the client's original URL (`B/traffic_rules.py:134,200`).
   - It remaps `pathFrom` → `pathTo`, sets the scheme, host and port (default 80 or 443), and optionally keeps the original Host (`keepHost`).
   - It applies `headerOps` and notes `"orig -> new"`.
9. Then **request Rewrite** (all matching rules, in order): header ops only.
10. Then **scenario** `on_request` (the first matching enabled scenario): `http-error-once` returns a synthetic one-time error, tracked in `scenario_used`.
11. Set `streamglass_forwarded_at`, and save the updated request, url and method plus `appliedRules` when something could have changed.

**Response stage:**
- `responseheaders`:
  1. Rewrite response headers and status (skipped for Map Local, Block or no response).
  2. Pass-through handling.
  3. Large Map Local body handling.
  4. `before_responseheaders` (large REST).
  5. SSE setup.
- `response`:
  1. Compute timings.
  2. Rewrite headers (idempotent) and rewrite body.
  3. Map Local SSE replay (events pass through `streamglass_sseevent`).
  4. `complete_response` for large streamed bodies.
  5. `process(flow,"response")`: scripts, then the breakpoint gate.
  6. Save with `state:"complete"`.
- **Rewrite body** (`B/traffic_rules.py:242-277`):
  - Only complete, buffered, UTF-8, non-SSE bodies of at most 8 MiB, decoded with the bounded decoder. Otherwise the original is kept and a `note` such as "streamed body not rewritten" is recorded.
  - It is a literal `str.replace(find, replace)` and `content` is re-encoded, which updates `content-length`.
  - A body rewrite changes nothing when `find` is absent.
- **Matching (`B/traffic_rules.py:133-134`):** `enabled` and method ∈ (`*`, same, case-insensitive) and `fnmatch.fnmatchcase(streamglass_rule_url or request.url, pattern)`.
- **Applied-rules note:** `{type:"map-remote"|"rewrite"|"block", id, name, detail?}`.

**Event stage (`B/service.py:1208-1260`):**
1. `on_event` (scenario: `delay-events`, `disconnect-after`, `context-only`), which also returns the forward decision.
2. `process("event")`: scripts, then the gate.
3. Retain the event, and forward the original raw bytes if unchanged; otherwise forward `serialize(value)`.

**HTTP request URL for matching:** `flow.request.url`, mitmproxy's normalised `scheme://host[:port]/path?query`. Rust must produce the same string for patterns to match identically.

### 4.4 `fnmatch` semantics (used by rules, Map Local/Remote/Rewrite/Block, scenarios, fields, assertions, codecs, network host pattern and search `wildcard`)

- Case-sensitive (`fnmatchcase`) over the whole string.
- `*` matches any run including `/`, `?`, newlines and empty; `?` matches exactly one character.
- `[seq]` and `[!seq]` are supported; there is no backslash escape; an unclosed `[` is literal.
- Two exceptions: `network_for` lowercases both the host and the pattern, and search casefolds both text and query.

### 4.5 Script and breakpoint rule engine (`B/service.py:648-695`)

- **Matching:** the rule's `enabled` (default true), `stage ∈ stages`, `method`, and the URL pattern. Matched rules keep their stored order (folder-tree order).
- **Scripts:** for each rule with a non-empty `script`, in order, POST `{STREAMGLASS_SCRIPT_URL}/execute` with `Authorization: Bearer <management token>` and the JSON payload:
  - `source`.
  - `hook`: `onRequest`, `onResponse` or `onEvent`.
  - `context: {flowId}`, `url`, and `request` (always).
  - `response` (if one exists).
  - The staged value under its stage key.
- **Script result:** a non-200 status is a `ValueError("JavaScript hook failed: …")`, which fails the flow. The result `value` must be an object. `logs` are appended to `record.logs` (at most 50 per call, last 200 kept). With no worker URL set the error is "JavaScript worker is unavailable".
- **Breakpoint gate:** if any matched rule has `breakpoint` true, one gate is created for the whole rule set, after the scripts have run.
  - Gate fields: `{token(uuid4), recordId, stage, value, url, method, matchedRules[ids], pausedAt(ms), future, original}`.
  - The record `state` becomes `paused` while waiting, then `pending` (or `streaming` for events) afterwards.
  - There is **no timeout** (`T/test_proxy_lifecycle.py:116`).
  - `note_pause` records the pause duration (`B/timings.py:11`).
- **Gate resolution:** the future is resolved by `POST /api/pending/{token}`, by pausing capture, or by cancel (an exception).
- **Failures:** any exception inside a hook calls `fail(flow,msg)`, which kills the flow and records `state:"error"`.

### 4.6 Search (`B/search.py`)

- **Scopes:** `url`, `request`, `response`, `event`. **Modes:** `contains`, `not_contains`, `equals`, `starts_with`, `ends_with`, `wildcard`.
  - Query ≤ 1024 characters; anything else gives 400.
  - An empty query returns every id.
- **Texts per scope:**
  - `url`: the URL.
  - `request` / `response`: header names and values, `body`, `bodyPreview`; plus the URL and method for `request`; plus the status for `response`.
  - `event`: `event`, `data`, `id` and `retry` of each event.
- **Matching:**
  - Text and query are both `casefold()`ed. `wildcard` uses `fnmatchcase` on those casefolded strings.
  - `not_contains` accepts a record only when no text contains the query **and** the record is not partial.
  - A record with no texts at all is never matched (it is skipped even for `not_contains`).
  - `partial` means `bodyUnavailable`, or for events `captureWarning` / `eventCount > len(events)`.
- **Result:** `ids` follow `service.records` dict order (not startedAt order), plus `incomplete` and `warning` ("Search covers retained text only; some contents were not captured.").
- **Caching:** results are cached per `(scope, query, mode)` and per record signature `(rev, url, request, response, len(events), captureWarning)`. Polling re-checks only changed records. A single lock serialises searches.
- **Saved views (productivity):** extra `conditions` (at most 7, each `joiner` and/or, with a scope, mode and filter), `protocols`, `statuses` (1..5), `device`, `application`, `library` (all/sse/pinned), `contentTypes` (at most 8 of json/form/xml/js/css/document/media/other).

### 4.7 SSE contract (`B/sse.py`, `B/service.py:1053-1260`, `B/sse_status.py`)

- **Parsing:**
  - Bytes are framed incrementally by `\r`, `\n` or `\r\n`.
  - A trailing `\r` at a chunk end waits for the next chunk.
  - A leading UTF-8 BOM is removed.
  - A blank line dispatches. `event` defaults to `message`; multiple `data` lines join with `\n`; `id` containing NUL is ignored; `retry` must be ASCII digits and at most 2^53−1.
  - An event with no `data` line is `dispatch:false` and its raw bytes are forwarded as is.
  - `MAX_EVENT` is 8 MiB. Incomplete data at EOF is emitted with `dispatch:false`.
- **Oversized event:** an event past 8 MiB raises `EventTooLarge`.
  - If any event rule matches, the flow fails with "SSE event exceeds 8 MiB event-editing limit; disable matching event rules to stream larger events".
  - Otherwise the parser is disabled and the rest is forwarded raw, with `captureWarning` "SSE event exceeds 8 MiB; remaining stream forwarded without event capture or editing.".
- **Serialisation (edited events):** `event: <type>\n[id: …\n][retry: …\n]data: …\n…\n\n`. Rejected inputs: CR or LF in the event type, CR/LF/NUL in the id, a negative retry, or output over 8 MiB.
- **Wire preservation:** an unchanged event forwards its original bytes exactly.
- **Compressed SSE:** `gzip`, `x-gzip`, `deflate` and `br` responses are decoded for parsing and forwarded **decoded**. The `content-encoding` and `content-length` headers are removed. Brotli output is bounded to 64 KiB per step. Other encodings fail the flow.
- **Retention:**
  - `captureWarning` is set and events stop being retained when the retained stream bytes pass `MAX_CAPTURE // 2` (16 MiB), or when a save fails on size.
  - Forwarding continues either way.
- **Diagnostics:**
  - `sseDiagnostics` carries `headersAt`, `firstEventAt`, `lastEventAt`, `eventCount`, `eventBytes`, `gapStats` (`GapStats`, newest 10000 gaps; nearest-rank p95), `endReason`, `endDetail`, `endedAt`.
  - `gapMs` per event is relative to the previous event (the first is relative to headers).
- **Status (`B/sse_status.py`):** live phases `connecting` → `open` → `streaming`; ended codes `server-closed|client-closed|server-dropped|stream-reset|proxy-closed|error`. See `classify_end` (`:7-23`) for the text mapping. `fail()` marks `proxy-closed` before killing.
- **`hasJsonEvents`:** true once any retained event `data` parses as JSON (not blank, not `[DONE]` alone, not a non-JSON constant). A string must be at most 1,048,576 characters (`B/service.py:91-106`).
- **Map Local SSE replay (`B/service.py:1278-1298`):** the body is parsed back into events, and each is passed through `streamglass_sseevent`. Per-event delays come from fixture `eventDelaysMs` plus the `delay-events` scenario delay, and are sent as `streamglass_timed_frames`.

### 4.8 Large bodies, replay, scenarios, assertions, journeys

- **Large REST (`B/large_body.py`):**
  - A known `content-length` above 8 MiB, or an unknown length once mitmproxy has buffered 8 MiB, switches to streaming.
  - Streaming keeps a 64 KiB preview and a `captureWarning`: "Response body was streamed unchanged; capture contains only a bounded preview. Full body export and body editing are unavailable."
  - Response rules still run on headers and status only (a `bodyUnavailable` value). Editing `content-length`, `transfer-encoding` or `content-encoding` is rejected, except for 204 and 304.
- **Replay (`B/lab.py:113-169`):**
  - `replay_message` accepts exactly `{url,method,headers,bodyBase64}`. It rejects CONNECT, a body above 8 MiB, and userinfo in the URL.
  - It strips `host`, `:authority`, `connection`, `proxy-connection`, `keep-alive`, `transfer-encoding`, `te`, `trailer` and `upgrade`, and sets `Host` from the URL.
  - The flow is created with a synthetic loopback client and runs through the **same proxy pipeline** (so capture and rules apply). The single-shot call is `master.commands.call("replay.client",[flow])`.
  - Repeat jobs (`B/repeat_replay.py`) run **sequentially** with a `ReplayHandler`, are bounded by `timeoutMs`, and cancel only their own flow.
- **Fixtures (`B/lab.py:70-110`):** they require a complete retained response (`state==complete`, no `captureWarning`, body present).
  - For SSE, every observed event must be retained, and the forwarded raw bytes are concatenated.
  - `timedSse` produces `eventDelaysMs`, each gap capped at 60 s.
  - A fixture is created disabled, with `statusCode`, `headers`, `bodyBase64` and `pattern=url`.
- **Scenarios (`B/lab.py:12-66`):** at most 100 rules with `id,name,pattern,method,enabled,action,eventCount(0..1e6),delayMs(0..60000),statusCode(400..599)`; `action` ∈ `context-only|disconnect-after|delay-events|http-error-once`.
- **Assertions (`B/productivity.py:281-329`):** kinds `first-data`, `required-field`, `duplicate-event-id`, `terminal-event`, with `result` ∈ pass/fail/pending/unknown. Only the first 1000 events are analysed.
  - Non-`required-field` kinds apply to SSE records only.
  - A first-data timeout is `timeoutMs` (1..3,600,000); an event whose timing was deferred (throttled or timed) is `unknown`.
  - An incomplete event history gives `unknown`.
  - The background monitor re-analyses every record about every second while any assertion is enabled, and writes `assertionSummaries`.
- **Journeys (`B/productivity.py:243-278`):**
  - Correlation values come from journey `paths` (JSONPath, at most 10) over request, response and event JSON, from `headers` (at most 10 names), and from `inventoryPath` (the first truthy event time).
  - Values are strings or ints of at most 256 characters; at most 50 are kept, sorted.
  - JSON analysis has a 4 MiB budget in total.
- **JSONPath (`B/productivity.py:21-66`):** `$`, `.name`, `.*`, `[n]`, `['key']`, `["key"]`, `[*]`, with at most 32 steps and at most 10000 results.

### 4.9 LAN guard (`B/lan_guard.py`), device identity, wake recovery

- **Policy:**
  - Clients whose address is not loopback (`is_lan_client`) must be in `settings.lanDevices`, else the connection is refused with `client.error="Device is not approved to use this proxy. Approve it in Streamglass."`.
  - Refused devices are recorded in `lanRequests` (at most 32, in memory only, 5-minute TTL unless denied).
  - Approvals last 24 h (`lanDeviceApprovals[address]`). Prune runs before every check and every summary. `lanDeviceExpiry=false` disables expiry.
  - Loopback clients are never restricted.
- **Validation:**
  - `validate_devices`: at most 64 addresses; loopback, unspecified and multicast are rejected; IPv4-mapped v6 is normalised; the list is deduplicated.
  - `validate_destinations`: at most 100 entries; each is an IP, a CIDR (`/0` rejected, and `*` and `*.*` rejected) or a lowercase host pattern from `[a-z0-9.*-_]`.
- **Destination check (`blocked_reason`, `:247-272`):**
  - "Own" means `localhost` or any resolved address that is bound on this Mac (`is_this_mac`: a UDP bind probe, with scope-id probing for link-local v6).
  - Own destinations on a port outside `DEV_SERVER_PORTS`, or on the management or proxy port, are always blocked.
  - Own destinations on other dev ports need a saved destination approval, except 8081 (Metro).
  - Non-own addresses that are restricted (not global, or multicast, or NAT64-wrapped private, or site-local) need a destination approval, matched by host or by address.
  - NAT64 `64:ff9b::/96` is unwrapped to its IPv4 address; `64:ff9b:1::/48` is always restricted.
  - Block messages are the quoted strings in `:258-271`.
- **Enforcement points:**
  - `requestheaders` and `http_connect` return a 403 text/plain "explanatory" response.
  - `server_connect` sets `data.server.error`.
  - `server_connected` rechecks the actual peer (anti DNS-rebind) and the device approval, and closes the server connection.
  - `close_devices` closes live connections when approval is revoked, expires, or the device is removed in settings.
  - `server_connect` also rewrites a loopback client's `10.0.2.2` destination to `127.0.0.1` when the lookup says the device is an Android emulator, annotating the record with "Routed to this Mac (127.0.0.1), preserving the original URL.".
- **Device identity for loopback clients (`B/service.py:40-60,703-815`):**
  - The lookup is a POST to `{script_url}/application` with `{clientHost, clientPort, proxyPort}`, 12 s timeout, and at most 16 concurrent lookups.
  - The response (at most 384 KiB) is checked by `application_value` (id ≤512, name ≤256, kind ≤64, pid int, optional `bundleId`/`platform`, optional PNG data-URI icon ≤256 KiB) and `device_value`.
  - `device_value` accepts only `ios-simulator|android-emulator|android-device` ids matching `[A-Za-z0-9._:@-]{1,200}`, a 1..128 character name without control characters, and a kind and platform that match the prefix. It requires `clientIsLocal` true.
  - Lookups do not start while capture is paused, except for Android alias routing.
- **`devicePlatform`:** from `deviceKind` first, then user-agent substrings (android / iphone, ipad, ipod / macintosh, mac os x).
- **Wake (`B/service.py:1401-1428`):**
  - If the proxy is disabled, nothing happens.
  - If the listener is gone, `stop_proxy` and `start_proxy` run, returning `restartedListener:true`.
  - Otherwise every proxy connection is closed except those holding a paused gate, in-flight flows are cancelled with `WAKE_RESET_REASON`, and the count is returned.
- **TLS failures (`B/service.py:911-953`):** `tlsFailure` is stored as `{side,reason,at,likelyCause}`.
  - `likelyCause` values are `untrusted-ca`, `pinning`, `protocol`, `unknown`, picked by the heuristics in `tls_failure_cause`.
  - A failure creates an error CONNECT record if none exists (not while paused).
  - A client that closes after the TLS handshake without sending a request is flagged `closed-after-handshake`.
- **Tunnel handling:**
  - A CONNECT record is `kind:"tunnel"`, `url:"host:port"`, `method:"CONNECT"`.
  - It is replaced by the first inspected request on that client connection.
  - On client disconnect a tunnel finishes as `complete`.
  - `interrupt_newly_inspected_tunnels` closes live tunnels that a TLS-pattern change newly makes inspectable. It marks them `state:"interrupted"` with `SSL_INTERRUPTION_REASON`.

### 4.10 Codecs (`B/codecs.py`)

- **Profile:** `{id,name,pattern(required),enabled,bundleId?,kind,compression,keyFormat,decodeSource?,encodeSource?,allowEditing}`.
  - At most 100 profiles. Any other field is rejected as "Unknown codec field; keys must use the session key endpoint".
  - `kind` ∈ base64, aes-cbc, aes-ctr, custom-js. `compression` ∈ none, gzip. `keyFormat` ∈ base64, native64.
  - Source fields are at most 100000 characters.
- **Keys:** only in the in-memory `codec_keys`; never persisted or put in workspaces.
  - `base64` format: decodes to 16, 24 or 32 bytes.
  - `native64`: exactly 64 ASCII characters; the key is `s[52:56]+s[3:7]+s[10:14]+s[17:21]` (16 bytes).
- **Transform:** bodies must be text of at most 4 MiB (UTF-8).
  - Decode: base64 (strict) → for AES, the first 16 bytes are the IV, then CBC (PKCS7) or CTR → optional gzip (bounded, must reach EOF with no trailing data) → UTF-8.
  - Encode: the reverse, with a random 16-byte IV.
  - Errors are normalised to "Codec failed: check key, format, compression and complete body".
- **Selection:** the first enabled profile whose pattern matches the URL, optionally filtered by `codecId`. If `bundleId` is set, the `x-bundle-id` header of the message must equal it. A `bodyUnavailable` or `bodyTruncated` value is refused.
- **Custom JS:** the same QuickJS worker, `POST /execute` with a wrapper script. `editable` requires `allowEditing` and, for custom codecs, an `encodeSource`.
- **Decoded edits (`prepare_decoded`):**
  - Response-stage gates only.
  - `x-nonce` and `x-bundle-id` headers are protected and restored.
  - An unchanged decoded body keeps the original body bytes.
  - Otherwise the new body is encoded and the encode-then-decode round trip is verified before the gate is released.

### 4.11 Custom fields (`B/custom_fields.py`)

- **Config limits:** at most 50 fields; each field has 1 to 10 `locations {pattern, method, source, path}`; `source` ∈ request, response, event, requestHeader, responseHeader; a header source takes a header name, other sources a JSONPath.
- **Value caps:** `MAX_VALUES=5` distinct values, `MAX_TEXT=256` characters (`MAX_FULL_TEXT=64 KiB` for the inspector), `MAX_EVENTS=20000`, `EVENT_BUDGET=32 MiB`.
- **Result per field:** `{id,name,locations,values,summaries,count,state,limited,note?}` with `state` ∈ found / pending / missing / unknown. `pending` applies while a record is unfinished and a location source is response, event or responseHeader.
- **Evaluation:**
  - Strings render raw; other values render as compact JSON.
  - `[N items]` and `{N keys}` summaries are produced for containers.
  - Tunnels have no fields.
  - SSE events are read incrementally past a cursor.
  - Bodies are re-parsed only when the body string changes.
- **Worker:** a background loop evaluates queued ids, newest first, in 8 ms slices, and publishes `changed()` at most every 100 ms.
- **Scripted fields (`:252-340`):** `POST {worker}/custom-field` with `{source, hook:"onCustomField", values, context:{name,url,method}}`, 2 s timeout, Bearer token. The result must be an array. The script-transformed values go to rows (`display`). Input values are never exposed for a scripted field.
- **`/api/records/{id}/fields`:** `evaluate_full` evaluates scripts under `field_script_lock`.

### 4.12 Timings (`B/timings.py`)

- **`record.timings` (epoch ms):** `requestStart, connectStart, tcpSetup, tlsSetup, requestSent, responseHeaders, responseEnd, connectMs, tlsMs, serverMs, requestMs, downloadMs, pausedMs`. Missing values are omitted.
- **Derivations:**
  - `requestSent` = `max(forwarded_at, tls_done or tcp_done)`.
  - `serverMs` = `responseHeaders − requestSent`.
  - `requestMs` = `requestSent − requestStart − connectMs − tlsMs − request-pause`.
  - `downloadMs` = `responseEnd − responseHeaders − response-pause`.
  - `pausedMs` = request pause + response pause.
- Timings are observational only, and not computed for Map Local responses.

---

## 5. Existing backend tests (`T = B/tests`): what each verifies, for 1-to-1 Rust test mapping

Tests are plain `unittest`, run with `package.json:26` → `.venv/bin/python -m unittest discover -s backend/tests`. Integration and HTTP/2 tests run a real proxy and a real origin on loopback.

| File | Tests (line) and behaviour covered |
|---|---|
| `T/test_applications.py` | Delayed lookup does not block rules or a completed request (90). CONNECT and later HTTP share one lookup (113). Delayed lookup updates the completed tunnel on disk (127). Metadata reaches multiple records (140). Port reuse does not inherit application (153) or device (244). Lookup failure leaves unknown, with no traffic error (168, 250). No lookup while paused (181). Shutdown cancels the lookup (187). Concurrency and tracking bounds (197). Simulator, emulator and Mac are separate devices on loopback (217). Device identity beats a misleading user agent and follows late lookups (232). Application and device validation (260-317). Deleting by `deviceId` (334). |
| `T/test_body_preview.py` | Compressed bodies are bounded without changing wire bytes (20). Charset and binary kept (37). gzip members share the limit (49). Malformed encoding is opaque and forwarded (53). Oversized plain body allocates no base64 (59). Sizes are decoded vs encoded (70-93). |
| `T/test_codecs.py` | Round trip and corrupt input (12). No-op, nonce and failure (24). Sandbox encode failure does not release the gate (41). Session key not persisted; stale gate (66). |
| `T/test_custom_fields.py` | Config validation, all sources, legacy and flat migration (75-150). Extraction: matching, caps, summaries, full values, case-insensitive headers, states and notes, distinct limited events (152-264). Locations: merge, state precedence (266-371). Cache: revision reuse, parse once, incremental events, saturation, restart, scan limit, LRU full cache, forget and discard (373-493). Background worker: rows never evaluate; results bump revision; coalescing; newest-first slices (495-608). API: PUT rebuilds rows, `changed` throttled, `/fields` route, **scripted fields publish display values only** (711), and PUT clears the full cache (610-736). |
| `T/test_daily_tools.py` | JSONPath quoted keys, wildcards and limits (33). Large-integer text and null (43). Deadline, duplicate and terminal events (55). Incomplete retention never passes assertions (66). Invalid paths and modes rejected (74). Capture warning and legacy timing are unknown (84). Archive is immutable and reopenable; import never replaces live (104). Import is atomic and checks the count (124). Normalized record that cannot be re-imported is rejected (132). Preferences use revision and survive restart (140). Repeat replay bounds, sequential results, stop on error, cancel owned flow, proxy stop cancels sleeping job (158-224). |
| `T/test_dependency_patch.py` | The mitmproxy patch preserves code and licence, rehashes every file; rejects changed upstream bytes or metadata; audit queries the upstream version (15-66). Build tooling, not the proxy contract. |
| `T/test_development_settings.py` | The dev default port does not override saved settings; invalid dev ports rejected (9-25). |
| `T/test_device_routing.py` (new) | Android `10.0.2.2` alias for loopback HTTP, CONNECT and WebSocket preserves the request (47). LAN alias never rewritten (70). Unattributed and Mac clients keep their destination (76). This-Mac dev server beyond Metro needs destination approval (84). Dev ports allowed and others denied even with approval (89). HTTP and CONNECT 403 while paused (99). Paused capture still passes allowed traffic (115). Local clients unrestricted; listener ports override the allowlist (136). Loopback clients reach any local port (143). Rebinding to this Mac is blocked even for an approved name (151). Interface probe binds without connecting (158). |
| `T/test_engine.py` | The patch installs hooks without editing the dependency (11). Pause queue limit counts the current queue, not drained bytes (28). |
| `T/test_event_storage.py` | JSON SSE summary follows retained events (32). JSON detection bounds (48). Events append without rewriting the record row (54). Reload restores events and sizes (69). Eviction and delete remove event rows (82). Allowlist change rebuilds the retention index (94). **Retention reorder and pin tracking (100, new).** **Delta serialises only dirty rows and tracks icon removal (118, new).** Exports restore `rawBase64` (145). Running gap stats equal sorted stats (151). |
| `T/test_export_all.py` | Complete retained session, UI filters ignored (30). Empty session and authentication (52). Icon refresh keeps identity and rejects mismatched ids (57). |
| `T/test_folders.py` | Create, rename, move, delete, restart (37). Validation and missing ids (76). Rules reject missing or cross-kind folders without mutation (95). Delete rolls back on DB failure (110). Nested folders, order, enabled cascade (124). Legacy config defaults to no folders (164). |
| `T/test_http2_compat.py` | Request and SSE arrive incrementally (117). Resetting one stream keeps others (167). Duplicate Host rejected before origin (191). Untrusted upstream certificate rejected (214). |
| `T/test_integration.py` | Paused proxy skips all rules and preserves compressed SSE (203). Pause releases scripted request, response and event originals (220). Pause cancels an awaited script, and a late result cannot apply (239). REST, auth, WebSocket, capture, export and delete (254). SSE wire and decompress (270). SSE status live and on client disconnect (278). Compressed REST expansion limits capture, not forwarding (291). Large SSE events (309), large compressed stream after the capture limit (316), huge SSE event streams exactly without capture (327), oversized SSE retains the first error (338). WebSocket upgrade passes (349). Metro chunked bundle and HMR (357). Event breakpoint edit allows a concurrent flow (379). Request and response breakpoints edit the actual wire (398). HTTPS tunnel then inspection on a new connection (417). Enabling inspection interrupts only matching live tunnels (458). Map Local skips origin; response gate sees script (546). Pause local-response gate fetches the original origin (562). Oversized upload never reaches the origin (577). Network throttle keeps SSE incremental (594). Pause bypasses map and cancels delays (606, 623). Upload and download preserve bytes (633). Lab replay and timed fixture (644). Scenarios context and once (676), disconnect after one event (689). Invalid replay and fixture requests (704). Codec decoded response edit and no-op reach the client (733). Failed encode stays pending, pause preserves wire (764). |
| `T/test_lab.py` | Once-then-upstream, reset on reload (23). Context and pause (37). Validation (45). Fixture validation and complete event count (52). Fixture requires body and preserves encoding (73). Timed fixture does not shorten long gaps (81). Fixture uses transmitted edited event bytes (90). |
| `T/test_lan_guard.py` | LAN off by default (36). **Approval expires after 24 hours (40, renamed).** Pre-expiry devices start their window now (61; name still says seven days). Expiry off and on (72). State reports lifetime (90). Loopback never restricted (94). Unknown device refused until approved (100). Denied device is not re-prompted (117). Request bound (126). **Pending requests survive retries and new addresses (131, new).** **Revocation and expiry close active clients (142, new).** Settings validation (157). Inspected storage setting (168). Restricted addresses incl. `fec0::1`, `64:ff9b::a00:1`, `64:ff9b:1::1` (185). LAN device cannot reach private or own addresses (191). Names checked by resolved address (205). Allowed destinations reachable (217). Connected peer rechecked (231). **Revoked device cannot open a new upstream connection (241, new).** Validators (249). |
| `T/test_large_body.py` | 32 MiB REST pass-through (content-length 128, chunked 131). Opaque chunked breakpoint has an editable body (134). Large response breakpoint edits headers only (163, 166). Script body edit is rejected (212). No-content statuses drop stream and framing (220). Framing edits rejected before mutation (231). |
| `T/test_pause.py` | Paused requests and responses keep message state (24). Pause releases every gate with the original before scripts (44). Pause discards a late script even after resume (68). Existing SSE flushes a partial frame without parsing more (85). Unchanged active hooks do not round-trip messages (99). |
| `T/test_proxy_lifecycle.py` | Stop releases the listener; play restarts on the same port (47). Occupied port restores the previous listener (61). **Wake closes idle client connections and keeps the listener (83, new).** **Wake restarts a stopped listener (101, new).** **Wake leaves a stopped proxy stopped (111, new).** Gate has no timeout (116). Startup on an occupied port reports the error and recovers (125). |
| `T/test_retention.py` | Allowlisted domains are exempt from limited eviction (18). Others are capped oldest first (32). Inspected records stay after leaving the allowlist (40). Allowlisted budget bounded (49) and follows the setting (63). `discard_captures` empties memory and DB but keeps settings (73). |
| `T/test_rules_revision.py` | Missing and stale revision cannot replace rules (23). Revision survives restart and tracks folder and rule changes (44). Workspace rule replacement invalidates open drafts (62). |
| `T/test_search.py` | Scopes search only their contents (28). Modes and missing contents (38). Unretained body warns and cannot match negative (46). Cache invalidates after changes (56). Polling rechecks only changed captures (62). API validates inputs (78). Zero-event SSE and legacy summary (92). Duration tracks terminal time (103). |
| `T/test_security.py` | Token and origin before state and mutation (31). Exact Host required (45). WebSocket query token does not authorize REST (53). **Query tokens and dev origins rejected by default (58, new).** **Breakpoint approval bound to the validated edit (64, new).** **TLS baseline conflict preserves desktop changes (86, new).** **Response preview shows status, changed headers, body summary (93, new).** **MCP SSE edit needs approval (107, new).** Preflight is narrow; invalid fixture header is atomic (116). |
| `T/test_service.py` | **Plain flow saves once per stage (11, new).** Device platform uses evidence, not IP (35). Duplicate headers and status edit (40). Header injection rejected before mutation (49). Status edit preserves binary body (57). No-content status removes body and length (64). Empty allowlist matches nothing (72). Tunnel reset uses the same patterns and cleans the registry (78). Unchanged WebSocket upgrade keeps handshake (111). Intentional tunnel interruption survives lifecycle callbacks (119). Legacy interruption migration preserves genuine errors (152). Changing a response into a WebSocket upgrade is rejected (174). Streamed request preserves unavailable body and framing (179). |
| `T/test_sse.py` | Split UTF-8, CRLF, multiple events (6). BOM, comments, invalid fields keep frames (16). Incomplete final line and EOF do not dispatch (32, 39). Edit round trip (44). Huge retry is opaque (50). Injection rejected (59). Oversized event rejected and fallback preserves completed events (63, 67). |
| `T/test_sse_decoding.py` | Brotli output per step is bounded (23). |
| `T/test_sse_status.py` | Live phases (11). End reasons from mitmproxy messages (20). Finish records reason, detail and time once (30). Clean end and proxy kill (39). Legacy raw end reason (48). |
| `T/test_state_polling.py` | Rows omit icons; unchanged polls are tiny (37). `since` returns changed rows and order only (59). Record events compact and incremental (83). `/api/pending` lists gates only (97). |
| `T/test_timings.py` | Breakdown from epoch seconds (14). Breakpoint time is not server time (25). Missing values omitted (36). Reused connection has no handshake (40). Gap stats (45). |
| `T/test_tls_failure.py` | Untrusted-CA record created (19). Attaches to an existing tunnel (28). Disconnect after other handshakes is pinning (36). Repeated failure on a working device is pinning (42). Server-side and protocol (49). Paused capture records nothing (55). Close after handshake without a request is flagged (60). Close without TLS is not flagged (71). |
| `T/test_traffic_rules.py` | Validation defaults and rejections (45). Persistence, revision and legacy config (70). Map Remote rewrites origin, keeps path and query, overrides headers (88). Keep-host, port, scheme and path boundary (102). No match or apply when disabled or paused (114). Rewrite request and response headers, status, body (123). Body rewrite skips SSE, streamed, binary and oversized bodies (144). Compressed bodies decoded with a bound (157). **Block responds without upstream and has precedence over Map Local (181).** Block `close` kills the flow and records the rule (192). **Map Local precedes Remote and request Rewrite; pause passes through (201).** Oversized upload matching Block is rejected before origin (223). |
| `T/test_traffic_tools.py` | Map Local first match, pause, persistence (31). Pause cancels delay and keeps pass-through (50). Pin survives eviction and restart (61). Invalid input rejected (73). Oversized upload rejected before origin (84). Pause at the local-response gate discards the map before send (95). |
| `T/test_traffic_tools_revision.py` | Missing and stale revision preserve newer config (24). Workspace load invalidates a stale draft (48). |
| `T/test_workspaces.py` | Round trip and validation before apply (26). Codecs exclude keys, session keys kept (47). Persistence failure restores all memory (60). |

JS-side tests under `/Users/salomohutapea/tvlk/streamglass/tests/*.test.mjs` (Electron, MCP, device setup) are outside the backend and were not catalogued.

---

## 6. Caveats and ambiguities for the Rust port

1. **Spec source:** use the working tree. HEAD is out of date for the LAN guard, device identity, wake, approvals and custom-field scripts.
2. **Order wording:** if the orchestrator wants "Block → Map Local → Map Remote → Rewrite → Script → Breakpoint" to hold, that is a behaviour change from the Python backend. Scripts and breakpoints actually run before Block and Map Local on the request stage.
3. **Script worker is external:** the scripts, codecs and custom-field scripts all POST to `STREAMGLASS_SCRIPT_URL`, implemented in `electron/script-service.mjs` (outside `backend/`). The Rust port needs either the same HTTP contract or an embedded JS engine.
4. **Two unwrapped surfaces:**
   - `/api/state` and WebSocket bodies are built from Python `json.dumps`, with `ensure_ascii=True` on the wire (state rows use compact separators), while stored payloads use `ensure_ascii=False`. Byte parity matters only for the approval stamp, but keep both modes in mind.
   - `export-all` writes version 1 and cannot be re-imported (import wants version 2).
5. **Quirks worth preserving or deciding on:**
   - `HTTPNotFound(text=…)` loses its custom message in the JSON error body.
   - `/api/search` ids follow dict order, not `startedAt`.
   - `not_contains` skips records with no texts.
   - Startup loads only 1000 rows even though the inspected group can hold 5000 (`B/service.py:263`).
   - `productivity_revision` is not persisted.
   - The server accepts unknown keys in rules.
6. **Not checked:** I did not read the bodies of unchanged tests beyond their names and the diffs. I did not run anything, so no claim here depends on a passing or failing test.