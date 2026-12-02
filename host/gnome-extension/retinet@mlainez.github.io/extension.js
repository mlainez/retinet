// SPDX-License-Identifier: MIT
//
// iMac Display: a Quick Settings tile for target display mode.
//
// The tile starts and stops the tdm-send user service (which finds the iMac
// on the LAN by itself) and, while it streams, two root helpers through
// systemd: tdm-gpu-boost@<render node> (clocks of the GPU the sender encodes
// on, when it uses one) and tdm-devices@<ip> (USB/IP). A polkit rule
// installed by install.sh allows those without a password. The iMac's disks
// are SMB shares, mounted here as the user (anonymous, through GVfs) so they
// appear in the file manager. The sender reports its state in
// $XDG_RUNTIME_DIR/tdm/status.json. The brightness slider writes the iMac's
// backlight level (percent) to ~/.config/tdm/brightness and the smooth video
// switch 1 or 0 to ~/.config/tdm/vsync; the sender sends both with every
// heartbeat.

import GObject from 'gi://GObject';
import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import St from 'gi://St';

import * as Main from 'resource:///org/gnome/shell/ui/main.js';
import * as PopupMenu from 'resource:///org/gnome/shell/ui/popupMenu.js';
import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';
import {QuickMenuToggle, SystemIndicator} from 'resource:///org/gnome/shell/ui/quickSettings.js';
import {Slider} from 'resource:///org/gnome/shell/ui/slider.js';

Gio._promisify(Gio.DBusConnection.prototype, 'call');
Gio._promisify(Gio.File.prototype, 'load_contents_async');
Gio._promisify(Gio.Subprocess.prototype, 'communicate_utf8_async');
Gio._promisify(Gio.Subprocess.prototype, 'wait_check_async');

const SEND_UNIT = 'tdm-send.service';
const boostUnit = node => `tdm-gpu-boost@${node}.service`;
const devicesUnit = ip => `tdm-devices@${ip}.service`;
const POLL_SECONDS = 2;
// The iMac's SMB shares (tdm-share: its disks, SD cards, the boot stick)
// are listed again this often, so an SD card inserted later appears.
const SHARE_RETRY_US = 10 * GLib.USEC_PER_SEC;
const shareUri = (ip, name) => `smb://${ip}/${encodeURIComponent(name)}`;

// Whether a share is mounted, by the volume monitor's list of mounts. GVfs
// names a mount in lower case, and a lookup by URI in this long-lived process
// can answer from a stale cache after the share went away.
const normalise = uri => decodeURIComponent(uri).toLowerCase().replace(/\/+$/, '');

function isMounted(uri) {
    const want = normalise(uri);
    return Gio.VolumeMonitor.get().get_mounts().some(m => normalise(m.get_root().get_uri()) === want);
}

// Share names on the iMac. GVfs lists a server once its location is mounted
// (anonymously).
async function listShares(ip) {
    await gio(['mount', '-a', `smb://${ip}/`]);
    const proc = Gio.Subprocess.new(['gio', 'list', `smb://${ip}/`],
        Gio.SubprocessFlags.STDOUT_PIPE | Gio.SubprocessFlags.STDERR_SILENCE);
    const [stdout] = await proc.communicate_utf8_async(null, null);
    if (!proc.get_successful())
        return null;
    return stdout.split('\n').map(l => l.trim()).filter(l => l);
}

async function gio(args) {
    const proc = Gio.Subprocess.new(['gio', ...args],
        Gio.SubprocessFlags.STDOUT_SILENCE | Gio.SubprocessFlags.STDERR_SILENCE);
    try {
        await proc.wait_check_async(null);
        return true;
    } catch {
        return false;
    }
}
const GPU_LIST_MAX_AGE_US = 30 * GLib.USEC_PER_SEC;
const SENDER = GLib.build_filenamev([GLib.get_home_dir(), '.local', 'lib', 'tdm', 'tdm-send']);

