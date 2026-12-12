//! Device log streams. Drivers say which command streams a device's log and in what format;
//! [`LogHub`] runs one stream per device into a bounded buffer that callers page through.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::process::{LineSink, ProcessSpawner, RunningProcess};
use crate::runner::{BoxFuture, PlatformError};

/// Lines kept per device.
pub const LOG_BUFFER_LINES: usize = 5000;
pub const MAX_LOG_QUERY_LINES: usize = 1000;
const MAX_MESSAGE_CHARS: usize = 4000;
/// Streams nobody read for this long are stopped.
const IDLE_STREAM: Duration = Duration::from_secs(120);
const PROCESS_CACHE: Duration = Duration::from_secs(5);

static LOGCAT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(\d\d-\d\d \d\d:\d\d:\d\d\.\d+)\s+(\d+)\s+(\d+)\s+([VDIWEFA])\s+(.*?)\s*: ?(.*)$")
        .expect("valid logcat regex")
});

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LogLevel {
    Debug,
    Info,
    Warning,
    Error,
    Fault,
}

impl LogLevel {
    pub const ALL: [Self; 5] = [
        Self::Debug,
        Self::Info,
        Self::Warning,
        Self::Error,
        Self::Fault,
    ];

    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Debug => "Debug",
            Self::Info => "Info",
            Self::Warning => "Warning",
            Self::Error => "Error",
            Self::Fault => "Fault",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LogLine {
    pub seq: u64,
    /// As the device printed it; formats differ between platforms.
    pub time: String,
    pub level: LogLevel,
    pub process: String,
    pub pid: Option<u32>,
    /// Subsystem and category on Apple platforms, the tag on Android.
    pub tag: String,
    pub message: String,
}

/// How a driver's log command prints lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogFormat {
    /// `log stream --style ndjson`.
    AppleNdjson,
    /// `logcat -v threadtime`.
    Logcat,
}

impl LogFormat {
    /// One printed line as a [`LogLine`] without its sequence number; `None` for banners.
    #[must_use]
    pub fn parse(self, line: &str) -> Option<LogLine> {
        match self {
            Self::AppleNdjson => parse_apple(line),
            Self::Logcat => parse_logcat(line),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogCommand {
    pub program: String,
    pub args: Vec<String>,
    pub format: LogFormat,
}

/// Processes that belong to one app, for filtering a device-wide stream.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AppProcesses {
    pub names: Vec<String>,
    pub pids: Vec<u32>,
    /// Subsystem or tag prefix the app logs under.
    pub tag_prefix: Option<String>,
}

impl AppProcesses {
    #[must_use]
    pub fn matches(&self, line: &LogLine) -> bool {
        line.pid.is_some_and(|pid| self.pids.contains(&pid))
            || self.names.iter().any(|n| n == &line.process)
            || self
                .tag_prefix
                .as_deref()
                .is_some_and(|prefix| line.tag.starts_with(prefix))
    }
}

/// A device family that can stream its log.
pub trait LogProvider: Send + Sync {
    fn log_command<'a>(
        &'a self,
        device_id: &'a str,
    ) -> BoxFuture<'a, Result<LogCommand, PlatformError>>;

    fn app_processes<'a>(
        &'a self,
        device_id: &'a str,
        bundle_id: &'a str,
    ) -> BoxFuture<'a, Result<AppProcesses, PlatformError>>;
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LogQuery {
    /// Only lines after this sequence number.
    pub after: Option<u64>,
    pub limit: usize,
    pub min_level: LogLevel,
    /// Only lines from this app's processes.
    pub bundle_id: Option<String>,
    /// Case-insensitive text in the message, process or tag.
    pub text: Option<String>,
}

impl Default for LogQuery {
    fn default() -> Self {
        Self {
            after: None,
            limit: 500,
            min_level: LogLevel::Debug,
            bundle_id: None,
            text: None,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LogBatch {
    pub lines: Vec<LogLine>,
    /// Pass as `after` to get only newer lines.
    pub cursor: u64,
    pub streaming: bool,
}

struct Buffer {
    lines: VecDeque<LogLine>,
    next_seq: u64,
}

struct Stream {
    buffer: Arc<Mutex<Buffer>>,
    process: Mutex<Box<dyn RunningProcess>>,
    last_read: Mutex<Instant>,
}

impl Stream {
    fn running(&self) -> bool {
        !self.process.lock().has_exited()
    }
}

/// One log stream per device, started on first read and stopped when idle.
pub struct LogHub {
    spawner: Arc<dyn ProcessSpawner>,
    streams: Arc<Mutex<HashMap<String, Arc<Stream>>>>,
    /// Held while a stream is being started so two readers never start two.
    starting: tokio::sync::Mutex<()>,
    idle: Duration,
    processes: Mutex<HashMap<(String, String), (Instant, AppProcesses)>>,
}

impl std::fmt::Debug for LogHub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LogHub")
            .field("streams", &self.streams.lock().len())
            .finish_non_exhaustive()
    }
}

impl LogHub {
    #[must_use]
    pub fn new(spawner: Arc<dyn ProcessSpawner>) -> Self {
        Self::with_idle(spawner, IDLE_STREAM)
    }

