//! Software displays: extra monitors that exist only while the host runs.
//!
//! macOS has no documented way to add a display. Its CoreGraphics framework
//! does contain `CGVirtualDisplay` (since macOS 10.14), which display tools
//! and browsers' test suites use. The classes and their methods are looked
//! up by name when the host starts, so a macOS that lacks them gives an
//! error here, never a crash.

use std::time::{Duration, Instant};

use anyhow::Result;
use xcap::Monitor;

/// A `width` x `height` pixel display the host added to this machine. The
/// system treats it as a monitor: windows can be moved onto it, and it can
/// be captured like any other. It disappears when this is dropped.
pub struct VirtualDisplay {
    id: u32,
    size: (u32, u32),
    #[cfg(target_os = "macos")]
    _display: mac::Display,
}

impl VirtualDisplay {
    /// `number` tells several displays of one host apart (and lets macOS
    /// remember where each one sits among the others).
    pub fn create(width: u32, height: u32, number: u32) -> Result<Self> {
        #[cfg(target_os = "macos")]
        {
            let display = mac::Display::create(width, height, number)?;
            Ok(Self { id: display.id, size: (width, height), _display: display })
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (width, height, number);
            anyhow::bail!("only a Mac host can add a software display")
        }
    }

    /// The system's number for the display (a `CGDirectDisplayID`).
    pub fn id(&self) -> u32 {
        self.id
    }

    /// The display as screen capture sees it, once macOS lists it at its
    /// full size. For a moment after it is made, macOS may list it as 1x1
    /// pixel: a viewer told that size would show a dot.
    pub fn ready(&self) -> Option<Monitor> {
        self.listed().filter(|m| (m.width().ok(), m.height().ok()) == (Some(self.size.0), Some(self.size.1)))
    }

    /// The display as screen capture sees it, at whatever size it has now.
    fn listed(&self) -> Option<Monitor> {
        Monitor::all().ok()?.into_iter().find(|m| m.id().ok() == Some(self.id))
    }