const CONFIG_DIR = GLib.build_filenamev([GLib.get_user_config_dir(), 'tdm']);
const SETTINGS_FILE = GLib.build_filenamev([CONFIG_DIR, 'extension.json']);
const SENDER_ENV = GLib.build_filenamev([CONFIG_DIR, 'sender.env']);
const STATUS_FILE = GLib.build_filenamev([GLib.get_user_runtime_dir(), 'tdm', 'status.json']);
const BRIGHTNESS_FILE = GLib.build_filenamev([CONFIG_DIR, 'brightness']);
const BRIGHTNESS_MIN = 5; // percent: the panel never goes black
const BRIGHTNESS_WRITE_MS = 100;
const VSYNC_FILE = GLib.build_filenamev([CONFIG_DIR, 'vsync']);

function loadVsync() {
    try {
        const [, bytes] = GLib.file_get_contents(VSYNC_FILE);
        return new TextDecoder().decode(bytes).trim() === '1';
    } catch {
        return false;
    }
}

// Percent, or null when never set (the iMac keeps its own level).
function loadBrightness() {
    try {
        const [, bytes] = GLib.file_get_contents(BRIGHTNESS_FILE);
        const b = parseInt(new TextDecoder().decode(bytes), 10);
        return b >= 0 && b <= 100 ? b : null;
    } catch {
        return null;
    }
}

function loadSettings() {
    // encoder: auto | vaapi (with device, a /dev/dri/by-path render node)
    // native: stream at the iMac panel's own resolution (5K) when it has one
    const defaults = {encoder: 'auto', device: null, devices: false, native: false};
    try {
        const [, bytes] = GLib.file_get_contents(SETTINGS_FILE);
        return {...defaults, ...JSON.parse(new TextDecoder().decode(bytes))};
    } catch {
        return defaults;
    }
}

function senderArgs(settings) {
    const args = [];
    if (settings.encoder === 'vaapi' && settings.device)
        args.push(`--device ${settings.device}`);
    if (settings.native)
        args.push('--native');
    return args.join(' ');
}

function senderEnv() {
    try {
        const [, bytes] = GLib.file_get_contents(SENDER_ENV);
        return new TextDecoder().decode(bytes).split('\n').filter(l => l);
    } catch {
        return [];
    }
}

// The machine's GPUs as the sender sees them:
// [{path, node, name, screens, can_encode, reason}, ...]
async function listGpus() {
    const proc = Gio.Subprocess.new([SENDER, '--list-gpus'],
        Gio.SubprocessFlags.STDOUT_PIPE | Gio.SubprocessFlags.STDERR_SILENCE);
    const [stdout] = await proc.communicate_utf8_async(null, null);
    return JSON.parse(stdout);
}

function saveSettings(settings) {
    GLib.mkdir_with_parents(CONFIG_DIR, 0o755);
    GLib.file_set_contents(SETTINGS_FILE, JSON.stringify(settings));
    // Other lines (added by hand) are kept.
    const lines = senderEnv().filter(l => !l.startsWith('TDM_ARGS='));
    lines.push(`TDM_ARGS=${senderArgs(settings)}`);
    GLib.file_set_contents(SENDER_ENV, `${lines.join('\n')}\n`);
}

// Minimal systemd client for one bus (user or system manager).
class Systemd {
    constructor(bus) {
        this._bus = bus;
    }

    _manager(method, params, type) {
        return this._bus.call('org.freedesktop.systemd1', '/org/freedesktop/systemd1',
            'org.freedesktop.systemd1.Manager', method, params,
            type ? new GLib.VariantType(type) : null, Gio.DBusCallFlags.NONE, 5000, null);
    }

