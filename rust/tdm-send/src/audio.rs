// SPDX-License-Identifier: MIT
//! "iMac speakers" and "iMac microphone" as PipeWire nodes of this process.
//!
//! The speakers are a sink node: what applications play into it is sent to
//! the iMac as RTP L16 (big-endian 16-bit PCM, 48 kHz stereo, payload type
//! 96) on UDP PORT+10, in 5 ms packets. The microphone is a source node fed
//! from the iMac's RTP L16 on UDP PORT+11 through a 40 ms buffer, which also
//! absorbs the drift between the two machines' clocks: audio is dropped when
//! the buffer runs ahead, and silence is played while it refills after
//! running dry. Both nodes go away with the process, nothing to unload.

use pipewire as pw;
use pw::spa;
use pw::spa::pod::Pod;
use pw::spa::sys as spa_sys;
use std::collections::VecDeque;
use std::net::{SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const RATE: u32 = 48000;
const CHANNELS: u32 = 2;
const FRAME_BYTES: usize = 4; // 2 channels x 16 bit
const PACKET_FRAMES: usize = RATE as usize / 200; // 5 ms
const MIC_TARGET: usize = RATE as usize * 40 / 1000; // frames buffered before playing
const MIC_MAX: usize = RATE as usize * 120 / 1000; // beyond this the buffer is trimmed

fn format_pod() -> Vec<u8> {
    let mut info = spa::param::audio::AudioInfoRaw::new();
    info.set_format(spa::param::audio::AudioFormat::S16LE);
    info.set_rate(RATE);
    info.set_channels(CHANNELS);
    let mut position = [0; spa::param::audio::MAX_CHANNELS];
    position[0] = spa_sys::SPA_AUDIO_CHANNEL_FL;
    position[1] = spa_sys::SPA_AUDIO_CHANNEL_FR;
    info.set_position(position);
    pw::spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &pw::spa::pod::Value::Object(pw::spa::pod::Object {
            type_: spa_sys::SPA_TYPE_OBJECT_Format,
            id: spa_sys::SPA_PARAM_EnumFormat,
            properties: info.into(),
        }),
    )
    .expect("pod")
    .0
    .into_inner()
}

/// RTP L16 packetizer for the speakers.
struct Speaker {
    sock: UdpSocket,
    dst: SocketAddrV4,
    seq: u16,
    ts: u32,
    ssrc: u32,
    pending: Vec<u8>, // big-endian samples not yet sent
    pkt: Vec<u8>,
}

impl Speaker {
    /// Adds little-endian S16 interleaved samples; sends whole 5 ms packets.
    fn push(&mut self, le: &[u8]) {
        for s in le.as_chunks::<2>().0 {
            self.pending.extend_from_slice(&[s[1], s[0]]);
        }
        let size = PACKET_FRAMES * FRAME_BYTES;
        let mut sent = 0;
        while self.pending.len() - sent >= size {
            self.pkt.clear();
            self.pkt.extend_from_slice(&[0x80, 96]);
            self.pkt.extend_from_slice(&self.seq.to_be_bytes());
            self.pkt.extend_from_slice(&self.ts.to_be_bytes());
            self.pkt.extend_from_slice(&self.ssrc.to_be_bytes());
            self.pkt.extend_from_slice(&self.pending[sent..sent + size]);
            let _ = self.sock.send_to(&self.pkt, self.dst);
            self.seq = self.seq.wrapping_add(1);
            self.ts = self.ts.wrapping_add(PACKET_FRAMES as u32);
            sent += size;
        }
        self.pending.drain(..sent);
    }
}

/// Microphone samples (little-endian S16 interleaved) waiting to be played.
struct MicBuffer {
    frames: VecDeque<[u8; FRAME_BYTES]>,
    filling: bool, // refilling after running dry: play silence meanwhile
}

/// Receives the iMac's microphone (RTP L16) into the buffer.
fn mic_receiver(sock: UdpSocket, buf: Arc<Mutex<MicBuffer>>, quit: &'static AtomicBool) {
    let _ = sock.set_read_timeout(Some(Duration::from_millis(200)));
    let mut pkt = [0u8; 2048];
    while !quit.load(Ordering::Relaxed) {
        let Ok(n) = sock.recv(&mut pkt) else { continue };
        if n < 12 || pkt[0] >> 6 != 2 {
            continue;
        }
        let off = 12 + 4 * (pkt[0] & 0x0f) as usize;
        if off >= n {
            continue;
        }
        let mut b = buf.lock().unwrap();
        for f in pkt[off..n].as_chunks::<FRAME_BYTES>().0 {
            b.frames.push_back([f[1], f[0], f[3], f[2]]);
        }
        if b.frames.len() > MIC_MAX {
            let excess = b.frames.len() - MIC_TARGET;
            b.frames.drain(..excess);
        }
    }
}

