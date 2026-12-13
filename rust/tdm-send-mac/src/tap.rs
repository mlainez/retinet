// SPDX-License-Identifier: MIT
//! The Mac's sound moved to the iMac: a Core Audio process tap (macOS 14.2
//! and later) on everything the Mac plays, muted on the Mac's own output
//! while it is tapped, read through a private aggregate device and handed
//! to the speaker. Removing the tap gives the Mac its sound back.
//!
//! macOS asks once for the "System Audio Recording" permission.

use crate::audio::Speaker;
use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::AllocAnyThread;
use objc2_core_audio::{
    kAudioAggregateDeviceIsPrivateKey, kAudioAggregateDeviceMainSubDeviceKey, kAudioAggregateDeviceNameKey,
    kAudioAggregateDeviceSubDeviceListKey, kAudioAggregateDeviceTapAutoStartKey, kAudioAggregateDeviceTapListKey,
    kAudioAggregateDeviceUIDKey, kAudioDevicePropertyDeviceUID, kAudioDevicePropertyMute,
    kAudioDevicePropertyVolumeDecibels, kAudioHardwarePropertyDefaultOutputDevice, kAudioObjectPropertyElementMain,
    kAudioObjectPropertyScopeGlobal, kAudioObjectPropertyScopeOutput, kAudioObjectSystemObject,
    kAudioSubDeviceUIDKey, kAudioSubTapDriftCompensationKey, kAudioSubTapUIDKey, kAudioTapPropertyFormat,
    AudioDeviceCreateIOProcIDWithBlock, AudioDeviceDestroyIOProcID, AudioDeviceIOProcID, AudioDeviceStart,
    AudioDeviceStop, AudioHardwareCreateAggregateDevice, AudioHardwareCreateProcessTap,
    AudioHardwareDestroyAggregateDevice, AudioHardwareDestroyProcessTap, AudioObjectGetPropertyData, AudioObjectID,
    AudioObjectPropertyAddress, CATapDescription, CATapMuteBehavior,
};
use objc2_core_audio_types::{AudioBufferList, AudioStreamBasicDescription, AudioTimeStamp};
use objc2_core_foundation::{CFDictionary, CFString};
use objc2_foundation::{NSArray, NSDictionary, NSNumber, NSString, NSUUID};
use std::cell::Cell;
use std::ffi::CStr;
use std::ptr::NonNull;
use std::sync::{Arc, Mutex};

type IoBlock = RcBlock<
    dyn Fn(NonNull<AudioTimeStamp>, NonNull<AudioBufferList>, NonNull<AudioTimeStamp>, NonNull<AudioBufferList>, NonNull<AudioTimeStamp>),
>;

pub struct Tap {
    tap: AudioObjectID,
    device: AudioObjectID,
    proc_id: AudioDeviceIOProcID,
    _block: IoBlock,
    _queue: dispatch2::DispatchRetained<dispatch2::DispatchQueue>,
}

// SAFETY: Core Audio object IDs and the IO block may be used from any
// thread; the tap is only created and destroyed by its owner.
unsafe impl Send for Tap {}

/// Any Objective-C object, as a dictionary value.
fn any<T: objc2::Message>(r: Retained<T>) -> Retained<AnyObject> {
    // SAFETY: every Objective-C object is an AnyObject.
    unsafe { Retained::cast_unchecked(r) }
}

fn key(k: &CStr) -> Retained<NSString> {
    NSString::from_str(k.to_str().unwrap_or_default())
}

fn status(what: &str, s: i32) -> Result<(), String> {
    if s == 0 {
        return Ok(());
    }
    // Core Audio statuses are often four characters.
    let b = s.to_be_bytes();
    let code = if b.iter().all(|c| c.is_ascii_graphic()) { String::from_utf8_lossy(&b).into_owned() } else { s.to_string() };
    Err(format!("{what}: {code}"))
}

