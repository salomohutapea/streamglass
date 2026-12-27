//! Bounded in-process QuickJS sandbox and worker pool.
//!
//! Executes traffic hooks, custom-field scripts, and custom JS body codecs inside isolated
//! per-invocation QuickJS runtimes with memory, stack, interrupt, timeout, and output caps.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use rquickjs::context::EvalOptions;
use rquickjs::{CaughtError, Coerced, Context, Error as QuickJsError, FromJs, Promise, Runtime};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::types::{
    CUSTOM_FIELD_WALL_TIMEOUT_MS, CodecScriptRequest, CodecScriptResult, CustomFieldContext,
    CustomFieldScriptRequest, CustomFieldScriptResult, INTERRUPT_DEADLINE_MS, MAX_CODEC_BODY_BYTES,
    MAX_CODEC_SOURCE_CHARS, MAX_CONCURRENT_CUSTOM_FIELDS, MAX_CONCURRENT_SCRIPTS,
    MAX_CONSOLE_LOG_CHARS, MAX_CONSOLE_LOGS, MAX_CUSTOM_FIELD_INPUT_BYTES,
    MAX_CUSTOM_FIELD_SOURCE_CHARS, MAX_CUSTOM_FIELD_VALUE_CODEPOINTS, MAX_CUSTOM_FIELD_VALUES,
    MAX_OUTPUT_BYTES, MAX_STACK_BYTES, MAX_TRAFFIC_INPUT_BYTES, MAX_TRAFFIC_SOURCE_CHARS,
    MEMORY_LIMIT_BYTES, ScriptError, ScriptHook, ScriptRequest, ScriptResult, WALL_TIMEOUT_MS,
};

/// Resource limits and concurrency configuration for [`ScriptSandbox`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxConfig {
    /// QuickJS heap limit in bytes.
    pub memory_limit_bytes: usize,
    /// QuickJS call stack limit in bytes.
    pub max_stack_bytes: usize,
    /// QuickJS bytecode interrupt deadline.
    pub interrupt_deadline: Duration,
    /// Hard wall-clock timeout for traffic and codec scripts.
    pub wall_timeout: Duration,
    /// Hard wall-clock timeout for `onCustomField` scripts.
    pub custom_field_wall_timeout: Duration,
    /// Maximum serialized JSON output size in bytes.
    pub max_output_bytes: usize,
    /// Maximum concurrent traffic/codec worker executions.
    pub max_concurrent_scripts: usize,
    /// Maximum concurrent `onCustomField` worker executions.
    pub max_concurrent_custom_fields: usize,
}

impl Default for SandboxConfig {
    fn default() -> Self {
        Self {
            memory_limit_bytes: MEMORY_LIMIT_BYTES,
            max_stack_bytes: MAX_STACK_BYTES,
            interrupt_deadline: Duration::from_millis(INTERRUPT_DEADLINE_MS),
            wall_timeout: Duration::from_millis(WALL_TIMEOUT_MS),
            custom_field_wall_timeout: Duration::from_millis(CUSTOM_FIELD_WALL_TIMEOUT_MS),
            max_output_bytes: MAX_OUTPUT_BYTES,
            max_concurrent_scripts: MAX_CONCURRENT_SCRIPTS,
            max_concurrent_custom_fields: MAX_CONCURRENT_CUSTOM_FIELDS,
        }
    }
}

/// Live concurrency telemetry for [`ScriptSandbox`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SandboxStats {
    /// Currently running traffic/codec scripts.
    pub active_scripts: usize,
    /// Peak concurrent traffic/codec scripts observed.
    pub peak_scripts: usize,
    /// Currently running `onCustomField` scripts.
    pub active_custom_fields: usize,
    /// Peak concurrent `onCustomField` scripts observed.
    pub peak_custom_fields: usize,
}

#[derive(Debug, Clone, Copy)]
struct SemaphoreSnapshot {
    active: usize,
    peak: usize,
}

#[derive(Debug)]
struct SemaphoreState {
    active: usize,
    peak: usize,
}

