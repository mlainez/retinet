// SPDX-License-Identifier: MIT
//! A virtual monitor from Mutter's own D-Bus API, placed in the desktop
//! layout.
//!
//! RemoteDesktop.CreateSession + ScreenCast.CreateSession (linked by the
//! remote desktop session id) + Session.RecordVirtual with is-platform=true
//! makes GNOME treat the monitor as a real display: it redraws on every
//! change. The pointer is delivered as cursor metadata (cursor-mode 2), not
//! drawn into the frames. No permission dialog is needed. Mutter removes the
//! monitor when the D-Bus connection that created it goes away.

use std::collections::HashMap;
use std::sync::mpsc;
use std::time::Duration;
use zbus::blocking::{Connection, MessageIterator};
use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value};
use zbus::MatchRule;

const RD_BUS: &str = "org.gnome.Mutter.RemoteDesktop";
const RD_PATH: &str = "/org/gnome/Mutter/RemoteDesktop";
const SC_BUS: &str = "org.gnome.Mutter.ScreenCast";
const SC_PATH: &str = "/org/gnome/Mutter/ScreenCast";
const DC_BUS: &str = "org.gnome.Mutter.DisplayConfig";
const DC_PATH: &str = "/org/gnome/Mutter/DisplayConfig";
const CURSOR_METADATA: u32 = 2;

type R<T> = Result<T, String>;

fn err(e: zbus::Error) -> String {
    e.to_string()
}

pub struct VirtualMonitor {
    conn: Connection,
    rd_session: OwnedObjectPath,
    pub node: u32,
}

impl VirtualMonitor {
    pub fn new(width: u32, height: u32, refresh: f64) -> R<VirtualMonitor> {
        let conn = Connection::session().map_err(err)?;
        let rd_session: OwnedObjectPath = conn
            .call_method(Some(RD_BUS), RD_PATH, Some(RD_BUS), "CreateSession", &())
            .map_err(err)?
            .body()
            .deserialize()
            .map_err(err)?;
        let session_id: OwnedValue = conn
            .call_method(
                Some(RD_BUS),
                &rd_session,
                Some("org.freedesktop.DBus.Properties"),
                "Get",
                &(format!("{RD_BUS}.Session"), "SessionId"),
            )
            .map_err(err)?
            .body()
            .deserialize()
            .map_err(err)?;
        let session_id: String = session_id.try_into().map_err(|e: zbus::zvariant::Error| e.to_string())?;

        let mut opts: HashMap<&str, Value> = HashMap::new();
        opts.insert("remote-desktop-session-id", Value::from(session_id));
        let sc_session: OwnedObjectPath = conn
            .call_method(Some(SC_BUS), SC_PATH, Some(SC_BUS), "CreateSession", &(opts,))
            .map_err(err)?
            .body()
            .deserialize()
            .map_err(err)?;

        let mut mode: HashMap<&str, Value> = HashMap::new();
        mode.insert("size", Value::from((width, height)));
        mode.insert("refresh-rate", Value::from(refresh));
        mode.insert("is-preferred", Value::from(true));
        let mut props: HashMap<&str, Value> = HashMap::new();
        props.insert("cursor-mode", Value::from(CURSOR_METADATA));
        props.insert("is-platform", Value::from(true));
        props.insert("modes", Value::from(vec![mode]));
        let stream: OwnedObjectPath = conn
            .call_method(Some(SC_BUS), &sc_session, Some(&*format!("{SC_BUS}.Session")), "RecordVirtual", &(props,))
            .map_err(err)?
            .body()
            .deserialize()
            .map_err(err)?;

        // The PipeWire node is announced by a signal once the session starts.
        let rule = MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .interface(format!("{SC_BUS}.Stream"))
            .map_err(err)?
            .member("PipeWireStreamAdded")
            .map_err(err)?
            .path(ObjectPath::from(&stream).to_owned())
            .map_err(err)?
            .build();
        let signals = MessageIterator::for_match_rule(rule, &conn, Some(4)).map_err(err)?;
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for msg in signals.flatten() {
                if let Ok((node,)) = msg.body().deserialize::<(u32,)>() {
                    let _ = tx.send(node);
                    return;
                }
            }
        });
        let vm = VirtualMonitor { conn, rd_session, node: 0 };
        vm.conn
            .call_method(Some(RD_BUS), &vm.rd_session, Some(&*format!("{RD_BUS}.Session")), "Start", &())
            .map_err(err)?;
        let node = rx
            .recv_timeout(Duration::from_secs(5))
            .map_err(|_| "Mutter did not announce the virtual monitor's PipeWire stream".to_string())?;
        Ok(VirtualMonitor { node, ..vm })
    }

    pub fn stop(&self) {
        let _ = self.conn.call_method(
            Some(RD_BUS),
            &self.rd_session,
            Some(&*format!("{RD_BUS}.Session")),
            "Stop",
            &(),
        );
    }
}