/// A property of a Core Audio object, `T` sized: a plain C type, for which
/// zeroed memory is a valid value.
unsafe fn property<T>(object: AudioObjectID, selector: u32) -> Result<T, String> {
    // SAFETY: as the caller promises.
    unsafe { property_at(object, selector, kAudioObjectPropertyScopeGlobal, kAudioObjectPropertyElementMain) }
}

/// The same, in a scope and element of the object.
unsafe fn property_at<T>(object: AudioObjectID, selector: u32, scope: u32, element: u32) -> Result<T, String> {
    let address = AudioObjectPropertyAddress { mSelector: selector, mScope: scope, mElement: element };
    // SAFETY: T is a plain C type (see above).
    let mut value: T = unsafe { std::mem::zeroed() };
    let mut size = std::mem::size_of::<T>() as u32;
    // SAFETY: value is a T of `size` bytes.
    let s = unsafe {
        AudioObjectGetPropertyData(
            object,
            NonNull::from(&address),
            0,
            std::ptr::null(),
            NonNull::from(&mut size),
            NonNull::from(&mut value).cast(),
        )
    };
    status("audio property", s)?;
    Ok(value)
}

/// The volume of the Mac's output device as a gain on the tapped sound,
/// which the tap takes before that volume: 0 when muted, 1 for a device
/// without a volume control.
fn output_gain(output: AudioObjectID) -> f32 {
    let out = kAudioObjectPropertyScopeOutput;
    // SAFETY: both properties are plain C values (a UInt32, a Float32).
    unsafe {
        if property_at::<u32>(output, kAudioDevicePropertyMute, out, kAudioObjectPropertyElementMain).is_ok_and(|m| m != 0) {
            return 0.0;
        }
        // The main element, else the first channel's.
        [kAudioObjectPropertyElementMain, 1]
            .iter()
            .find_map(|&e| property_at::<f32>(output, kAudioDevicePropertyVolumeDecibels, out, e).ok())
            .map_or(1.0, |db| 10f32.powf(db / 20.0))
    }
}

