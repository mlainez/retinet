// SPDX-License-Identifier: MIT
//! ScreenCaptureKit streams of the virtual display, in the encoder's input
//! format (NV12, BT.709 video range), frames handed to the encoder as they
//! arrive: one stream, or one per half of a frame sent as halves. The
//! pointer is left out: it travels on its own (cursor.rs). With a speaker,
//! the Mac's sound comes along (this app's own excluded) and goes to the
//! iMac.

use crate::audio::Speaker;
use crate::encoder::Video;
use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::{define_class, AllocAnyThread, DefinedClass};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_core_graphics::kCGDisplayStreamYCbCrMatrix_ITU_R_709_2;
use objc2_core_media::{CMSampleBuffer, CMTime};
use objc2_foundation::{NSArray, NSError, NSObject, NSObjectProtocol};
use objc2_screen_capture_kit::{
    SCContentFilter, SCDisplay, SCShareableContent, SCStream, SCStreamConfiguration, SCStreamOutput,
    SCStreamOutputType,
};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange ('420v').
const NV12_VIDEO_RANGE: u32 = u32::from_be_bytes(*b"420v");

pub struct Ivars {
    encoder: Arc<Video>,
    /// The part of the frame this stream captures.
    part: usize,
    speaker: Option<Mutex<Speaker>>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements; no Drop impl.
    #[unsafe(super(NSObject))]
    #[ivars = Ivars]
    struct FrameSink;

    unsafe impl NSObjectProtocol for FrameSink {}

    unsafe impl SCStreamOutput for FrameSink {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn stream_did_output(&self, _stream: &SCStream, sample: &CMSampleBuffer, kind: SCStreamOutputType) {
            if kind == SCStreamOutputType::Audio {
                if let Some(s) = &self.ivars().speaker {
                    s.lock().unwrap().send(sample);
                }
                return;
            }
            if kind != SCStreamOutputType::Screen {
                return;
            }
            // Frames with nothing new (idle, blank) carry no image.
            if let Some(image) = unsafe { sample.image_buffer() } {
                self.ivars().encoder.captured(self.ivars().part, image);
            }
        }
    }
);

impl FrameSink {
    fn new(encoder: Arc<Video>, part: usize, speaker: Option<Speaker>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(Ivars { encoder, part, speaker: speaker.map(Mutex::new) });
        unsafe { objc2::msg_send![super(this), init] }
    }
}

/// Sendable wrapper for the display found by the completion handler.
struct Found(Retained<SCDisplay>);
// SAFETY: SCDisplay is an immutable description of a display.
unsafe impl Send for Found {}

/// The SCDisplay for a CGDirectDisplayID, once it has `points` (or any
/// size). A display macOS just created can take a moment to appear, first
/// as 1 x 1 points, and a new mode takes a moment to reach
/// ScreenCaptureKit, which checks capture rectangles against this size:
/// this retries every 250 ms, `tries` times.
fn find_display(id: u32, points: Option<(usize, usize)>, tries: u32) -> Result<Retained<SCDisplay>, String> {
    for _ in 0..tries {
        let (tx, rx) = mpsc::channel::<Result<Option<Found>, String>>();
        let handler = RcBlock::new(move |content: *mut SCShareableContent, err: *mut NSError| {
            let r = if let Some(content) = unsafe { content.as_ref() } {
                let displays = unsafe { content.displays() };
                let ready = |d: &SCDisplay| unsafe {
                    let (w, h) = (d.width() as usize, d.height() as usize);
                    d.displayID() == id && points.map_or(w > 1 && h > 1, |p| p == (w, h))
                };
                Ok(displays.iter().find(|d| ready(d)).map(Found))
            } else if let Some(err) = unsafe { err.as_ref() } {
                Err(err.localizedDescription().to_string())
            } else {
                Err("no shareable content".into())
            };
            let _ = tx.send(r);
        });
        unsafe { SCShareableContent::getShareableContentWithCompletionHandler(&handler) };
        match rx.recv_timeout(Duration::from_secs(10)) {
            Ok(Ok(Some(Found(d)))) => return Ok(d),
            Ok(Ok(None)) => std::thread::sleep(Duration::from_millis(250)),
            Ok(Err(e)) => return Err(format!(
                "screen capture is not allowed ({e}): allow this program (or the terminal running it) in \
                 System Settings > Privacy & Security > Screen & System Audio Recording, then start it again"
            )),
            Err(_) => return Err("ScreenCaptureKit did not answer".into()),
        }
    }
    Err(format!("display {id} did not appear for screen capture"))
}

/// The display's size in points, from its current mode.
fn points(id: u32) -> Option<(usize, usize)> {
    crate::display::current_mode(id).map(|(w, h, ..)| (w, h))
}

/// Waits up to a second for ScreenCaptureKit's answer to a request.
fn wait(f: impl FnOnce(&block2::DynBlock<dyn Fn(*mut NSError)>)) -> Option<String> {
    let (tx, rx) = mpsc::channel::<Option<String>>();
    let done = RcBlock::new(move |err: *mut NSError| {
        let _ = tx.send(unsafe { err.as_ref() }.map(|e| e.localizedDescription().to_string()));
    });
    f(&done);
    rx.recv_timeout(Duration::from_secs(1)).unwrap_or(Some("no answer".into()))
}

pub struct Capture {
    streams: Vec<(Retained<SCStream>, Retained<FrameSink>)>,
    id: u32,
    /// Side-by-side parts, a stream each.
    parts: usize,
    width: u32,
    height: u32,
    fps: u32,
    /// The display's size the halves were cut from.
    points: Option<(usize, usize)>,
}