    /// A hub that stops streams nobody has read for `idle`, even when no one reads any more.
    #[must_use]
    pub fn with_idle(spawner: Arc<dyn ProcessSpawner>, idle: Duration) -> Self {
        let streams: Arc<Mutex<HashMap<String, Arc<Stream>>>> = Arc::default();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let weak = Arc::downgrade(&streams);
            let every = (idle / 4).max(Duration::from_millis(10));
            runtime.spawn(async move {
                loop {
                    tokio::time::sleep(every).await;
                    let Some(streams) = weak.upgrade() else {
                        return;
                    };
                    reap(&streams, idle, None);
                }
            });
        }
        Self {
            spawner,
            streams,
            starting: tokio::sync::Mutex::new(()),
            idle,
            processes: Mutex::new(HashMap::new()),
        }
    }

    pub async fn read(
        &self,
        provider: &dyn LogProvider,
        device_id: &str,
        query: &LogQuery,
    ) -> Result<LogBatch, PlatformError> {
        if let Some(bundle) = &query.bundle_id {
            super::actions::validate_bundle_id(bundle)?;
        }
        self.stop_idle(device_id);
        let stream = self.stream(provider, device_id).await?;
        *stream.last_read.lock() = Instant::now();
        let app = match &query.bundle_id {
            Some(bundle) => Some(self.app_processes(provider, device_id, bundle).await),
            None => None,
        };
        let needle = query
            .text
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_lowercase);
        let limit = query.limit.clamp(1, MAX_LOG_QUERY_LINES);
        let buffer = stream.buffer.lock();
        let mut lines: Vec<LogLine> = buffer
            .lines
            .iter()
            .rev()
            .filter(|l| query.after.is_none_or(|after| l.seq > after))
            .filter(|l| l.level >= query.min_level)
            .filter(|l| app.as_ref().is_none_or(|a| a.matches(l)))
            .filter(|l| {
                needle.as_deref().is_none_or(|n| {
                    l.message.to_lowercase().contains(n)
                        || l.process.to_lowercase().contains(n)
                        || l.tag.to_lowercase().contains(n)
                })
            })
            .take(limit)
            .cloned()
            .collect();
        lines.reverse();
        let cursor = buffer.next_seq.saturating_sub(1);
        drop(buffer);
        Ok(LogBatch {
            lines,
            cursor,
            streaming: stream.running(),
        })
    }

    /// Stop every stream; used when the app quits.
    pub fn stop_all(&self) {
        self.streams.lock().clear();
    }

    async fn stream(
        &self,
        provider: &dyn LogProvider,
        device_id: &str,
    ) -> Result<Arc<Stream>, PlatformError> {
        let _starting = self.starting.lock().await;
        if let Some(stream) = self.streams.lock().get(device_id).cloned()
            && stream.running()
        {
            return Ok(stream);
        }
        let command = provider.log_command(device_id).await?;
        let buffer = Arc::new(Mutex::new(Buffer {
            lines: VecDeque::new(),
            next_seq: 1,
        }));
        let sink_buffer = Arc::clone(&buffer);
        let format = command.format;
        let sink: LineSink = Arc::new(move |raw: &str| {
            if let Some(mut line) = format.parse(raw) {
                let mut buffer = sink_buffer.lock();
                line.seq = buffer.next_seq;
                buffer.next_seq += 1;
                if buffer.lines.len() >= LOG_BUFFER_LINES {
                    buffer.lines.pop_front();
                }
                buffer.lines.push_back(line);
            }
        });
        let args: Vec<&str> = command.args.iter().map(String::as_str).collect();
        let process = self.spawner.spawn_lines(&command.program, &args, sink)?;
        let stream = Arc::new(Stream {
            buffer,
            process: Mutex::new(process),
            last_read: Mutex::new(Instant::now()),
        });
        self.streams
            .lock()
            .insert(device_id.to_string(), Arc::clone(&stream));
        Ok(stream)
    }