    async state(unit) {
        const [path] = (await this._manager('LoadUnit',
            new GLib.Variant('(s)', [unit]), '(o)')).deepUnpack();
        const reply = await this._bus.call('org.freedesktop.systemd1', path,
            'org.freedesktop.DBus.Properties', 'Get',
            new GLib.Variant('(ss)', ['org.freedesktop.systemd1.Unit', 'ActiveState']),
            new GLib.VariantType('(v)'), Gio.DBusCallFlags.NONE, 5000, null);
        return reply.recursiveUnpack()[0];
    }

    start(unit) {
        return this._manager('StartUnit', new GLib.Variant('(ss)', [unit, 'replace']), '(o)');
    }

    stop(unit) {
        return this._manager('StopUnit', new GLib.Variant('(ss)', [unit, 'replace']), '(o)');
    }

    restart(unit) {
        return this._manager('RestartUnit', new GLib.Variant('(ss)', [unit, 'replace']), '(o)');
    }

    // Unit names of loaded instances matching a glob, e.g. tdm-devices@*.service.
    async active(pattern) {
        const reply = await this._manager('ListUnitsByPatterns',
            new GLib.Variant('(asas)', [['active', 'activating'], [pattern]]),
            '(a(ssssssouso))');
        return reply.deepUnpack()[0].map(u => u[0]);
    }
}

const running = s => s === 'active' || s === 'activating' || s === 'reloading';

const IMacToggle = GObject.registerClass(
class IMacToggle extends QuickMenuToggle {
    _init(ext) {
        super._init({
            title: 'iMac Display',
            subtitle: 'Off',
            iconName: 'video-display-symbolic',
            toggleMode: false,
        });
        this._ext = ext;
        this.menu.setHeader('video-display-symbolic', 'iMac Display', 'Target display mode');

        this._statusItem = new PopupMenu.PopupMenuItem('', {reactive: false});
        this.menu.addMenuItem(this._statusItem);

        const brightness = new PopupMenu.PopupBaseMenuItem({activate: false});
        brightness.add_child(new St.Icon({
            icon_name: 'display-brightness-symbolic',
            style_class: 'popup-menu-icon',
        }));
        this._brightness = new Slider((loadBrightness() ?? 100) / 100);
        this._brightness.x_expand = true;
        this._brightness.accessible_name = 'iMac brightness';
        this._brightness.connect('notify::value', () =>
            ext.setBrightness(Math.max(BRIGHTNESS_MIN, Math.round(this._brightness.value * 100))));
        brightness.add_child(this._brightness);
        this.menu.addMenuItem(brightness);

        // Page flips that wait for the panel's refresh: no tearing in fast
        // motion, about 10 ms more latency.
        this._vsyncItem = new PopupMenu.PopupSwitchMenuItem('Smooth video (no tearing, +10 ms)',
            loadVsync());
        this._vsyncItem.connect('toggled', (_item, on) => {
            GLib.mkdir_with_parents(CONFIG_DIR, 0o755);
            GLib.file_set_contents(VSYNC_FILE, on ? '1\n' : '0\n');
        });
        this.menu.addMenuItem(this._vsyncItem);
        // The panel's own 5120x2880 at 200 % instead of 3840x2160 at 150 %:
        // the same desktop size, sharper; restarts the stream.
        this._nativeItem = new PopupMenu.PopupSwitchMenuItem('Full resolution (5K, sharper)', false);
        this._nativeItem.connect('toggled', (_item, on) => ext.setNative(on));
        this.menu.addMenuItem(this._nativeItem);
        this.menu.addMenuItem(new PopupMenu.PopupSeparatorMenuItem('Encoder'));
        this._encoderSection = new PopupMenu.PopupMenuSection();
        this.menu.addMenuItem(this._encoderSection);
        this._encoderKey = null;
        this.menu.addMenuItem(new PopupMenu.PopupSeparatorMenuItem());
        this._devicesItem = new PopupMenu.PopupSwitchMenuItem('Share iMac USB devices and disks',
            false);
        this._devicesItem.connect('toggled', (_item, on) => ext.setDevices(on));
        this.menu.addMenuItem(this._devicesItem);

        this.connect('clicked', () => ext.toggle());
        this.menu.connect('open-state-changed', (_menu, open) => {
            if (open)
                ext.refreshGpus();
        });
    }

    // Automatic and one entry per GPU (greyed out when it cannot encode,
    // with the reason). Rebuilt only when the list or choice changes.
    _buildEncoders(view) {
        const key = JSON.stringify([view.gpus, view.encoder, view.device, view.autoGpu]);
        if (key === this._encoderKey)
            return;
        this._encoderKey = key;
        this._encoderSection.removeAll();
        const add = (label, checked, onActivate, sensitive = true) => {
            const item = new PopupMenu.PopupMenuItem(label);
            item.setOrnament(checked ? PopupMenu.Ornament.CHECK : PopupMenu.Ornament.NONE);
            item.setSensitive(sensitive);
            if (onActivate)
                item.connect('activate', onActivate);
            this._encoderSection.addMenuItem(item);
        };
        add(view.autoGpu ? `Automatic (using ${view.autoGpu})` : 'Automatic',
            view.encoder === 'auto', () => this._ext.setEncoder('auto'));
        if (view.gpus === null)
            add('Looking for GPUs…', false, null, false);
        for (const gpu of view.gpus ?? []) {
            const screens = gpu.screens ? ' · drives the screens' : '';
            const label = gpu.can_encode
                ? `GPU: ${gpu.name}${screens}` : `GPU: ${gpu.name} — ${gpu.reason}`;
            add(label, view.encoder === 'vaapi' && view.device === gpu.path,
                () => this._ext.setEncoder('vaapi', gpu.path), gpu.can_encode);
        }
    }

    update(view) {
        this.checked = view.on;
        this.subtitle = view.subtitle;
        this._statusItem.label.text = view.status;
        this._buildEncoders(view);
        this._devicesItem.setToggleState(view.devices);
        this._nativeItem.setToggleState(view.native);
    }
});

