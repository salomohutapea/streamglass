use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::json;
use streamglass_scripts::{
    CodecDirection, CodecScriptRequest, CustomFieldContext, CustomFieldScriptRequest,
    MAX_CODEC_BODY_BYTES, MAX_CONSOLE_LOG_CHARS, MAX_CONSOLE_LOGS, MAX_CUSTOM_FIELD_INPUT_BYTES,
    MAX_CUSTOM_FIELD_SOURCE_CHARS, MAX_CUSTOM_FIELD_VALUE_CODEPOINTS, MAX_CUSTOM_FIELD_VALUES,
    MAX_TRAFFIC_INPUT_BYTES, MAX_TRAFFIC_SOURCE_CHARS, SandboxConfig, ScriptError, ScriptRequest,
    ScriptSandbox,
};

#[test]
fn isolated_request_hook_changes_only_its_returned_data() {
    let sandbox = ScriptSandbox::new();
    let result = sandbox
        .execute(ScriptRequest::on_request(
            r#"async function onRequest(ctx, url, request) { request.headers.push(["X-Test", "yes"]); return request; }"#,
            "https://example.test",
            json!({ "flowId": "flow-1" }),
            json!({ "headers": [], "body": "" }),
        ))
        .expect("onRequest succeeds");

    assert_eq!(result.value["headers"], json!([["X-Test", "yes"]]));
}

#[test]
fn guest_source_can_read_original_input() {
    let result = ScriptSandbox::new()
        .execute(ScriptRequest::on_request(
            "function onRequest() { return { hook: input.hook, url: input.url }; }",
            "https://example.test",
            json!({}),
            json!({}),
        ))
        .expect("input is available to guest source");
    assert_eq!(
        result.value,
        json!({"hook": "onRequest", "url": "https://example.test"})
    );
}

#[test]
fn guest_has_no_node_process_or_require() {
    let sandbox = ScriptSandbox::new();
    let result = sandbox
        .execute(ScriptRequest::on_event(
            r#"function onEvent(ctx, url, request, event) { event.data = typeof process + ":" + typeof require; return event; }"#,
            "",
            json!({}),
            json!({}),
            json!({ "data": "" }),
        ))
        .expect("onEvent succeeds");

    assert_eq!(result.value["data"], json!("undefined:undefined"));
}

#[test]
fn infinite_hook_is_terminated() {
    let sandbox = ScriptSandbox::new();
    let start = Instant::now();
    let err = sandbox
        .execute(ScriptRequest::on_request(
            "function onRequest() { while (true) {} }",
            "https://example.test",
            json!({}),
            json!({}),
        ))
        .expect_err("infinite loop must fail");
    let elapsed = start.elapsed();

    let msg = err.to_string().to_ascii_lowercase();
    assert!(
        msg.contains("interrupt") || msg.contains("deadline"),
        "expected interrupt/deadline error, got: {err}"
    );
    assert!(
        elapsed < Duration::from_millis(1400),
        "expected interrupt deadline (~750ms) to fire before wall timeout, took {elapsed:?}"
    );
}

#[test]
fn custom_field_hook_transforms_display_values_in_existing_sandbox() {
    let sandbox = ScriptSandbox::new();
    let ctx = CustomFieldContext {
        name: "Greeting".into(),
        url: Some("https://example.test/api".into()),
        method: Some("GET".into()),
    };

    let result = sandbox
        .execute_custom_field(CustomFieldScriptRequest {
            source: r#"function onCustomField(values, context) { return [context.name + ": " + values[0].toUpperCase(), typeof process]; }"#.into(),
            values: vec!["hello".into()],
            context: ctx.clone(),
        })
        .expect("custom field transform succeeds");
    assert_eq!(
        result.values,
        vec![json!("Greeting: HELLO"), json!("undefined")]
    );

    let unchanged = sandbox
        .execute_custom_field(CustomFieldScriptRequest {
            source: "function onCustomField(values) { values.pop(); }".into(),
            values: vec!["hello".into()],
            context: ctx,
        })
        .expect("undefined return keeps original values");
    assert_eq!(unchanged.values, vec![json!("hello")]);
}

