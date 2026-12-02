// SPDX-License-Identifier: MIT
//! The panel through KMS dumb buffers: one framebuffer per connected
//! connector, drawn in software. Connectors carrying a DRM TILE property
//! share one canvas by their tile position, so the halves of a tiled panel
//! form a single image; untiled connectors each get their own canvas.

use crate::slate::{self, Canvas, Fonts};
use drm::buffer::{Buffer, DrmFourcc};
use drm::control::{connector, crtc, dumbbuffer::DumbBuffer, framebuffer, Device as ControlDevice, Mode, ModeTypeFlags};
use drm::Device as DrmDevice;
use std::os::fd::{AsFd, BorrowedFd};

pub struct Card(std::fs::File);

impl AsFd for Card {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}
impl DrmDevice for Card {}
impl ControlDevice for Card {}

/// The first DRM card with connectors (the GPU driving the panel).
fn open_card() -> Result<Card, String> {
    for i in 0..4 {
        let Ok(f) = std::fs::OpenOptions::new().read(true).write(true).open(format!("/dev/dri/card{i}")) else {
            continue;
        };
        let card = Card(f);
        if card.resource_handles().is_ok_and(|r| !r.connectors().is_empty()) {
            return Ok(card);
        }
    }
    Err("no DRM device with connectors".into())
}

/// Position of a connector in a tiled panel ("group:flags:num_h:num_v:
/// h_loc:v_loc:tile_w:tile_h").
#[derive(Clone, Copy)]
struct Tile {
    group: i32,
    h_loc: i32,
    v_loc: i32,
    w: i32,
    h: i32,
}

fn read_tile(card: &Card, conn: connector::Handle) -> Option<Tile> {
    let props = card.get_properties(conn).ok()?;
    let (handles, values) = props.as_props_and_values();
    for (&h, &v) in handles.iter().zip(values) {
        let info = card.get_property(h).ok()?;
        if info.name().to_bytes() != b"TILE" || v == 0 {
            continue;
        }
        let blob = card.get_property_blob(v).ok()?;
        let text = String::from_utf8_lossy(&blob);
        let f: Vec<i32> = text.trim_end_matches('\0').split(':').filter_map(|n| n.trim().parse().ok()).collect();
        if f.len() == 8 {
            return Some(Tile { group: f[0], h_loc: f[4], v_loc: f[5], w: f[6], h: f[7] });
        }
    }
    None
}

struct Output {
    conn: connector::Handle,
    crtc: crtc::Handle,
    mode: Mode,
    db: DumbBuffer,
    fb: framebuffer::Handle,
    tile: Option<Tile>,
    canvas: usize,
    cx: i32,
    cy: i32,
}

pub struct Display {
    card: Card,
    outs: Vec<Output>,
    canvases: Vec<Canvas>,
}

impl Display {
    pub fn new() -> Result<Display, String> {
        let card = open_card()?;
        let res = card.resource_handles().map_err(|e| e.to_string())?;
        let mut used: Vec<crtc::Handle> = Vec::new();
        let mut outs = Vec::new();
        for &c in res.connectors() {
            let Ok(info) = card.get_connector(c, false) else { continue };
            if info.state() != connector::State::Connected || info.modes().is_empty() {
                continue;
            }
            let mode = info
                .modes()
                .iter()
                .find(|m| m.mode_type().contains(ModeTypeFlags::PREFERRED))
                .copied()
                .unwrap_or(info.modes()[0]);
            let crtc = info.encoders().iter().find_map(|&e| {
                let enc = card.get_encoder(e).ok()?;
                res.filter_crtcs(enc.possible_crtcs()).into_iter().find(|h| !used.contains(h))
            });
            let Some(crtc) = crtc else { continue };
            let (w, h) = mode.size();
            let fb = card
                .create_dumb_buffer((w as u32, h as u32), DrmFourcc::Xrgb8888, 32)
                .and_then(|db| card.add_framebuffer(&db, 24, 32).map(|fb| (db, fb)));
            let (db, fb) = match fb {
                Ok(x) => x,
                Err(e) => {
                    eprintln!("tdm: framebuffer for connector {c:?}: {e}");
                    continue;
                }
            };
            used.push(crtc);
            let tile = read_tile(&card, c);
            eprintln!(
                "tdm: connector {c:?} {w}x{h} crtc {crtc:?}{}",
                if tile.is_some() { " (tiled)" } else { "" }
            );
            outs.push(Output { conn: c, crtc, mode, db, fb, tile, canvas: 0, cx: 0, cy: 0 });
        }
        if outs.is_empty() {
            return Err("no connected display".into());
        }
        let canvases = layout(&mut outs);
        Ok(Display { card, outs, canvases })
    }

