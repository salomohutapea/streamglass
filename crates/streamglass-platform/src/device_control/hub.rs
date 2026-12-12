//! Routes device ids to the family that owns them.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::Utc;
use parking_lot::Mutex;

use super::activity::{ActivityEntry, ActivityLog};
use super::android::AndroidDriver;
use super::family::{DeviceDriver, DeviceFamily};
use super::input::{DeviceKey, InputCommand, InputSupport, ScreenPoint};
use super::inspect::ViewTree;
use super::logs::{LogBatch, LogHub, LogQuery};
use super::process::{ProcessSpawner, TokioProcessSpawner};
use super::profiler::ProfileSample;
use super::storage::{
    FileBytes, FileContents, FileEntry, PlistFormatter, PlutilFormatter, Previewer, StoragePath,
};
use super::{
    ActionOutcome, Capability, DeviceAction, DeviceApp, DeviceCatalog, DeviceKind, DeviceMedia,
    DeviceSource, MediaStore, SimulatorDriver, error_message, run_in_order, validate_device_id,
};
use crate::runner::{BoxFuture, CommandRunner, PlatformError};

/// Mirror frames kept per device; older ones are removed so the folder stays small.
const FRAMES_KEPT: u64 = 3;

/// Property lists shown as their raw text when no formatter is available.
struct RawPlist;

impl PlistFormatter for RawPlist {
    fn format<'a>(&'a self, file: &'a Path) -> BoxFuture<'a, Result<String, PlatformError>> {
        Box::pin(async move { Ok(String::from_utf8_lossy(&std::fs::read(file)?).into_owned()) })
    }
}

pub struct DeviceHub {
    families: Vec<DeviceFamily>,
    media: MediaStore,
    logs: LogHub,
    previewer: Previewer,
    activity: ActivityLog,
    frames: Mutex<HashMap<String, u64>>,
}

impl std::fmt::Debug for DeviceHub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeviceHub")
            .field("families", &self.families)
            .field("media", &self.media)
            .finish_non_exhaustive()
    }
}

impl DeviceHub {
    #[must_use]
    pub fn new(media_dir: PathBuf) -> Self {
        Self::with_services(media_dir, Arc::new(TokioProcessSpawner), Arc::new(RawPlist))
    }

    #[must_use]
    pub fn with_services(
        media_dir: PathBuf,
        spawner: Arc<dyn ProcessSpawner>,
        plist: Arc<dyn PlistFormatter>,
    ) -> Self {
        let media = MediaStore::new(media_dir);
        let previewer = Previewer::new(media.scratch_dir("previews"), plist);
        Self {
            families: Vec::new(),
            logs: LogHub::new(spawner),
            previewer,
            media,
            activity: ActivityLog::default(),
            frames: Mutex::new(HashMap::new()),
        }
    }

    /// Hub with the device families this host supports; media lives under
    /// `<data_dir>/device-media`.
    #[must_use]
    pub fn for_host(data_dir: &Path, runner: Arc<dyn CommandRunner>) -> Self {
        let spawner: Arc<dyn ProcessSpawner> = Arc::new(TokioProcessSpawner);
        let plist: Arc<dyn PlistFormatter> = if cfg!(target_os = "macos") {
            Arc::new(PlutilFormatter::new(runner.clone()))
        } else {
            Arc::new(RawPlist)
        };
        let mut hub = Self::with_services(data_dir.join("device-media"), spawner.clone(), plist);
        if cfg!(target_os = "macos") {
            hub = hub.with_family(DeviceFamily::complete(Arc::new(SimulatorDriver::new(
                runner.clone(),
                spawner.clone(),
            ))));
        }
        hub.with_family(DeviceFamily::complete(Arc::new(AndroidDriver::new(
            runner, spawner,
        ))))
    }

    /// Adds a family, replacing any that owned the same kinds.
    #[must_use]
    pub fn with_family(mut self, family: DeviceFamily) -> Self {
        self.families
            .retain(|f| !f.kinds().iter().any(|k| family.kinds().contains(k)));
        self.families.push(family);
        self
    }