const IMacIndicator = GObject.registerClass(
class IMacIndicator extends SystemIndicator {
    _init(ext) {
        super._init();
        this._icon = this._addIndicator();
        this._icon.iconName = 'video-display-symbolic';
        this._icon.visible = false;
        this.toggle = new IMacToggle(ext);
        this.quickSettingsItems.push(this.toggle);
    }

    update(view) {
        this._icon.visible = view.streaming;
        this.toggle.update(view);
    }
});

export default class IMacDisplayExtension extends Extension {
    enable() {
        this._user = new Systemd(Gio.DBus.session);
        this._system = new Systemd(Gio.DBus.system);
        this._settings = loadSettings();
        this._sendState = 'inactive';
        this._status = {state: 'stopped'};
        this._devicesIp = null; // instance this extension started
        this._devicesFailedIp = null;
        this._boostFailed = null;
        this._sharesIp = null;
        this._shareNames = [];
        this._sharesListedAt = 0;
        this._gpus = null;
        this._gpusAt = 0;
        this._error = null;
        this._indicator = new IMacIndicator(this);
        Main.panel.statusArea.quickSettings.addExternalIndicator(this._indicator);
        this._poll();
        this.refreshGpus();
        this._timer = GLib.timeout_add_seconds(GLib.PRIORITY_DEFAULT, POLL_SECONDS, () => {
            this._poll();
            return GLib.SOURCE_CONTINUE;
        });
    }

    // The services keep running when the extension is disabled (screen lock
    // included); the tile picks their state up again on enable.
    disable() {
        GLib.source_remove(this._timer);
        this._timer = 0;
        if (this._brightnessTimer) {
            GLib.source_remove(this._brightnessTimer);
            this._writeBrightness();
        }
        this._indicator.quickSettingsItems.forEach(i => i.destroy());
        this._indicator.destroy();
        this._indicator = null;
    }