    async fn app_processes(
        &self,
        provider: &dyn LogProvider,
        device_id: &str,
        bundle_id: &str,
    ) -> AppProcesses {
        let key = (device_id.to_string(), bundle_id.to_string());
        if let Some((at, cached)) = self.processes.lock().get(&key)
            && at.elapsed() < PROCESS_CACHE
        {
            return cached.clone();
        }
        let found = provider
            .app_processes(device_id, bundle_id)
            .await
            .unwrap_or_else(|_| AppProcesses {
                tag_prefix: Some(bundle_id.to_string()),
                ..AppProcesses::default()
            });
        self.processes
            .lock()
            .insert(key, (Instant::now(), found.clone()));
        found
    }

    fn stop_idle(&self, keep: &str) {
        reap(&self.streams, self.idle, Some(keep));
    }

    /// Devices with a stream running right now.
    #[must_use]
    pub fn active_streams(&self) -> usize {
        self.streams.lock().len()
    }
}

/// Drop streams nobody read for `idle`; dropping one kills its process.
fn reap(streams: &Mutex<HashMap<String, Arc<Stream>>>, idle: Duration, keep: Option<&str>) {
    streams
        .lock()
        .retain(|id, s| Some(id.as_str()) == keep || s.last_read.lock().elapsed() < idle);
}

fn clip(message: &str) -> String {
    if message.chars().count() <= MAX_MESSAGE_CHARS {
        message.to_string()
    } else {
        let mut out: String = message.chars().take(MAX_MESSAGE_CHARS).collect();
        out.push('…');
        out
    }
}

fn parse_apple(line: &str) -> Option<LogLine> {
    let value: Value = serde_json::from_str(line.trim()).ok()?;
    let object = value.as_object()?;
    let text = |key: &str| object.get(key).and_then(Value::as_str).unwrap_or_default();
    let message = object.get("eventMessage").and_then(Value::as_str)?;
    let level = match text("messageType") {
        "Debug" => LogLevel::Debug,
        "Error" => LogLevel::Error,
        "Fault" => LogLevel::Fault,
        _ => LogLevel::Info,
    };
    let process = text("processImagePath")
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .to_string();
    let tag = match (text("subsystem"), text("category")) {
        ("", _) => String::new(),
        (subsystem, "") => subsystem.to_string(),
        (subsystem, category) => format!("{subsystem}:{category}"),
    };
    Some(LogLine {
        seq: 0,
        time: text("timestamp").to_string(),
        level,
        process,
        pid: object
            .get("processID")
            .and_then(Value::as_u64)
            .and_then(|p| u32::try_from(p).ok()),
        tag,
        message: clip(message),
    })
}

fn parse_logcat(line: &str) -> Option<LogLine> {
    let caps = LOGCAT_RE.captures(line.trim_end_matches('\r'))?;
    let level = match &caps[4] {
        "V" | "D" => LogLevel::Debug,
        "I" => LogLevel::Info,
        "W" => LogLevel::Warning,
        "E" => LogLevel::Error,
        _ => LogLevel::Fault,
    };
    Some(LogLine {
        seq: 0,
        time: caps[1].to_string(),
        level,
        process: String::new(),
        pid: caps[2].parse().ok(),
        tag: caps[5].to_string(),
        message: clip(&caps[6]),
    })
}

#[cfg(test)]
mod tests {
    use super::super::process::testing::MockSpawner;
    use super::*;

    struct FakeProvider;