    /// Adds a family that only supports quick actions.
    #[must_use]
    pub fn with_driver(self, driver: Arc<dyn DeviceDriver>) -> Self {
        self.with_family(DeviceFamily::new(driver))
    }

    #[must_use]
    pub fn media_store(&self) -> &MediaStore {
        &self.media
    }

    pub async fn catalog(&self) -> DeviceCatalog {
        let results = run_in_order(
            self.families
                .iter()
                .map(|f| async move { (f, f.control.list().await) }),
        )
        .await;
        let mut catalog = DeviceCatalog::default();
        for (family, result) in results {
            match result {
                Ok(devices) => {
                    let extra = family.feature_capabilities();
                    catalog.devices.extend(devices.into_iter().map(|mut d| {
                        for cap in &extra {
                            if !d.capabilities.contains(cap) {
                                d.capabilities.push(*cap);
                            }
                        }
                        d
                    }));
                    for kind in family.kinds() {
                        catalog.sources.push(DeviceSource {
                            kind: *kind,
                            available: true,
                            error: None,
                        });
                    }
                }
                Err(error) => {
                    for kind in family.kinds() {
                        catalog.sources.push(DeviceSource {
                            kind: *kind,
                            available: false,
                            error: Some(error_message(&error)),
                        });
                    }
                }
            }
        }
        catalog
    }

    pub async fn apps(&self, device_id: &str) -> Result<Vec<DeviceApp>, PlatformError> {
        self.family(device_id)?.control.apps(device_id).await
    }

    /// Runs an action and records the result in the activity history.
    pub async fn perform(
        &self,
        device_id: &str,
        action: &DeviceAction,
    ) -> Result<ActionOutcome, PlatformError> {
        action.validate()?;
        let family = self.family(device_id)?;
        let result = family.control.perform(device_id, action, &self.media).await;
        self.activity.record(ActivityEntry {
            seq: 0,
            at: Utc::now(),
            device_id: device_id.to_string(),
            action: action.label().to_string(),
            bundle_id: action.bundle_id().map(str::to_string),
            ok: result.is_ok(),
            message: match &result {
                Ok(outcome) => outcome.message.clone(),
                Err(e) => error_message(e),
            },
            file: result.as_ref().ok().and_then(|o| o.file.clone()),
        });
        result
    }