    async toggle() {
        this._error = null;
        try {
            if (running(this._sendState)) {
                await this._user.stop(SEND_UNIT);
                await this._stopHelpers();
            } else {
                saveSettings(this._settings);
                await this._user.start(SEND_UNIT);
            }
        } catch (e) {
            this._error = e.message;
        }
        this._poll();
    }

    async refreshGpus() {
        const now = GLib.get_monotonic_time();
        if (this._gpusLoading || (this._gpus && now - this._gpusAt < GPU_LIST_MAX_AGE_US))
            return;
        this._gpusLoading = true;
        try {
            this._gpus = await listGpus();
            this._gpusAt = now;
        } catch (e) {
            this._gpus ??= [];
            console.warn(`iMac Display: cannot list GPUs: ${e.message}`);
        }
        this._gpusLoading = false;
        this._indicator?.update(this._view());
    }

    async setEncoder(encoder, device = null) {
        this._settings.encoder = encoder;
        this._settings.device = device;
        saveSettings(this._settings);
        if (running(this._sendState))
            await this._user.restart(SEND_UNIT).catch(e => (this._error = e.message));
        this._poll();
    }

    async setNative(on) {
        this._settings.native = on;
        saveSettings(this._settings);
        if (running(this._sendState))
            await this._user.restart(SEND_UNIT).catch(e => (this._error = e.message));
        this._poll();
    }

    // Coalesces a slider drag into a write every BRIGHTNESS_WRITE_MS.
    setBrightness(percent) {
        this._brightnessPending = percent;
        this._brightnessTimer ||= GLib.timeout_add(GLib.PRIORITY_DEFAULT, BRIGHTNESS_WRITE_MS, () => {
            this._writeBrightness();
            return GLib.SOURCE_REMOVE;
        });
    }

    _writeBrightness() {
        this._brightnessTimer = 0;
        GLib.mkdir_with_parents(CONFIG_DIR, 0o755);
        GLib.file_set_contents(BRIGHTNESS_FILE, `${this._brightnessPending}\n`);
    }

    setDevices(on) {
        this._settings.devices = on;
        this._devicesFailedIp = null;
        saveSettings(this._settings);
        this._poll();
    }

    // Mounts the iMac's shares while it streams with sharing on, listing
    // them again now and then; unmounts them otherwise.
    async _syncShares(ip) {
        if (this._sharesIp && this._sharesIp !== ip) {
            for (const name of this._shareNames) {
                const uri = shareUri(this._sharesIp, name);
                if (isMounted(uri))
                    await gio(['mount', '-u', uri]);
            }
            this._sharesIp = null;
            this._shareNames = [];
            this._sharesListedAt = 0;
        }
        if (!ip)
            return;
        this._sharesIp = ip;
        const now = GLib.get_monotonic_time();
        if (now - this._sharesListedAt < SHARE_RETRY_US)
            return;
        this._sharesListedAt = now;
        const names = await listShares(ip).catch(() => null);
        if (!names)
            return;
        // Shares gone from the iMac (an SD card taken out).
        for (const name of this._shareNames.filter(n => !names.includes(n))) {
            const uri = shareUri(ip, name);
            if (isMounted(uri))
                await gio(['mount', '-u', uri]);
        }
        this._shareNames = names;
        for (const name of names) {
            const uri = shareUri(ip, name);
            if (!isMounted(uri) && !await gio(['mount', '-a', uri]))
                console.warn(`iMac Display: cannot mount ${uri}`);
        }
    }

    async _stopHelpers() {
        await this._syncShares(null);
        for (const unit of await this._system.active('tdm-devices@*.service'))
            await this._system.stop(unit);
        this._devicesIp = null;
        for (const unit of await this._system.active('tdm-gpu-boost@*.service'))
            await this._system.stop(unit);
    }

