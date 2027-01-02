# Android integration

Where droidc can hand the guest something Android already has, and how to get it there. Written after
reviewing the systemd shim work (PR #5) and Termux's API bridge. **Only the journal → logcat part is
implemented**; the rest is a ranked list with a proposed mechanism. Nothing here was tried on a device.

## How Termux bridges Android APIs

Termux:API is a separate app. Its `termux-api` client binary (in the guest) talks to it with two
abstract Unix sockets and, when no API server is already listening, an `am broadcast`
(source: [termux-api-package](https://github.com/termux/termux-api-package/blob/master/termux-api.c)):

1. Try an abstract socket the API app listens on (`com.termux.api://listen`, Android < 14 only), and
   check the peer's uid.
2. Otherwise create two abstract sockets with random names (one for stdin, one for stdout), and run
   `am broadcast --user 0 -n com.termux.api/.TermuxApiReceiver --es socket_input … --es socket_output …
   --es api_method <name>`. The app's receiver connects to both: stdin goes in, results come out.
3. File descriptors travel as `SCM_RIGHTS` messages (e.g. a USB device fd); the exit code is carried back.

Two lessons carry over. Abstract sockets work across proot (it shares the network namespace) and need no
filesystem path or bind. And the `am` hop exists only because Termux:API is a *different* app from the
one running the shell. Selkie runs the guest as its own uid, so droidc can skip that hop: the app listens,
the guest connects, and `SO_PEERCRED` confirms it is the same uid. (When the app is not running, the
client gets `ECONNREFUSED` and reports it.)

## Proposed shape

Three layers, each usable without the next:

- **A. A socket protocol and a client.** Newline-delimited JSON over an abstract socket, in the style of
  droidc's `--json` events: `{"id":1,"method":"settings.get","params":{…}}` → `{"id":1,"result":…}` or
  `{"id":1,"error":{"kind":…}}`, plus server-pushed `{"event":…}` messages and `SCM_RIGHTS` for fds
  (a document picked through the storage framework arrives as an fd). `droidc android <method> [args]`
  is the scriptable client (the Termux CLI equivalent); a small Rust client module serves the layers
  below. The server is Selkie's. droidc owns the protocol document and tests it against a fake server.
- **B. D-Bus stand-ins** for what GNOME already asks the system and session buses (the pattern
  `login1.rs` set), fed by layer A.
- **C. An `xdg-desktop-portal` backend** (`org.freedesktop.impl.portal.desktop.droidc`): apps written for
  GNOME or Flatpak reach Android through portals without knowing it, so this is the widest door.

## Integration points, ranked

Value for effort, cheapest first. "Code" names where it would attach in the current tree.

| # | What | Android side | Guest side (layer) | Code |
| --- | --- | --- | --- | --- |
| 1 | **Logs** | logd | journal sockets → `adb logcat` (**done**, `DROIDC_LOGCAT`) | `journal.rs`, `logcat.rs` |
| 2 | **Appearance, locale, time zone, hostname** | night mode, accent, font scale, animation scale, contrast, 12/24-hour clock, `Locale`, `TimeZone`, device name | `droidc host-link`: an `appearance` line sets GNOME's `color-scheme`, `accent-color`, `text-scaling-factor`, `enable-animations`, `high-contrast` and `clock-format` (**appearance done**), which the GNOME portal hands on as `org.freedesktop.portal.Settings`; `droidc system-settings` answers `hostname1`, `timedate1` and `locale1` on the system bus from `/etc/hostname`, `/etc/machine-info`, `os-release`, `/etc/localtime` or `TZ`, `/etc/locale.conf` and `/etc/vconsole.conf`, so `hostnamectl`, `timedatectl`, `localectl` and GNOME Settings' About, Date & Time and Region panels work; the time, the zone and NTP stay Android's (**stand-ins done**); still open: the device's chassis, vendor and model (`DROIDC_CHASSIS`, `DROIDC_HARDWARE_VENDOR`, `DROIDC_HARDWARE_MODEL`) in the `shell-spec` env from Selkie | `host_link.rs`, `system_settings.rs`, `status.rs` |
| 3 | **Open links and files** | `ACTION_VIEW` intents | `droidc open` and a hidden `dev.droidc.AndroidOpen` desktop entry, the default `x-scheme-handler` for http, https, mailto, tel, sms and geo where the user has none, so `xdg-open`, GNOME apps and the GNOME `OpenURI` portal open links on Android (**links done**); still open: files (`file:` paths need a copy into shared storage first) | `open.rs` |
| 4 | **Suspend, lock, inhibit** | Activity pause/resume, `KeyguardManager`, wake locks | `droidc host-link`: `keep-awake` while a desktop app holds a gnome-session idle inhibitor (in droidc's GNOME session, `droidc session-manager` keeps the inhibitors, #68) (the host keeps the screen on), and the host's `screen-lock` turns GNOME's lock screen, idle blank and idle suspend off since Android locks the device (**done**); and the host's `lock-state` sets the session's `LockedHint` while Android's keyguard shows and `IdleHint` while it does or the screen is off (**done**); still open in `login1`: `PrepareForSleep`, `CanSuspend`/`CanPowerOff` (today `na`, and the power calls are refused) | `awake.rs`, `login1.rs` |
| 5 | **Battery and power** | `BatteryManager`, power-save mode | `droidc host-link` serves `org.freedesktop.UPower` on the container's system bus (one battery and the display device), fed by the host's `battery` lines (**battery done**), and power-profiles-daemon's `org.freedesktop.UPower.PowerProfiles` (and `net.hadess.PowerProfiles`) with `power-saver` and `balanced`, following the host's `power-save` lines from Android's battery saver; a pick in GNOME's quick settings holds until Android's saver next changes, and `power-saver` holds are released with their holder (**done**) | `upower.rs`, `power_profiles.rs` |
| 6 | **Network state** | `ConnectivityManager` | `droidc host-link` serves NetworkManager on the container's system bus, fed by the host's `network` lines: the manager's `Connectivity`, `Metered`, `State` and `PrimaryConnectionType`, so GLib's network monitor and the NetworkMonitor portal see Android's captive portals, lost connections and metered networks, and an object manager on `/org/freedesktop` with one read-only device, active connection and profile (`Settings.Connection`) for Android's default network, so libnm (`nmcli`, gnome-shell's network menu, GNOME Settings, GNOME Software) sees it too (**done**); not served: other saved connections and scans, as Android's Quick Settings stay in charge | `network.rs` |
| 7 | **Memory pressure** | `onTrimMemory`, lmkd | `org.freedesktop.LowMemoryMonitor` (GNOME and portals watch it) fed by trim events; Android's own kill policy is the real limit | B |
| 8 | **Notifications** | `NotificationManager` (and through it Wear OS) | `droidc host-link` watches the bus as a monitor (the shell owns both names) and reports `org.freedesktop.Notifications` and `org.gtk.Notifications` (GNotification, portal) calls as `notify`/`close-notification`; taps and replies on `GNotification` buttons go back to the app, and Android's Do Not Disturb turns the desktop's banners off with it (**done**); next: progress, Live Updates, per-app channels, console sessions and terminal sequences, in [`design/live-notifications.md`](design/live-notifications.md) | `notifications.rs` |
| 9 | **File chooser** | storage access framework | `droidc host-link` serves `org.freedesktop.impl.portal.FileChooser` as `org.freedesktop.impl.portal.desktop.droidc`, registered through `$XDG_DATA_HOME/xdg-desktop-portal/portals/droidc.portal` and a `FileChooser=droidc;gnome;kde;gtk;` line in the user's `portals.conf` (xdg-desktop-portal before 1.20.1 reads `.portal` files only from `/usr/share`, so for those host-link builds `$XDG_RUNTIME_DIR/droidc/xdg-desktop-portal` with the image's portals linked, `droidc.portal` and the `portals.conf` the portal would have read, and points the portal's unit at it with `XDG_DESKTOP_PORTAL_DIR` in a runtime drop-in); Open and Save dialogs become `file-chooser` lines, the host copies picks into `/run/droidc-files/<id>`, and saved files are copied back after each write (**open and save done**); where FUSE can't run (no `/dev/fuse`), host-link also serves `org.freedesktop.portal.Documents` from plain directories (`/run/droidc-files/doc`, linked from `$XDG_RUNTIME_DIR/doc`): a pick registered for a Flatpak app moves to `by-app/<app id>/<doc id>/` (what `flatpak run` binds at `/run/flatpak/doc`) and its old path becomes a symlink, so the app and the host see one file. Flatpak picks still depend on the frontend recognizing the caller as sandboxed; the test simulates registration rather than exercising that identification (#75). Also open: folders, `SaveFiles`, sharing one document with two apps, and `xdg-user-dirs` bound to shared storage (Selkie) | `file_chooser.rs`, `documents.rs`, C |
| 10 | **Brightness, sensors, location, haptics** | `SensorManager`, `LocationManager`, `Vibrator` | `droidc host-link` serves `net.hadess.SensorProxy` (the `iio-sensor-proxy` interface) from the host's `sensors` lines: orientation relative to the screen as Android shows it (so the desktop never turns twice), light in lux and proximity, and asks the host for only the sensors a client has claimed (`sensors-wanted`) (**stand-in done**; Selkie's side open); still open: `login1` `SetBrightness` (refused today), GeoClue (Weather, Maps, automatic time zone), `feedbackd` | `sensors.rs`, B |
| 11 | **App launcher** | launcher shortcuts | `droidc apps --json`: read the deployment's `.desktop` files (name, icon path, categories, `NoDisplay`) with no guest process, so Selkie can list and launch guest apps | new, host side |
| 12 | **Media controls** | `MediaSession` (lock screen, shade, headset buttons; later Android Auto) | `droidc media`: watch the guest's MPRIS players on its session bus, JSON lines out, `play-pause <player>` and the like in (**done**) | `media.rs` |
| 13 | **Clipboard, IME, audio** | `ClipboardManager`, IME, AAudio | belong to Selkie's compositor and audio path, not droidc | out of scope |

Items 2 to 4 are what makes a session feel native and most are read-only or one-way, so start there.

`droidc apps` reports `available` and `unavailable_reason` for each displayed application;
`--available` filters out unavailable entries without changing `hidden`. The static checks require
an executable `Exec` program and, when set, `TryExec`, using the image config's `PATH` (or the
shell-spec default if absent). For `flatpak run`, an active app deployment must exist in the system
or a guest user's installation, respecting explicit `--user`, `--system`, `--arch` and `--branch`.
Known service-dependent commands are also checked against the services provided by droidc: GNOME
Disks (native or Flatpak) needs UDisks2, `gcm-viewer` needs colord, and `ujust update` needs bootc. A missing service
gives `unavailable_reason: "service-missing"` and names it in `unavailable_service`; otherwise
`unavailable_service` is null. Other reasons are `exec-not-found`, `try-exec-not-found`, and
`flatpak-not-installed`; available entries have a null reason. This is a static, limited list, not
a live bus check or a guarantee of successful launch. In particular, actual session environment,
Flatpak runtime and permissions may differ, and user installations are checked across the guest
homes because the inventory is not scoped to one user.

## The microphone

`droidc audio-in` is the mirror of `audio-out`: it creates a virtual PipeWire source (`selkie-in`),
makes it the default, and plays into it the raw S16LE PCM the host writes to its stdin (48 kHz mono
by default). The host starts it only after the person allowed the microphone and stops it by closing
stdin, which removes the source again. Nothing reaches the guest that the host did not write there.
Not yet run against a real guest.

## The camera

`droidc camera-in` gives the guest one PipeWire video source (`selkie-camera`) through the image's
`gst-launch-1.0` and `pipewiresink mode=provide`, fed with the raw I420 frames the host writes to its
stdin (640x480 at 15 fps by default). It prints `wanted 1` when a program connects to the camera and
`wanted 0` when the last one leaves; the host turns the real camera on only in between, after the
person allowed it, and until then the node shows black. Closing stdin removes the node. Needs
GStreamer's PipeWire plugin in the image. Not yet run against a real guest.

## The host link

The portals' half of it is a crate of its own, `crates/xdg-desktop-portal-droidc`: files below that have to do
with a portal (`file_chooser.rs`, `documents.rs`, `screencast.rs`, `wallpaper.rs`, `print.rs`, `access.rs`,
`app_chooser.rs`, `settings.rs`, `inhibit.rs`, `notification.rs`) are there, and `portal_host.rs` turns its requests into the lines described here.

`droidc host-link` is the one channel for everything above that is neither sound (`audio-out`) nor
media (`media`). The host starts it in the guest under `supervise`, next to the desktop, and talks
JSON lines over its stdio, one object per line with a `kind`, instead of the abstract socket of layer A:
the host already owns the process, so there is no peer to check and nothing to listen on.

- Host to guest (stdin): `appearance` (`dark`, `accent` as `#rrggbb`, `text_scale`, `animations`,
  `high_contrast`, `clock_24h`; each optional). Settings are written with the image's `gsettings` (or
  `DROIDC_GSETTINGS`), only when they change; a key the image's GNOME lacks is tried once.
- Guest to host (stdout): `ready` with droidc's `version` and host-link `protocol`, first; then `open-uri` (`uri`) for each link
  the desktop opens. host-link serves `dev.droidc.HostLink1.OpenUri` on the session bus for
  `droidc open` to call, and only passes the schemes in `open::SCHEMES` (no `file:`, no `intent:`).
  Bluetooth is a read-only `org.bluez` (`bluez.rs`): one adapter and the phone's paired devices from
  `/run/android/bluetooth`, served only when those files are readable as host-link starts. Nothing
  can be powered, found, paired or connected from the guest.
  The phone's operator and signal are a read-only `org.freedesktop.ModemManager1` (`modem.rs`): one
  modem from `/run/android/telephony`, served only when those files say something as host-link
  starts. No SIM or messaging. `Modem.Voice` only starts a call: a call's `Start` goes to the host
  as a `tel:` link for Android's dialer to confirm, and the call object ends there.
  Haptics are `org.sigxcpu.Feedback` on the session bus (`feedback.rs`): a feedbackd event or a
  `Vibrate` pattern becomes milliseconds written to `/run/android/haptics/vibrate`, which buzzes
  the phone where the host made that file writable. No sounds or LEDs.
  A fingerprint is `net.reactivated.Fprint` (`fprint.rs`): `VerifyStart` sends the host
  `verify-user {id}`, and its `user-verified {id, ok}` answer becomes `VerifyStatus`. Nothing is
  enrolled or stored; an image uses it only if `pam_fprintd` is in its PAM stack.
  Saved passwords are the Secret Service, `org.freedesktop.secrets`, on the session bus
  (`secrets.rs`): one `login` collection, also the `default` alias, whose items the host keeps.
  `secrets-open` asks for `secrets-index {index}` (labels and attributes, so searches find items
  locked); running an unlock prompt sends `secrets-unlock {id}`, answered after Android's
  confirmation by `secrets-unlocked {id, ok, data}`; every change sends `secrets-save {index, data}`
  whole. Sessions are `plain` or `dh-ietf1024-sha256-aes128-cbc-pkcs7` (`secret_dh.rs`), which some
  clients insist on; a keyring that owns the name stays.
  Sharing the screen is `org.freedesktop.impl.portal.ScreenCast` (`screencast.rs`), beside the file
  chooser: `Start` sends `screen-share {on: true}` and waits a minute for the node of
  `droidc camera-in --screen` (`selkie-screen`); closing the session sends `{on: false}`. A
  desktop's own backend stays in charge where there is one.
  May an app use the camera, the location or the wallpaper, and which app opens a link or a file, are
  the portals' `Access` (`access.rs`) and `AppChooser` (`app_chooser.rs`). `access` (`id`, `what` as
  `camera`, `location`, `wallpaper` or `other`, `app_id`, `title`, `subtitle`, `body`, `grant_label`,
  `deny_label`) is answered by `access-result` (`id`, and `allowed`, `cancelled` or `error`);
  `choose-app` (`id`, `app_id`, `apps` as `{id, name}`, `last`, `opens`, `content_type`) by
  `choose-app-result` (`id`, and `app`, `cancelled` or `error`). The frontend keeps an `allowed` of
  either kind for good; the others it asks again. They are served only when the host lists them in
  `DROIDC_HOST_ANSWERS` (`access,choose-app`), since an app waits for the answer without a limit.
  Apps that follow the Settings portal get the `appearance` line's `dark`, `accent` (Android's own colour,
  where GSettings has nine), `high_contrast`, `animations` and `text_scale` from `settings.rs`.
  An app that asks the Inhibit portal not to go idle holds `keep-awake` on until it lets go or is gone
  (`inhibit.rs`), together with gnome-session's inhibitors below; one that watches the session hears of
  `lock-state`. Holding off a suspend or a logout is accepted and does nothing.
  An app's notification through the portal comes to droidc itself (`notification.rs`), as
  `org.freedesktop.impl.portal.Notification`, in every session. It is a `notify` line, and droidc gives it to the
  guest's own `org.freedesktop.Notifications` server too. A button pressed on either side reaches the app, with
  a typed reply from Android, and a dismissal on one side takes it off the other. One that only ran out of time
  in the guest stays on Android.
  Settings, Inhibit, the questions and ScreenCast get a `portals.conf` preference only while no other backend in the image has
  the interface: without one the frontend would not use droidc's (it looks at `UseIn`, and a desktop's
  name is not set for an app on its own). Once a desktop's backend is installed, the line goes.
  An image with no portal frontend of its own gets the one the host binds at
  `/usr/lib/droidc/portal.tar.zst` (`DROIDC_PORTAL`, empty turns it off; `portal_bundle.rs`).
  The calendar needs no stand-in: while `/run/android/calendar/upcoming` holds a calendar,
  `calendar.rs` keeps one read-only source for the image's own Evolution Data Server
  (`~/.config/evolution/sources/droidc-android-calendar.source`) pointing at it.
  Contacts are copied (`contacts.rs`): an address book source `droidc-android-contacts` is written
  and, over the session bus, filled from `/run/android/contacts/all` whenever that changes; taken
  back, the book is emptied and its source removed.
  Location is `org.freedesktop.GeoClue2` on the system bus (`geoclue.rs`), read from the host's
  `/run/android/location` files every few seconds while a client is started; with no fix there
  (`unknown`) a client simply gets none. There is no agent: the person's answer is the host's.
  "Set as wallpaper" goes through `org.freedesktop.impl.portal.Wallpaper`, served beside the
  FileChooser (`wallpaper.rs`): the image is copied to `wallpaper/image` in the picks directory and
  one `set-wallpaper` line (`name`, `on`) tells the host, which decides whether to apply it.
  Printing goes through `org.freedesktop.impl.portal.Print` beside them (`print.rs`): the app's PDF is
  copied to `print/<n>.pdf` in the picks directory and one `print` line (`name`, `title`) tells the
  host, which opens Android's print screen. Printer, copies and pages are picked there. Only apps that
  print through the portal reach it (GTK's do with `GDK_DEBUG=portals`, as for the picker).
  Memory: `memory` lines (`level`: `low`, `medium` or `critical`) go out as `low-memory-monitor`'s
  `LowMemoryWarning` on the container's system bus (`memory.rs`), which `GMemoryMonitor` listens for.
  `android-app://<package>` is one of them (capability `open-android-app`): the host starts that
  package's launcher activity and nothing else.
  The host opens it with `ACTION_VIEW`. `ready` comes after the bus name is taken, so a host that has
  seen it can rely on links working. `keep-awake` (`on`) follows bit 8 (idle) of gnome-session's
  `InhibitedActions`; it is sent only when it changes, starting from off.
- Host to guest also: `battery` (`present`, `percent`, `status` as `charging`, `discharging`, `full` or
  `not-charging`, `plugged`, `time_to_full` in seconds) updates the UPower stand-in, which host-link
  serves on `$DBUS_SYSTEM_BUS_ADDRESS` unless a real upowerd owns the name.
- Host to guest also: `power-save` (`on`, from `PowerManager.isPowerSaveMode`) picks the
  power-profiles-daemon stand-in's profile, `power-saver` or `balanced`, unless a real
  power-profiles-daemon owns the name. The guest can't change Android's saver.
- Host to guest also: `network` (`connected`, `validated`, `portal`, `metered`, `transport` as `wifi`,
  `cellular`, `ethernet`, `bluetooth` or `vpn`, and `interface`, the default network's interface name)
  updates the NetworkManager stand-in beside it, unless a real NetworkManager owns the name.
- Host to guest also: `sensors` (`has_accelerometer`, `orientation` as `normal`, `bottom-up`, `left-up`,
  `right-up` or `undefined` relative to the screen as Android shows it, `has_light`, `light` in lux,
  `has_proximity`, `proximity_near`; each optional) updates the iio-sensor-proxy stand-in
  (`net.hadess.SensorProxy`), unless a real one owns the name. Guest to host: `sensors-wanted`
  (`accelerometer`, `light`, `proximity`) whenever the set of claimed sensors changes, so the host
  listens only to those.
- Host to guest also: `screen-lock` (`by_android: true`) writes `lock-enabled=false`,
  `idle-delay=0` and the power plugin's `sleep-inactive-*-type='nothing'`.
- Host to guest also: `lock-state` (`locked` from `KeyguardManager.isKeyguardLocked`, `screen_on`
  from `PowerManager.isInteractive`, default true) calls the session's `SetLockedHint` and
  `SetIdleHint` (idle when locked or the screen is off) on the login1 of the container's system bus.
  It never calls `Lock`, so GNOME doesn't show a second lock screen.
- Host to guest also: `do-not-disturb` (`on`, true for any interruption filter but "all") writes
  `org.gnome.desktop.notifications show-banners`, which GNOME's and Phosh's Do Not Disturb toggles
  use. A guest toggle goes back the other way as a write of `priority` or `off` to the host's
  `/run/android/dnd/mode`, once the host has said what Android's state is and where it made that file
  writable (`dnd.rs`).
- Host to guest also: `notification-action` (`key`, optional `action` id, optional `text` for a
  reply) and `notification-closed` (`key`, optional `reason`), for a mirrored notification tapped or
  taken down on Android. `reason` is `dismissed` (the user swiped it; also when absent) or `expired`
  (Android's own timeout) or `app` (the host closing what the guest withdrew with `close-notification`).
  Only `dismissed` withdraws it from the guest's shell; the others just make droidc forget it.
- Guest to host also: `notify` (`key`, `app_id`, `app_name`, `title`, `body`, `icon` as `names` or a guest
  `path`, `priority`, `category`, `actions` with `id`, `label` and `reply`) and `close-notification`
  (`key`) as the guest's notifications come and go. Every field after `key` and `title` is optional,
  and older hosts skip those they don't know. Added fields (design/live-notifications.md, section 2):
  - `origin`: `desktop` (always, for now; `console` is for the console-session server).
  - `progress`: `{ "value": 0-100 or null, "state": "normal" | "error" | "paused" }` from the `value` hint
    (clamped; a negative value is no progress). Only `normal` is produced so far.
  - `started_at`: Unix ms of the key's first sighting with progress, kept while it has progress.
  - `ongoing` (`resident`), `timeout_ms` (`expire_timeout` above 0; 0 and -1 mean none), `transient`
    (`transient` hint, portal `display-hint` `transient`), `show_as_new` (`display-hint` `show-as-new`),
    `reply_placeholder` (`x-kde-reply-placeholder-text`).
  - `silent`: `suppress-sound` or the portal's `sound` of `silent`.
  - `lock_screen`: `hide` for the portal's `hide-on-lock-screen`, `hide-content` for
    `hide-content-on-lock-screen`; absent otherwise.
  - `body_markup`: the body has markup (the portal's `markup-body`, which then replaces the body, or a
    libnotify body with `<` or `&` in it).
  - `number` and `job` (`{ "source": "app" | "unit" | "bootc", "user_initiated": bool }`) are reserved: no
    guest source sets them yet (LauncherEntry and marked units are separate work).
  Keys are `fdo:<id>`, `gtk:<app id>/<id>`, `portal:<app id>/<id>`, and `tag:<app>/<tag>` when the sender sets
  `x-dunst-stack-tag` or `x-canonical-private-synchronous` (`<app>` is the desktop entry, else the app
  name), so a sender that never keeps the id still updates one notification. The key stays with the newest
  id, so an older id closing leaves the live notification alone.
- Guest to host: `ready` also lists `capabilities`, strings for what this droidc can send beyond the
  base protocol: `notify-progress`, `notify-tags`, `notify-timeout` and `notify-closed-reason`. The protocol number stays 1: hosts check the list, not the number.
- Guest to host also: `file-chooser` (`id`, `mode` as `open` or `save`, `title`, `multiple`, `filters`
  with `name`, `patterns` and `mime_types`, `current_name` to save, and `dir`, a new directory under
  `/run/droidc-files`, or `DROIDC_FILES_DIR`) for each Open or Save dialog. The host answers with one
  `file-chooser-result` (`id`, then `files`, paths directly in `dir`, or `cancelled: true`, or `error`).
  Picks must be regular files, not symlinks. For a save, the host may leave the empty file to droidc's
  chooser; the document portal only registers that existing file. `file-saved` (`id`, `path`) follows
  each finished write to it, for the host to copy back to the document the user created. Picks older
  than a week are removed when the link starts.
- The runtime config for older frontend versions selects `FileChooser=droidc;` alone when using
  droidc's default. Older frontends can otherwise select a different backend from the fallback list
  even though droidc is listed first. Other chooser preferences are copied unchanged.
- Host to guest also: `storage` (`volumes`, each with `label`, guest `path`, `primary` and `removable`;
  `user_dirs`, an XDG user dir name such as `DOWNLOAD` or `VIDEOS` to a guest path) after the host has
  bound Android's shared storage into the guest. host-link writes those dirs to
  `$XDG_CONFIG_HOME/user-dirs.dirs` and a GTK bookmark per volume, keeping the guest's own values in
  `$XDG_STATE_HOME/droidc/storage.json` and putting them back when the host stops sending them (an
  empty `storage` line means no access). The line is input from the app, so host-link checks it
  before writing anything (see `storage.rs`): every path must be absolute, without `.`, `..`, empty
  parts, `:` or control characters; no path may be at or under `/bin`, `/boot`, `/dev`, `/etc`,
  `/lib*`, `/proc`, `/run/droidc`, `/sbin`, `/sys` or `/usr`, and no volume may hold one of them (so
  not `/run`); each path must be an existing directory with no symlink anywhere on it, checked by
  opening it one component at a time with `O_PATH | O_DIRECTORY | O_NOFOLLOW` and `fstat`ing each
  step; and each user dir must be at or under a volume accepted from the same line, opened from that
  volume's descriptor, so a folder bound on its own is sent as a volume too. Anything else is skipped
  with a warning on stderr. host-link never creates or removes anything at those paths, only its own
  config and state files, each through a fresh temporary file (`O_EXCL | O_NOFOLLOW`). The binds themselves are the host's: `-b HOST:GUEST` to proot,
  `--bind HOST:/GUEST` to `droidc enter` (chroot), and a `bwrap` sandbox may bind what those binds
  show; a guest path can't contain `:`.
- Send an `accessibility-bus` line with no fields to request the live guest desktop's AT-SPI bus.
  The guest replies with `accessibility-bus` and an `address` under its `XDG_RUNTIME_DIR`, or
  `address: null` when there is no desktop or the image cannot provide the bus. The graphical
  supervisor activates the image's AT-SPI launcher and registry through D-Bus after the display
  is up. The host resolves the socket inside that container's runtime directory and requests
  the address again after a desktop restart. Send one request at a time. Discovery times out
  after three seconds and concurrent requests can be coalesced. Selkie's TalkBack adapter is a
  separate integration.
- Send `{"kind":"screen-reader","enabled":true}` while an Android screen reader (TalkBack) is on, and
  `enabled:false` when it stops; `enabled` is required and the guest sends no reply. The bus always
  runs, but `org.a11y.Status`'s `IsEnabled` and `ScreenReaderEnabled` tell every toolkit that an
  assistive technology is present (Qt apps show their screen reader mode, Chromium builds full
  accessibility trees), so the guest holds both false unless the host has said `enabled:true`. A new
  desktop session writes them false, and the guest writes the last state it was given again with each
  `accessibility-bus` reply, so request the address after a desktop restart. This overwrites any
  value left in the guest's settings, including by an earlier droidc that forced `IsEnabled` on.
- Guest commands: the link listens on `/run/droidc-host-link.sock` (`DROIDC_HOST_LINK_SOCKET`) and passes
  one request line per connection to the host with an `id`; the host answers with `progress` lines and one
  `reply` carrying that `id`, which go back to that command. Only `adb-pair`, `adb-port`, `usb-list` and `usb-ask` are passed on.
  `droidc adb pair` asks the host to open Wireless debugging and take the pairing code in a notification,
  then the guest's own `adb` pairs, so the key stays in the guest; where an earlier pairing still connects it
  says so and asks for no code. Every other `droidc adb ARGS` asks for
  Wireless debugging's current port, connects, then runs `adb ARGS`. The adb server listens on
  `localfilesystem:/run/droidc-adb.sock` unless `ADB_SERVER_SOCKET` is set, never TCP 5037.

- USB (`droidc usb`, #151; the host's half is Selkie's UsbBridge, droidc-dev/Selkie#128). Requests
  are the same shape as the adb ones; `bus`, `dev`, `vendor_id` and `product_id` are JSON integers
  (ids in decimal, droidc prints them in hex), and a host that doesn't know a kind should answer
  `{"kind":"reply","id":N,"ok":false,"error":"..."}` so the command fails at once instead of waiting.
  - `usb-list` (no fields) asks for every device Android reports. The reply is
    `{"kind":"reply","id":N,"ok":true,"devices":[...]}`, each device with `bus`, `dev` (from
    `UsbDevice.getDeviceName()`, `/dev/bus/usb/BBB/DDD`), `vendor_id`, `product_id`, `allowed` (true
    when Android has granted Selkie the device, so it is in the guest's `/dev/bus/usb`), and, when
    Android gives them, `manufacturer`, `product` and `serial` (strings; omit rather than send null or
    empty). Extra fields are ignored. Waits 8 seconds.
  - `usb-ask` (`bus`, `dev`) asks Android's permission prompt for one device (`UsbManager.requestPermission`,
    or the notification described in `docs/design/usb.md`) and waits up to 2 minutes. The host may send
    `progress` lines (`message`) while the prompt is up. The reply is
    `{"kind":"reply","id":N,"ok":true,"allowed":true}` once the person allowed it (and Selkie has written
    the device's entries), `"allowed":false` when they refused or dismissed the prompt, or `"ok":false`
    with an `error` (the device went away, no USB host, Selkie can't show a prompt now). A device that
    is already allowed answers `allowed:true` at once. droidc never sends `usb-ask` for a device the
    last `usb-list` showed allowed, and never sends a device it didn't list.
  - `droidc usb list` prints one `lsusb`-shaped line per device (`Bus 001 Device 005: ID 18d1:4ee0
    Google Pixel [not allowed]`). `droidc usb ask [BUS:DEV | VID:PID]` takes a decimal bus and device
    number (`1:5`, as `lsusb -s`) or four hex digits each for the ids (`18d1:4ee0`, as `lsusb -d`),
    lists, then sends one `usb-ask` per matching device that isn't allowed, in the order the host listed them; with no
    selector that is every such device. It exits 1 if any asked device is still not allowed, and
    fails with `not-found` when the selector matches nothing. With `--json` the last line is
    `{"event":"result","ok":true,"data":{"devices":[...]}}` (each device as above plus, for `ask`,
    `already`: it was allowed before the request); progress arrives as `log` events.

Notifications: only `GNotification` actions can be run from the host, since only the server may emit
`org.freedesktop.Notifications.ActionInvoked`; a tap on any other notification should just bring the
desktop up. A `GNotification` the user closes in GNOME's own list sends nothing on the bus, so it stays
on Android until the app withdraws it; notifications showing before the link started aren't seen.

Unknown kinds and bad lines are skipped with a warning on stderr, so the host and droidc can be updated
separately. Later integration points add kinds in both directions.

## Review notes on the systemd shim (PR #5)

- `login1.rs` is the natural attachment point for 4 and 10. Its stubs already have the right method
  surface; what they lack is a source of truth, which layer A would provide.
- The shim owns a fake cgroup tree, so `cgroup.freeze` (and `cgroup.kill`, already done) can be honoured
  by signalling the processes the helper already tracks. That would let the app freeze the session when
  it is backgrounded, instead of leaving Android's phantom-process killer to pick victims.
- `/proc/pressure/*` is likely unavailable to apps; `LowMemoryMonitor` fed by `onTrimMemory` replaces
  what `systemd-oomd` and GNOME read there.
- Unit output is kept in the guest's journal (or the bounded fallback described below).
  `DROIDC_LOGCAT` additionally forwards it to Android under the unit's identifier.

## User units without kernel support

Under the cgroup shim, the keeper runtime-masks `podman-auto-update.timer` and its service: rootless
Podman requires kernel cgroups and user namespaces, not the shim's accounting directory. It also
masks `xdg-document-portal.service` when `/dev/fuse` cannot be opened read/write (including Android
app uids). GNOME and GTK portal backends' own units are skipped without a graphical display and stopped with
`graphical-session.target`; a new desktop session clears only their failed state before activation. Outside
a session, an app on its own gets backends from units of droidc's (see
[systemd on proot](systemd-on-proot.md)), on the host compositor's display.

Without a document portal, Flatpak apps cannot receive file-chooser picks. With `droidc host-link`
running, droidc's non-FUSE document store provides Android Open/Save picks for one app per document
(see the file-chooser row above); it is not a general FUSE document filesystem. Folder picks and
sharing one document between multiple apps are not supported. The native portal remains available on
Linux where FUSE can be opened. The frontend must recognize the caller as a Flatpak app to register
the pick for that app, which takes `procshim` in the guest (see [the engine design](design-mvp.md)).

## Guest journals and logcat

`droidc log [-p debug|info|warn|error] [-t tag] message...` writes one message from a script, in the
guest or on the host, whatever `DROIDC_LOGCAT` says. Checked on a Galaxy Tab S10+ (Android 16, SELinux
enforcing): from the adb shell uid, from Selkie's app uid, and from inside proot, each shows up in
`adb logcat -v uid` under the right uid with the right priority.

The user-services keeper first tries the image's `systemd-journald`, before either bus or the user
manager starts. It opens the native journal and stdout sockets itself. Read unit output with:

```sh
journalctl --user -n 50
journalctl --user -u xdg-desktop-portal-gtk.service -f
```

Runtime defaults use `/run/log/journal`, with `Storage=volatile`, `RuntimeMaxUse=16M`,
`RuntimeMaxFileSize=4M` and `RuntimeMaxFiles=4`; explicit image settings are respected. No privileged
system daemon or real PID 1 is required. Journald sees a system-style user-slice prefix through cgshim
so it can identify `_SYSTEMD_USER_UNIT` while the user manager keeps its existing cgroup view.
Volatile journald stores user messages in system journal files; in this single-user guest, runtime
`user-UID.journal` aliases let `journalctl --user` open those files, including archived rotations.
These aliases are not multi-user access isolation. The journald-only `CGSHIM_JOURNAL_UID` setting
provides `_SYSTEMD_OWNER_UID` attribution; `_UID` remains the sender's socket credentials.
These runtime logs last only as long as the guest's `/run` does; they are not an audit log.
`DROIDC_SYSTEMD_STDIO=inherit` is a debugging override that sends unit stdout/stderr to the keeper
instead of the journal; leave it unset for guest-readable unit output.

If journald is missing or cannot start, the keeper warns and uses droidc's socket stand-in. This is
**not a journal-file implementation**: `journalctl` cannot read it. Records, including the unit name
separately from the syslog identifier, are retained in a private, size-capped (1 MiB) NDJSON file at
`$XDG_RUNTIME_DIR/droidc/journal.log`. Read it without logcat:

```sh
droidc log --read
droidc log --read -u xdg-desktop-portal-gtk.service -f
```

Use the full unit name in fallback filters. The newest records are retained when the cap is reached.
If native journald exits, new connections use the fallback; restart already-running units to reconnect
their stdout/stderr streams. `systemctl --user status UNIT` is still useful for exit status, with
`journalctl --user -u UNIT` (native) or `droidc log --read -u UNIT` (fallback) as its log companion.
Both implementations accept syslog at `/run/systemd/journal/dev-log`. A launcher with a private,
writable `/dev` can link `/dev/log` there. When Android's `/dev` is bound read-only, use
`logger --socket /run/systemd/journal/dev-log MESSAGE`; droidc does not modify the host's `/dev`.
Native stdout and `journalctl --user -u` retrieval are covered by an unprivileged, isolated proot
integration test using the host's real systemd binaries; this is not Android device validation.

`DROIDC_LOGCAT=off|auto|debug|info|warn|error` (default off; `auto` means info). `supervise` binds the
journal's datagram and stdout sockets in fallback mode; with native journald it follows journal
records instead. With forwarding enabled, records reach `/dev/socket/logdw`, which is how `liblog`
itself writes.
The identifier is the tag; journal `PRIORITY` (and `<N>` prefixes on unit output) become the Android
priority; long lines are split. Opt-in because guest logs can hold paths and user names and logcat
lands in bug reports; logd also throttles floods, so debug level on a busy shell will lose lines.
`DROIDC_LOGDW` points at another socket for tests. The wire format is logd's ABI to liblog rather than a
documented API, stable since Android 7, and checked on the device above (the guest sees `/dev/socket/logdw` through Selkie's `/dev` bind). The
forwarding of journal and unit output (`DROIDC_LOGCAT` with `supervise`) has so far been run against a
fake logd only.