#[test]
fn response_hook_and_missing_hook_semantics() {
    let sandbox = ScriptSandbox::new();
    let res = sandbox
        .execute(ScriptRequest::on_response(
            r#"
            async function onResponse(ctx, url, request, response) {
                console.log("status", response.statusCode, "flow", ctx.flowId);
                return {
                    ...response,
                    statusCode: 201,
                    headers: [...response.headers, ["x-hook-url", url], ["x-req-method", request.method]],
                    body: response.body.toUpperCase()
                };
            }
            "#,
            "https://api.example.test/v1",
            json!({ "flowId": "f-42" }),
            json!({ "method": "POST", "headers": [] }),
            json!({ "statusCode": 200, "headers": [["content-type", "text/plain"]], "body": "ok" }),
        ))
        .expect("onResponse succeeds");

    assert_eq!(res.value["statusCode"], json!(201));
    assert_eq!(res.value["body"], json!("OK"));
    assert_eq!(
        res.value["headers"],
        json!([
            ["content-type", "text/plain"],
            ["x-hook-url", "https://api.example.test/v1"],
            ["x-req-method", "POST"]
        ])
    );
    assert_eq!(res.logs, vec!["status 200 flow f-42"]);

    // Missing traffic hook returns original stage value unchanged.
    let passthrough = sandbox
        .execute(ScriptRequest::on_request(
            "function helper() { return 1; }",
            "https://example.test",
            json!({}),
            json!({ "headers": [["a", "b"]], "body": "raw" }),
        ))
        .expect("missing traffic hook passes through");
    assert_eq!(
        passthrough.value,
        json!({ "headers": [["a", "b"]], "body": "raw" })
    );

    // Missing onCustomField throws an explicit error.
    let err = sandbox
        .execute_custom_field(CustomFieldScriptRequest {
            source: "function onRequest(c, u, r) { return r; }".into(),
            values: vec!["x".into()],
            context: CustomFieldContext::default(),
        })
        .expect_err("missing onCustomField must error");
    assert!(err.to_string().contains("Define an onCustomField function"));
}

#[test]
fn sandbox_isolation_blocks_all_host_and_runtime_apis() {
    let sandbox = ScriptSandbox::new();
    let res = sandbox
        .execute(ScriptRequest::on_request(
            r#"
            function onRequest(ctx, url, req) {
                const input = "shadowed-user-input";
                const value = "shadowed-user-value";
                const result = "shadowed-user-result";
                return {
                    process: typeof process,
                    require: typeof require,
                    fetch: typeof fetch,
                    deno: typeof globalThis.Deno,
                    buffer: typeof Buffer,
                    globalObj: typeof global,
                    setTimeout: typeof setTimeout,
                    setInterval: typeof setInterval,
                    print: typeof print,
                    xhr: typeof XMLHttpRequest,
                    ws: typeof WebSocket,
                    leakedInput: typeof globalThis.__streamglass_input,
                    shadowCheck: [input, value, result].join(",")
                };
            }
            "#,
            "https://example.test",
            json!({}),
            json!({}),
        ))
        .expect("isolation probe succeeds");

    for key in [
        "process",
        "require",
        "fetch",
        "deno",
        "buffer",
        "globalObj",
        "setTimeout",
        "setInterval",
        "print",
        "xhr",
        "ws",
        "leakedInput",
    ] {
        assert_eq!(
            res.value[key],
            json!("undefined"),
            "expected {key} undefined"
        );
    }
    assert_eq!(
        res.value["shadowCheck"],
        json!("shadowed-user-input,shadowed-user-value,shadowed-user-result")
    );
}