    async _readStatus() {
        try {
            const [bytes] = await Gio.File.new_for_path(STATUS_FILE).load_contents_async(null);
            return JSON.parse(new TextDecoder().decode(bytes));
        } catch {
            return {state: 'stopped'};
        }
    }

    // One poll at a time: overlapping ones could start a unit twice.
    async _poll() {
        if (this._polling) {
            this._pollAgain = true;
            return;
        }
        this._polling = true;
        do {
            this._pollAgain = false;
            try {
                // The file is the truth (it may be edited by hand); every
                // change made here writes it at once.
                this._settings = loadSettings();
                this._sendState = await this._user.state(SEND_UNIT);
                this._status = await this._readStatus();
                await this._syncHelpers();
            } catch (e) {
                this._error = e.message;
            }
        } while (this._pollAgain && this._indicator);
        this._polling = false;
        this._indicator?.update(this._view());
    }

    // Root helpers follow the sender: GPU boost while it runs, devices while
    // it streams to an iMac (and sharing is on).
    async _syncHelpers() {
        const on = running(this._sendState);
        const ip = on && this._status.state === 'streaming' ? this._status.imac : null;

        // The GPU boost follows the render node the sender encodes on.
        const node = ip && this._status.device ? this._status.device.split('/').pop() : null;
        const wantBoost = node ? boostUnit(node) : null;
        const boosted = await this._system.active('tdm-gpu-boost@*.service');
        for (const unit of boosted.filter(u => u !== wantBoost))
            await this._system.stop(unit);
        if (wantBoost && !boosted.includes(wantBoost) && this._boostFailed !== wantBoost) {
            try {
                await this._system.start(wantBoost);
            } catch (e) {
                this._boostFailed = wantBoost;
                throw e;
            }
        }

        const want = this._settings.devices && ip ? ip : null;
        await this._syncShares(want);
        if (this._devicesIp && this._devicesIp !== want) {
            await this._system.stop(devicesUnit(this._devicesIp));
            this._devicesIp = null;
        }
        if (want && !this._devicesIp && this._devicesFailedIp !== want) {
            await this._system.start(devicesUnit(want));
            this._devicesIp = want;
        }
        if (this._devicesIp) {
            const s = await this._system.state(devicesUnit(this._devicesIp));
            if (s === 'failed') {
                this._devicesFailedIp = this._devicesIp;
                this._devicesIp = null;
            }
        }
    }

    _view() {
        const on = running(this._sendState);
        const streaming = on && this._status.state === 'streaming';
        let subtitle = 'Off', status = 'Not streaming';
        if (this._sendState === 'failed') {
            subtitle = 'Failed';
            status = 'The sender failed: journalctl --user -u tdm-send';
        } else if (streaming) {
            subtitle = this._status.imac;
            const how = this._status.encoder === 'vaapi'
                ? `GPU zero-copy on ${this._gpuName(this._status.device)}` : this._status.encoder;
            status = `Streaming to ${this._status.imac}\n${how}`;
        } else if (on) {
            subtitle = 'Searching…';
            status = 'Waiting for an iMac on the network';
        }
        if (this._devicesFailedIp)
            status += `\nDevices failed: journalctl -u ${devicesUnit(this._devicesFailedIp)}`;
        else if (this._devicesIp)
            status += '\niMac USB devices and disks attached';
        if (this._error)
            status += `\n${this._error}`;
        const autoGpu = streaming && this._settings.encoder === 'auto'
            ? this._gpuName(this._status.device)
            : null;
        return {
            on, streaming, subtitle, status, autoGpu,
            encoder: this._settings.encoder,
            device: this._settings.device,
            devices: this._settings.devices,
            native: this._settings.native,
            gpus: this._gpus,
        };
    }

    // "/dev/dri/renderD128" -> the GPU's name, when listed.
    _gpuName(device) {
        const node = device?.split('/').pop();
        return this._gpus?.find(g => g.node === node)?.name ?? device;
    }
}
