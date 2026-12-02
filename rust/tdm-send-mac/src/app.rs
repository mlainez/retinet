// SPDX-License-Identifier: MIT
//! Retinet.app: the macOS sender as a menu bar app, the counterpart of the
//! GNOME tile. While streaming is on it runs sessions one after another: a
//! new one when the iMac comes back after going away, or when the display
//! size, frame rate or bitrate changes. Brightness and smooth video are the
//! files the running session reads with every heartbeat, so they apply at
//! once. The other settings live in ~/.config/tdm/mac.conf.

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("Retinet.app is the macOS sender's menu bar app");
    std::process::exit(2);
}

#[cfg(target_os = "macos")]
fn main() {
    app::main();
}

#[cfg(target_os = "macos")]
mod app {
    use block2::RcBlock;
    use objc2::rc::Retained;
    use objc2::runtime::AnyObject;
    use objc2::{define_class, msg_send, sel, AllocAnyThread, DefinedClass, MainThreadMarker, MainThreadOnly};
    use objc2_app_kit::{
        NSApplication, NSApplicationActivationPolicy, NSColor, NSControlSize, NSControlStateValueOff,
        NSControlStateValueOn, NSFont, NSImage, NSImageScaling, NSImageView, NSLineBreakMode, NSMenu, NSMenuItem,
        NSMenuItemBadge, NSSegmentSwitchTracking, NSSegmentedControl, NSSlider, NSStatusBar, NSStatusItem, NSSwitch,
        NSTextField, NSVariableStatusItemLength, NSView,
    };
    use objc2_foundation::{NSArray, NSObject, NSObjectProtocol, NSPoint, NSRect, NSSize, NSString, NSTimer};
    use objc2_service_management::{SMAppService, SMAppServiceStatus};
    use std::cell::OnceCell;
    use std::path::PathBuf;
    use std::collections::HashSet;
    use std::net::Ipv4Addr;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};
    use tdm_send_mac::disks;
    use tdm_send_mac::session::{self, Config, End, Status};

    /// "Looks like" sizes, in points (HiDPI: rendered at twice that);
    /// None leaves the choice to System Settings → Displays.
    const SIZES: [(Option<(u32, u32)>, &str); 6] = [
        (None, "As in System Settings"),
        (Some((1280, 720)), "1280 × 720 (largest text)"),
        (Some((1600, 900)), "1600 × 900"),
        (Some((1920, 1080)), "1920 × 1080 (4K default)"),
        (Some((2560, 1440)), "2560 × 1440 (5K default)"),
        (Some((3200, 1800)), "3200 × 1800 (most space, 5K only)"),
    ];
    /// The stream, by segment: 4K, or the panel's own resolution (5K).
    const RESOLUTIONS: [(bool, &str); 2] = [(false, "4K"), (true, "5K")];
    const RATES: [u32; 2] = [60, 30];
    const BITRATES: [u32; 3] = [20, 50, 100];

    fn config_file(name: &str) -> Option<PathBuf> {
        tdm_proto::config_dir().map(|d| d.join(name))
    }

    fn write_setting(name: &str, value: &str) {
        if let Some(p) = config_file(name) {
            let _ = std::fs::create_dir_all(p.parent().unwrap());
            let _ = std::fs::write(p, format!("{value}\n"));
        }
    }

    fn read_setting(name: &str) -> Option<String> {
        Some(std::fs::read_to_string(config_file(name)?).ok()?.trim().to_string())
    }

    /// Display size, frame rate, bitrate and disk mounting from mac.conf
    /// ("key=value").
    fn load_config() -> (Config, bool) {
        let mut c = Config::default();
        let mut mount = true;
        for line in read_setting("mac.conf").unwrap_or_default().lines() {
            let Some((k, v)) = line.split_once('=') else { continue };
            match k.trim() {
                "points" => {
                    if let Some((w, h)) = v.trim().split_once('x') {
                        if let (Ok(w), Ok(h)) = (w.parse(), h.parse()) {
                            c.points = Some((w, h));
                        }
                    }
                }
                "native" => c.native = v.trim() == "1",
                "fps" => c.fps = v.trim().parse().unwrap_or(c.fps),
                "bitrate" => c.bitrate = v.trim().parse().unwrap_or(c.bitrate),
                "mount_disks" => mount = v.trim() != "0",
                _ => {}
            }
        }
        (c, mount)
    }

    fn save_config(c: &Config, mount: bool) {
        write_setting(
            "mac.conf",
            &format!(
                "{}native={}\nfps={}\nbitrate={}\nmount_disks={}",
                c.points.map(|(w, h)| format!("points={w}x{h}\n")).unwrap_or_default(),
                c.native as u8,
                c.fps,
                c.bitrate,
                mount as u8
            ),
        );
    }

    /// State shared between the menu (main thread) and the worker thread.
    struct Shared {
        /// Streaming is on.
        want: AtomicBool,
        config: Mutex<Config>,
        status: Mutex<Status>,
        /// Ends the current session (to stop, or to restart it).
        quit: Mutex<Arc<AtomicBool>>,
        running: AtomicBool,
        /// Mount the iMac's disks while streaming.
        mount: AtomicBool,
        /// The iMac went away: its volumes are dead.
        imac_gone: AtomicBool,
        /// Volumes of the iMac this app mounted.
        mounted: AtomicUsize,
        /// Why the last attempt to list or mount the iMac's disks failed.
        disk_error: Mutex<Option<String>>,
    }

    impl Shared {
        fn end_session(&self) {
            self.quit.lock().unwrap().store(true, Ordering::Relaxed);
        }
    }

    fn worker(shared: Arc<Shared>) {
        loop {
            sessions(&shared);
            shared.running.store(false, Ordering::SeqCst);
            // Streaming turned back on while this thread was ending: the
            // menu saw it running and started none.
            if !shared.want.load(Ordering::SeqCst) || shared.running.swap(true, Ordering::SeqCst) {
                return;
            }
        }
    }

    fn sessions(shared: &Shared) {
        while shared.want.load(Ordering::Relaxed) {
            let quit = Arc::new(AtomicBool::new(false));
            *shared.quit.lock().unwrap() = quit.clone();
            let cfg = shared.config.lock().unwrap().clone();
            match session::run(&cfg, &quit, &shared.status) {
                // Stopped, restarted for new settings, or the iMac went away:
                // the loop searches again while streaming is on.
                Ok(End::Stopped) => {}
                Ok(End::ImacGone(_)) => shared.imac_gone.store(true, Ordering::SeqCst),
                Err(e) => {
                    *shared.status.lock().unwrap() = Status::Failed(e);
                    let t0 = Instant::now();
                    while shared.want.load(Ordering::Relaxed)
                        && !quit.load(Ordering::Relaxed)
                        && t0.elapsed() < Duration::from_secs(5)
                    {
                        std::thread::sleep(Duration::from_millis(100));
                    }
                }
            }
        }
        *shared.status.lock().unwrap() = Status::Stopped;
    }

    /// Unmounts the volumes this app mounted: politely first, then by
    /// force, since the iMac stops serving them either way.
    fn release(mounts: &mut Vec<String>, imac_gone: bool) {
        for path in mounts.drain(..) {
            let r = if imac_gone {
                disks::unmount(&path, true)
            } else {
                disks::unmount(&path, false).or_else(|_| disks::unmount(&path, true))
            };
            if let Err(e) = r {
                eprintln!("retinet: unmounting {path}: {e}");
            }
        }
    }

    /// Mounts the iMac's shares while streaming, and unmounts them when
    /// streaming stops, the setting is turned off or the iMac goes away.
    /// The shares stay mounted while a session restarts for new settings.
    /// A volume ejected by hand is not mounted again until the next time
    /// streaming starts.
    fn disk_keeper(shared: Arc<Shared>) {
        let mut imac: Option<Ipv4Addr> = None;
        let mut mounts: Vec<String> = Vec::new();
        let mut tried: HashSet<String> = HashSet::new();
        let mut last_scan: Option<Instant> = None;
        loop {
            std::thread::sleep(Duration::from_millis(500));
            let gone = shared.imac_gone.swap(false, Ordering::SeqCst);
            let streaming_to = match *shared.status.lock().unwrap() {
                Status::Streaming { imac, .. } => Some(imac),
                _ => None,
            };
            let keep = shared.want.load(Ordering::SeqCst) && shared.mount.load(Ordering::SeqCst) && !gone;
            if !keep {
                *shared.disk_error.lock().unwrap() = None;
            }
            if imac.is_some() && (!keep || streaming_to.is_some_and(|ip| Some(ip) != imac)) {
                release(&mut mounts, gone);
                tried.clear();
                imac = None;
            }
            // Ejected by hand: no longer ours.
            if let Some(ip) = imac {
                let now: Vec<String> = disks::mounted(ip).into_iter().map(|(_, p)| p).collect();
                mounts.retain(|p| now.contains(p));
            }
            shared.mounted.store(mounts.len(), Ordering::SeqCst);
            let Some(ip) = streaming_to.filter(|_| keep) else { continue };
            if last_scan.is_some_and(|t| t.elapsed() < Duration::from_secs(5)) && imac == Some(ip) {
                continue;
            }
            imac = Some(ip);
            last_scan = Some(Instant::now());
            // The iMac mounts its disks when streaming starts: new shares
            // appear for a few seconds.
            let shares = match disks::shares(ip) {
                Ok(s) => s,
                Err(e) => {
                    *shared.disk_error.lock().unwrap() = Some(e);
                    continue;
                }
            };
            let mut error = None;
            let already: Vec<String> = disks::mounted(ip).into_iter().map(|(s, _)| s).collect();
            for share in shares {
                if already.contains(&share) || !tried.insert(share.clone()) {
                    continue;
                }
                match disks::mount(ip, &share) {
                    Ok(path) if !path.is_empty() => mounts.push(path),
                    Ok(_) => {}
                    Err(e) => error = Some(e),
                }
            }
            *shared.disk_error.lock().unwrap() = error;
            shared.mounted.store(mounts.len(), Ordering::SeqCst);
        }
    }

    /// The menu's width, as the system menus (Wi-Fi, Bluetooth) have it.
    const W: f64 = 300.0;
    /// Left and right margin of the custom rows.
    const INSET: f64 = 14.0;

    /// The status, as two short lines under the header.
    fn status_lines(s: &Status) -> (String, String) {
        match s {
            Status::Stopped => ("Not streaming".into(), "Turn on to extend the desktop to the iMac".into()),
            Status::Searching => ("Looking for an iMac…".into(), "On this network".into()),
            Status::Starting(ip) => (format!("Connecting to {ip}…"), String::new()),
            Status::Streaming { imac, fps, mbps, hardware, pixels } => {
                let res = if pixels.0 >= 5120 { "5K" } else { "4K" };
                let enc = if *hardware == Some(false) { " · software encoder" } else { "" };
                (format!("Streaming to {imac}"), format!("{fps:.0} fps · {mbps:.0} Mb/s · {res}{enc}"))
            }
            Status::Failed(e) => ("Not streaming: an error".into(), e.clone()),
        }
    }

    fn rect(x: f64, y: f64, w: f64, h: f64) -> NSRect {
        NSRect::new(NSPoint::new(x, y), NSSize::new(w, h))
    }

    fn symbol(name: &str) -> Option<Retained<NSImage>> {
        NSImage::imageWithSystemSymbolName_accessibilityDescription(&NSString::from_str(name), None)
    }

    fn icon(mtm: MainThreadMarker, name: &str, frame: NSRect, tint: Retained<NSColor>) -> Retained<NSImageView> {
        let v = NSImageView::initWithFrame(NSImageView::alloc(mtm), frame);
        if let Some(img) = symbol(name) {
            v.setImage(Some(&img));
        }
        v.setImageScaling(NSImageScaling::ScaleProportionallyUpOrDown);
        v.setContentTintColor(Some(&tint));
        v
    }

    /// A one-line label that truncates with "…" rather than growing.
    fn label(mtm: MainThreadMarker, text: &str, size: f64, bold: bool, secondary: bool, frame: NSRect) -> Retained<NSTextField> {
        let l = NSTextField::labelWithString(&NSString::from_str(text), mtm);
        let font = if bold { NSFont::boldSystemFontOfSize(size) } else { NSFont::systemFontOfSize(size) };
        l.setFont(Some(&font));
        if secondary {
            l.setTextColor(Some(&NSColor::secondaryLabelColor()));
        }
        l.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
        l.setFrame(frame);
        l
    }

    fn row(mtm: MainThreadMarker, height: f64) -> Retained<NSView> {
        NSView::initWithFrame(NSView::alloc(mtm), rect(0.0, 0.0, W, height))
    }

    fn switch(mtm: MainThreadMarker, action: objc2::runtime::Sel, target: &Controller, y: f64) -> Retained<NSSwitch> {
        let s = NSSwitch::initWithFrame(NSSwitch::alloc(mtm), rect(W - INSET - 32.0, y, 32.0, 18.0));
        s.setControlSize(NSControlSize::Small);
        unsafe {
            s.setTarget(Some(target));
            s.setAction(Some(action));
        }
        s
    }

    /// A menu item showing `view`.
    fn view_item(mtm: MainThreadMarker, view: &NSView, target: &Controller) -> Retained<NSMenuItem> {
        let i = item(mtm, "", None, target);
        i.setView(Some(view));
        i
    }

    /// A row with a title, an optional grey line under it, and a switch.
    fn toggle_row(
        mtm: MainThreadMarker,
        title: &str,
        subtitle: Option<&str>,
        action: objc2::runtime::Sel,
        target: &Controller,
    ) -> (Retained<NSMenuItem>, Retained<NSSwitch>, Option<Retained<NSTextField>>) {
        let h = if subtitle.is_some() { 36.0 } else { 26.0 };
        let v = row(mtm, h);
        let text_w = W - 2.0 * INSET - 44.0;
        let title_y = if subtitle.is_some() { 18.0 } else { 5.0 };
        v.addSubview(&label(mtm, title, 13.0, false, false, rect(INSET, title_y, text_w, 16.0)));
        let sub = subtitle.map(|t| {
            let l = label(mtm, t, 11.0, false, true, rect(INSET, 3.0, text_w, 14.0));
            v.addSubview(&l);
            l
        });
        let sw = switch(mtm, action, target, (h - 18.0) / 2.0);
        v.addSubview(&sw);
        (view_item(mtm, &v, target), sw, sub)
    }

    struct Ui {
        status_item: Retained<NSStatusItem>,
        streaming: Retained<NSSwitch>,
        status1: Retained<NSTextField>,
        status2: Retained<NSTextField>,
        vsync: Retained<NSSwitch>,
        mount: Retained<NSSwitch>,
        mount_line: Retained<NSTextField>,
        login: Retained<NSSwitch>,
        resolution: Retained<NSSegmentedControl>,
        size_menu: Retained<NSMenuItem>,
        rate_menu: Retained<NSMenuItem>,
        bitrate_menu: Retained<NSMenuItem>,
        sizes: Vec<Retained<NSMenuItem>>,
        rates: Vec<Retained<NSMenuItem>>,
        bitrates: Vec<Retained<NSMenuItem>>,
        _timer: Retained<NSTimer>,
    }

    struct Ivars {
        shared: Arc<Shared>,
        ui: OnceCell<Ui>,
    }

    define_class!(
        // SAFETY: NSObject has no subclassing requirements; no Drop impl.
        #[unsafe(super(NSObject))]
        #[thread_kind = MainThreadOnly]
        #[ivars = Ivars]
        struct Controller;

        unsafe impl NSObjectProtocol for Controller {}

        impl Controller {
            #[unsafe(method(toggleStreaming:))]
            fn toggle_streaming(&self, _sender: Option<&AnyObject>) {
                let shared = &self.ivars().shared;
                if shared.want.load(Ordering::Relaxed) {
                    shared.want.store(false, Ordering::Relaxed);
                    shared.end_session();
                } else {
                    shared.want.store(true, Ordering::SeqCst);
                    if !shared.running.swap(true, Ordering::SeqCst) {
                        let s = shared.clone();
                        std::thread::spawn(move || worker(s));
                    }
                }
                self.refresh();
            }

            #[unsafe(method(setBrightness:))]
            fn set_brightness(&self, sender: Option<&NSSlider>) {
                if let Some(s) = sender {
                    write_setting("brightness", &format!("{}", s.doubleValue().round() as u32));
                }
            }

            #[unsafe(method(toggleVsync:))]
            fn toggle_vsync(&self, _sender: Option<&AnyObject>) {
                let on = read_setting("vsync").as_deref() == Some("1");
                write_setting("vsync", if on { "0" } else { "1" });
                self.refresh();
            }

            #[unsafe(method(toggleMount:))]
            fn toggle_mount(&self, _sender: Option<&AnyObject>) {
                let shared = &self.ivars().shared;
                let on = !shared.mount.load(Ordering::SeqCst);
                shared.mount.store(on, Ordering::SeqCst);
                save_config(&shared.config.lock().unwrap(), on);
                self.refresh();
            }

            #[unsafe(method(chooseSize:))]
            fn choose_size(&self, sender: Option<&NSMenuItem>) {
                if let Some((size, _)) = sender.and_then(|s| SIZES.get(s.tag() as usize)) {
                    self.change(|c| c.points = *size);
                }
            }

            #[unsafe(method(chooseResolution:))]
            fn choose_resolution(&self, sender: Option<&NSSegmentedControl>) {
                if let Some((native, _)) = sender.and_then(|s| RESOLUTIONS.get(s.selectedSegment() as usize)) {
                    self.change(|c| c.native = *native);
                }
            }

            #[unsafe(method(chooseRate:))]
            fn choose_rate(&self, sender: Option<&NSMenuItem>) {
                if let Some(r) = sender.and_then(|s| RATES.get(s.tag() as usize)) {
                    self.change(|c| c.fps = *r);
                }
            }

            #[unsafe(method(chooseBitrate:))]
            fn choose_bitrate(&self, sender: Option<&NSMenuItem>) {
                if let Some(b) = sender.and_then(|s| BITRATES.get(s.tag() as usize)) {
                    self.change(|c| c.bitrate = *b);
                }
            }

            #[unsafe(method(toggleLogin:))]
            fn toggle_login(&self, _sender: Option<&AnyObject>) {
                unsafe {
                    let service = SMAppService::mainAppService();
                    let r = if service.status() == SMAppServiceStatus::Enabled {
                        service.unregisterAndReturnError()
                    } else {
                        service.registerAndReturnError()
                    };
                    if let Err(e) = r {
                        *self.ivars().shared.status.lock().unwrap() =
                            Status::Failed(format!("open at login: {}", e.localizedDescription()));
                    }
                }
                self.refresh();
            }

            #[unsafe(method(quit:))]
            fn quit(&self, _sender: Option<&AnyObject>) {
                let shared = &self.ivars().shared;
                shared.want.store(false, Ordering::Relaxed);
                shared.end_session();
                // The session removes the iMac display as it ends, and the
                // disk keeper unmounts the iMac's volumes.
                let t0 = Instant::now();
                while (shared.running.load(Ordering::Relaxed) || shared.mounted.load(Ordering::SeqCst) > 0)
                    && t0.elapsed() < Duration::from_secs(8)
                {
                    std::thread::sleep(Duration::from_millis(50));
                }
                NSApplication::sharedApplication(self.mtm()).terminate(None);
            }
        }
    );

    impl Controller {
        fn new(mtm: MainThreadMarker, shared: Arc<Shared>) -> Retained<Self> {
            let this = Self::alloc(mtm).set_ivars(Ivars { shared, ui: OnceCell::new() });
            unsafe { msg_send![super(this), init] }
        }

        /// Applies a settings change; a running session restarts with it.
        fn change(&self, f: impl FnOnce(&mut Config)) {
            let shared = &self.ivars().shared;
            {
                let mut c = shared.config.lock().unwrap();
                f(&mut c);
                save_config(&c, shared.mount.load(Ordering::SeqCst));
            }
            if shared.want.load(Ordering::Relaxed) {
                shared.end_session();
            }
            self.refresh();
        }

        fn refresh(&self) {
            let Some(ui) = self.ivars().ui.get() else { return };
            let shared = &self.ivars().shared;
            let status = shared.status.lock().unwrap().clone();
            let want = shared.want.load(Ordering::Relaxed);
            let state = |on: bool| if on { NSControlStateValueOn } else { NSControlStateValueOff };

            let (l1, l2) = status_lines(&status);
            ui.status1.setStringValue(&NSString::from_str(&l1));
            ui.status2.setStringValue(&NSString::from_str(&l2));
            // The whole line, when it is cut short.
            ui.status2.setToolTip(Some(&NSString::from_str(&l2)));
            ui.streaming.setState(state(want));

            ui.vsync.setState(state(read_setting("vsync").as_deref() == Some("1")));
            let mount = shared.mount.load(Ordering::SeqCst);
            ui.mount.setState(state(mount));
            let n = shared.mounted.load(Ordering::SeqCst);
            let disks = match (shared.disk_error.lock().unwrap().as_ref(), n) {
                _ if !mount => "Off".to_string(),
                (Some(e), _) => format!("Error: {e}"),
                (None, 0) => "While streaming".into(),
                (None, 1) => "1 disk in Finder".into(),
                (None, n) => format!("{n} disks in Finder"),
            };
            ui.mount_line.setStringValue(&NSString::from_str(&disks));
            ui.mount_line.setToolTip(Some(&NSString::from_str(&disks)));
            let login = unsafe { SMAppService::mainAppService().status() } == SMAppServiceStatus::Enabled;
            ui.login.setState(state(login));

            let c = shared.config.lock().unwrap().clone();
            ui.resolution.setSelectedSegment(if c.native { 1 } else { 0 });
            let check = |item: &NSMenuItem, on: bool| item.setState(state(on));
            for (item, (size, _)) in ui.sizes.iter().zip(SIZES) {
                check(item, c.points == size);
            }
            for (item, r) in ui.rates.iter().zip(RATES) {
                check(item, c.fps == r);
            }
            for (item, b) in ui.bitrates.iter().zip(BITRATES) {
                check(item, c.bitrate == b);
            }
            let badge = |parent: &NSMenuItem, text: &str| {
                let b = NSMenuItemBadge::initWithString(NSMenuItemBadge::alloc(), &NSString::from_str(text));
                parent.setBadge(Some(&b));
            };
            let size = match c.points {
                Some((w, h)) => format!("{w} × {h}"),
                None => "System Settings".into(),
            };
            badge(&ui.size_menu, &size);
            badge(&ui.rate_menu, &format!("{} Hz", c.fps));
            badge(&ui.bitrate_menu, &format!("{} Mb/s", c.bitrate));

            if let Some(button) = ui.status_item.button(self.mtm()) {
                let streaming = matches!(status, Status::Streaming { .. });
                let name = if streaming { "display.2" } else { "display" };
                if let Some(img) = NSImage::imageWithSystemSymbolName_accessibilityDescription(
                    &NSString::from_str(name),
                    Some(&NSString::from_str("Retinet")),
                ) {
                    img.setTemplate(true);
                    button.setImage(Some(&img));
                }
            }
        }
    }

    fn item(mtm: MainThreadMarker, title: &str, action: Option<objc2::runtime::Sel>, target: &Controller) -> Retained<NSMenuItem> {
        let i = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                NSMenuItem::alloc(mtm),
                &NSString::from_str(title),
                action,
                &NSString::from_str(""),
            )
        };
        if action.is_some() {
            unsafe { i.setTarget(Some(target)) };
        }
        i
    }

    fn submenu(mtm: MainThreadMarker, title: &str, entries: &[String], action: objc2::runtime::Sel, target: &Controller) -> (Retained<NSMenuItem>, Vec<Retained<NSMenuItem>>) {
        let parent = item(mtm, title, None, target);
        let menu = NSMenu::new(mtm);
        let items: Vec<_> = entries
            .iter()
            .enumerate()
            .map(|(k, e)| {
                let i = item(mtm, e, Some(action), target);
                i.setTag(k as isize);
                menu.addItem(&i);
                i
            })
            .collect();
        parent.setSubmenu(Some(&menu));
        (parent, items)
    }

    fn section(mtm: MainThreadMarker, title: &str) -> Retained<NSMenuItem> {
        NSMenuItem::sectionHeaderWithTitle(&NSString::from_str(title), mtm)
    }

    pub fn main() {
        let mtm = MainThreadMarker::new().expect("the main thread");
        let app = NSApplication::sharedApplication(mtm);
        app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);

        let (config, mount) = load_config();
        let shared = Arc::new(Shared {
            want: AtomicBool::new(false),
            config: Mutex::new(config),
            status: Mutex::new(Status::Stopped),
            quit: Mutex::new(Arc::new(AtomicBool::new(false))),
            running: AtomicBool::new(false),
            mount: AtomicBool::new(mount),
            imac_gone: AtomicBool::new(false),
            mounted: AtomicUsize::new(0),
            disk_error: Mutex::new(None),
        });
        let keeper = shared.clone();
        std::thread::spawn(move || disk_keeper(keeper));
        let controller = Controller::new(mtm, shared);
        let c = &*controller;

        let menu = NSMenu::new(mtm);
        menu.setAutoenablesItems(false);
        menu.setMinimumWidth(W);

        // Header: the iMac, a switch for streaming, two lines of status.
        let head = row(mtm, 60.0);
        head.addSubview(&icon(mtm, "display", rect(INSET, 33.0, 22.0, 20.0), NSColor::controlAccentColor()));
        let text_x = INSET + 30.0;
        let text_w = W - text_x - INSET - 40.0;
        head.addSubview(&label(mtm, "iMac Display", 13.0, true, false, rect(text_x, 35.0, text_w, 17.0)));
        let streaming = switch(mtm, sel!(toggleStreaming:), c, 35.0);
        head.addSubview(&streaming);
        let line_w = W - text_x - INSET;
        let status1 = label(mtm, "Not streaming", 12.0, false, true, rect(text_x, 18.0, line_w, 15.0));
        let status2 = label(mtm, "", 12.0, false, true, rect(text_x, 3.0, line_w, 15.0));
        head.addSubview(&status1);
        head.addSubview(&status2);
        menu.addItem(&view_item(mtm, &head, c));
        menu.addItem(&NSMenuItem::separatorItem(mtm));

        // Brightness, as in Control Center: between a small and a big sun.
        menu.addItem(&section(mtm, "Brightness"));
        let bright = row(mtm, 28.0);
        bright.addSubview(&icon(mtm, "sun.min", rect(INSET, 7.0, 14.0, 14.0), NSColor::secondaryLabelColor()));
        let slider = NSSlider::initWithFrame(NSSlider::alloc(mtm), rect(INSET + 22.0, 4.0, W - 2.0 * INSET - 48.0, 20.0));
        slider.setMinValue(5.0);
        slider.setMaxValue(100.0);
        slider.setDoubleValue(read_setting("brightness").and_then(|v| v.parse().ok()).unwrap_or(100.0));
        slider.setContinuous(true);
        unsafe {
            slider.setTarget(Some(c));
            slider.setAction(Some(sel!(setBrightness:)));
        }
        bright.addSubview(&slider);
        bright.addSubview(&icon(mtm, "sun.max", rect(W - INSET - 18.0, 5.0, 18.0, 18.0), NSColor::secondaryLabelColor()));
        menu.addItem(&view_item(mtm, &bright, c));
        menu.addItem(&NSMenuItem::separatorItem(mtm));

        menu.addItem(&section(mtm, "Picture"));
        let res_row = row(mtm, 30.0);
        res_row.addSubview(&label(mtm, "Resolution", 13.0, false, false, rect(INSET, 7.0, 120.0, 16.0)));
        let labels = NSArray::from_retained_slice(&[NSString::from_str("4K"), NSString::from_str("5K")]);
        let resolution = unsafe {
            NSSegmentedControl::segmentedControlWithLabels_trackingMode_target_action(
                &labels,
                NSSegmentSwitchTracking::SelectOne,
                Some(c),
                Some(sel!(chooseResolution:)),
                mtm,
            )
        };
        resolution.setControlSize(NSControlSize::Small);
        resolution.setFrame(rect(W - INSET - 96.0, 5.0, 96.0, 20.0));
        res_row.addSubview(&resolution);
        menu.addItem(&view_item(mtm, &res_row, c));
        let (vsync_item, vsync, _) =
            toggle_row(mtm, "Smooth video", Some("No tearing, about 10 ms more delay"), sel!(toggleVsync:), c);
        menu.addItem(&vsync_item);
        let size_names: Vec<String> = SIZES.iter().map(|(_, n)| n.to_string()).collect();
        let (size_menu, sizes) = submenu(mtm, "Looks like", &size_names, sel!(chooseSize:), c);
        menu.addItem(&size_menu);
        let rate_names: Vec<String> = RATES.iter().map(|r| format!("{r} Hz")).collect();
        let (rate_menu, rates) = submenu(mtm, "Refresh rate", &rate_names, sel!(chooseRate:), c);
        menu.addItem(&rate_menu);
        let bitrate_names: Vec<String> = BITRATES.iter().map(|b| format!("{b} Mb/s")).collect();
        let (bitrate_menu, bitrates) = submenu(mtm, "Bitrate", &bitrate_names, sel!(chooseBitrate:), c);
        menu.addItem(&bitrate_menu);
        menu.addItem(&NSMenuItem::separatorItem(mtm));

        menu.addItem(&section(mtm, "iMac"));
        let (mount_item, mount, mount_line) =
            toggle_row(mtm, "Mount iMac disks", Some("While streaming"), sel!(toggleMount:), c);
        menu.addItem(&mount_item);
        let (login_item, login, _) = toggle_row(mtm, "Open at login", None, sel!(toggleLogin:), c);
        menu.addItem(&login_item);
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        let quit = item(mtm, "Quit Retinet", Some(sel!(quit:)), c);
        quit.setKeyEquivalent(&NSString::from_str("q"));
        menu.addItem(&quit);

        let status_item = NSStatusBar::systemStatusBar().statusItemWithLength(NSVariableStatusItemLength);
        status_item.setMenu(Some(&menu));

        let weak = objc2::rc::Weak::from_retained(&controller);
        let tick = RcBlock::new(move |_timer| {
            if let Some(c) = weak.load() {
                c.refresh();
            }
        });
        let timer = unsafe { NSTimer::scheduledTimerWithTimeInterval_repeats_block(1.0, true, &tick) };

        let _ = controller.ivars().ui.set(Ui {
            status_item,
            streaming,
            status1,
            status2,
            vsync,
            mount,
            mount_line: mount_line.expect("a subtitle"),
            login,
            resolution,
            size_menu,
            rate_menu,
            bitrate_menu,
            sizes,
            rates,
            bitrates,
            _timer: timer,
        });
        controller.refresh();
        app.run();
    }
}
