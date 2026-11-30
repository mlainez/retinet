// SPDX-License-Identifier: MIT
//! Frames and the pointer from GNOME's virtual monitor, through PipeWire.
//!
//! Only DMA-BUFs in the LINEAR layout are accepted: every VA-API driver can
//! import them, which is not true of vendor tilings or Intel's compressed
//! layouts, and GNOME's own pick on AMD is LINEAR anyway. Cursor metadata is
//! requested for every buffer; buffers without a picture (an empty chunk)
//! carry pointer updates only.

use crate::vaenc::DmaBuf;
use pipewire as pw;
use pw::spa;
use pw::spa::pod::{Pod, Property, PropertyFlags, Value};
use pw::spa::sys as spa_sys;
use pw::spa::utils::{Choice, ChoiceEnum, ChoiceFlags, Fraction, Rectangle, SpaTypes};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const DRM_FORMAT_MOD_LINEAR: i64 = 0;

pub trait Handler {
    /// The negotiated frame format.
    fn format(&mut self, width: u32, height: u32, alpha: bool);
    /// A new picture. The buffer goes back to GNOME when this returns.
    fn frame(&mut self, buf: DmaBuf);
    /// Cursor metadata of any buffer (raw, bitmap at bitmap_offset).
    fn cursor(&mut self, meta: &spa_sys::spa_meta_cursor);
    /// GNOME's buffers changed; imports of the old ones are stale.
    fn buffers_changed(&mut self);
    /// Every 100 ms on the capture thread.
    fn tick(&mut self);
}

fn serialize(v: Value) -> Vec<u8> {
    pw::spa::pod::serialize::PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &v)
        .expect("pod")
        .0
        .into_inner()
}

fn enum_format(format: spa::param::video::VideoFormat, width: u32, height: u32, fps: u32) -> Vec<u8> {
    use spa::param::format::{FormatProperties as F, MediaSubtype, MediaType};
    let id = |k: F, v: u32| Property::new(k.as_raw(), Value::Id(spa::utils::Id(v)));
    let mut modifier = Property::new(
        F::VideoModifier.as_raw(),
        Value::Choice(spa::pod::ChoiceValue::Long(Choice(
            ChoiceFlags::empty(),
            ChoiceEnum::Enum { default: DRM_FORMAT_MOD_LINEAR, alternatives: vec![DRM_FORMAT_MOD_LINEAR] },
        ))),
    );
    modifier.flags = PropertyFlags::from_bits_retain(spa_sys::SPA_POD_PROP_FLAG_MANDATORY | spa_sys::SPA_POD_PROP_FLAG_DONT_FIXATE);
    serialize(Value::Object(spa::pod::Object {
        type_: SpaTypes::ObjectParamFormat.as_raw(),
        id: spa::param::ParamType::EnumFormat.as_raw(),
        properties: vec![
            id(F::MediaType, MediaType::Video.as_raw()),
            id(F::MediaSubtype, MediaSubtype::Raw.as_raw()),
            id(F::VideoFormat, format.as_raw()),
            modifier,
            Property::new(
                F::VideoSize.as_raw(),
                Value::Choice(spa::pod::ChoiceValue::Rectangle(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Range {
                        default: Rectangle { width, height },
                        min: Rectangle { width: 1, height: 1 },
                        max: Rectangle { width: 8192, height: 8192 },
                    },
                ))),
            ),
            Property::new(
                F::VideoFramerate.as_raw(),
                Value::Choice(spa::pod::ChoiceValue::Fraction(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Range {
                        default: Fraction { num: fps, denom: 1 },
                        min: Fraction { num: 0, denom: 1 },
                        max: Fraction { num: 1000, denom: 1 },
                    },
                ))),
            ),
        ],
    }))
}

fn cursor_meta_size(w: u32, h: u32) -> i32 {
    (std::mem::size_of::<spa_sys::spa_meta_cursor>() + std::mem::size_of::<spa_sys::spa_meta_bitmap>()) as i32
        + (w * h * 4) as i32
}

/// Buffers as DMA-BUFs, with header and cursor metadata.
fn buffer_params() -> Vec<Vec<u8>> {
    let obj = |type_: SpaTypes, id: spa::param::ParamType, properties: Vec<Property>| {
        serialize(Value::Object(spa::pod::Object { type_: type_.as_raw(), id: id.as_raw(), properties }))
    };
    let dmabuf = 1i32 << spa_sys::SPA_DATA_DmaBuf;
    vec![
        obj(
            SpaTypes::ObjectParamBuffers,
            spa::param::ParamType::Buffers,
            vec![Property::new(
                spa_sys::SPA_PARAM_BUFFERS_dataType,
                Value::Choice(spa::pod::ChoiceValue::Int(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Flags { default: dmabuf, flags: vec![dmabuf] },
                ))),
            )],
        ),
        obj(
            SpaTypes::ObjectParamMeta,
            spa::param::ParamType::Meta,
            vec![
                Property::new(spa_sys::SPA_PARAM_META_type, Value::Id(spa::utils::Id(spa_sys::SPA_META_Header))),
                Property::new(
                    spa_sys::SPA_PARAM_META_size,
                    Value::Int(std::mem::size_of::<spa_sys::spa_meta_header>() as i32),
                ),
            ],
        ),
        // Mutter offers a fixed size (384x384 sprites); the range must
        // include it or the metadata is dropped.
        obj(
            SpaTypes::ObjectParamMeta,
            spa::param::ParamType::Meta,
            vec![
                Property::new(spa_sys::SPA_PARAM_META_type, Value::Id(spa::utils::Id(spa_sys::SPA_META_Cursor))),
                Property::new(
                    spa_sys::SPA_PARAM_META_size,
                    Value::Choice(spa::pod::ChoiceValue::Int(Choice(
                        ChoiceFlags::empty(),
                        ChoiceEnum::Range {
                            default: cursor_meta_size(64, 64),
                            min: cursor_meta_size(1, 1),
                            max: cursor_meta_size(1024, 1024),
                        },
                    ))),
                ),
            ],
        ),
    ]
}

