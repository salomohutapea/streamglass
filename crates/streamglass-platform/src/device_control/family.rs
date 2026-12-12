//! The traits a device family implements and the bundle the hub routes to.

use std::sync::Arc;

use super::input::DeviceInput;
use super::inspect::{ScreenMirror, ViewInspector};
use super::logs::LogProvider;
use super::profiler::AppProfiler;
use super::storage::StorageProvider;
use super::{
    ActionOutcome, Capability, DeviceAction, DeviceApp, DeviceKind, DeviceSummary, MediaStore,
};
use crate::runner::{BoxFuture, PlatformError};

/// Lists and controls one family of devices. Every operation takes the full device id and
/// validated, typed input; drivers never run caller-supplied commands.
pub trait DeviceDriver: Send + Sync {
    /// Kinds of device this driver owns; each kind has exactly one driver in a hub.
    fn kinds(&self) -> &'static [DeviceKind];

    fn list(&self) -> BoxFuture<'_, Result<Vec<DeviceSummary>, PlatformError>>;

    fn apps<'a>(
        &'a self,
        device_id: &'a str,
    ) -> BoxFuture<'a, Result<Vec<DeviceApp>, PlatformError>>;

    fn perform<'a>(
        &'a self,
        device_id: &'a str,
        action: &'a DeviceAction,
        media: &'a MediaStore,
    ) -> BoxFuture<'a, Result<ActionOutcome, PlatformError>>;

    /// Stop long-running work such as recordings before the app quits.
    fn shutdown(&self) -> BoxFuture<'_, ()>;
}

/// A driver plus whichever optional features its family supports.
#[derive(Clone)]
pub struct DeviceFamily {
    pub(super) control: Arc<dyn DeviceDriver>,
    pub(super) logs: Option<Arc<dyn LogProvider>>,
    pub(super) storage: Option<Arc<dyn StorageProvider>>,
    pub(super) inspector: Option<Arc<dyn ViewInspector>>,
    pub(super) mirror: Option<Arc<dyn ScreenMirror>>,
    pub(super) input: Option<Arc<dyn DeviceInput>>,
    pub(super) profiler: Option<Arc<dyn AppProfiler>>,
}

impl std::fmt::Debug for DeviceFamily {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeviceFamily")
            .field("kinds", &self.control.kinds())
            .field("features", &self.feature_capabilities())
            .finish()
    }
}

impl DeviceFamily {
    #[must_use]
    pub fn new(control: Arc<dyn DeviceDriver>) -> Self {
        Self {
            control,
            logs: None,
            storage: None,
            inspector: None,
            mirror: None,
            input: None,
            profiler: None,
        }
    }

    /// A family whose driver implements every feature.
    #[must_use]
    pub fn complete<T>(driver: Arc<T>) -> Self
    where
        T: DeviceDriver
            + LogProvider
            + StorageProvider
            + ViewInspector
            + ScreenMirror
            + DeviceInput
            + AppProfiler
            + 'static,
    {
        Self::new(driver.clone())
            .with_logs(driver.clone())
            .with_storage(driver.clone())
            .with_inspector(driver.clone())
            .with_mirror(driver.clone())
            .with_input(driver.clone())
            .with_profiler(driver)
    }

    #[must_use]
    pub fn with_logs(mut self, logs: Arc<dyn LogProvider>) -> Self {
        self.logs = Some(logs);
        self
    }

    #[must_use]
    pub fn with_storage(mut self, storage: Arc<dyn StorageProvider>) -> Self {
        self.storage = Some(storage);
        self
    }

    #[must_use]
    pub fn with_inspector(mut self, inspector: Arc<dyn ViewInspector>) -> Self {
        self.inspector = Some(inspector);
        self
    }

    #[must_use]
    pub fn with_mirror(mut self, mirror: Arc<dyn ScreenMirror>) -> Self {
        self.mirror = Some(mirror);
        self
    }

    #[must_use]
    pub fn with_input(mut self, input: Arc<dyn DeviceInput>) -> Self {
        self.input = Some(input);
        self
    }

    #[must_use]
    pub fn with_profiler(mut self, profiler: Arc<dyn AppProfiler>) -> Self {
        self.profiler = Some(profiler);
        self
    }

    #[must_use]
    pub fn kinds(&self) -> &'static [DeviceKind] {
        self.control.kinds()
    }

    /// Capabilities that come from the optional features rather than the driver.
    #[must_use]
    pub fn feature_capabilities(&self) -> Vec<Capability> {
        [
            (self.logs.is_some(), Capability::Logs),
            (self.storage.is_some(), Capability::Storage),
            (self.inspector.is_some(), Capability::ViewTree),
            (self.mirror.is_some(), Capability::Mirror),
            (self.input.is_some(), Capability::Input),
            (self.profiler.is_some(), Capability::Profiler),
        ]
        .into_iter()
        .filter_map(|(present, cap)| present.then_some(cap))
        .collect()
    }
}