    /// Draws the slate for `ip`, or `msg` instead, and shows it.
    pub fn show(&mut self, fonts: &Fonts, ip: Option<&str>, msg: Option<&str>) {
        self.paint(|c| match msg {
            Some(m) => slate::render_message(c, fonts, m),
            None => slate::render_slate(c, fonts, ip),
        });
    }

    /// The picture behind the slate and the other screens, prepared once
    /// for each canvas; None: the gradient.
    pub fn set_background(&mut self, img: Option<&slate::Image>) {
        for c in &mut self.canvases {
            c.backdrop = img.map(|i| slate::backdrop(i, c.w, c.h));
        }
    }

    /// Draws every canvas with `draw` and shows them.
    pub fn paint(&mut self, draw: impl Fn(&mut Canvas)) {
        for c in &mut self.canvases {
            draw(c);
        }
        for o in &mut self.outs {
            let cv = &self.canvases[o.canvas];
            let (w, h) = o.mode.size();
            let pitch = o.db.pitch() as usize;
            match self.card.map_dumb_buffer(&mut o.db) {
                Ok(mut map) => {
                    for y in 0..h as usize {
                        let src = ((o.cy as usize + y) * cv.w as usize) + o.cx as usize;
                        let row = &mut map[y * pitch..y * pitch + w as usize * 4];
                        for (px, d) in cv.px[src..src + w as usize].iter().zip(row.as_chunks_mut::<4>().0) {
                            *d = px.to_le_bytes();
                        }
                    }
                }
                Err(e) => eprintln!("tdm: map: {e}"),
            }
            if let Err(e) = self.card.set_crtc(o.crtc, Some(o.fb), (0, 0), &[o.conn], Some(o.mode)) {
                eprintln!("tdm: SetCrtc {:?}: {e}", o.crtc);
            }
        }
    }

    /// Lets a receiver drive the display (it becomes DRM master on open).
    /// The panel's size in pixels: the largest canvas (both halves of a
    /// tiled panel together).
    pub fn panel_size(&self) -> Option<(i32, i32)> {
        self.canvases.iter().map(|c| (c.w, c.h)).max_by_key(|&(w, h)| w * h)
    }

    /// Switches the panel off: every CRTC disabled. show() lights it again,
    /// and so does a receiver setting its mode.
    pub fn sleep(&self) {
        for o in &self.outs {
            if let Err(e) = self.card.set_crtc(o.crtc, None, (0, 0), &[], None) {
                eprintln!("tdm: SetCrtc off {:?}: {e}", o.crtc);
            }
        }
    }

    pub fn release(&self) {
        let _ = self.card.release_master_lock();
    }

    pub fn take_back(&self) {
        let _ = self.card.acquire_master_lock();
    }
}

/// Places outputs on canvases: tiles of one group share a canvas sized to the
/// bounding box of the connected tiles; every other output has its own.
fn layout(outs: &mut [Output]) -> Vec<Canvas> {
    let mut groups: Vec<Option<i32>> = Vec::new(); // tile group per canvas
    for o in outs.iter_mut() {
        let g = o.tile.map(|t| t.group);
        let existing = g.and_then(|g| groups.iter().position(|&x| x == Some(g)));
        o.canvas = existing.unwrap_or_else(|| {
            groups.push(g);
            groups.len() - 1
        });
    }
    let mut canvases = Vec::new();
    for c in 0..groups.len() {
        let (mut x0, mut y0, mut x1, mut y1) = (i32::MAX, i32::MAX, 0, 0);
        for o in outs.iter_mut().filter(|o| o.canvas == c) {
            let (x, y) = o.tile.map_or((0, 0), |t| (t.h_loc * t.w, t.v_loc * t.h));
            let (w, h) = o.mode.size();
            (o.cx, o.cy) = (x, y);
            x0 = x0.min(x);
            y0 = y0.min(y);
            x1 = x1.max(x + w as i32);
            y1 = y1.max(y + h as i32);
        }
        for o in outs.iter_mut().filter(|o| o.canvas == c) {
            o.cx -= x0;
            o.cy -= y0;
        }
        canvases.push(Canvas::new(x1 - x0, y1 - y0));
    }
    canvases
}