#[test]
fn console_capture_supports_log_warn_error_and_enforces_bounds() {
    let sandbox = ScriptSandbox::new();
    let res = sandbox
        .execute(ScriptRequest::on_request(
            r#"
            function onRequest(ctx, url, req) {
                console.log("hello", { a: 1 });
                console.warn("careful");
                console.error("boom", 42);
                console.log("x".repeat(3000));
                for (let i = 0; i < 150; i++) {
                    console.log("line-" + i);
                }
                return { frozen: Object.isFrozen(console) };
            }
            "#,
            "https://example.test",
            json!({}),
            json!({}),
        ))
        .expect("console bounds test succeeds");

    assert_eq!(res.value["frozen"], json!(true));
    assert_eq!(res.logs.len(), MAX_CONSOLE_LOGS);
    assert_eq!(res.logs[0], r#"hello {"a":1}"#);
    assert_eq!(res.logs[1], "careful");
    assert_eq!(res.logs[2], "boom 42");
    assert_eq!(res.logs[3].len(), MAX_CONSOLE_LOG_CHARS);
}

#[test]
fn uncatchable_interrupt_and_microtask_loop_are_terminated() {
    let sandbox = ScriptSandbox::new();

    // `try/catch` must not swallow the deadline interrupt.
    let err = sandbox
        .execute(ScriptRequest::on_request(
            "function onRequest() { try { while (true) {} } catch (e) { return { caught: true }; } }",
            "https://example.test",
            json!({}),
            json!({}),
        ))
        .expect_err("try/catch must not bypass interrupt");
    assert!(matches!(err, ScriptError::DeadlineExceeded(_)));

    // Infinite async await loop must also terminate within deadline.
    let err = sandbox
        .execute(ScriptRequest::on_request(
            "async function onRequest() { while (true) { await Promise.resolve(); } }",
            "https://example.test",
            json!({}),
            json!({}),
        ))
        .expect_err("async await loop must be interrupted");
    assert!(
        matches!(err, ScriptError::DeadlineExceeded(_)),
        "expected DeadlineExceeded for async loop, got: {err:?}"
    );

    // Never-settling promise fails cleanly instead of hanging.
    let err = sandbox
        .execute(ScriptRequest::on_request(
            "function onRequest() { return new Promise(() => {}); }",
            "https://example.test",
            json!({}),
            json!({}),
        ))
        .expect_err("unresolved promise must fail");
    assert!(matches!(err, ScriptError::UnresolvedPromise));
}

#[test]
fn memory_bomb_and_stack_overflow_are_rejected_cleanly() {
    let sandbox = ScriptSandbox::new();

    let mem_err = sandbox
        .execute(ScriptRequest::on_request(
            "function onRequest() { const chunks = []; while (true) { chunks.push(new Uint8Array(1024 * 1024)); } }",
            "https://example.test",
            json!({}),
            json!({}),
        ))
        .expect_err("memory bomb must hit 32 MiB limit");
    assert!(
        matches!(mem_err, ScriptError::MemoryLimitExceeded),
        "expected MemoryLimitExceeded, got: {mem_err}"
    );

    let stack_err = sandbox
        .execute(ScriptRequest::on_request(
            "function onRequest() { function recurse(n) { return recurse(n + 1); } return recurse(0); }",
            "https://example.test",
            json!({}),
            json!({}),
        ))
        .expect_err("infinite recursion must hit stack limit");
    assert!(
        matches!(stack_err, ScriptError::Execution(_)),
        "expected Execution stack overflow, got: {stack_err}"
    );
}

#[test]
fn output_cap_over_8_mib_is_rejected_cleanly() {
    let sandbox = ScriptSandbox::with_config(SandboxConfig {
        // Deadline behavior is tested separately. Give serialization time to reach the size check.
        interrupt_deadline: Duration::from_secs(5),
        wall_timeout: Duration::from_secs(8),
        ..SandboxConfig::default()
    });
    let err = sandbox
        .execute(ScriptRequest::on_request(
            "function onRequest() { return { blob: 'a'.repeat(9 * 1024 * 1024) }; }",
            "https://example.test",
            json!({}),
            json!({}),
        ))
        .expect_err("output > 8 MiB must be rejected");
    assert!(
        matches!(err, ScriptError::OutputTooLarge),
        "expected OutputTooLarge, got: {err}"
    );
}

#[test]
fn custom_codec_encode_and_decode_parity() {
    let sandbox = ScriptSandbox::new();
    let decode_source = r#"(body, headers, context) => {
        const prefix = context.direction + ":";
        if (!body.startsWith(prefix)) throw new Error("missing prefix");
        return body.slice(prefix.length) + "|hdr=" + headers[0][1];
    }"#;
    let encode_source =
        r#"async (body, headers, context) => context.direction + ":" + body.split("|hdr=")[0]"#;

    let decoded = sandbox
        .execute_codec(CodecScriptRequest {
            source: decode_source.into(),
            direction: CodecDirection::Decode,
            url: "https://api.example.test/items".into(),
            body: "decode:secret-payload".into(),
            request: json!({ "method": "GET" }),
            response: json!({ "statusCode": 200, "headers": [["x-bundle-id", "com.app.test"]] }),
        })
        .expect("custom codec decode succeeds");
    assert_eq!(decoded.body, "secret-payload|hdr=com.app.test");

    let encoded = sandbox
        .execute_codec(CodecScriptRequest {
            source: encode_source.into(),
            direction: CodecDirection::Encode,
            url: "https://api.example.test/items".into(),
            body: decoded.body,
            request: json!({ "method": "GET" }),
            response: json!({ "statusCode": 200, "headers": [["x-bundle-id", "com.app.test"]] }),
        })
        .expect("custom codec encode succeeds");
    assert_eq!(encoded.body, "encode:secret-payload");

    let non_text = sandbox
        .execute_codec(CodecScriptRequest {
            source: "(body) => 12345".into(),
            direction: CodecDirection::Decode,
            url: "https://api.example.test/items".into(),
            body: "abc".into(),
            request: json!({}),
            response: json!({ "headers": [] }),
        })
        .expect_err("non-string codec output must fail");
    assert!(non_text.to_string().contains("Codec must return text"));
}

