// SPDX-License-Identifier: MIT
//! ScreenCaptureKit stream of the virtual display, in the encoder's input
//! format (NV12, BT.709 video range), frames handed to the encoder as they
//! arrive. The pointer is left out: it travels on its own (cursor.rs). With a speaker, the Mac's
//! sound comes along (this app's own excluded) and goes to the iMac.

use crate::audio::Speaker;
use crate::encoder::Video;
use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::{define_class, AllocAnyThread, DefinedClass};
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
                self.ivars().encoder.captured(image);
            }
        }
    }
);

impl FrameSink {
    fn new(encoder: Arc<Video>, speaker: Option<Speaker>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(Ivars { encoder, speaker: speaker.map(Mutex::new) });
        unsafe { objc2::msg_send![super(this), init] }
    }
}

/// Sendable wrapper for the display found by the completion handler.
struct Found(Retained<SCDisplay>);
// SAFETY: SCDisplay is an immutable description of a display.
unsafe impl Send for Found {}

/// The SCDisplay for a CGDirectDisplayID. A display macOS just created can
/// take a moment to appear, so this retries for a few seconds.
pub fn find_display(id: u32) -> Result<Retained<SCDisplay>, String> {
    for _ in 0..20 {
        let (tx, rx) = mpsc::channel::<Result<Option<Found>, String>>();
        let handler = RcBlock::new(move |content: *mut SCShareableContent, err: *mut NSError| {
            let r = if let Some(content) = unsafe { content.as_ref() } {
                let displays = unsafe { content.displays() };
                Ok(displays.iter().find(|d| unsafe { d.displayID() } == id).map(Found))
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

pub struct Capture {
    stream: Retained<SCStream>,
    _sink: Retained<FrameSink>,
}

impl Capture {
    pub fn start(
        display: &SCDisplay,
        width: u32,
        height: u32,
        fps: u32,
        encoder: Arc<Video>,
        speaker: Option<Speaker>,
    ) -> Result<Capture, String> {
        unsafe {
            let filter = SCContentFilter::initWithDisplay_excludingWindows(
                SCContentFilter::alloc(),
                display,
                &NSArray::new(),
            );
            let config = SCStreamConfiguration::new();
            config.setWidth(width as usize);
            config.setHeight(height as usize);
            config.setMinimumFrameInterval(CMTime::new(1, fps as i32));
            config.setPixelFormat(NV12_VIDEO_RANGE);
            config.setColorMatrix(kCGDisplayStreamYCbCrMatrix_ITU_R_709_2);
            config.setShowsCursor(false);
            // The most ScreenCaptureKit lends: the encoders keep some while they
            // work, and capture stalls when none is left.
            config.setQueueDepth(8);
            let audio = speaker.is_some();
            if audio {
                config.setCapturesAudio(true);
                config.setSampleRate(48_000);
                config.setChannelCount(2);
                config.setExcludesCurrentProcessAudio(true);
            }

            let stream = SCStream::initWithFilter_configuration_delegate(SCStream::alloc(), &filter, &config, None);
            let sink = FrameSink::new(encoder, speaker);
            let queue = dispatch2::DispatchQueue::new("retinet.capture", None);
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
                Ok(None) => Ok(Capture { stream, _sink: sink }),
                Ok(Some(e)) => Err(format!("screen capture failed to start: {e}")),
                Err(_) => Err("screen capture did not start".into()),
            }
        }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        let (tx, rx) = mpsc::channel::<()>();
        let done = RcBlock::new(move |_err: *mut NSError| {
            let _ = tx.send(());
        });
        unsafe { self.stream.stopCaptureWithCompletionHandler(Some(&done)) };
        let _ = rx.recv_timeout(Duration::from_secs(3));
    }
}