struct State<H: Handler> {
    handler: Rc<RefCell<H>>,
    format: spa::param::video::VideoInfoRaw,
}

/// Runs the capture until `quit` is set or the stream fails.
pub fn run<H: Handler + 'static>(
    node: u32,
    width: u32,
    height: u32,
    fps: u32,
    handler: H,
    quit: &'static AtomicBool,
) -> Result<(), String> {
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None).map_err(|e| e.to_string())?;
    let context = pw::context::ContextRc::new(&mainloop, None).map_err(|e| e.to_string())?;
    let core = context.connect_rc(None).map_err(|e| e.to_string())?;
    let stream = pw::stream::StreamBox::new(
        &core,
        "tdm-send",
        pw::properties::properties! {
            *pw::keys::MEDIA_TYPE => "Video",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Screen",
        },
    )
    .map_err(|e| e.to_string())?;

    let handler = Rc::new(RefCell::new(handler));
    let failed = Rc::new(RefCell::new(None::<String>));
    let failed2 = failed.clone();
    let ml = mainloop.clone();
    let _listener = stream
        .add_local_listener_with_user_data(State { handler: handler.clone(), format: Default::default() })
        .state_changed(move |_, _, _old, new| {
            if let pw::stream::StreamState::Error(e) = new {
                *failed2.borrow_mut() = Some(e);
                ml.quit();
            }
        })
        .param_changed(|stream, st, id, param| {
            let Some(param) = param else { return };
            if id != spa::param::ParamType::Format.as_raw() || st.format.parse(param).is_err() {
                return;
            }
            let alpha = st.format.format() == spa::param::video::VideoFormat::BGRA;
            let size = st.format.size();
            st.handler.borrow_mut().format(size.width, size.height, alpha);
            let params = buffer_params();
            let mut pods: Vec<&Pod> = params.iter().map(|p| Pod::from_bytes(p).unwrap()).collect();
            let _ = stream.update_params(&mut pods);
        })
        .remove_buffer(|_, st, _| st.handler.borrow_mut().buffers_changed())
        .process(|stream, st| unsafe {
            let b = stream.dequeue_raw_buffer();
            if b.is_null() {
                return;
            }
            let sb = (*b).buffer;
            let mut h = st.handler.borrow_mut();
            let cursor = spa_sys::spa_buffer_find_meta_data(
                sb,
                spa_sys::SPA_META_Cursor,
                std::mem::size_of::<spa_sys::spa_meta_cursor>(),
            ) as *const spa_sys::spa_meta_cursor;
            if !cursor.is_null() {
                h.cursor(&*cursor);
            }
            if (*sb).n_datas >= 1 {
                let d = &*(*sb).datas;
                let chunk = &*d.chunk;
                if d.type_ == spa_sys::SPA_DATA_DmaBuf && chunk.size > 0 {
                    h.frame(DmaBuf {
                        fd: d.fd as i32,
                        offset: chunk.offset,
                        stride: chunk.stride as u32,
                        size: d.maxsize,
                        modifier: st.format.modifier(),
                        alpha: st.format.format() == spa::param::video::VideoFormat::BGRA,
                    });
                }
            }
            drop(h);
            stream.queue_raw_buffer(b);
        })
        .register()
        .map_err(|e| e.to_string())?;

    let formats = [
        enum_format(spa::param::video::VideoFormat::BGRx, width, height, fps),
        enum_format(spa::param::video::VideoFormat::BGRA, width, height, fps),
    ];
    let mut pods: Vec<&Pod> = formats.iter().map(|p| Pod::from_bytes(p).unwrap()).collect();
    stream
        .connect(spa::utils::Direction::Input, Some(node), pw::stream::StreamFlags::AUTOCONNECT, &mut pods)
        .map_err(|e| e.to_string())?;

    let ml = mainloop.clone();
    let h = handler.clone();
    let timer = mainloop.loop_().add_timer(move |_| {
        if quit.load(Ordering::Relaxed) {
            ml.quit();
        }
        h.borrow_mut().tick();
    });
    timer.update_timer(Some(Duration::from_millis(100)), Some(Duration::from_millis(100)));
    mainloop.run();
    let _ = stream.disconnect();
    let r = failed.borrow_mut().take();
    match r {
        Some(e) => Err(format!("PipeWire stream: {e}")),
        None => Ok(()),
    }
}
