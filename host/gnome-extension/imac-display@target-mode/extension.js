// SPDX-License-Identifier: MIT
//
// iMac Display: a Quick Settings tile for target display mode.
//
// The tile starts and stops the tdm-send user service (which finds the iMac
// on the LAN by itself) and, while it streams, two root helpers through
// systemd: tdm-gpu-boost@<render node> (clocks of the GPU the sender encodes
// on, when it uses one) and tdm-devices@<ip> (USB/IP and
// NBD). A polkit rule installed by install.sh allows those without a
// password. The sender reports its state in $XDG_RUNTIME_DIR/tdm/status.json.

import GObject from 'gi://GObject';
import Gio from 'gi://Gio';
import GLib from 'gi://GLib';

import * as Main from 'resource:///org/gnome/shell/ui/main.js';
import * as PopupMenu from 'resource:///org/gnome/shell/ui/popupMenu.js';
import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';
import {QuickMenuToggle, SystemIndicator} from 'resource:///org/gnome/shell/ui/quickSettings.js';

Gio._promisify(Gio.DBusConnection.prototype, 'call');
Gio._promisify(Gio.File.prototype, 'load_contents_async');

const SEND_UNIT = 'tdm-send.service';
const boostUnit = node => `tdm-gpu-boost@${node}.service`;
const devicesUnit = ip => `tdm-devices@${ip}.service`;
const POLL_SECONDS = 2;

const ENCODERS = [
    ['auto', 'Automatic (GPU if it can encode)'],
    ['vaapi', 'GPU zero-copy (lowest latency)'],
    ['x264', 'CPU x264 4:4:4 (sharpest text)'],
];

const CONFIG_DIR = GLib.build_filenamev([GLib.get_user_config_dir(), 'tdm']);
const SETTINGS_FILE = GLib.build_filenamev([CONFIG_DIR, 'extension.json']);
const SENDER_ENV = GLib.build_filenamev([CONFIG_DIR, 'sender.env']);
const STATUS_FILE = GLib.build_filenamev([GLib.get_user_runtime_dir(), 'tdm', 'status.json']);

function loadSettings() {
    const defaults = {encoder: 'auto', devices: false};
    try {
        const [, bytes] = GLib.file_get_contents(SETTINGS_FILE);
        return {...defaults, ...JSON.parse(new TextDecoder().decode(bytes))};
    } catch {
        return defaults;
    }
}

function saveSettings(settings) {
    GLib.mkdir_with_parents(CONFIG_DIR, 0o755);
    GLib.file_set_contents(SETTINGS_FILE, JSON.stringify(settings));
    // Other lines (TDM_CONTAINER from install.sh) are kept.
    let lines = [];
    try {
        const [, bytes] = GLib.file_get_contents(SENDER_ENV);
        lines = new TextDecoder().decode(bytes).split('\n')
            .filter(l => l && !l.startsWith('TDM_ARGS='));
    } catch {}
    lines.push(`TDM_ARGS=--encoder ${settings.encoder}`);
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
        this.menu.addMenuItem(new PopupMenu.PopupSeparatorMenuItem('Encoder'));
        this._encoderItems = ENCODERS.map(([id, label]) => {
            const item = new PopupMenu.PopupMenuItem(label);
            item.connect('activate', () => ext.setEncoder(id));
            this.menu.addMenuItem(item);
            return [id, item];
        });
        this.menu.addMenuItem(new PopupMenu.PopupSeparatorMenuItem());
        this._devicesItem = new PopupMenu.PopupSwitchMenuItem('Share iMac USB devices and disks',
            false);
        this._devicesItem.connect('toggled', (_item, on) => ext.setDevices(on));
        this.menu.addMenuItem(this._devicesItem);

        this.connect('clicked', () => ext.toggle());
    }

    update(view) {
        this.checked = view.on;
        this.subtitle = view.subtitle;
        this._statusItem.label.text = view.status;
        for (const [id, item] of this._encoderItems) {
            item.setOrnament(id === view.encoder
                ? PopupMenu.Ornament.CHECK : PopupMenu.Ornament.NONE);
        }
        this._devicesItem.setToggleState(view.devices);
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
        this._error = null;
        this._indicator = new IMacIndicator(this);
        Main.panel.statusArea.quickSettings.addExternalIndicator(this._indicator);
        this._poll();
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

    async setEncoder(encoder) {
        this._settings.encoder = encoder;
        saveSettings(this._settings);
        if (running(this._sendState))
            await this._user.restart(SEND_UNIT).catch(e => (this._error = e.message));
        this._poll();
    }

    setDevices(on) {
        this._settings.devices = on;
        this._devicesFailedIp = null;
        saveSettings(this._settings);
        this._poll();
    }

    async _stopHelpers() {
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
                ? `GPU zero-copy on ${this._status.device}` : 'CPU x264 4:4:4';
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
        return {
            on, streaming, subtitle, status,
            encoder: this._settings.encoder,
            devices: this._settings.devices,
        };
    }
}
