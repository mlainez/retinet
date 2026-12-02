// SPDX-License-Identifier: MIT
//! The pointer, sent apart from the video as the Linux sender does: "TDMC"
//! packets (UDP PORT-3) with its position and, when it changes, its image,
//! which the iMac shows on its hardware cursor plane. The pointer then moves
//! at full rate, however fast the picture comes; the captured frames leave
//! it out.
//!
//! The position comes from a CoreGraphics event (global display space, in
//! points), the image from the system's current cursor, drawn at the
//! stream's scale.

use objc2::rc::Retained;
use objc2_app_kit::{NSCursor, NSImage};
use objc2_core_foundation::{CFRetained, CGPoint, CGRect, CGSize};
use objc2_core_graphics::{CGColorSpace, CGContext, CGDisplayBounds, CGEvent};
use objc2_foundation::{NSPoint, NSRect, NSSize};
use std::ffi::c_void;
use std::net::{SocketAddrV4, UdpSocket};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tdm_proto::CursorPacket;

/// The iMac's GPU (DCE 6) has 64x64 hardware cursors.
const CURSOR_MAX: f64 = 64.0;
/// Position packets: at most this often.
const POLL: Duration = Duration::from_millis(4);
/// The image is looked at this often, and re-sent this often for a receiver
/// that started late or lost the packet.
const IMAGE_CHECK: Duration = Duration::from_millis(100);
const IMAGE_RESEND: Duration = Duration::from_millis(500);

/// kCGImageAlphaPremultipliedFirst | kCGBitmapByteOrder32Little: B, G, R, A
/// in memory, the iMac's ARGB8888.
const BGRA_PREMULTIPLIED: u32 = 2 | (2 << 12);

unsafe extern "C" {
    fn CGBitmapContextCreate(
        data: *mut c_void,
        width: usize,
        height: usize,
        bits_per_component: usize,
        bytes_per_row: usize,
        space: *const CGColorSpace,
        bitmap_info: u32,
    ) -> *mut CGContext;
}

/// A cursor image at the stream's scale: ARGB8888 premultiplied, with its
/// hotspot, in pixels.
struct Sprite {
    w: usize,
    h: usize,
    hot: (i32, i32),
    pixels: Vec<u8>,
}

/// The system's current cursor (the arrow when macOS does not say), drawn
/// `scale` pixels per point, no larger than the hardware cursor.
fn sprite(scale: f64) -> Option<(usize, Sprite)> {
    #[allow(deprecated)]
    let cursor: Retained<NSCursor> = NSCursor::currentSystemCursor().unwrap_or_else(NSCursor::arrowCursor);
    let image: Retained<NSImage> = cursor.image();
    let size = image.size();
    if size.width <= 0.0 || size.height <= 0.0 {
        return None;
    }
    // Shrunk to fit the hardware cursor if need be.
    let k = scale.min(CURSOR_MAX / size.width).min(CURSOR_MAX / size.height);
    let (w, h) = ((size.width * k).round().max(1.0) as usize, (size.height * k).round().max(1.0) as usize);
    let mut rect = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(w as f64, h as f64));
    // SAFETY: rect outlives the call; the context draws into `pixels`,
    // which outlives it, with the row length given.
    unsafe {
        let cg = image.CGImageForProposedRect_context_hints(&mut rect, None, None)?;
        let space = CGColorSpace::new_device_rgb()?;
        let mut pixels = vec![0u8; w * h * 4];
        let ctx = CGBitmapContextCreate(
            pixels.as_mut_ptr().cast(),
            w,
            h,
            8,
            w * 4,
            CFRetained::as_ptr(&space).as_ptr(),
            BGRA_PREMULTIPLIED,
        );
        let ctx = CFRetained::from_raw(NonNull::new(ctx)?);
        CGContext::draw_image(
            Some(&ctx),
            CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(w as f64, h as f64)),
            Some(&cg),
        );
        drop(ctx);
        let hs = cursor.hotSpot();
        let hot = ((hs.x * k).round() as i32, (hs.y * k).round() as i32);
        // Which cursor it is: its image object and hotspot.
        let id = Retained::as_ptr(&image) as usize ^ (hot.0 as usize) << 48 ^ (hot.1 as usize) << 56;
        Some((id, Sprite { w, h, hot, pixels }))
    }
}

/// Sends the pointer over `display` to `dst` until `quit`; positions in the
/// stream's pixels (`stream` wide and high).
pub fn run(display: u32, stream: (u32, u32), dst: SocketAddrV4, quit: &AtomicBool) {
    let Ok(sock) = UdpSocket::bind("0.0.0.0:0") else { return };
    let mut pkt = Vec::new();
    let mut last: Option<(bool, i32, i32)> = None;
    let mut current: Option<(usize, Sprite)> = None;
    let (mut checked, mut image_sent) = (Instant::now() - IMAGE_CHECK, Instant::now());
    let mut scale_seen = 0.0f64;
    while !quit.load(Ordering::Relaxed) {
        std::thread::sleep(POLL);
        let at = CGEvent::location(CGEvent::new(None).as_deref());
        let b = CGDisplayBounds(display);
        if b.size.width <= 0.0 {
            continue;
        }
        let scale = stream.0 as f64 / b.size.width;
        let inside = at.x >= b.origin.x
            && at.y >= b.origin.y
            && at.x < b.origin.x + b.size.width
            && at.y < b.origin.y + b.size.height;
        let x = ((at.x - b.origin.x) * scale).round() as i32;
        let y = ((at.y - b.origin.y) * scale).round() as i32;

        let mut with_image = false;
        if inside && (checked.elapsed() >= IMAGE_CHECK || scale != scale_seen) {
            checked = Instant::now();
            if let Some((id, s)) = sprite(scale) {
                if current.as_ref().is_none_or(|(old, _)| *old != id) || scale != scale_seen {
                    current = Some((id, s));
                    with_image = true;
                }
            }
            scale_seen = scale;
        }
        with_image |= inside && image_sent.elapsed() >= IMAGE_RESEND;
        if !with_image && last == Some((inside, x, y)) {
            continue;
        }
        let Some((_, s)) = &current else { continue };
        CursorPacket {
            visible: inside,
            bitmap: with_image.then_some(&s.pixels[..]),
            w: s.w as u16,
            h: s.h as u16,
            hot_x: s.hot.0 as i16,
            hot_y: s.hot.1 as i16,
            x,
            y,
        }
        .encode(&mut pkt);
        let _ = sock.send_to(&pkt, dst);
        if with_image {
            image_sent = Instant::now();
        }
        last = Some((inside, x, y));
    }
    // The iMac hides its cursor.
    CursorPacket { visible: false, bitmap: None, w: 0, h: 0, hot_x: 0, hot_y: 0, x: 0, y: 0 }.encode(&mut pkt);
    let _ = sock.send_to(&pkt, dst);
}