    /// Screenshots and recordings, newest first, optionally for one device.
    pub fn media(
        &self,
        device_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<DeviceMedia>, PlatformError> {
        if let Some(id) = device_id {
            validate_device_id(id)?;
        }
        self.media.list(device_id, limit)
    }

    /// Device actions, newest first.
    pub fn activity(
        &self,
        device_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<ActivityEntry>, PlatformError> {
        if let Some(id) = device_id {
            validate_device_id(id)?;
        }
        Ok(self.activity.recent(device_id, limit))
    }

    pub async fn logs(&self, device_id: &str, query: &LogQuery) -> Result<LogBatch, PlatformError> {
        let provider = self.feature(device_id, |f| f.logs.clone(), Capability::Logs)?;
        self.logs.read(provider.as_ref(), device_id, query).await
    }

    pub async fn list_files(
        &self,
        device_id: &str,
        bundle_id: &str,
        path: &StoragePath,
    ) -> Result<Vec<FileEntry>, PlatformError> {
        super::actions::validate_bundle_id(bundle_id)?;
        let storage = self.feature(device_id, |f| f.storage.clone(), Capability::Storage)?;
        storage.list_files(device_id, bundle_id, path).await
    }

    /// A file's preview; SQLite databases include their write-ahead log.
    pub async fn read_file(
        &self,
        device_id: &str,
        bundle_id: &str,
        path: &StoragePath,
    ) -> Result<FileContents, PlatformError> {
        super::actions::validate_bundle_id(bundle_id)?;
        let storage = self.feature(device_id, |f| f.storage.clone(), Capability::Storage)?;
        let file = storage
            .read_file(device_id, bundle_id, path)
            .await?
            .ok_or_else(|| {
                PlatformError::InvalidInput(format!("{} does not exist", path.as_str()))
            })?;
        let mut companions = Vec::new();
        if file.bytes.starts_with(b"SQLite format 3\0") {
            for suffix in ["-wal", "-shm"] {
                if let Some(side) = path.with_suffix(suffix)
                    && let Ok(Some(FileBytes { bytes, .. })) =
                        storage.read_file(device_id, bundle_id, &side).await
                {
                    companions.push((suffix, bytes));
                }
            }
        }
        self.previewer.preview(path, file, companions).await
    }

    pub async fn view_tree(&self, device_id: &str) -> Result<ViewTree, PlatformError> {
        let inspector = self.feature(device_id, |f| f.inspector.clone(), Capability::ViewTree)?;
        inspector.view_tree(device_id).await
    }

    /// Captures the screen into a new PNG frame and returns its path.
    pub async fn mirror_frame(&self, device_id: &str) -> Result<PathBuf, PlatformError> {
        let mirror = self.feature(device_id, |f| f.mirror.clone(), Capability::Mirror)?;
        let dir = self.media.scratch_dir("frames");
        std::fs::create_dir_all(&dir)?;
        let key = MediaStore::device_key(device_id);
        let n = {
            let mut frames = self.frames.lock();
            let n = frames.entry(device_id.to_string()).or_insert(0);
            *n += 1;
            *n
        };
        let target = dir.join(format!("{key}-{n}.png"));
        mirror.capture_frame(device_id, &target).await?;
        if n > FRAMES_KEPT {
            let _ = std::fs::remove_file(dir.join(format!("{key}-{}.png", n - FRAMES_KEPT)));
        }
        Ok(target)
    }

    /// Whether the screen can be touched, or only watched, with the reason when it can't.
    /// One reading of how hard `app_id` is working on the device.
    pub async fn profile(
        &self,
        device_id: &str,
        app_id: &str,
    ) -> Result<ProfileSample, PlatformError> {
        let profiler = self.feature(device_id, |f| f.profiler.clone(), Capability::Profiler)?;
        profiler.sample(device_id, app_id).await
    }

    pub async fn input_support(&self, device_id: &str) -> Result<InputSupport, PlatformError> {
        let input = self.feature(device_id, |f| f.input.clone(), Capability::Input)?;
        Ok(input.support(device_id).await)
    }

    pub async fn send_input(
        &self,
        device_id: &str,
        command: InputCommand,
    ) -> Result<(), PlatformError> {
        match command {
            InputCommand::Tap { at } => self.tap(device_id, at).await,
            InputCommand::Drag { from, to, millis } => self.drag(device_id, from, to, millis).await,
            InputCommand::Type { text } => self.type_text(device_id, &text).await,
            InputCommand::Press { key } => self.press_key(device_id, key).await,
        }
    }

    pub async fn tap(&self, device_id: &str, at: ScreenPoint) -> Result<(), PlatformError> {
        let input = self.feature(device_id, |f| f.input.clone(), Capability::Input)?;
        input.tap(device_id, at).await
    }

    pub async fn drag(
        &self,
        device_id: &str,
        from: ScreenPoint,
        to: ScreenPoint,
        millis: u32,
    ) -> Result<(), PlatformError> {
        let input = self.feature(device_id, |f| f.input.clone(), Capability::Input)?;
        input.drag(device_id, from, to, millis).await
    }

    pub async fn type_text(&self, device_id: &str, text: &str) -> Result<(), PlatformError> {
        let input = self.feature(device_id, |f| f.input.clone(), Capability::Input)?;
        input.type_text(device_id, text).await
    }

    pub async fn press_key(&self, device_id: &str, key: DeviceKey) -> Result<(), PlatformError> {
        let input = self.feature(device_id, |f| f.input.clone(), Capability::Input)?;
        input.press(device_id, key).await
    }

    pub async fn shutdown(&self) {
        self.logs.stop_all();
        run_in_order(self.families.iter().map(|f| f.control.shutdown())).await;
        let _ = std::fs::remove_dir_all(self.media.scratch_dir("frames"));
        let _ = std::fs::remove_dir_all(self.media.scratch_dir("previews"));
    }

    fn family(&self, device_id: &str) -> Result<&DeviceFamily, PlatformError> {
        validate_device_id(device_id)?;
        let (kind, _) = DeviceKind::split_id(device_id)
            .ok_or_else(|| PlatformError::InvalidInput(format!("Unknown device: {device_id}")))?;
        self.families
            .iter()
            .find(|f| f.kinds().contains(&kind))
            .ok_or_else(|| {
                PlatformError::Unsupported(format!("{} are not available here", kind.label()))
            })
    }

    fn feature<T: ?Sized>(
        &self,
        device_id: &str,
        pick: impl Fn(&DeviceFamily) -> Option<Arc<T>>,
        capability: Capability,
    ) -> Result<Arc<T>, PlatformError> {
        let family = self.family(device_id)?;
        pick(family).ok_or_else(|| {
            let kind = DeviceKind::split_id(device_id).map_or("This device", |(k, _)| k.label());
            PlatformError::Unsupported(format!(
                "{kind} don't support {}",
                capability.label().to_lowercase()
            ))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device_control::{DeviceState, DeviceSummary};

    struct OnlyControl;

    impl DeviceDriver for OnlyControl {
        fn kinds(&self) -> &'static [DeviceKind] {
            &[DeviceKind::AndroidEmulator, DeviceKind::AndroidDevice]
        }

        fn list(&self) -> BoxFuture<'_, Result<Vec<DeviceSummary>, PlatformError>> {
            Box::pin(async {
                Ok(vec![DeviceSummary {
                    id: "android-emulator:Pixel_8".into(),
                    kind: DeviceKind::AndroidEmulator,
                    name: "Pixel 8".into(),
                    os_version: None,
                    model: None,
                    state: DeviceState::Booted,
                    capabilities: vec![Capability::Screenshot],
                    recording: false,
                }])
            })
        }

        fn apps<'a>(
            &'a self,
            _device_id: &'a str,
        ) -> BoxFuture<'a, Result<Vec<DeviceApp>, PlatformError>> {
            Box::pin(async { Ok(Vec::new()) })
        }

        fn perform<'a>(
            &'a self,
            _device_id: &'a str,
            _action: &'a DeviceAction,
            _media: &'a MediaStore,
        ) -> BoxFuture<'a, Result<ActionOutcome, PlatformError>> {
            Box::pin(async { Ok(ActionOutcome::message("done")) })
        }