#[derive(Debug)]
struct Semaphore {
    max: usize,
    state: Mutex<SemaphoreState>,
    cv: Condvar,
}

impl Semaphore {
    fn new(max: usize) -> Arc<Self> {
        Arc::new(Self {
            max: max.max(1),
            state: Mutex::new(SemaphoreState { active: 0, peak: 0 }),
            cv: Condvar::new(),
        })
    }

    fn acquire(self: &Arc<Self>) -> SemaphorePermit {
        let mut guard = self.state.lock().expect("semaphore mutex poisoned");
        while guard.active >= self.max {
            guard = self.cv.wait(guard).expect("semaphore mutex poisoned");
        }
        guard.active += 1;
        guard.peak = guard.peak.max(guard.active);
        SemaphorePermit {
            sem: Arc::clone(self),
        }
    }

    fn try_acquire(self: &Arc<Self>) -> Option<SemaphorePermit> {
        let mut guard = self.state.lock().expect("semaphore mutex poisoned");
        if guard.active >= self.max {
            return None;
        }
        guard.active += 1;
        guard.peak = guard.peak.max(guard.active);
        Some(SemaphorePermit {
            sem: Arc::clone(self),
        })
    }

    fn snapshot(&self) -> SemaphoreSnapshot {
        let guard = self.state.lock().expect("semaphore mutex poisoned");
        SemaphoreSnapshot {
            active: guard.active,
            peak: guard.peak,
        }
    }
}

struct SemaphorePermit {
    sem: Arc<Semaphore>,
}

impl Drop for SemaphorePermit {
    fn drop(&mut self) {
        let mut guard = self.sem.state.lock().expect("semaphore mutex poisoned");
        guard.active = guard.active.saturating_sub(1);
        self.sem.cv.notify_one();
    }
}

#[derive(Debug)]
struct SandboxInner {
    config: SandboxConfig,
    script_slots: Arc<Semaphore>,
    custom_field_slots: Arc<Semaphore>,
}

/// Bounded in-process QuickJS script sandbox matching `script-service.mjs` / `script-worker.mjs`.
///
/// Each invocation runs inside a disposable `Runtime` + `Context` on a dedicated OS thread with
/// strict heap, stack, interrupt-deadline, wall-timeout, output-size, and concurrency caps.
#[derive(Debug, Clone)]
pub struct ScriptSandbox {
    inner: Arc<SandboxInner>,
}

impl Default for ScriptSandbox {
    fn default() -> Self {
        Self::new()
    }
}

impl ScriptSandbox {
    /// Create a sandbox with Streamglass default limits.
    #[must_use]
    pub fn new() -> Self {
        Self::with_config(SandboxConfig::default())
    }

    /// Create a sandbox with custom [`SandboxConfig`] limits.
    #[must_use]
    pub fn with_config(config: SandboxConfig) -> Self {
        let script_slots = Semaphore::new(config.max_concurrent_scripts);
        let custom_field_slots = Semaphore::new(config.max_concurrent_custom_fields);
        Self {
            inner: Arc::new(SandboxInner {
                config,
                script_slots,
                custom_field_slots,
            }),
        }
    }

    /// Return the active configuration.
    #[must_use]
    pub fn config(&self) -> &SandboxConfig {
        &self.inner.config
    }

    /// Return active and peak concurrency counts for both execution lanes.
    #[must_use]
    pub fn stats(&self) -> SandboxStats {
        let scripts = self.inner.script_slots.snapshot();
        let custom_fields = self.inner.custom_field_slots.snapshot();
        SandboxStats {
            active_scripts: scripts.active,
            peak_scripts: scripts.peak,
            active_custom_fields: custom_fields.active,
            peak_custom_fields: custom_fields.peak,
        }
    }

    /// Execute a traffic hook (`onRequest`, `onResponse`, or `onEvent`), waiting for a slot.
    pub fn execute(&self, request: ScriptRequest) -> Result<ScriptResult, ScriptError> {
        let input_json = prepare_traffic_input(&request)?;
        let permit = self.inner.script_slots.acquire();
        run_in_worker(
            permit,
            &self.inner.config,
            self.inner.config.wall_timeout,
            request.source,
            input_json,
        )
    }