impl Tap {
    /// Taps the Mac's sound, mutes it on the Mac, and sends it to `speaker`.
    pub fn start(speaker: Arc<Mutex<Speaker>>) -> Result<Tap, String> {
        // SAFETY: the calls below follow Core Audio's tap interface; every
        // object created is destroyed in Drop, or here on failure.
        unsafe {
            let desc = CATapDescription::initStereoGlobalTapButExcludeProcesses(
                CATapDescription::alloc(),
                &NSArray::<NSNumber>::new(),
            );
            desc.setName(&NSString::from_str("Retinet"));
            desc.setPrivate(true);
            desc.setMuteBehavior(CATapMuteBehavior::Muted);
            let mut tap: AudioObjectID = 0;
            status("audio tap (System Audio Recording permission?)", AudioHardwareCreateProcessTap(Some(&desc), &mut tap))?;
            let tap_uid = desc.UUID().UUIDString();

            let fail = |tap: AudioObjectID, e: String| -> Result<Tap, String> {
                AudioHardwareDestroyProcessTap(tap);
                Err(e)
            };

            // The aggregate device: the current output device, with the tap.
            let output: AudioObjectID = match property(kAudioObjectSystemObject as u32, kAudioHardwarePropertyDefaultOutputDevice) {
                Ok(o) => o,
                Err(e) => return fail(tap, e),
            };
            let output_uid: *const CFString = match property(output, kAudioDevicePropertyDeviceUID) {
                Ok(u) => u,
                Err(e) => return fail(tap, e),
            };
            if output_uid.is_null() {
                return fail(tap, "no output device".into());
            }
            // SAFETY: the property returns a retained CFString, toll-free
            // bridged to NSString.
            let output_uid: Retained<NSString> = Retained::from_raw(output_uid as *mut NSString).unwrap();
            let yes = NSNumber::new_bool(true);
            let sub_device = NSDictionary::<NSString, AnyObject>::from_retained_objects(
                &[&*key(kAudioSubDeviceUIDKey)],
                &[any(output_uid.clone())],
            );
            let sub_tap = NSDictionary::<NSString, AnyObject>::from_retained_objects(
                &[&*key(kAudioSubTapUIDKey), &*key(kAudioSubTapDriftCompensationKey)],
                &[any(tap_uid), any(yes.clone())],
            );
            let uid = NSUUID::new().UUIDString();
            let description = NSDictionary::<NSString, AnyObject>::from_retained_objects(
                &[
                    &*key(kAudioAggregateDeviceNameKey),
                    &*key(kAudioAggregateDeviceUIDKey),
                    &*key(kAudioAggregateDeviceMainSubDeviceKey),
                    &*key(kAudioAggregateDeviceIsPrivateKey),
                    &*key(kAudioAggregateDeviceTapAutoStartKey),
                    &*key(kAudioAggregateDeviceSubDeviceListKey),
                    &*key(kAudioAggregateDeviceTapListKey),
                ],
                &[
                    any(NSString::from_str("Retinet")),
                    any(uid),
                    any(output_uid),
                    any(yes.clone()),
                    any(yes),
                    any(NSArray::from_retained_slice(&[sub_device])),
                    any(NSArray::from_retained_slice(&[sub_tap])),
                ],
            );
            // SAFETY: NSDictionary is toll-free bridged to CFDictionary.
            let cf: &CFDictionary = &*(Retained::as_ptr(&description) as *const CFDictionary);
            let mut device: AudioObjectID = 0;
            if let Err(e) = status("aggregate audio device", AudioHardwareCreateAggregateDevice(cf, NonNull::from(&mut device))) {
                return fail(tap, e);
            }
            let fail = |e: String| -> Result<Tap, String> {
                AudioHardwareDestroyAggregateDevice(device);
                AudioHardwareDestroyProcessTap(tap);
                Err(e)
            };

            let format: AudioStreamBasicDescription = match property(tap, kAudioTapPropertyFormat) {
                Ok(f) => f,
                Err(e) => return fail(e),
            };
            // The volume keys still move the output device's volume: read
            // it about every 100 ms (10 ms buffers).
            let calls = Cell::new(0u32);
            let block: IoBlock = RcBlock::new(
                move |_now: NonNull<AudioTimeStamp>,
                      input: NonNull<AudioBufferList>,
                      _in_time: NonNull<AudioTimeStamp>,
                      _output: NonNull<AudioBufferList>,
                      _out_time: NonNull<AudioTimeStamp>| {
                    let mut speaker = speaker.lock().unwrap();
                    if calls.get().is_multiple_of(10) {
                        speaker.set_gain(output_gain(output));
                    }
                    calls.set(calls.get().wrapping_add(1));
                    // SAFETY: Core Audio passes the tap's samples, valid
                    // for this call, in the tap's format.
                    speaker.send_list(input.as_ref(), &format);
                },
            );
            let queue = dispatch2::DispatchQueue::new("retinet.tap", None);
            let mut proc_id: AudioDeviceIOProcID = None;
            if let Err(e) = status(
                "audio IO",
                AudioDeviceCreateIOProcIDWithBlock(
                    NonNull::from(&mut proc_id),
                    device,
                    Some(&queue),
                    RcBlock::as_ptr(&block),
                ),
            ) {
                return fail(e);
            }
            if let Err(e) = status("audio start", AudioDeviceStart(device, proc_id)) {
                AudioDeviceDestroyIOProcID(device, proc_id);
                return fail(e);
            }
            Ok(Tap { tap, device, proc_id, _block: block, _queue: queue })
        }
    }
}

impl Drop for Tap {
    fn drop(&mut self) {
        // SAFETY: the objects were created by start() and are destroyed
        // once, in reverse order; the Mac's sound comes back unmuted.
        unsafe {
            AudioDeviceStop(self.device, self.proc_id);
            AudioDeviceDestroyIOProcID(self.device, self.proc_id);
            AudioHardwareDestroyAggregateDevice(self.device);
            AudioHardwareDestroyProcessTap(self.tap);
        }
    }
}