// --------------------------------------------------------------- layout

type Mode = (String, i32, i32, f64, f64, Vec<f64>, HashMap<String, OwnedValue>);
type MonitorId = (String, String, String, String);
type Monitor = (MonitorId, Vec<Mode>, HashMap<String, OwnedValue>);
type Logical = (i32, i32, f64, u32, bool, Vec<MonitorId>, HashMap<String, OwnedValue>);
type State = (u32, Vec<Monitor>, Vec<Logical>, HashMap<String, OwnedValue>);
type NewLogical<'a> = (i32, i32, f64, u32, bool, Vec<(String, String, HashMap<&'a str, Value<'a>>)>);

/// The scale Mutter offers for a mode (`offered`) closest to `want`.
fn closest(offered: &[f64], want: f64) -> f64 {
    offered.iter().copied().min_by(|a, b| (a - want).abs().total_cmp(&(b - want).abs())).unwrap_or(1.0)
}

fn flag(props: &HashMap<String, OwnedValue>, key: &str) -> bool {
    props.get(key).and_then(|v| bool::try_from(v).ok()).unwrap_or(false)
}

/// Adds Mutter's virtual monitor to the right of the active monitors, top
/// edges aligned, with a temporary layout (DisplayConfig method 1). Returns
/// its connector name, or None when GNOME has not listed it yet.
pub fn extend(scale: f64) -> R<Option<String>> {
    let conn = Connection::session().map_err(err)?;
    let (serial, monitors, logical, _): State = conn
        .call_method(Some(DC_BUS), DC_PATH, Some(DC_BUS), "GetCurrentState", &())
        .map_err(err)?
        .body()
        .deserialize()
        .map_err(err)?;

    let current = |m: &Monitor| -> Option<Mode> {
        let modes = &m.1;
        modes
            .iter()
            .find(|md| flag(&md.6, "is-current"))
            .or_else(|| modes.iter().find(|md| flag(&md.6, "is-preferred")))
            .or(modes.first())
            .cloned()
    };
    let Some(virt) = monitors.iter().find(|m| m.0 .1 == "MetaVendor") else {
        return Ok(None);
    };
    let connector = virt.0 .0.clone();
    let vmode = current(virt).ok_or("the virtual monitor has no mode")?;

    // Mutter requires the layout's top-left corner at (0, 0): existing
    // monitors are shifted up so the topmost one starts at y=0.
    let others: Vec<&Logical> = logical.iter().filter(|l| !l.5.iter().any(|m| m.0 == connector)).collect();
    let top = others.iter().map(|l| l.1).min().unwrap_or(0);
    let mut right_edge = 0;
    let mut new: Vec<NewLogical> = Vec::new();
    for l in others {
        let mut entries = Vec::new();
        // The monitor's own scale, unless Mutter no longer offers it for
        // its mode (a layout saved by an older GNOME): then it refuses
        // the whole layout, so the closest scale it offers.
        let mut lscale = l.2;
        for id in &l.5 {
            let Some(m) = monitors.iter().find(|m| m.0 .0 == id.0) else { continue };
            let Some(md) = current(m) else { continue };
            lscale = closest(&md.5, l.2);
            let w = if l.3 % 2 == 0 { md.1 } else { md.2 };
            right_edge = right_edge.max(l.0 + (w as f64 / lscale).round() as i32);
            entries.push((id.0.clone(), md.0.clone(), HashMap::new()));
        }
        new.push((l.0, l.1 - top, lscale, l.3, l.4, entries));
    }
    let vscale = closest(&vmode.5, scale);
    new.push((right_edge, 0, vscale, 0, false, vec![(connector.clone(), vmode.0.clone(), HashMap::new())]));

    let props: HashMap<&str, Value> = HashMap::new();
    conn.call_method(Some(DC_BUS), DC_PATH, Some(DC_BUS), "ApplyMonitorsConfig", &(serial, 1u32, new, props))
        .map_err(err)?;
    Ok(Some(connector))
}

#[cfg(test)]
mod tests {
    use super::closest;

    #[test]
    fn a_scale_no_longer_offered_becomes_the_closest_offered() {
        // A Framework 13's 2256x1504 panel on GNOME 51, left at 1.25125.
        let offered = [1.0, 1.3333333730697632, 2.0, 2.6666667461395264];
        assert_eq!(closest(&offered, 1.2512478828430176), 1.3333333730697632);
        assert_eq!(closest(&offered, 2.0), 2.0);
        assert_eq!(closest(&[], 1.5), 1.0);
    }
}