        fn shutdown(&self) -> BoxFuture<'_, ()> {
            Box::pin(async {})
        }
    }

    fn hub() -> DeviceHub {
        DeviceHub::new(std::env::temp_dir().join(format!("sg-hub-{}", uuid::Uuid::new_v4())))
    }

    #[tokio::test]
    async fn missing_family_and_feature_are_unsupported() {
        let empty = hub();
        let err = empty
            .perform("ios-simulator:ABC", &DeviceAction::Screenshot)
            .await
            .unwrap_err();
        assert!(matches!(err, PlatformError::Unsupported(_)));
        assert!(empty.catalog().await.devices.is_empty());

        let hub = hub().with_driver(Arc::new(OnlyControl));
        let err = hub
            .logs("android-emulator:Pixel_8", &LogQuery::default())
            .await
            .unwrap_err();
        assert_eq!(
            error_message(&err),
            "Android Emulators don't support device logs"
        );
        assert!(hub.view_tree("android-device:SERIAL").await.is_err());
    }

    #[tokio::test]
    async fn one_driver_serves_several_kinds_and_actions_are_recorded() {
        let hub = hub().with_driver(Arc::new(OnlyControl));
        let catalog = hub.catalog().await;
        assert_eq!(catalog.sources.len(), 2);
        assert_eq!(
            catalog.devices[0].capabilities,
            vec![Capability::Screenshot]
        );
        hub.perform("android-emulator:Pixel_8", &DeviceAction::Screenshot)
            .await
            .unwrap();
        let activity = hub.activity(Some("android-emulator:Pixel_8"), 10).unwrap();
        assert_eq!(activity.len(), 1);
        assert_eq!(activity[0].message, "done");
        assert!(activity[0].ok);
    }
}