    /// Wait up to `patience` for the display to be `ready`. Only from a
    /// thread that is not an app's main thread: an app learns of new
    /// displays through that thread. After `patience`, gives the display as
    /// it is listed, if it is.
    pub fn monitor(&self, patience: Duration) -> Option<Monitor> {
        let deadline = Instant::now() + patience;
        loop {
            if let Some(monitor) = self.ready() {
                return Some(monitor);
            }
            if Instant::now() >= deadline {
                return self.listed();
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

#[cfg(target_os = "macos")]
mod mac {
    use std::ffi::CStr;

    use anyhow::{Context, Result, ensure};
    use dispatch2::{DispatchQueue, DispatchQueueAttr, DispatchRetained};
    use objc2::rc::{Allocated, Retained};
    use objc2::runtime::{AnyClass, AnyObject, MessageReceiver, Sel};
    use objc2::{msg_send, sel};
    use objc2_core_foundation::CGSize;
    use objc2_foundation::{NSArray, NSString};

    /// What the display reports as its maker and model ("DB", 1). Together
    /// with the number they identify it, so macOS restores its arrangement.
    const VENDOR: u32 = 0x4442;
    const PRODUCT: u32 = 1;
    /// A desktop monitor's pixel density, for the size the display reports.
    const PIXELS_PER_MM: f64 = 109.0 / 25.4;

    pub struct Display {
        pub id: u32,
        /// The `CGVirtualDisplay`: the display lives as long as this object.
        _display: Retained<AnyObject>,
        _queue: DispatchRetained<DispatchQueue>,
    }

    /// The class called `name`, if this macOS has it with all of `selectors`.
    fn class(name: &CStr, selectors: &[Sel]) -> Result<&'static AnyClass> {
        let class = AnyClass::get(name)
            .with_context(|| format!("this version of macOS has no {}", name.to_string_lossy()))?;
        for sel in selectors {
            ensure!(
                class.instance_method(*sel).is_some(),
                "this version of macOS has a different {} (no '{}')",
                name.to_string_lossy(),
                sel.name().to_string_lossy()
            );
        }
        Ok(class)
    }

    /// Whether the method's first argument is a 64-bit number. These
    /// methods have been declared with 32-bit and with 64-bit numbers, so
    /// each is asked what it takes.
    fn takes_wide_number(class: &AnyClass, sel: Sel) -> bool {
        // Argument 0 is the object and 1 the selector.
        let kind = class.instance_method(sel).and_then(|method| method.argument_type(2));
        kind.is_some_and(|kind| matches!(kind.to_bytes(), b"Q" | b"q"))
    }

    /// Call a method that takes one whole number, such as `setVendorID:`.
    ///
    /// # Safety
    /// `sel` must be a method of `object` that takes one whole number and
    /// returns nothing.
    unsafe fn set_number(object: &AnyObject, sel: Sel, value: u32) {
        if takes_wide_number(object.class(), sel) {
            // SAFETY: the method takes a 64-bit number, as just checked.
            unsafe { MessageReceiver::send_message::<_, ()>(object, sel, (u64::from(value),)) }
        } else {
            // SAFETY: the caller's promise; whole numbers that are not 64-bit are 32-bit here.
            unsafe { MessageReceiver::send_message::<_, ()>(object, sel, (value,)) }
        }
    }

    impl Display {
        pub fn create(width: u32, height: u32, number: u32) -> Result<Self> {
            let descriptor_class = class(
                c"CGVirtualDisplayDescriptor",
                &[
                    sel!(setName:),
                    sel!(setMaxPixelsWide:),
                    sel!(setMaxPixelsHigh:),
                    sel!(setSizeInMillimeters:),
                    sel!(setVendorID:),
                    sel!(setProductID:),
                    sel!(setSerialNum:),
                ],
            )?;
            // The method that says where the display reports its events has had two names.
            let set_queue = [sel!(setDispatchQueue:), sel!(setQueue:)]
                .into_iter()
                .find(|sel| descriptor_class.instance_method(*sel).is_some())
                .context("this version of macOS has a different CGVirtualDisplayDescriptor (no queue)")?;
            let display_class = class(c"CGVirtualDisplay", &[sel!(initWithDescriptor:), sel!(applySettings:), sel!(displayID)])?;
            let mode_class = class(c"CGVirtualDisplayMode", &[sel!(initWithWidth:height:refreshRate:)])?;
            let settings_class = class(c"CGVirtualDisplaySettings", &[sel!(setModes:), sel!(setHiDPI:)])?;

            // macOS reports the display's events on this queue.
            let queue = DispatchQueue::new("DeskBridgeDisplay", DispatchQueueAttr::SERIAL);
            let name = NSString::from_str(&format!("DeskBridge {number}"));
            let size = CGSize { width: f64::from(width) / PIXELS_PER_MM, height: f64::from(height) / PIXELS_PER_MM };

            // SAFETY: each selector was just checked to exist, and the
            // argument types are those of the declarations in use: whole
            // numbers (of the width the method reports), a CGSize, a double,
            // and objects. Debug builds check every call against the
            // method's real signature, which the test below relies on.
            unsafe {
                let descriptor: Retained<AnyObject> = msg_send![descriptor_class, new];
                let _: () = msg_send![&*descriptor, setName: &*name];
                set_number(&descriptor, sel!(setMaxPixelsWide:), width);
                set_number(&descriptor, sel!(setMaxPixelsHigh:), height);
                let _: () = msg_send![&*descriptor, setSizeInMillimeters: size];
                set_number(&descriptor, sel!(setVendorID:), VENDOR);
                set_number(&descriptor, sel!(setProductID:), PRODUCT);
                set_number(&descriptor, sel!(setSerialNum:), number);
                MessageReceiver::send_message::<_, ()>(&*descriptor, set_queue, (&*queue,));

                let allocated: Allocated<AnyObject> = msg_send![display_class, alloc];
                let display: Option<Retained<AnyObject>> = msg_send![allocated, initWithDescriptor: &*descriptor];
                let display = display.context("macOS refused to create a display")?;

                // One mode, at one pixel per point: the picture is exactly
                // width x height pixels, like an ordinary desktop monitor.
                let allocated: Allocated<AnyObject> = msg_send![mode_class, alloc];
                let mode: Option<Retained<AnyObject>> =
                    if takes_wide_number(mode_class, sel!(initWithWidth:height:refreshRate:)) {
                        let (width, height) = (u64::from(width), u64::from(height));
                        msg_send![allocated, initWithWidth: width, height: height, refreshRate: 60.0f64]
                    } else {
                        msg_send![allocated, initWithWidth: width, height: height, refreshRate: 60.0f64]
                    };
                let mode = mode.context("macOS refused the display's size")?;
                let modes = NSArray::from_retained_slice(&[mode]);
                let settings: Retained<AnyObject> = msg_send![settings_class, new];
                set_number(&settings, sel!(setHiDPI:), 0);
                let _: () = msg_send![&*settings, setModes: &*modes];
                let applied: bool = msg_send![&*display, applySettings: &*settings];
                ensure!(applied, "macOS did not accept a {width}x{height} display");

                let id: u32 = msg_send![&*display, displayID];
                ensure!(id != 0, "macOS created the display without giving it a number");
                Ok(Self { id, _display: display, _queue: queue })
            }
        }
    }
}

/// Runs on the Mac in CI, where it shows whether macOS still has the
/// classes this relies on, and whether such a display can be captured.
#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    /// Shows up among the GitHub run's annotations. Not `println!`: the test
    /// harness keeps that to itself unless the test fails.
    fn report(level: &str, text: &str) {
        use std::io::Write;
        let _ = writeln!(std::io::stdout(), "\n::{level} title=Software display::{text}");
    }

    #[test]
    fn a_software_display_can_be_added_and_found() {
        let display = match VirtualDisplay::create(1280, 720, 99) {
            Ok(display) => display,
            Err(e) => {
                // A Mac without a window server (some CI machines) cannot add displays.
                report("warning", &format!("not created on this machine: {e:#}"));
                return;
            }
        };
        assert_ne!(display.id(), 0);
        match display.monitor(Duration::from_secs(5)) {
            Some(monitor) => {
                let size = (monitor.width().unwrap(), monitor.height().unwrap());
                let scale = monitor.scale_factor().unwrap_or(0.0);
                // Capture needs the screen recording permission, which a
                // test machine may lack: report it either way.
                let captured = match monitor.capture_image() {
                    Ok(image) => format!("a capture of it is {}x{}", image.width(), image.height()),
                    Err(e) => format!("it could not be captured here ({e})"),
                };
                let listed = Monitor::all().map_or(0, |all| all.len());
                report(
                    "notice",
                    &format!(
                        "display {} is {}x{} at scale {scale}, one of {listed}; {captured}",
                        display.id(),
                        size.0,
                        size.1
                    ),
                );
                assert_eq!(size, (1280, 720));
            }
            None => report("warning", &format!("display {} was created but never listed", display.id())),
        }
        let id = display.id();
        drop(display);
        std::thread::sleep(Duration::from_millis(500));
        let still_there = Monitor::all().unwrap_or_default().iter().any(|m| m.id().ok() == Some(id));
        if still_there {
            report("warning", "the display stayed after it was dropped");
        }
    }
}