    /// Execute a traffic hook without blocking on concurrency capacity (`CapacityReached` if full).
    pub fn try_execute(&self, request: ScriptRequest) -> Result<ScriptResult, ScriptError> {
        let input_json = prepare_traffic_input(&request)?;
        let permit = self
            .inner
            .script_slots
            .try_acquire()
            .ok_or(ScriptError::CapacityReached)?;
        run_in_worker(
            permit,
            &self.inner.config,
            self.inner.config.wall_timeout,
            request.source,
            input_json,
        )
    }

    /// Execute an `onCustomField` script on the dedicated serial lane (2 s wall timeout).
    pub fn execute_custom_field(
        &self,
        request: CustomFieldScriptRequest,
    ) -> Result<CustomFieldScriptResult, ScriptError> {
        let input_json = prepare_custom_field_input(&request)?;
        let permit = self.inner.custom_field_slots.acquire();
        let res = run_in_worker(
            permit,
            &self.inner.config,
            self.inner.config.custom_field_wall_timeout,
            request.source,
            input_json,
        )?;
        parse_custom_field_result(res)
    }

    /// Execute an `onCustomField` script without blocking if the serial lane is busy.
    pub fn try_execute_custom_field(
        &self,
        request: CustomFieldScriptRequest,
    ) -> Result<CustomFieldScriptResult, ScriptError> {
        let input_json = prepare_custom_field_input(&request)?;
        let permit = self
            .inner
            .custom_field_slots
            .try_acquire()
            .ok_or(ScriptError::CapacityReached)?;
        let res = run_in_worker(
            permit,
            &self.inner.config,
            self.inner.config.custom_field_wall_timeout,
            request.source,
            input_json,
        )?;
        parse_custom_field_result(res)
    }

    /// Execute a `custom-js` body codec profile (`encodeSource` / `decodeSource`).
    pub fn execute_codec(
        &self,
        request: CodecScriptRequest,
    ) -> Result<CodecScriptResult, ScriptError> {
        let script_req = prepare_codec_request(request)?;
        let res = self.execute(script_req)?;
        parse_codec_result(res)
    }

    /// Execute a `custom-js` body codec profile without blocking on concurrency capacity.
    pub fn try_execute_codec(
        &self,
        request: CodecScriptRequest,
    ) -> Result<CodecScriptResult, ScriptError> {
        let script_req = prepare_codec_request(request)?;
        let res = self.try_execute(script_req)?;
        parse_codec_result(res)
    }
}

/// Create and configure a bounded QuickJS runtime matching Streamglass sandbox defaults.
pub fn create_sandboxed_runtime(
    memory_limit_bytes: usize,
    max_stack_size_bytes: usize,
    cancelled: Arc<AtomicBool>,
) -> Result<Runtime, ScriptError> {
    create_runtime_with_interrupt(
        memory_limit_bytes,
        max_stack_size_bytes,
        Box::new(move || cancelled.load(Ordering::Relaxed)),
    )
}

fn create_runtime_with_interrupt(
    memory_limit_bytes: usize,
    max_stack_size_bytes: usize,
    interrupt_handler: Box<dyn FnMut() -> bool + Send + 'static>,
) -> Result<Runtime, ScriptError> {
    let runtime = Runtime::new()?;
    runtime.set_memory_limit(memory_limit_bytes);
    runtime.set_max_stack_size(max_stack_size_bytes);
    runtime.set_interrupt_handler(Some(interrupt_handler));
    Ok(runtime)
}

#[derive(Serialize)]
struct WorkerTrafficInput<'a> {
    hook: &'static str,
    context: &'a Value,
    url: &'a str,
    request: &'a Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    response: Option<&'a Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    event: Option<&'a Value>,
}

