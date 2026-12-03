//! macOS system wake-from-sleep notifications via IOKit (`IORegisterForSystemPower`).
//!
//! Equivalent to Electron's `powerMonitor.on('resume', ...)`: invokes the wake callback on
//! `kIOMessageSystemHasPoweredOn` and acknowledges `kIOMessageCanSystemSleep` /
//! `kIOMessageSystemWillSleep` via `IOAllowPowerChange` so sleep is never delayed.
//!
//! # Technical Justification for `unsafe`
//!
//! macOS exposes root-power-domain sleep/wake notifications and the mandatory
//! `IOAllowPowerChange` acknowledgement exclusively through C framework APIs in
//! `IOKit.framework` and `CoreFoundation.framework` (`IORegisterForSystemPower` and
//! `CFRunLoopRun`). Neither the Rust standard library nor Tokio provides a safe binding
//! for IOKit power-domain callbacks, so a small, self-contained FFI adapter in this module
//! is required. All `unsafe` blocks are isolated inside `mod imp` behind the safe
//! [`PowerWakeMonitor`] wrapper.

/// `iokit_common_msg(0x270)` (`IOKit/IOMessage.h` + `IOReturn.h`).
pub const K_IO_MESSAGE_CAN_SYSTEM_SLEEP: u32 = 0xe000_0270;
/// `iokit_common_msg(0x280)` (`IOKit/IOMessage.h` + `IOReturn.h`).
pub const K_IO_MESSAGE_SYSTEM_WILL_SLEEP: u32 = 0xe000_0280;
/// `iokit_common_msg(0x300)` (`IOKit/IOMessage.h` + `IOReturn.h`).
pub const K_IO_MESSAGE_SYSTEM_HAS_POWERED_ON: u32 = 0xe000_0300;

/// Action taken for an incoming IOKit root power domain message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerAction {
    AllowSleep,
    SystemWoke,
    Ignore,
}