impl Capture {
    /// Captures display `id` at `width` x `height`, as `encoder.parts()`
    /// side-by-side parts; the sound comes with the first.
    pub fn start(
        id: u32,
        width: u32,
        height: u32,
        fps: u32,
        encoder: Arc<Video>,
        mut speaker: Option<Speaker>,
    ) -> Result<Capture, String> {
        let n = encoder.parts();
        let points = points(id).filter(|_| n > 1);
        let display = find_display(id, points, 40)?;
        let mut capture = Capture { streams: Vec::new(), id, parts: n, width, height, fps, points };
        for k in 0..n {
            let s = capture.stream(&display, k, encoder.clone(), speaker.take())?;
            capture.streams.push(s);
        }
        Ok(capture)
    }

    /// The configuration of part `k`'s stream.
    fn config(&self, k: usize, audio: bool) -> Retained<SCStreamConfiguration> {
        let n = self.parts;
        unsafe {
            let config = SCStreamConfiguration::new();
            config.setWidth(self.width as usize / n);
            config.setHeight(self.height as usize);
            if let Some((w, h)) = self.points {
                // In the display's points.
                let part = w as f64 / n as f64;
                config.setSourceRect(CGRect::new(CGPoint::new(part * k as f64, 0.0), CGSize::new(part, h as f64)));
            }
            config.setMinimumFrameInterval(CMTime::new(1, self.fps as i32));
            config.setPixelFormat(NV12_VIDEO_RANGE);
            config.setColorMatrix(kCGDisplayStreamYCbCrMatrix_ITU_R_709_2);
            config.setShowsCursor(false);
            // The most ScreenCaptureKit lends: the encoders keep some while
            // they work, and capture stalls when none is left.
            config.setQueueDepth(8);
            if audio {
                config.setCapturesAudio(true);
                config.setSampleRate(48_000);
                config.setChannelCount(2);
                config.setExcludesCurrentProcessAudio(true);
            }
            config
        }
    }

    fn stream(
        &self,
        display: &SCDisplay,
        k: usize,
        encoder: Arc<Video>,
        speaker: Option<Speaker>,
    ) -> Result<(Retained<SCStream>, Retained<FrameSink>), String> {
        let audio = speaker.is_some();
        let config = self.config(k, audio);
        unsafe {
            let filter = SCContentFilter::initWithDisplay_excludingWindows(
                SCContentFilter::alloc(),
                display,
                &NSArray::new(),
            );
            let stream = SCStream::initWithFilter_configuration_delegate(SCStream::alloc(), &filter, &config, None);
            let sink = FrameSink::new(encoder, k, speaker);
            let queue = dispatch2::DispatchQueue::new(&format!("retinet.capture.{k}"), None);
            stream
                .addStreamOutput_type_sampleHandlerQueue_error(
                    ProtocolObject::from_ref(&*sink),
                    SCStreamOutputType::Screen,
                    Some(&queue),
                )
                .map_err(|e| format!("capture output: {}", e.localizedDescription()))?;
            if audio {
                // Its own queue: sound never waits behind a frame.
                let audio_queue = dispatch2::DispatchQueue::new("retinet.audio", None);
                stream
                    .addStreamOutput_type_sampleHandlerQueue_error(
                        ProtocolObject::from_ref(&*sink),
                        SCStreamOutputType::Audio,
                        Some(&audio_queue),
                    )
                    .map_err(|e| format!("audio output: {}", e.localizedDescription()))?;
            }

            let (tx, rx) = mpsc::channel::<Option<String>>();
            let done = RcBlock::new(move |err: *mut NSError| {
                let _ = tx.send(err.as_ref().map(|e| e.localizedDescription().to_string()));
            });
            stream.startCaptureWithCompletionHandler(Some(&done));
            match rx.recv_timeout(Duration::from_secs(10)) {
                Ok(None) => Ok((stream, sink)),
                Ok(Some(e)) => Err(format!("screen capture failed to start: {e}")),
                Err(_) => Err("screen capture did not start".into()),
            }
        }
    }

    /// Follows a change of the display's size (System Settings → Displays)
    /// when the frame is captured as halves, whose rectangles are in
    /// points. Call it every second or so; it waits a second at most and
    /// tries again at the next call while ScreenCaptureKit lags behind.
    pub fn follow(&mut self) -> Result<(), String> {
        let Some(old) = self.points else { return Ok(()) };
        let Some(now) = points(self.id).filter(|&p| p != old) else { return Ok(()) };
        let Ok(display) = find_display(self.id, Some(now), 4) else { return Ok(()) };
        self.points = Some(now);
        for (k, (stream, sink)) in self.streams.iter().enumerate() {
            let config = self.config(k, sink.ivars().speaker.is_some());
            unsafe {
                let filter = SCContentFilter::initWithDisplay_excludingWindows(
                    SCContentFilter::alloc(),
                    &display,
                    &NSArray::new(),
                );
                if let Some(e) = wait(|done| stream.updateContentFilter_completionHandler(&filter, Some(done))) {
                    return Err(format!("capture of the new size: {e}"));
                }
                if let Some(e) = wait(|done| stream.updateConfiguration_completionHandler(&config, Some(done))) {
                    return Err(format!("capture of the new size: {e}"));
                }
            }
        }
        Ok(())
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        for (stream, _) in &self.streams {
            let (tx, rx) = mpsc::channel::<()>();
            let done = RcBlock::new(move |_err: *mut NSError| {
                let _ = tx.send(());
            });
            unsafe { stream.stopCaptureWithCompletionHandler(Some(&done)) };
            let _ = rx.recv_timeout(Duration::from_secs(3));
        }
    }
}