    impl LogProvider for FakeProvider {
        fn log_command<'a>(
            &'a self,
            _device_id: &'a str,
        ) -> BoxFuture<'a, Result<LogCommand, PlatformError>> {
            Box::pin(async {
                Ok(LogCommand {
                    program: "adb".into(),
                    args: vec!["logcat".into()],
                    format: LogFormat::Logcat,
                })
            })
        }

        fn app_processes<'a>(
            &'a self,
            _device_id: &'a str,
            _bundle_id: &'a str,
        ) -> BoxFuture<'a, Result<AppProcesses, PlatformError>> {
            Box::pin(async {
                Ok(AppProcesses {
                    pids: vec![42],
                    ..AppProcesses::default()
                })
            })
        }
    }

    #[tokio::test]
    async fn two_readers_share_one_stream() {
        let spawner = Arc::new(MockSpawner::default());
        let hub = LogHub::new(spawner.clone());
        let query = LogQuery::default();
        let (a, b) = tokio::join!(
            hub.read(&FakeProvider, "d1", &query),
            hub.read(&FakeProvider, "d1", &query)
        );
        a.unwrap();
        b.unwrap();
        assert_eq!(spawner.spawned.lock().len(), 1);
    }

    #[tokio::test]
    async fn a_stream_nobody_reads_is_stopped_on_its_own() {
        let spawner = Arc::new(MockSpawner::default());
        let hub = LogHub::with_idle(spawner.clone(), Duration::from_millis(40));
        hub.read(&FakeProvider, "d1", &LogQuery::default())
            .await
            .unwrap();
        assert_eq!(hub.active_streams(), 1);
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(hub.active_streams(), 0);
    }

    #[test]
    fn parses_apple_ndjson_and_skips_banners() {
        assert!(parse_apple("Filtering the log data using \"type == 1024\"").is_none());
        let line = parse_apple(
            r#"{"timestamp":"2026-12-11 10:00:00.1+0000","messageType":"Error","processImagePath":"/x/Travel.app/Travel","processID":77,"subsystem":"com.example.travel","category":"net","eventMessage":"Request failed"}"#,
        )
        .unwrap();
        assert_eq!(line.level, LogLevel::Error);
        assert_eq!(line.process, "Travel");
        assert_eq!(line.pid, Some(77));
        assert_eq!(line.tag, "com.example.travel:net");
    }

    #[test]
    fn parses_logcat_threadtime() {
        let line =
            parse_logcat("12-11 14:05:38.123  1234  1250 W OkHttp  : slow response").unwrap();
        assert_eq!(line.level, LogLevel::Warning);
        assert_eq!(line.pid, Some(1234));
        assert_eq!(line.tag, "OkHttp");
        assert_eq!(line.message, "slow response");
        assert!(parse_logcat("--------- beginning of main").is_none());
    }

    #[tokio::test]
    async fn hub_streams_filters_and_pages() {
        let spawner = Arc::new(MockSpawner::default());
        let hub = LogHub::new(spawner.clone());
        let device = "android-device:SERIAL1";
        let first = hub
            .read(&FakeProvider, device, &LogQuery::default())
            .await
            .unwrap();
        assert!(first.lines.is_empty());
        assert!(first.streaming);
        spawner.emit("12-11 14:05:38.123    42    42 I App: hello");
        spawner.emit("12-11 14:05:38.124    99    99 E Other: boom");
        let all = hub
            .read(&FakeProvider, device, &LogQuery::default())
            .await
            .unwrap();
        assert_eq!(all.lines.len(), 2);
        assert_eq!(all.cursor, 2);
        let app = LogQuery {
            bundle_id: Some("com.example".into()),
            ..LogQuery::default()
        };
        let mine = hub.read(&FakeProvider, device, &app).await.unwrap();
        assert_eq!(mine.lines.len(), 1);
        assert_eq!(mine.lines[0].message, "hello");
        let errors = LogQuery {
            min_level: LogLevel::Error,
            ..LogQuery::default()
        };
        let errs = hub.read(&FakeProvider, device, &errors).await.unwrap();
        assert_eq!(errs.lines.len(), 1);
        let newer = LogQuery {
            after: Some(2),
            ..LogQuery::default()
        };
        assert!(
            hub.read(&FakeProvider, device, &newer)
                .await
                .unwrap()
                .lines
                .is_empty()
        );
        assert_eq!(spawner.spawned.lock().len(), 1);
    }
}