#[test]
fn input_validation_caps_are_enforced() {
    let sandbox = ScriptSandbox::new();

    let too_long_src = "a".repeat(MAX_TRAFFIC_SOURCE_CHARS + 1);
    let err = sandbox
        .execute(ScriptRequest::on_request(
            too_long_src,
            "https://example.test",
            json!({}),
            json!({}),
        ))
        .expect_err("oversized traffic source rejected");
    assert!(matches!(err, ScriptError::InvalidInput(_)));

    let too_long_cf_src = "a".repeat(MAX_CUSTOM_FIELD_SOURCE_CHARS + 1);
    let err = sandbox
        .execute_custom_field(CustomFieldScriptRequest {
            source: too_long_cf_src,
            values: vec!["ok".into()],
            context: CustomFieldContext::default(),
        })
        .expect_err("oversized custom field source rejected");
    assert!(matches!(err, ScriptError::InvalidInput(_)));

    let too_many_values = vec!["v".into(); MAX_CUSTOM_FIELD_VALUES + 1];
    let err = sandbox
        .execute_custom_field(CustomFieldScriptRequest {
            source: "function onCustomField(v) { return v; }".into(),
            values: too_many_values,
            context: CustomFieldContext::default(),
        })
        .expect_err("> 5 custom field values rejected");
    assert!(matches!(err, ScriptError::InvalidInput(_)));

    let too_long_value = "x".repeat(MAX_CUSTOM_FIELD_VALUE_CODEPOINTS + 1);
    let err = sandbox
        .execute_custom_field(CustomFieldScriptRequest {
            source: "function onCustomField(v) { return v; }".into(),
            values: vec![too_long_value],
            context: CustomFieldContext::default(),
        })
        .expect_err("> 65536 codepoints value rejected");
    assert!(matches!(err, ScriptError::InvalidInput(_)));

    let err = sandbox
        .execute_codec(CodecScriptRequest {
            source: "(b) => b".into(),
            direction: CodecDirection::Decode,
            url: "https://example.test".into(),
            body: "b".repeat(MAX_CODEC_BODY_BYTES + 1),
            request: json!({}),
            response: json!({ "headers": [] }),
        })
        .expect_err("> 4 MiB codec body rejected");
    assert!(matches!(err, ScriptError::InvalidInput(_)));

    let non_array_cf = sandbox
        .execute_custom_field(CustomFieldScriptRequest {
            source: "function onCustomField() { return { not: 'an array' }; }".into(),
            values: vec!["x".into()],
            context: CustomFieldContext::default(),
        })
        .expect_err("non-array custom field output must fail");
    assert!(matches!(non_array_cf, ScriptError::InvalidReturnValue(_)));
}