/// Runs both nodes until `quit` is set. `imac` is the iMac's address,
/// `port` the base port (speakers at PORT+10, microphone at PORT+11).
pub fn run(imac: SocketAddrV4, port: u16, quit: &'static AtomicBool) -> Result<(), String> {
    let e = |e: pw::Error| e.to_string();
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None).map_err(e)?;
    let context = pw::context::ContextRc::new(&mainloop, None).map_err(e)?;
    let core = context.connect_rc(None).map_err(e)?;

    // Speakers: a sink node; its process callback receives what is played.
    let speakers = pw::stream::StreamBox::new(
        &core,
        "iMac speakers",
        pw::properties::properties! {
            *pw::keys::MEDIA_TYPE => "Audio",
            *pw::keys::MEDIA_CLASS => "Audio/Sink",
            *pw::keys::NODE_NAME => "tdm_imac_speakers",
            *pw::keys::NODE_DESCRIPTION => "iMac speakers",
            *pw::keys::NODE_LATENCY => "240/48000",
        },
    )
    .map_err(e)?;
    let speaker = Speaker {
        sock: UdpSocket::bind("0.0.0.0:0").map_err(|e| e.to_string())?,
        dst: SocketAddrV4::new(*imac.ip(), port + 10),
        seq: 0,
        ts: 0,
        ssrc: std::process::id().wrapping_mul(2654435761),
        pending: Vec::new(),
        pkt: Vec::with_capacity(12 + PACKET_FRAMES * FRAME_BYTES),
    };
    let _speakers_listener = speakers
        .add_local_listener_with_user_data(speaker)
        .process(|stream, sp| {
            let Some(mut buffer) = stream.dequeue_buffer() else { return };
            let datas = buffer.datas_mut();
            let Some(d) = datas.first_mut() else { return };
            let (off, size) = (d.chunk().offset() as usize, d.chunk().size() as usize);
            if let Some(bytes) = d.data() {
                let end = (off + size).min(bytes.len());
                sp.push(&bytes[off.min(end)..end]);
            }
        })
        .register()
        .map_err(e)?;

    // Microphone: a source node; its process callback fills buffers.
    let mic_buf = Arc::new(Mutex::new(MicBuffer { frames: VecDeque::new(), filling: true }));
    let mic_sock = UdpSocket::bind(("0.0.0.0", port + 11)).map_err(|e| format!("UDP {}: {e}", port + 11))?;
    let rx = {
        let b = mic_buf.clone();
        std::thread::spawn(move || mic_receiver(mic_sock, b, quit))
    };
    let mic = pw::stream::StreamBox::new(
        &core,
        "iMac microphone",
        pw::properties::properties! {
            *pw::keys::MEDIA_TYPE => "Audio",
            *pw::keys::MEDIA_CLASS => "Audio/Source",
            *pw::keys::NODE_NAME => "tdm_imac_mic",
            *pw::keys::NODE_DESCRIPTION => "iMac microphone",
            *pw::keys::NODE_LATENCY => "240/48000",
        },
    )
    .map_err(e)?;
    let _mic_listener = mic
        .add_local_listener_with_user_data(mic_buf)
        .process(|stream, buf| {
            let Some(mut buffer) = stream.dequeue_buffer() else { return };
            let datas = buffer.datas_mut();
            let Some(d) = datas.first_mut() else { return };
            let Some(out) = d.data() else { return };
            let frames = out.len() / FRAME_BYTES;
            out.fill(0);
            // Never block the real-time thread: on contention, play silence.
            if let Ok(mut b) = buf.try_lock() {
                if b.filling && b.frames.len() >= MIC_TARGET {
                    b.filling = false;
                }
                if !b.filling {
                    let n = frames.min(b.frames.len());
                    for (i, f) in b.frames.drain(..n).enumerate() {
                        out[i * FRAME_BYTES..][..FRAME_BYTES].copy_from_slice(&f);
                    }
                    if n < frames {
                        b.filling = true; // ran dry: refill to the target first
                    }
                }
            }
            let chunk = d.chunk_mut();
            *chunk.offset_mut() = 0;
            *chunk.stride_mut() = FRAME_BYTES as i32;
            *chunk.size_mut() = (frames * FRAME_BYTES) as u32;
        })
        .register()
        .map_err(e)?;

    let format = format_pod();
    let flags = pw::stream::StreamFlags::MAP_BUFFERS | pw::stream::StreamFlags::RT_PROCESS;
    speakers
        .connect(spa::utils::Direction::Input, None, flags, &mut [Pod::from_bytes(&format).unwrap()])
        .map_err(e)?;
    mic.connect(spa::utils::Direction::Output, None, flags, &mut [Pod::from_bytes(&format).unwrap()])
        .map_err(e)?;

    let ml = mainloop.clone();
    let timer = mainloop.loop_().add_timer(move |_| {
        if quit.load(Ordering::Relaxed) {
            ml.quit();
        }
    });
    timer.update_timer(Some(Duration::from_millis(100)), Some(Duration::from_millis(100)));
    mainloop.run();
    let _ = speakers.disconnect();
    let _ = mic.disconnect();
    let _ = rx.join();
    Ok(())
}