#[derive(Serialize)]
struct WorkerCustomFieldInput<'a> {
    hook: &'static str,
    values: &'a [String],
    context: &'a CustomFieldContext,
}

#[derive(Deserialize)]
struct WorkerOutput {
    #[serde(default)]
    value: Value,
    #[serde(default)]
    logs: Vec<String>,
}

fn prepare_traffic_input(request: &ScriptRequest) -> Result<String, ScriptError> {
    if request.source.encode_utf16().count() > MAX_TRAFFIC_SOURCE_CHARS {
        return Err(ScriptError::InvalidInput("Invalid script or hook".into()));
    }
    let empty_context;
    let context_ref = if request.context.is_null() {
        empty_context = Value::Object(Map::new());
        &empty_context
    } else {
        &request.context
    };
    let wire_input = WorkerTrafficInput {
        hook: request.hook.as_str(),
        context: context_ref,
        url: &request.url,
        request: &request.request,
        response: match request.hook {
            ScriptHook::OnResponse => Some(request.response.as_ref().unwrap_or(&Value::Null)),
            _ => request.response.as_ref(),
        },
        event: match request.hook {
            ScriptHook::OnEvent => Some(request.event.as_ref().unwrap_or(&Value::Null)),
            _ => request.event.as_ref(),
        },
    };
    let input_json =
        serde_json::to_string(&wire_input).map_err(|e| ScriptError::InvalidInput(e.to_string()))?;
    // Account for the `source` size as well when checking the 8 MiB payload limit.
    let total_size = input_json.len().saturating_add(request.source.len());
    if total_size > MAX_TRAFFIC_INPUT_BYTES {
        return Err(ScriptError::InputTooLarge {
            size: total_size,
            limit: MAX_TRAFFIC_INPUT_BYTES,
        });
    }
    Ok(input_json)
}

fn prepare_custom_field_input(request: &CustomFieldScriptRequest) -> Result<String, ScriptError> {
    if request.source.encode_utf16().count() > MAX_CUSTOM_FIELD_SOURCE_CHARS {
        return Err(ScriptError::InvalidInput("Invalid script or hook".into()));
    }
    if request.values.len() > MAX_CUSTOM_FIELD_VALUES
        || request
            .values
            .iter()
            .any(|v| v.chars().count() > MAX_CUSTOM_FIELD_VALUE_CODEPOINTS)
    {
        return Err(ScriptError::InvalidInput(
            "Invalid custom field values".into(),
        ));
    }
    let wire_input = WorkerCustomFieldInput {
        hook: "onCustomField",
        values: &request.values,
        context: &request.context,
    };
    let input_json =
        serde_json::to_string(&wire_input).map_err(|e| ScriptError::InvalidInput(e.to_string()))?;
    let total_size = input_json.len().saturating_add(request.source.len());
    if total_size > MAX_CUSTOM_FIELD_INPUT_BYTES {
        return Err(ScriptError::InputTooLarge {
            size: total_size,
            limit: MAX_CUSTOM_FIELD_INPUT_BYTES,
        });
    }
    Ok(input_json)
}

fn parse_custom_field_result(res: ScriptResult) -> Result<CustomFieldScriptResult, ScriptError> {
    match res.value {
        Value::Array(values) => Ok(CustomFieldScriptResult { values }),
        _ => Err(ScriptError::InvalidReturnValue(
            "Custom field scripts must return an array of JSON values".into(),
        )),
    }
}

