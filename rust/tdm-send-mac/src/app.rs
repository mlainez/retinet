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
    use objc2::{define_class, msg_send, sel, DefinedClass, MainThreadMarker, MainThreadOnly};
    use objc2_app_kit::{
        NSApplication, NSApplicationActivationPolicy, NSControlStateValueOff, NSControlStateValueOn, NSImage,
        NSMenu, NSMenuItem, NSSlider, NSStatusBar, NSStatusItem, NSVariableStatusItemLength,
    };
    use objc2_foundation::{NSObject, NSObjectProtocol, NSPoint, NSRect, NSSize, NSString, NSTimer};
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
    /// The stream: 4K, or the panel's own resolution (5K).
    const RESOLUTIONS: [(bool, &str); 2] =
        [(false, "4K (3840 × 2160)"), (true, "5K, the panel's own (5120 × 2880)")];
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

    fn status_text(s: &Status) -> String {
        match s {
            Status::Stopped => "Not streaming".into(),
            Status::Searching => "Looking for an iMac…".into(),
            Status::Starting(ip) => format!("Connecting to {ip}…"),
            Status::Streaming { imac, fps, mbps, hardware } => {
                let enc = if *hardware == Some(false) { " · software encoder" } else { "" };
                format!("Streaming to {imac} · {fps:.0} fps · {mbps:.0} Mb/s{enc}")
            }
            Status::Failed(e) => {
                let e: String = e.chars().take(90).collect();
                format!("Error: {e}")
            }
        }
    }

    struct Ui {
        status_item: Retained<NSStatusItem>,
        status_line: Retained<NSMenuItem>,
        toggle: Retained<NSMenuItem>,
        vsync: Retained<NSMenuItem>,
        mount: Retained<NSMenuItem>,
        login: Retained<NSMenuItem>,
        sizes: Vec<Retained<NSMenuItem>>,
        resolutions: Vec<Retained<NSMenuItem>>,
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
            fn choose_resolution(&self, sender: Option<&NSMenuItem>) {
                if let Some((native, _)) = sender.and_then(|s| RESOLUTIONS.get(s.tag() as usize)) {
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
                            Status::Failed(format!("start at login: {}", e.localizedDescription()));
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
            let mut line = status_text(&status);
            match shared.mounted.load(Ordering::SeqCst) {
                0 => {}
                1 => line += " · 1 disk",
                n => line += &format!(" · {n} disks"),
            }
            if let Some(e) = shared.disk_error.lock().unwrap().as_ref() {
                let e: String = e.chars().take(80).collect();
                line += &format!(" · disks: {e}");
            }
            ui.status_line.setTitle(&NSString::from_str(&line));
            ui.toggle.setTitle(&NSString::from_str(if want { "Stop streaming" } else { "Start streaming" }));
            let check = |item: &NSMenuItem, on: bool| {
                item.setState(if on { NSControlStateValueOn } else { NSControlStateValueOff })
            };
            check(&ui.vsync, read_setting("vsync").as_deref() == Some("1"));
            check(&ui.mount, shared.mount.load(Ordering::SeqCst));
            let login = unsafe { SMAppService::mainAppService().status() } == SMAppServiceStatus::Enabled;
            check(&ui.login, login);
            let c = shared.config.lock().unwrap().clone();
            for (item, (size, _)) in ui.sizes.iter().zip(SIZES) {
                check(item, c.points == size);
            }
            for (item, (native, _)) in ui.resolutions.iter().zip(RESOLUTIONS) {
                check(item, c.native == native);
            }
            for (item, r) in ui.rates.iter().zip(RATES) {
                check(item, c.fps == r);
            }
            for (item, b) in ui.bitrates.iter().zip(BITRATES) {
                check(item, c.bitrate == b);
            }
            if let Some(button) = ui.status_item.button(self.mtm()) {
                let streaming = matches!(status, Status::Streaming { .. });
                let symbol = if streaming { "display.2" } else { "display" };
                if let Some(img) = NSImage::imageWithSystemSymbolName_accessibilityDescription(
                    &NSString::from_str(symbol),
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
        let status_line = item(mtm, "Not streaming", None, c);
        status_line.setEnabled(false);
        menu.addItem(&status_line);
        let toggle = item(mtm, "Start streaming", Some(sel!(toggleStreaming:)), c);
        menu.addItem(&toggle);
        menu.addItem(&NSMenuItem::separatorItem(mtm));

        let label = item(mtm, "iMac brightness", None, c);
        label.setEnabled(false);
        menu.addItem(&label);
        let slider = NSSlider::initWithFrame(
            NSSlider::alloc(mtm),
            NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(240.0, 28.0)),
        );
        slider.setMinValue(5.0);
        slider.setMaxValue(100.0);
        slider.setDoubleValue(read_setting("brightness").and_then(|v| v.parse().ok()).unwrap_or(100.0));
        slider.setContinuous(true);
        unsafe {
            slider.setTarget(Some(c));
            slider.setAction(Some(sel!(setBrightness:)));
        }
        let slider_item = item(mtm, "", None, c);
        slider_item.setView(Some(&slider));
        menu.addItem(&slider_item);
        let vsync = item(mtm, "Smooth video (no tearing, +10 ms)", Some(sel!(toggleVsync:)), c);
        menu.addItem(&vsync);
        let mount = item(mtm, "Mount iMac disks", Some(sel!(toggleMount:)), c);
        menu.addItem(&mount);
        menu.addItem(&NSMenuItem::separatorItem(mtm));

        let resolution_names: Vec<String> = RESOLUTIONS.iter().map(|(_, n)| n.to_string()).collect();
        let (resolution_menu, resolutions) =
            submenu(mtm, "Resolution", &resolution_names, sel!(chooseResolution:), c);
        menu.addItem(&resolution_menu);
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

        let login = item(mtm, "Start at login", Some(sel!(toggleLogin:)), c);
        menu.addItem(&login);
        let quit = item(mtm, "Quit Retinet", Some(sel!(quit:)), c);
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
            status_line,
            toggle,
            vsync,
            mount,
            login,
            sizes,
            resolutions,
            rates,
            bitrates,
            _timer: timer,
        });
        controller.refresh();
        app.run();
    }
}