#[test]
fn concurrency_cap_of_4_scripts_and_serial_custom_field_lane() {
    let sandbox = Arc::new(ScriptSandbox::new());
    let spin_source = r#"
        function onRequest(ctx, url, req) {
            const end = Date.now() + 120;
            while (Date.now() < end) {}
            return req;
        }
    "#;

    // Launch 8 concurrent scripts; peak active must never exceed 4, and total time >= 240 ms.
    let start = Instant::now();
    let mut handles = Vec::new();
    for i in 0..8 {
        let sb = Arc::clone(&sandbox);
        handles.push(thread::spawn(move || {
            sb.execute(ScriptRequest::on_request(
                spin_source,
                format!("https://example.test/{i}"),
                json!({}),
                json!({ "id": i }),
            ))
        }));
    }

    for h in handles {
        let res = h.join().expect("thread join").expect("script succeeds");
        assert!(res.value["id"].is_number());
    }
    let elapsed = start.elapsed();
    let stats = sandbox.stats();

    assert_eq!(stats.active_scripts, 0);
    assert!(
        stats.peak_scripts <= 4 && stats.peak_scripts >= 2,
        "expected peak concurrency in 2..=4, got {}",
        stats.peak_scripts
    );
    assert!(
        elapsed >= Duration::from_millis(200),
        "8 x 120ms scripts with 4 slots must take >= 200ms, took {elapsed:?}"
    );

    // Also verify `try_execute` fails with CapacityReached when all 4 slots are occupied.
    let busy_sandbox = Arc::new(ScriptSandbox::new());
    let mut blockers = Vec::new();
    for i in 0..4 {
        let sb = Arc::clone(&busy_sandbox);
        blockers.push(thread::spawn(move || {
            sb.execute(ScriptRequest::on_request(
                r#"function onRequest() { const end = Date.now() + 200; while (Date.now() < end) {} return {}; }"#,
                format!("https://busy.test/{i}"),
                json!({}),
                json!({}),
            ))
        }));
    }

    // Wait briefly for all 4 slots to become active.
    let wait_start = Instant::now();
    while busy_sandbox.stats().active_scripts < 4
        && wait_start.elapsed() < Duration::from_millis(150)
    {
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(busy_sandbox.stats().active_scripts, 4);

    let rejected = busy_sandbox
        .try_execute(ScriptRequest::on_request(
            "function onRequest(c, u, r) { return r; }",
            "https://busy.test/overflow",
            json!({}),
            json!({}),
        ))
        .expect_err("5th concurrent script must hit CapacityReached");
    assert!(matches!(rejected, ScriptError::CapacityReached));

    // Meanwhile, the dedicated custom-field lane (1 serial slot) remains independent!
    let cf_while_scripts_busy = busy_sandbox
        .try_execute_custom_field(CustomFieldScriptRequest {
            source: "function onCustomField(v) { return [v[0].toUpperCase()]; }".into(),
            values: vec!["independent".into()],
            context: CustomFieldContext::default(),
        })
        .expect("custom field lane should not be blocked by 4 traffic scripts");
    assert_eq!(cf_while_scripts_busy.values, vec![json!("INDEPENDENT")]);

    for b in blockers {
        b.join().expect("blocker join").expect("blocker succeeds");
    }
}

#[test]
fn serial_custom_field_lane_rejects_concurrent_try_execute_and_enforces_2s_timeout() {
    let sandbox = Arc::new(ScriptSandbox::new());
    let blocker_sb = Arc::clone(&sandbox);
    let blocker = thread::spawn(move || {
        blocker_sb.execute_custom_field(CustomFieldScriptRequest {
            source: r#"function onCustomField(values) {
                const end = Date.now() + 180;
                while (Date.now() < end) {}
                return values;
            }"#
            .into(),
            values: vec!["first".into()],
            context: CustomFieldContext::default(),
        })
    });

    let wait_start = Instant::now();
    while sandbox.stats().active_custom_fields < 1
        && wait_start.elapsed() < Duration::from_millis(120)
    {
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(sandbox.stats().active_custom_fields, 1);

    let err = sandbox
        .try_execute_custom_field(CustomFieldScriptRequest {
            source: "function onCustomField(v) { return v; }".into(),
            values: vec!["second".into()],
            context: CustomFieldContext::default(),
        })
        .expect_err("second concurrent custom field must hit CapacityReached");
    assert!(matches!(err, ScriptError::CapacityReached));

    let res = blocker
        .join()
        .expect("blocker join")
        .expect("first succeeds");
    assert_eq!(res.values, vec![json!("first")]);
    assert_eq!(sandbox.stats().peak_custom_fields, 1);
    assert_eq!(
        sandbox.config().custom_field_wall_timeout,
        Duration::from_millis(2000)
    );
}

#[test]
fn wall_timeout_payload_size_caps_and_syntax_error_handling() {
    // Verify hard wall-clock timeout returns DeadlineExceeded before interrupt fires.
    let short_wall = ScriptSandbox::with_config(SandboxConfig {
        interrupt_deadline: Duration::from_millis(300),
        wall_timeout: Duration::from_millis(60),
        ..SandboxConfig::default()
    });
    let start = Instant::now();
    let err = short_wall
        .execute(ScriptRequest::on_request(
            "function onRequest() { while (true) {} }",
            "https://example.test",
            json!({}),
            json!({}),
        ))
        .expect_err("wall timeout must fire");
    assert!(matches!(err, ScriptError::DeadlineExceeded(_)));
    assert!(start.elapsed() < Duration::from_millis(250));
    // Wait briefly so worker finishes cleanly at 300ms before sandbox drops.
    thread::sleep(Duration::from_millis(300));

    // Verify 8 MiB traffic input byte cap and 3 MiB custom-field input byte cap.
    let sandbox = ScriptSandbox::new();
    let big_body = "x".repeat(MAX_TRAFFIC_INPUT_BYTES + 1);
    let err = sandbox
        .execute(ScriptRequest::on_request(
            "function onRequest(c, u, r) { return r; }",
            "https://example.test",
            json!({}),
            json!({ "body": big_body }),
        ))
        .expect_err("> 8 MiB traffic input rejected");
    assert!(matches!(err, ScriptError::InputTooLarge { .. }));

    let big_cf_values = vec!["y".repeat(60_000); 5]; // ~300 KB (allowed)
    let ok_cf = sandbox
        .execute_custom_field(CustomFieldScriptRequest {
            source: "function onCustomField(v) { return [v.length]; }".into(),
            values: big_cf_values,
            context: CustomFieldContext::default(),
        })
        .expect("300 KB custom field input fits under 3 MiB");
    assert_eq!(ok_cf.values, vec![json!(5)]);

    // Confirm custom field input limit constant is 3 MiB.
    assert_eq!(MAX_CUSTOM_FIELD_INPUT_BYTES, 3 * 1024 * 1024);

    // Syntax error returns clean ScriptError::Execution.
    let syntax_err = sandbox
        .execute(ScriptRequest::on_request(
            "function onRequest( { broken",
            "https://example.test",
            json!({}),
            json!({}),
        ))
        .expect_err("syntax error must fail cleanly");
    assert!(matches!(syntax_err, ScriptError::Execution(_)));
}

#[test]
fn guest_scope_and_console_edge_cases_are_isolated() {
    let sandbox = ScriptSandbox::new();

    // User `var logs`, `const console`, top-level `return`, and trailing line comment must not
    // collide with sandbox internals or skip JSON serialization.
    let shadowed = sandbox
        .execute(ScriptRequest::on_request(
            r#"
            var logs = ["user-logs"];
            const console = { log: () => {} };
            function onRequest(ctx, url, req) {
                return { ...req, userLogs: logs.length };
            }
            return;
            // trailing comment"#,
            "https://example.test",
            json!({}),
            json!({ "ok": true }),
        ))
        .expect("shadowing logs/console and top-level return must not error");
    assert_eq!(shadowed.value, json!({ "ok": true }));
    assert!(shadowed.logs.is_empty());

    // `function console()` and `var logs` with active logging via `onRequest` before `return`
    // would skip hook extraction only after top-level return, while without top-level return
    // `var logs` must not collide with sandbox log capture.
    let var_logs = sandbox
        .execute(ScriptRequest::on_request(
            r#"
            var logs = 42;
            function onRequest(ctx, url, req) {
                const shared = { nested: 1 };
                const cyclic = { label: "loop" };
                cyclic.self = cyclic;
                console.log(undefined, 123n, { big: 456n }, cyclic, { a: shared, b: shared });
                return { ...req, logsVar: logs };
            }
            // trailing comment"#,
            "https://example.test",
            json!({}),
            json!({}),
        ))
        .expect("console edge cases must succeed");
    assert_eq!(var_logs.value["logsVar"], json!(42));
    assert_eq!(var_logs.logs.len(), 1);
    assert_eq!(
        var_logs.logs[0],
        r#"undefined 123 {"big":"456"} {"label":"loop","self":"[Circular]"} {"a":{"nested":1},"b":{"nested":1}}"#
    );

    // Custom codec ending with a `//` line comment must still parse cleanly.
    let codec_res = sandbox
        .execute_codec(CodecScriptRequest {
            source: "(body) => body.toUpperCase() // trailing codec comment".into(),
            direction: CodecDirection::Decode,
            url: "https://example.test".into(),
            body: "hello".into(),
            request: json!({}),
            response: json!({ "headers": [] }),
        })
        .expect("codec with trailing comment succeeds");
    assert_eq!(codec_res.body, "HELLO");
}