fn prepare_codec_request(request: CodecScriptRequest) -> Result<ScriptRequest, ScriptError> {
    if request.source.trim().is_empty() {
        return Err(ScriptError::InvalidInput(
            "Custom codec source is unavailable".into(),
        ));
    }
    if request.source.encode_utf16().count() > MAX_CODEC_SOURCE_CHARS {
        return Err(ScriptError::InvalidInput(
            "Custom codec source exceeds 100000 characters".into(),
        ));
    }
    validate_codec_body(&request.body)?;

    // Exact wrapper from backend/codecs.py:121, with newlines around user source so trailing
    // line comments cannot swallow the closing parenthesis.
    let wrapper = format!(
        concat!(
            "const onResponse = async (context,url,request,response) => {{ ",
            "const codec = (\n{}\n); ",
            "const body = await codec(response.body, response.headers, context); ",
            "if (typeof body !== \"string\") throw Error(\"Codec must return text\"); ",
            "return {{...response,body}}; ",
            "}};"
        ),
        request.source
    );

    let req_ctx = if request.request.is_null() {
        Value::Object(Map::new())
    } else {
        request.request
    };
    let context = serde_json::json!({
        "direction": request.direction.as_str(),
        "url": request.url,
        "request": req_ctx,
    });

    let mut response_obj = match request.response {
        Value::Object(map) => map,
        Value::Null => Map::new(),
        _ => {
            return Err(ScriptError::InvalidInput(
                "Codec response must be a JSON object".into(),
            ));
        }
    };
    response_obj.insert("body".into(), Value::String(request.body));

    Ok(ScriptRequest::on_response(
        wrapper,
        request.url,
        context,
        req_ctx,
        Value::Object(response_obj),
    ))
}

fn parse_codec_result(res: ScriptResult) -> Result<CodecScriptResult, ScriptError> {
    let body = res
        .value
        .as_object()
        .and_then(|obj| obj.get("body"))
        .and_then(Value::as_str)
        .ok_or_else(|| ScriptError::InvalidReturnValue("Codec must return text".into()))?
        .to_owned();
    validate_codec_body(&body)?;
    Ok(CodecScriptResult {
        body,
        logs: res.logs,
    })
}

fn validate_codec_body(body: &str) -> Result<(), ScriptError> {
    if body.len() > MAX_CODEC_BODY_BYTES {
        return Err(ScriptError::InvalidInput(
            "Codec body must be text under 4 MiB".into(),
        ));
    }
    Ok(())
}

fn run_in_worker(
    permit: SemaphorePermit,
    config: &SandboxConfig,
    wall_timeout: Duration,
    source: String,
    input_json: String,
) -> Result<ScriptResult, ScriptError> {
    let memory_limit_bytes = config.memory_limit_bytes;
    let max_stack_bytes = config.max_stack_bytes;
    let interrupt_deadline = config.interrupt_deadline;
    let max_output_bytes = config.max_output_bytes;
    let cancelled = Arc::new(AtomicBool::new(false));
    let worker_cancelled = Arc::clone(&cancelled);

    let (tx, rx) = mpsc::sync_channel::<Result<ScriptResult, ScriptError>>(1);
    let spawn_result = std::thread::Builder::new()
        .name("streamglass-qjs".into())
        .spawn(move || {
            // Keep the concurrency permit owned by the worker thread so a stalled runtime
            // continues occupying its slot until cleanup completes.
            let permit = permit;
            let result = execute_quickjs_sync(
                memory_limit_bytes,
                max_stack_bytes,
                interrupt_deadline,
                max_output_bytes,
                worker_cancelled,
                &source,
                &input_json,
            );
            // Free the slot before reporting: a caller that starts another script as soon as this
            // one returns must not find it still counted as running.
            drop(permit);
            let _ = tx.send(result);
        });

    if let Err(err) = spawn_result {
        return Err(ScriptError::Execution(format!(
            "Failed to spawn script worker thread: {err}"
        )));
    }

    match rx.recv_timeout(wall_timeout) {
        Ok(res) => res,
        Err(RecvTimeoutError::Timeout) => {
            cancelled.store(true, Ordering::Relaxed);
            tracing::warn!(
                timeout_ms = wall_timeout.as_millis() as u64,
                "QuickJS worker hit wall-clock timeout"
            );
            Err(ScriptError::DeadlineExceeded(
                "Script deadline exceeded".into(),
            ))
        }
        Err(RecvTimeoutError::Disconnected) => {
            cancelled.store(true, Ordering::Relaxed);
            tracing::error!("QuickJS worker exited without sending a result");
            Err(ScriptError::WorkerExited)
        }
    }
}