/// Classify a raw IOKit `IOMessage` code into sleep acknowledgement, wake callback, or ignore.
#[must_use]
pub fn classify_power_message(message_type: u32) -> PowerAction {
    match message_type {
        K_IO_MESSAGE_CAN_SYSTEM_SLEEP | K_IO_MESSAGE_SYSTEM_WILL_SLEEP => PowerAction::AllowSleep,
        K_IO_MESSAGE_SYSTEM_HAS_POWERED_ON => PowerAction::SystemWoke,
        _ => PowerAction::Ignore,
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use std::ffi::c_void;
    use std::fmt;
    use std::ptr;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::mpsc;
    use std::thread::JoinHandle;

    use super::{PowerAction, classify_power_message};
    use crate::runner::PlatformError;

    type IoConnect = u32;
    type IoObject = u32;
    type IoService = u32;
    type IoReturn = i32;
    type IoNotificationPortRef = *mut c_void;
    type CfRunLoopRef = *mut c_void;
    type CfRunLoopSourceRef = *mut c_void;
    type CfRunLoopObserverRef = *mut c_void;
    type CfRunLoopMode = *const c_void;
    type CfAllocatorRef = *const c_void;

    const K_CF_RUN_LOOP_ENTRY: usize = 1;

    /// Thread-safe wrapper around a retained `CFRunLoopRef` pointer.
    #[derive(Clone, Copy)]
    struct SendRunLoopRef(CfRunLoopRef);

    // SAFETY: Apple documents `CFRunLoopStop` and `CFRunLoopWakeUp` as thread-safe on a
    // retained `CFRunLoopRef`, and `PowerWakeMonitor::stop` releases it only after joining
    // the run-loop thread.
    unsafe impl Send for SendRunLoopRef {}

    // SAFETY: Only thread-safe CoreFoundation signaling operations are called through a shared
    // `SendRunLoopRef`.
    unsafe impl Sync for SendRunLoopRef {}

    #[repr(C)]
    struct CfRunLoopObserverContext {
        version: isize,
        info: *mut c_void,
        retain: Option<unsafe extern "C" fn(*const c_void) -> *const c_void>,
        release: Option<unsafe extern "C" fn(*const c_void)>,
        copy_description: Option<unsafe extern "C" fn(*const c_void) -> *const c_void>,
    }

    // SAFETY: External symbol declarations matching Apple's `IOKit/pwr_mgt/IOPMLib.h` and
    // `IOKit/IOKitLib.h` C ABI on macOS.
    #[link(name = "IOKit", kind = "framework")]
    unsafe extern "C" {
        fn IORegisterForSystemPower(
            refcon: *mut c_void,
            the_port_ref: *mut IoNotificationPortRef,
            callback: unsafe extern "C" fn(*mut c_void, IoService, u32, *mut c_void),
            notifier: *mut IoObject,
        ) -> IoConnect;
        fn IODeregisterForSystemPower(notifier: *mut IoObject) -> IoReturn;
        fn IOAllowPowerChange(kernel_port: IoConnect, notification_id: isize) -> IoReturn;
        fn IOServiceClose(connect: IoConnect) -> IoReturn;
        fn IONotificationPortGetRunLoopSource(notify: IoNotificationPortRef) -> CfRunLoopSourceRef;
        fn IONotificationPortDestroy(notify: IoNotificationPortRef);
    }

    // SAFETY: External symbol declarations matching Apple's `CoreFoundation/CFRunLoop.h` and
    // `CoreFoundation/CFBase.h` C ABI on macOS.
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        static kCFRunLoopDefaultMode: CfRunLoopMode;
        fn CFRunLoopGetCurrent() -> CfRunLoopRef;
        fn CFRunLoopAddSource(rl: CfRunLoopRef, source: CfRunLoopSourceRef, mode: CfRunLoopMode);
        fn CFRunLoopRemoveSource(rl: CfRunLoopRef, source: CfRunLoopSourceRef, mode: CfRunLoopMode);
        fn CFRunLoopObserverCreate(
            allocator: CfAllocatorRef,
            activities: usize,
            repeats: u8,
            order: isize,
            callout: unsafe extern "C" fn(CfRunLoopObserverRef, usize, *mut c_void),
            context: *mut CfRunLoopObserverContext,
        ) -> CfRunLoopObserverRef;
        fn CFRunLoopAddObserver(
            rl: CfRunLoopRef,
            observer: CfRunLoopObserverRef,
            mode: CfRunLoopMode,
        );
        fn CFRunLoopRemoveObserver(
            rl: CfRunLoopRef,
            observer: CfRunLoopObserverRef,
            mode: CfRunLoopMode,
        );
        fn CFRunLoopObserverInvalidate(observer: CfRunLoopObserverRef);
        fn CFRunLoopRun();
        fn CFRunLoopStop(rl: CfRunLoopRef);
        fn CFRunLoopWakeUp(rl: CfRunLoopRef);
        fn CFRetain(cf: *const c_void) -> *const c_void;
        fn CFRelease(cf: *const c_void);
    }

    struct PowerContext {
        root_port: AtomicU32,
        stopped: Arc<AtomicBool>,
        on_wake: Arc<dyn Fn() + Send + Sync>,
    }

    /// IOKit system-power callback invoked on the monitor's `CFRunLoop` thread.
    ///
    /// # Safety
    ///
    /// `refcon` must be either null or a valid, aligned pointer to a live `PowerContext`
    /// allocation that outlives the IOKit notification registration.
    // SAFETY: Invoked by IOKit on the run-loop thread; Rust 2024 `extern "C"` aborts on unwind.
    unsafe extern "C" fn power_callback(
        refcon: *mut c_void,
        _service: IoService,
        message_type: u32,
        message_argument: *mut c_void,
    ) {
        if refcon.is_null() {
            return;
        }
        // SAFETY: `refcon` is non-null and points to the `Box<PowerContext>` kept alive until
        // after `IODeregisterForSystemPower` and `IONotificationPortDestroy` complete.
        let ctx = unsafe { &*(refcon as *const PowerContext) };
        match classify_power_message(message_type) {
            PowerAction::AllowSleep => {
                let port = ctx.root_port.load(Ordering::Acquire);
                if port != 0 {
                    // SAFETY: `port` is an open `IoConnect` from `IORegisterForSystemPower`, and
                    // `message_argument` is the notification token passed by IOKit.
                    unsafe {
                        let _ = IOAllowPowerChange(port, message_argument as isize);
                    }
                }
            }
            PowerAction::SystemWoke => {
                if !ctx.stopped.load(Ordering::Acquire) {
                    (ctx.on_wake)();
                }
            }
            PowerAction::Ignore => {}
        }
    }

    /// `CFRunLoop` entry observer that handles a `stop()` signal arriving before `CFRunLoopRun()`.
    ///
    /// # Safety
    ///
    /// `info` must be either null or a valid, aligned pointer to a live `PowerContext`
    /// allocation that outlives the observer registration.
    // SAFETY: Invoked by CoreFoundation on the run-loop thread; Rust 2024 `extern "C"` aborts on
    // unwind.
    unsafe extern "C" fn entry_observer_callback(
        _observer: CfRunLoopObserverRef,
        _activity: usize,
        info: *mut c_void,
    ) {
        if info.is_null() {
            return;
        }
        // SAFETY: `info` is non-null and points to the `Box<PowerContext>` kept alive until
        // after `CFRunLoopObserverInvalidate` completes.
        let ctx = unsafe { &*(info as *const PowerContext) };
        if ctx.stopped.load(Ordering::SeqCst) {
            // SAFETY: Called on the active run-loop thread inside `CFRunLoopRun`.
            unsafe {
                CFRunLoopStop(CFRunLoopGetCurrent());
            }
        }
    }

    /// Clean up an initialized IOKit registration and free `raw_ctx`.
    ///
    /// # Safety
    ///
    /// `raw_ctx` must have been allocated via `Box::into_raw` and no callbacks may run after
    /// deregistration completes.
    unsafe fn cleanup_power_registration(
        notifier: &mut IoObject,
        root_port: IoConnect,
        notify_port: IoNotificationPortRef,
        raw_ctx: *mut PowerContext,
    ) {
        if *notifier != 0 {
            // SAFETY: Caller guarantees `notifier` is a live registration or zeroed.
            unsafe {
                let _ = IODeregisterForSystemPower(notifier);
            }
        }
        if root_port != 0 {
            // SAFETY: Caller guarantees `root_port` is an open `IoConnect`.
            unsafe {
                let _ = IOServiceClose(root_port);
            }
        }
        if !notify_port.is_null() {
            // SAFETY: Caller guarantees `notify_port` is a valid non-null port.
            unsafe {
                IONotificationPortDestroy(notify_port);
            }
        }
        // SAFETY: All IOKit callbacks are deregistered above, so `raw_ctx` has exclusive ownership.
        unsafe {
            drop(Box::from_raw(raw_ctx));
        }
    }

    /// Background macOS `CFRunLoop` listening for IOKit system sleep/wake notifications.
    pub struct PowerWakeMonitor {
        run_loop: Option<SendRunLoopRef>,
        stopped: Arc<AtomicBool>,
        thread: Option<JoinHandle<()>>,
    }

    impl fmt::Debug for PowerWakeMonitor {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("PowerWakeMonitor")
                .field("running", &self.thread.is_some())
                .field("stopped", &self.stopped.load(Ordering::Relaxed))
                .finish()
        }
    }

    impl PowerWakeMonitor {
        /// Spawn the background run-loop thread and start listening for system wake events.
        pub fn start(on_wake: Arc<dyn Fn() + Send + Sync>) -> Result<Self, PlatformError> {
            let stopped = Arc::new(AtomicBool::new(false));
            let stopped_thread = Arc::clone(&stopped);
            let (tx, rx) = mpsc::sync_channel::<Result<SendRunLoopRef, String>>(1);

            let thread = std::thread::Builder::new()
                .name("streamglass-power-wake".to_string())
                .spawn(move || {
                    let raw_ctx = Box::into_raw(Box::new(PowerContext {
                        root_port: AtomicU32::new(0),
                        stopped: stopped_thread,
                        on_wake,
                    }));
                    let mut notify_port: IoNotificationPortRef = ptr::null_mut();
                    let mut notifier: IoObject = 0;

                    // SAFETY: `raw_ctx` outlives deregistration, and `notify_port`/`notifier`
                    // are valid stack out-pointers.
                    let root_port = unsafe {
                        IORegisterForSystemPower(
                            raw_ctx.cast::<c_void>(),
                            &mut notify_port,
                            power_callback,
                            &mut notifier,
                        )
                    };
                    if root_port == 0 || notify_port.is_null() {
                        // SAFETY: Registration failed or is incomplete; clean up allocated handles.
                        unsafe {
                            cleanup_power_registration(
                                &mut notifier,
                                root_port,
                                notify_port,
                                raw_ctx,
                            );
                        }
                        let _ = tx.send(Err("IORegisterForSystemPower failed".to_string()));
                        return;
                    }

                    // SAFETY: `raw_ctx` is exclusively owned here until run-loop sources start.
                    unsafe {
                        (*raw_ctx).root_port.store(root_port, Ordering::Release);
                    }

                    // SAFETY: `notify_port` was verified non-null above.
                    let source = unsafe { IONotificationPortGetRunLoopSource(notify_port) };
                    if source.is_null() {
                        // SAFETY: Source creation failed; deregister IOKit handles and free ctx.
                        unsafe {
                            cleanup_power_registration(
                                &mut notifier,
                                root_port,
                                notify_port,
                                raw_ctx,
                            );
                        }
                        let _ = tx.send(Err(
                            "IONotificationPortGetRunLoopSource returned null".to_string()
                        ));
                        return;
                    }

                    // SAFETY: `CFRunLoopGetCurrent()` returns the current thread's run loop;
                    // `CFRetain` balances the `CFRelease` performed in `stop()`.
                    let rl = unsafe {
                        let current = CFRunLoopGetCurrent();
                        CFRetain(current.cast::<c_void>());
                        CFRunLoopAddSource(current, source, kCFRunLoopDefaultMode);
                        current
                    };

                    let mut obs_ctx = CfRunLoopObserverContext {
                        version: 0,
                        info: raw_ctx.cast::<c_void>(),
                        retain: None,
                        release: None,
                        copy_description: None,
                    };
                    // SAFETY: `obs_ctx` and `raw_ctx` remain valid until after the observer is
                    // removed and invalidated before `CFRunLoopRun` exits.
                    let observer = unsafe {
                        CFRunLoopObserverCreate(
                            ptr::null(),
                            K_CF_RUN_LOOP_ENTRY,
                            0,
                            0,
                            entry_observer_callback,
                            &mut obs_ctx,
                        )
                    };
                    if observer.is_null() {
                        // SAFETY: Fail startup instead of entering `CFRunLoopRun` without the
                        // entry observer, preventing a `stop()`/`CFRunLoopStop` race deadlock.
                        unsafe {
                            CFRunLoopRemoveSource(rl, source, kCFRunLoopDefaultMode);
                            CFRelease(rl.cast::<c_void>());
                            cleanup_power_registration(
                                &mut notifier,
                                root_port,
                                notify_port,
                                raw_ctx,
                            );
                        }
                        let _ = tx.send(Err("CFRunLoopObserverCreate returned null".to_string()));
                        return;
                    }

                    // SAFETY: `observer` and `rl` are non-null and owned by this thread.
                    unsafe {
                        CFRunLoopAddObserver(rl, observer, kCFRunLoopDefaultMode);
                    }

                    if tx.send(Ok(SendRunLoopRef(rl))).is_ok() {
                        // SAFETY: Run loop has both the IOKit source and entry observer attached.
                        unsafe {
                            CFRunLoopRun();
                        }
                    }

                    // SAFETY: `CFRunLoopRun` has exited; tear down observer, source, IOKit
                    // registration, and `raw_ctx` in reverse order.
                    unsafe {
                        CFRunLoopRemoveObserver(rl, observer, kCFRunLoopDefaultMode);
                        CFRunLoopObserverInvalidate(observer);
                        CFRelease(observer.cast::<c_void>());
                        CFRunLoopRemoveSource(rl, source, kCFRunLoopDefaultMode);
                        cleanup_power_registration(&mut notifier, root_port, notify_port, raw_ctx);
                    }
                })
                .map_err(|e| PlatformError::Command(format!("spawn wake monitor failed: {e}")))?;

            match rx.recv() {
                Ok(Ok(run_loop)) => Ok(Self {
                    run_loop: Some(run_loop),
                    stopped,
                    thread: Some(thread),
                }),
                Ok(Err(msg)) => {
                    let _ = thread.join();
                    Err(PlatformError::Command(msg))
                }
                Err(_) => {
                    let _ = thread.join();
                    Err(PlatformError::Command(
                        "power wake monitor thread exited before startup".to_string(),
                    ))
                }
            }
        }

        /// Stop the background run loop and join the monitor thread.
        pub fn stop(&mut self) {
            self.stopped.store(true, Ordering::SeqCst);
            if let Some(run_loop) = self.run_loop {
                // SAFETY: `run_loop` was retained via `CFRetain` on startup and has not yet been
                // released. `CFRunLoopStop` and `CFRunLoopWakeUp` are thread-safe.
                unsafe {
                    CFRunLoopStop(run_loop.0);
                    CFRunLoopWakeUp(run_loop.0);
                }
            }
            if let Some(handle) = self.thread.take() {
                let _ = handle.join();
            }
            if let Some(run_loop) = self.run_loop.take() {
                // SAFETY: Monitor thread has exited, so this balances the startup `CFRetain`.
                unsafe {
                    CFRelease(run_loop.0.cast::<c_void>());
                }
            }
        }
    }

    impl Drop for PowerWakeMonitor {
        fn drop(&mut self) {
            self.stop();
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod imp {
    use std::sync::Arc;

    use crate::runner::PlatformError;

    /// No-op system wake monitor on non-macOS hosts.
    #[derive(Debug)]
    pub struct PowerWakeMonitor;

    impl PowerWakeMonitor {
        /// Succeed immediately with a no-op monitor on non-macOS hosts.
        pub fn start(_on_wake: Arc<dyn Fn() + Send + Sync>) -> Result<Self, PlatformError> {
            Ok(Self)
        }

        /// No-op stop on non-macOS hosts.
        pub fn stop(&mut self) {}
    }
}

pub use imp::PowerWakeMonitor;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_iokit_sleep_and_wake_messages() {
        assert_eq!(
            classify_power_message(K_IO_MESSAGE_CAN_SYSTEM_SLEEP),
            PowerAction::AllowSleep
        );
        assert_eq!(
            classify_power_message(K_IO_MESSAGE_SYSTEM_WILL_SLEEP),
            PowerAction::AllowSleep
        );
        assert_eq!(
            classify_power_message(K_IO_MESSAGE_SYSTEM_HAS_POWERED_ON),
            PowerAction::SystemWoke
        );
        assert_eq!(classify_power_message(0xe000_0320), PowerAction::Ignore);
    }
}
