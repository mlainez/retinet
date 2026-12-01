// SPDX-License-Identifier: MIT
//! The iMac as a display macOS extends the desktop to: a virtual display
//! made with CoreGraphics' CGVirtualDisplay classes (private, present since
//! macOS 11 and used by BetterDisplay and DeskPad). It lives as long as the
//! returned object.

use objc2::rc::{Allocated, Retained};
use objc2::runtime::{AnyClass, AnyObject};
use objc2::msg_send;
use objc2_core_foundation::CGSize;
use objc2_foundation::{NSArray, NSString};

pub struct VirtualDisplay {
    /// Releasing it removes the display.
    _display: Retained<AnyObject>,
    pub id: u32,
}

fn class(name: &str) -> Result<&'static AnyClass, String> {
    AnyClass::get(&std::ffi::CString::new(name).unwrap())
        .ok_or_else(|| format!("{name} is missing: this macOS has no virtual display support"))
}

impl VirtualDisplay {
    /// A display of `points` (width, height) in HiDPI mode, so twice as many
    /// pixels each way, at `fps` Hz.
    pub fn new(points: (u32, u32), fps: u32) -> Result<VirtualDisplay, String> {
        let (w, h) = points;
        // SAFETY: the selectors and argument types below are those of the
        // classes' interfaces (CGVirtualDisplay*.h, as reverse-engineered by
        // the projects named above).
        unsafe {
            let desc: Retained<AnyObject> = msg_send![class("CGVirtualDisplayDescriptor")?, new];
            let name = NSString::from_str("iMac (Retinet)");
            let _: () = msg_send![&*desc, setName: &*name];
            let _: () = msg_send![&*desc, setMaxPixelsWide: w * 2];
            let _: () = msg_send![&*desc, setMaxPixelsHigh: h * 2];
            // A 27-inch 16:9 panel, so macOS reports a sensible pixel density.
            let _: () = msg_send![&*desc, setSizeInMillimeters: CGSize { width: 597.0, height: 336.0 }];
            let _: () = msg_send![&*desc, setVendorID: 0x5254u32]; // "RT"
            let _: () = msg_send![&*desc, setProductID: 0x0001u32];
            let _: () = msg_send![&*desc, setSerialNum: 0x0001u32];
            let queue = dispatch2::DispatchQueue::new("retinet.display", None);
            let queue_ptr: *mut AnyObject = dispatch2::DispatchRetained::as_ptr(&queue).as_ptr().cast();
            let _: () = msg_send![&*desc, setQueue: queue_ptr];

            let alloc: Allocated<AnyObject> = msg_send![class("CGVirtualDisplay")?, alloc];
            let display: Option<Retained<AnyObject>> = msg_send![alloc, initWithDescriptor: &*desc];
            let display = display.ok_or("macOS refused to create the virtual display")?;

            let mode_alloc: Allocated<AnyObject> = msg_send![class("CGVirtualDisplayMode")?, alloc];
            let mode: Retained<AnyObject> =
                msg_send![mode_alloc, initWithWidth: w as usize, height: h as usize, refreshRate: fps as f64];
            let modes = NSArray::from_retained_slice(&[mode]);
            let settings: Retained<AnyObject> = msg_send![class("CGVirtualDisplaySettings")?, new];
            let _: () = msg_send![&*settings, setHiDPI: 1u32];
            let _: () = msg_send![&*settings, setModes: &*modes];
            let ok: bool = msg_send![&*display, applySettings: &*settings];
            if !ok {
                return Err(format!("macOS refused the display mode {w}x{h}@{fps} (HiDPI)"));
            }
            let id: u32 = msg_send![&*display, displayID];
            // The descriptor's property retains the queue.
            drop(queue);
            Ok(VirtualDisplay { _display: display, id })
        }
    }
}

/// The display's current mode: (points wide, high, pixels wide, high, Hz).
pub fn current_mode(id: u32) -> Option<(usize, usize, usize, usize, f64)> {
    use objc2_core_graphics::{CGDisplayCopyDisplayMode, CGDisplayMode};
    let m = CGDisplayCopyDisplayMode(id)?;
    let m = Some(&*m);
    Some((
        CGDisplayMode::width(m),
        CGDisplayMode::height(m),
        CGDisplayMode::pixel_width(m),
        CGDisplayMode::pixel_height(m),
        CGDisplayMode::refresh_rate(m),
    ))
}

/// Switches the display to the mode with `pixels` (width, height) at half
/// that size in points (HiDPI): macOS may otherwise pick the same size at
/// 1x, and the iMac then shows a 1080p desktop scaled up.
pub fn select_hidpi(id: u32, pixels: (usize, usize)) -> Result<(), String> {
    use objc2_core_foundation::{CFBoolean, CFDictionary, CFString, CFType};
    use objc2_core_graphics::{
        kCGDisplayShowDuplicateLowResolutionModes, CGBeginDisplayConfiguration, CGCompleteDisplayConfiguration,
        CGConfigureDisplayWithDisplayMode, CGConfigureOption, CGDisplayConfigRef, CGDisplayCopyAllDisplayModes,
        CGDisplayMode,
    };
    unsafe {
        let opts = CFDictionary::<CFString, CFType>::from_slices(
            &[kCGDisplayShowDuplicateLowResolutionModes],
            &[CFBoolean::new(true).as_ref()],
        );
        let modes = CGDisplayCopyAllDisplayModes(id, Some(opts.as_opaque())).ok_or("no display modes")?;
        let modes = modes.cast_unchecked::<CGDisplayMode>();
        let want = (0..modes.len()).filter_map(|i| modes.get(i)).find(|m| {
            let m = Some(&**m);
            (CGDisplayMode::pixel_width(m), CGDisplayMode::pixel_height(m)) == pixels
                && CGDisplayMode::width(m) * 2 == pixels.0
        });
        let Some(mode) = want else {
            return Err(format!("macOS offers no HiDPI mode of {}x{} pixels", pixels.0, pixels.1));
        };
        let mut config: CGDisplayConfigRef = std::ptr::null_mut();
        if CGBeginDisplayConfiguration(&mut config).0 != 0 {
            return Err("cannot configure the display".into());
        }
        CGConfigureDisplayWithDisplayMode(config, id, Some(&mode), None);
        let e = CGCompleteDisplayConfiguration(config, CGConfigureOption::ForSession);
        if e.0 != 0 {
            return Err(format!("cannot switch the display to HiDPI ({})", e.0));
        }
        Ok(())
    }
}