fn build_guest_program(source: &str) -> String {
    // Isolate user source inside a nested parameterless arrow function so `var logs`,
    // `const console`/`function console()`, or top-level `return` cannot collide with `__sg_*`
    // variables or exit the outer async IIFE before serializing the response.
    format!(
        r#"(() => {{
  const __sg_input = globalThis.__streamglass_input;
  delete globalThis.__streamglass_input;
  return (async () => {{
    const __sg_logs = [];
    const __sg_formatLogArg = (x) => {{
      if (typeof x === 'string') return x;
      if (x === undefined) return 'undefined';
      if (typeof x === 'bigint') return x.toString();
      try {{
        const ancestors = [];
        const json = JSON.stringify(x, function (_k, v) {{
          if (typeof v === 'bigint') return v.toString();
          if (typeof v !== 'object' || v === null) return v;
          while (ancestors.length > 0 && ancestors[ancestors.length - 1] !== this) {{
            ancestors.pop();
          }}
          if (ancestors.includes(v)) return '[Circular]';
          ancestors.push(v);
          return v;
        }});
        return json === undefined ? String(x) : json;
      }} catch (_err) {{
        try {{
          return String(x);
        }} catch (_err2) {{
          return '[Unprintable]';
        }}
      }}
    }};
    const __sg_pushLog = (...args) => {{
      if (__sg_logs.length < {MAX_CONSOLE_LOGS}) {{
        const line = args.map(__sg_formatLogArg).join(' ').slice(0, {MAX_CONSOLE_LOG_CHARS});
        __sg_logs.push(line);
      }}
    }};
    const __sg_console = Object.freeze({{
      log: __sg_pushLog,
      warn: __sg_pushLog,
      error: __sg_pushLog
    }});
    const __sg_rawHooks = ((console, input) => (() => {{
      {source}
      return {{
        onRequest: typeof onRequest === 'function' ? onRequest : undefined,
        onResponse: typeof onResponse === 'function' ? onResponse : undefined,
        onEvent: typeof onEvent === 'function' ? onEvent : undefined,
        onCustomField: typeof onCustomField === 'function' ? onCustomField : undefined
      }};
    }})())(__sg_console, __sg_input);
    const __sg_hooks =
      __sg_rawHooks && typeof __sg_rawHooks === 'object' ? __sg_rawHooks : {{}};
    const __sg_candidate = __sg_hooks[__sg_input.hook];
    const __sg_fn = typeof __sg_candidate === 'function' ? __sg_candidate : undefined;
    const __sg_field = __sg_input.hook === 'onCustomField';
    if (__sg_field && !__sg_fn) throw new Error('Define an onCustomField function');
    const __sg_value = __sg_field
      ? __sg_input.values
      : __sg_input.hook === 'onRequest'
        ? __sg_input.request
        : __sg_input.hook === 'onResponse'
          ? __sg_input.response
          : __sg_input.event;
    const __sg_args = __sg_field
      ? [__sg_value.slice(), __sg_input.context]
      : [__sg_input.context || {{}}, __sg_input.url, __sg_input.request];
    if (__sg_input.hook === 'onResponse') __sg_args.push(__sg_input.response);
    if (__sg_input.hook === 'onEvent') __sg_args.push(__sg_input.event);
    const __sg_result = __sg_fn ? await __sg_fn(...__sg_args) : __sg_value;
    return JSON.stringify({{
      value: __sg_result === undefined ? __sg_value : __sg_result,
      logs: __sg_field ? [] : __sg_logs
    }});
  }})();
}})()"#
    )
}

fn execute_quickjs_sync(
    memory_limit_bytes: usize,
    max_stack_bytes: usize,
    interrupt_deadline: Duration,
    max_output_bytes: usize,
    cancelled: Arc<AtomicBool>,
    source: &str,
    input_json: &str,
) -> Result<ScriptResult, ScriptError> {
    let deadline = Instant::now() + interrupt_deadline;
    let timed_out = Arc::new(AtomicBool::new(false));
    let timed_out_handler = Arc::clone(&timed_out);

    let runtime = create_runtime_with_interrupt(
        memory_limit_bytes,
        max_stack_bytes,
        Box::new(move || {
            if cancelled.load(Ordering::Relaxed) || Instant::now() > deadline {
                timed_out_handler.store(true, Ordering::Relaxed);
                true
            } else {
                false
            }
        }),
    )?;

    let context = Context::full(&runtime)?;
    let program = build_guest_program(source);

    let output: WorkerOutput = context.with(|ctx| {
        let input_val = ctx
            .json_parse(input_json.as_bytes())
            .map_err(|err| classify_js_error(&ctx, err, &timed_out))?;
        ctx.globals()
            .set("__streamglass_input", input_val)
            .map_err(|err| classify_js_error(&ctx, err, &timed_out))?;

        let mut opts = EvalOptions::default();
        opts.global = true;
        opts.strict = false;
        opts.filename = Some("user-hook.js".to_string());

        let promise: Promise<'_> = ctx
            .eval_with_options(program, opts)
            .map_err(|err| classify_js_error(&ctx, err, &timed_out))?;

        let result_value: rquickjs::Value<'_> = promise
            .finish()
            .map_err(|err| classify_js_error(&ctx, err, &timed_out))?;

        let Some(js_str) = result_value.as_string() else {
            return Err(ScriptError::UnresolvedPromise);
        };
        let cstr = js_str
            .clone()
            .to_cstring()
            .map_err(|err| classify_js_error(&ctx, err, &timed_out))?;
        if cstr.len() > max_output_bytes {
            return Err(ScriptError::OutputTooLarge);
        }
        let validated = cstr
            .validate()
            .map_err(|err| classify_js_error(&ctx, err, &timed_out))?;
        serde_json::from_str(validated.as_str())
            .map_err(|err| ScriptError::InvalidReturnValue(err.to_string()))
    })?;

    Ok(ScriptResult {
        value: output.value,
        logs: output.logs,
    })
}

fn classify_js_error<'js>(
    ctx: &rquickjs::Ctx<'js>,
    err: QuickJsError,
    timed_out: &AtomicBool,
) -> ScriptError {
    if timed_out.load(Ordering::Relaxed) {
        return ScriptError::DeadlineExceeded("Script exceeded execution deadline".into());
    }
    match err {
        QuickJsError::WouldBlock => ScriptError::UnresolvedPromise,
        QuickJsError::Allocation => ScriptError::MemoryLimitExceeded,
        other => match CaughtError::from_error(ctx, other) {
            CaughtError::Exception(exception) => {
                let message = exception.message().unwrap_or_else(|| exception.to_string());
                classify_error_message(message, timed_out)
            }
            CaughtError::Value(val) => {
                let message = Coerced::<String>::from_js(ctx, val)
                    .map(|c| c.0)
                    .unwrap_or_else(|_| "JavaScript exception".to_string());
                classify_error_message(message, timed_out)
            }
            CaughtError::Error(QuickJsError::Allocation) => ScriptError::MemoryLimitExceeded,
            CaughtError::Error(QuickJsError::WouldBlock) => ScriptError::UnresolvedPromise,
            CaughtError::Error(e) => {
                ScriptError::Execution(format!("QuickJS execution error: {e}"))
            }
        },
    }
}

fn classify_error_message(message: String, timed_out: &AtomicBool) -> ScriptError {
    if timed_out.load(Ordering::Relaxed) || message.eq_ignore_ascii_case("interrupted") {
        ScriptError::DeadlineExceeded(message)
    } else if message.to_ascii_lowercase().contains("out of memory") {
        ScriptError::MemoryLimitExceeded
    } else {
        ScriptError::Execution(message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quickjs_runtime_limits_compile() {
        let flag = Arc::new(AtomicBool::new(false));
        let rt = create_sandboxed_runtime(8 * 1024 * 1024, 256 * 1024, flag)
            .expect("create quickjs runtime");
        let _ctx = Context::full(&rt).expect("create context");
    }
}
