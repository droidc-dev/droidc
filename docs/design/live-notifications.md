# Live notifications: guest notifications and jobs on Android

Design note, 2026-11-29. Status: **draft for Kepler's review**; his four calls are recorded under
Decisions. Nothing here is built yet beyond what "What exists" lists. Covers droidc (guest side, `droidc
host-link`) and Selkie (host side, `GuestNotifier`, the terminal, `SessionService`).

Evidence is labelled as in the other design notes: **verified** (read in droidc's or Selkie's code),
**cited** (an official document says so, not checked on a device) or **inferred**.

Guiding rule, in Kepler's words: "We should adhere to existing Linux standards wherever possible, like
XDG and LSB". Here that means guest apps and scripts use the interfaces they already use
(`org.freedesktop.Notifications`, `GNotification`, the notification portal, terminal escape sequences,
systemd units), and nothing an unmodified client would need to know about is added. droidc adds only
what a standard leaves open, and names it the way that standard says to (an `X-` key, an `x-` hint).

## Goal

A guest notification, or a long job running in the guest, reaches Android the way a native app's would:
in the shade, on the lock screen (with the right amount of detail), on the watch, with working buttons and
replies, and, for the few things that deserve it, as an Android 16 **Live Update** in the status bar chip
and at the top of the shade. This has to hold for both kinds of session Selkie runs:

- **Desktop sessions**: GNOME (Harbor, Bluefin and friends on the tablet) and Phosh (Hooded on the phone),
  where a shell inside the guest owns the notification service.
- **Console sessions**: Selkie's terminal tabs, and containers with no compositor at all (Monk), where
  nothing in the guest serves notifications today.

## What exists (verified, `main` at 6a1774b and Selkie at 1c0569d)

- `crates/droidc/src/notifications.rs`: `droidc host-link` watches the session bus as a **monitor**
  (`org.freedesktop.DBus.Monitoring.BecomeMonitor`) and turns `org.freedesktop.Notifications.Notify`,
  `CloseNotification`, `NotificationClosed` and `org.gtk.Notifications.AddNotification` /
  `RemoveNotification` into `notify` and `close-notification` lines on host-link's stdout. Keys are
  `fdo:<id>` and `gtk:<app id>/<id>`. It reads `urgency`, `desktop-entry`, `category`, `image-path` and
  the `GNotification` fields (title, body, icon, priority, category, default action, buttons with the
  `im.reply-with-text` purpose).
- From the host, `notification-action` runs a `GNotification` button or default action through
  `org.freedesktop.Application.ActivateAction`/`Activate`, with typed text appended for replies, and
  `notification-closed` withdraws it. `do-not-disturb` turns GNOME's `show-banners` off.
- Known gaps, written down in the code: `org.freedesktop.Notifications` actions can't be run because
  only the server may emit `ActionInvoked` (droidc #65); a `GNotification` closed in GNOME's own list
  sends nothing on the bus; notifications showing before the link started aren't seen; image bytes
  (`image-data`, `GIcon` bytes) are dropped.
- Selkie `link/GuestNotifications.kt`: `GuestNotifier` posts each one with `NotificationCompat`, tagged
  by a container-scoped key, on three shared channels (`guest`, `guest_urgent`, `guest_low`) in one
  "Desktop apps" group, up to three actions, `RemoteInput` for replies, a Wear dismissal id, and
  category mapping (`im` → message, `email` → email, `transfer` → progress, and so on). The small icon
  is Android's stock chat icon. Visibility is the channel default.
- Selkie `SessionService`: its foreground notification shows operation progress with
  `setProgress(100, n, false)` or indeterminate. `compileSdk = 36`, `targetSdk = 35`, `minSdk = 29`,
  `androidx.core` 1.17.0. `POST_NOTIFICATIONS` is declared.
- Selkie's terminal is Termux's `terminal-emulator` 0.118.3 from JitPack. Its `TerminalSessionClient`
  has `onTitleChanged`, `onBell` and clipboard callbacks, but no hook for other OSC sequences.
- droidc's `--json` operations already emit `progress` events with a `phase` (`download`, …),
  `current`, `total` and `unit` (`events.rs`), throttled to 200 ms per phase.

## What the platforms offer

### Android (cited: developer.android.com, "Create a Live Update notification", updated 2026-11-18, and "Progress-centric notifications")

- **Live Updates** are promoted ongoing notifications: shown expanded and uncollapsible at the top of
  the shade and on the lock screen, with a status bar chip. A notification is promoted only if it
  - uses a standard style: `BigTextStyle`, `CallStyle`, `ProgressStyle` or `MetricStyle`;
  - asks for it with `setRequestPromotedOngoing(true)` (`Notification.Builder` and
    `NotificationCompat.Builder`) or the `EXTRA_REQUEST_PROMOTED_ONGOING` extra;
  - is ongoing (`setOngoing(true)`), has a content title, has no custom `RemoteViews`, is not a group
    summary, is not colorized, and its channel isn't `IMPORTANCE_MIN`;
  - comes from an app holding `android.permission.POST_PROMOTED_NOTIFICATIONS` (manifest only, not a
    runtime permission).
- `NotificationManager.canPostPromotedNotifications()` says whether the user allows it (they can turn
  it off per app); `Notification.hasPromotableCharacteristics()` checks the notification itself;
  `Notification.FLAG_PROMOTED_ONGOING` is set on one the system promoted;
  `Settings.ACTION_MANAGE_APP_PROMOTED_NOTIFICATIONS` opens the setting. OEMs may add their own rules.
- **The chip**: icon always, plus `setShortCriticalText()` if it fits (96 dp; text under 7 characters
  shows whole), or a countdown from `setWhen()` at least 2 minutes ahead, or a chronometer
  (`setUsesChronometer`, `setChronometerCountdown`).
- **`Notification.ProgressStyle`** (Android 16): `setProgress`, `setProgressSegments` with
  `Segment(length).setColor()`, `setProgressPoints` with `Point(position).setColor()`,
  `setProgressTrackerIcon`, `setStyledByProgress`. The AndroidX reference lists
  `NotificationCompat.ProgressStyle` too; which `androidx.core` release ships it, and the exact names of
  the indeterminate and start/end icon setters, are **not verified yet** and must be checked against the
  class pages before implementation.
- **What Google says Live Updates are for**: ongoing, time-sensitive, mostly user-initiated activities
  with a clear start and end (navigation, calls, rides, deliveries). **Not** for ads, chat messages,
  alerts, calendar events, package tracking, quick access to features or ambient information, and
  "don't allow activities triggered by other parties to generate Live Updates". Users can demote one,
  and unwanted ones make users revoke the permission: "Don't repost Live Updates that the user
  dismissed. Use `setDeleteIntent` to detect dismissed updates." Live Updates bridge to some Wear OS
  watches.
- Ordinary notifications: channels own importance, sound and lock-screen visibility from Android 8 on
  (the app sets the initial values, the user owns them after); `setVisibility` with a
  `setPublicVersion` per notification; `setSilent`, `setOnlyAlertOnce`, `setTimeoutAfter`, `setNumber`;
  at most three actions; `RemoteInput` for inline replies; `POST_NOTIFICATIONS` is a runtime permission
  from Android 13.
- Rate limits (cited from AOSP's `NotificationManagerService`, not checked on a device): about 5
  enqueues per second per package (`MAX_PACKAGE_ENQUEUE_RATE`) and 50 active notifications per package
  (`MAX_PACKAGE_NOTIFICATIONS`). Over the rate, updates are **dropped silently**, except progress
  updates to an existing notification; over the count, new ones are refused. Every guest app shares
  Selkie's one package, so these budgets are shared too.

### freedesktop and portals (cited)

- **Desktop Notifications Specification 1.3** (2024-08-18): `Notify(app_name, replaces_id, app_icon,
  summary, body, actions, hints, expire_timeout)`. A non-zero `replaces_id` updates in place and returns
  the same id. `expire_timeout` is ms, `-1` server default, `0` never. `NotificationClosed(id, reason)`
  with 1 expired, 2 dismissed, 3 closed by call, 4 undefined. `ActionInvoked(id, key)` and
  `ActivationToken(id, token)` (xdg-activation) are emitted by the server. Standard hints:
  `urgency`, `category`, `desktop-entry`, `image-data`, `image-path`, `sound-file`, `sound-name`,
  `suppress-sound`, `transient`, `resident`, `action-icons`, `x`/`y`. Servers ignore hints they don't
  know.
- **De-facto extensions** the spec doesn't list but clients send (inferred from their documentation and
  `notify-send` usage; to confirm per server): `value` (int 0–100, progress; dunst, mako, swaync,
  notify-osd), `x-dunst-stack-tag` and `x-canonical-private-synchronous` (replace by tag), and KDE's
  `inline-reply` capability with the `NotificationReplied(id, text)` signal and
  `x-kde-reply-placeholder-text` hint. The `default` action key is the conventional "tap the
  notification" action.
- **Notification portal** (`org.freedesktop.portal.Notification`, version 2): `AddNotification(id,
  notification)` with `title`, `body`, `markup-body` (`<b>`, `<i>`, `<a href>`), `icon` (themed names or
  an fd), `sound` (fd, `default` or `silent`), `priority` (`low` … `urgent`), `default-action` and
  target, `buttons` (`label`, `action`, `target`, `purpose` such as `im.reply-with-text`, `call.accept`),
  `display-hint` (`transient`, `tray`, `persistent`, `hide-on-lock-screen`,
  `hide-content-on-lock-screen`, `show-as-new`) and `category` (`im.received`, `call.incoming`,
  `call.ongoing`, `alarm.ringing`, `os.battery.low`, `browser.web-notification`, …).
  `SupportedOptions` advertises categories and purposes. `app.` actions go through
  `org.freedesktop.Application.ActivateAction`, others come back as `ActionInvoked(id, action,
  parameter)` with an activation token and the user's response.
- **App progress outside notifications**: `com.canonical.Unity.LauncherEntry.Update(app_uri,
  properties)` broadcast signal with `progress` (0.0–1.0), `progress-visible`, `count`,
  `count-visible`, `urgent`. Firefox, Chromium and others send it for downloads and badges (inferred:
  used by dock extensions; which GNOME apps send it in our images is to be checked). KDE's
  `org.kde.JobViewServer` is the Plasma equivalent and out of scope for GNOME and Phosh images.

### GNOME and Phosh (verified for GNOME in our code; Phosh inferred, check on Hooded)

- GNOME Shell owns both `org.freedesktop.Notifications` and `org.gtk.Notifications`.
  `xdg-desktop-portal-gnome` implements the portal's notification backend by forwarding to the shell.
  GLib's `GNotification` uses the portal in a sandbox, `org.gtk.Notifications` when someone owns it, and
  `org.freedesktop.Notifications` otherwise.
- Phosh serves `org.freedesktop.Notifications` itself and shows notifications on its lock screen. Whether
  it owns `org.gtk.Notifications`, and which portal backend Hooded uses for notifications, is to be
  checked on the Razr. If Phosh doesn't own `org.gtk.Notifications`, `GNotification`s arrive as fd.o
  `Notify` calls with actions, which makes #65 matter more on the phone.

### Notification settings the guest already has (verified in the upstream sources, 2026-11-29)

The guest's own settings are the standard place for notification policy, so Selkie follows them and
adds no new guest-side knob.

- **GNOME** (`gsettings-desktop-schemas`, `org.gnome.desktop.notifications.gschema.xml.in`):
  - `org.gnome.desktop.notifications`: `show-banners` (default true), `show-in-lock-screen` (default
    true), and `application-children`, the list of apps that have a per-app policy.
  - Per app, the relocatable `org.gnome.desktop.notifications.application` at
    `/org/gnome/desktop/notifications/application/<id>/`: `application-id`, `enable` (true),
    `enable-sound-alerts` (true), `show-banners` (true), `force-expanded` (false),
    `show-in-lock-screen` (true) and `details-in-lock-screen` (**false**).
  - GNOME Shell (`js/ui/messageTray.js`) makes `<id>` from the app id by lowercasing it, turning every
    character other than `a-z`, `0-9` and `-` into `-`, and squeezing repeated dashes. A notification
    shows on the lock screen only when both the global and the app's `show-in-lock-screen` are true, and
    its title and body only when the app's `details-in-lock-screen` is also true. So GNOME's own default
    is already "shown, content hidden". GNOME Settings' Notifications panel is where users change these.
- **Notification portal** (`org.freedesktop.portal.Notification` v2): the `display-hint` values are
  exactly `transient`, `tray`, `persistent`, `hide-on-lock-screen`, `hide-content-on-lock-screen` and
  `show-as-new`. The backend interface is `org.freedesktop.impl.portal.Notification`
  (`AddNotification(app_id, id, notification)`, `RemoveNotification`, the `ActionInvoked` signal and
  `SupportedOptions`).
- **GLib**: `GNotification` picks its backend with the `GNOTIFICATION_BACKEND` environment variable
  (`portal`, `gtk` or `freedesktop`, `gnotificationbackend.c`), but the portal backend only counts as
  supported inside a Flatpak or Snap, or when `GIO_USE_PORTALS=1` is set (`gportalsupport.c`).
- **Phosh**: not checked. Its source (`sm.puri.phosh` schemas, `src/notifications/`) could not be read
  from here. droidc's Do Not Disturb code already assumes Phosh's toggle is GNOME's `show-banners`
  (`host_link.rs`). Whether Phosh honours the global and per-app `show-in-lock-screen` and
  `details-in-lock-screen` keys is to be checked on the Razr (`gsettings list-recursively sm.puri.phosh`,
  and a locked phone with an app's details switched on and off).

### Terminals (cited from each terminal's documentation; the OSC 9 conflict is well known)

| Sequence | Origin | Meaning |
| --- | --- | --- |
| `OSC 9 ; text ST` | iTerm2 (also Windows Terminal, WezTerm, Ghostty, foot) | Notification with body `text` |
| `OSC 9 ; 4 ; st ; pr ST` | ConEmu, adopted by Windows Terminal, Ghostty, VTE-based Ptyxis | Progress: `st` 0 clear, 1 value `pr` %, 2 error, 3 indeterminate, 4 paused/warning |
| `OSC 777 ; notify ; title ; body ST` | urxvt, Fedora's VTE patch (GNOME Console, Ptyxis), foot | Notification with title and body |
| `OSC 99 ; metadata ; payload ST` | kitty desktop notification protocol | Notification with id, title/body parts, urgency, actions, and an occasion (`o=always`, `unfocused`, `invisible`) |
| `OSC 133 ; A/B/C/D[;exit] ST` | FinalTerm semantic prompts (fish 4 by default; bash/zsh integration scripts; VTE, kitty, WezTerm, Ghostty) | Prompt start, command start, output start, command end with exit status |

`OSC 9 ; <number> ; …` is ConEmu's subcommand form and is never shown as text, which is how other
terminals resolve the clash. Fedora's `vte.sh` uses `OSC 777;notify` for "command completed" only when
`VTE_VERSION` is set; Selkie must not pretend to be VTE.

## Design

### 1. Who serves notifications in the guest

| Session | `org.freedesktop.Notifications` | `org.gtk.Notifications` | droidc's role |
| --- | --- | --- | --- |
| GNOME desktop | gnome-shell | gnome-shell | monitor (as today) |
| Phosh desktop | phosh | phosh or nobody (check) | monitor; serve `org.gtk.Notifications` only if nobody does |
| Console only (Monk, terminals with no desktop running) | **droidc host-link** | **droidc host-link** | server |

In a console session nobody serves notifications today, so `notify-send` fails and `GNotification`s go
nowhere. host-link becomes the server there:

- It asks for both names with `DBUS_NAME_FLAG_ALLOW_REPLACEMENT`, only when the name has no owner, and
  queues otherwise. A shell that asks with `REPLACE` takes it over; host-link sees `NameLost` and goes
  back to monitoring. `droidc supervise --session` also releases host-link's names before it starts the
  shell, for shells that don't ask with `REPLACE` (we control the start, so this doesn't depend on the
  shell's flags).
- As the server it answers `GetCapabilities` with `actions`, `body`, `body-markup`, `icon-static`,
  `persistence`, `inline-reply` (KDE's extension) and `x-droidc-progress` (so clients that look for it
  know the `value` hint is honoured), and `GetServerInformation` with `droidc`, `droidc-dev`, its version,
  `1.3`.
- Because it is the server, it can emit `ActionInvoked`, `ActivationToken`, `NotificationReplied` and
  `NotificationClosed` with the real reason. **This solves #65 for console sessions.** Desktop sessions
  use the portal route below.
- **Desktop sessions (decided: the portal route).** droidc already serves a portal backend for the file
  chooser (`crates/xdg-desktop-portal-droidc`: bus name `org.freedesktop.impl.portal.desktop.droidc`, a `droidc.portal`
  file in `$XDG_DATA_HOME/xdg-desktop-portal/portals`, and an
  `org.freedesktop.impl.portal.FileChooser=droidc;gnome;kde;gtk;` line under `[preferred]` in the user's
  `portals.conf`, unless the user already chose one). The notification backend is the same thing for one
  more interface: `org.freedesktop.impl.portal.Notification` is added to the `.portal` file's
  `Interfaces` and gets its own `[preferred]` line, so GNOME's or Phosh's backend keeps everything else.
  As the backend, droidc gets each `AddNotification` with the app id, sends it to Android, and re-posts
  it to the shell over `org.freedesktop.Notifications` with the app's `desktop-entry` hint, so the guest
  desktop still shows it. droidc is the client of that re-post, so it receives the shell's
  `ActionInvoked`, and as the backend it emits `ActionInvoked` back to the app, so buttons work from
  both sides. The monitor skips droidc's own re-posts (by sender), so nothing reaches Android twice.
  Flatpak apps use the portal already. Unsandboxed `GApplication`s use it only with `GIO_USE_PORTALS=1`
  (see What the platforms offer), which changes other GIO behaviour too, so that is an open engineering
  question (11). A plain fd.o `Notify` (`notify-send`, libnotify) in a desktop session still can't get its
  actions run; that part of #65 stays open.
- `org.gtk.Notifications` as a server is the reverse of the parsing `notifications.rs` already does: the
  same `GNotification` to `notify` mapping, and actions run the same way.

The guest `droidc` also grows `droidc notify`, a client of that standard interface with `notify-send`'s
options (`-u`, `-c`, `-a`, `-i`, `-h`, `-r`/`--replace-id`, `-p`/`--print-id`, `-A`, `-t`, `-e`), for
images that ship no libnotify. It speaks `org.freedesktop.Notifications` like any other client, so it
works the same under GNOME, Phosh or host-link.

### 2. Transport

Nothing new: guest session bus (the image's `dbus-daemon`, or `dbus-broker` behind droidc's own
launcher, both of which support `BecomeMonitor`), then host-link, then its stdio as JSON lines, then
Selkie's `GuestLink`. The broker policy already lets the session's one uid own and monitor anything.
Terminal escape sequences never cross the guest at all: Selkie's own terminal emulator reads them (see
section 7).

Lines stay backward compatible: new fields are optional, and both sides keep skipping what they don't
know. host-link adds a `capabilities` list to its `ready` line (`["notify-progress", "notify-server",
…]`) so Selkie knows which fields to expect from an older guest droidc.

**Guest to host, `notify`, new optional fields:**

| Field | Type | From |
| --- | --- | --- |
| `origin` | `desktop` or `console` | which side produced it |
| `progress` | `{ "value": 0–100 or null, "state": "normal" \| "error" \| "paused" }` | `value` hint, LauncherEntry, units |
| `ongoing` | bool | `resident`, LauncherEntry while visible, running units |
| `started_at` | Unix ms | first sighting of a job, for the chronometer |
| `timeout_ms` | int | `expire_timeout` > 0 |
| `transient` | bool | `transient` hint, portal `transient` |
| `silent` | bool | `suppress-sound`, portal sound `silent`, or the app's GNOME `show-banners` or `enable-sound-alerts` off |
| `lock_screen` | `show` \| `hide-content` \| `hide` | the guest's GNOME settings and portal `display-hint`, combined (section 8) |
| `show_as_new` | bool | portal `show-as-new` (alert again on update) |
| `body_markup` | bool | `body-markup` / `markup-body`; body is then a reduced subset, see Privacy |
| `image` | `{ "path": … }` | `image-path`, or `image-data` / icon bytes written by host-link to `$XDG_RUNTIME_DIR/droidc/notifications/<key>.png` |
| `number` | int | LauncherEntry `count` |
| `reply_placeholder` | string | `x-kde-reply-placeholder-text` |
| `job` | `{ "source": "app" \| "unit" \| "bootc", "user_initiated": bool }` | see section 6 |

**Host to guest:** `notification-closed` gains `reason` (`dismissed`, `expired`, `app`).
`notification-action` is unchanged (`key`, optional `action`, optional `text`).

**Keys:** `fdo:<id>`, `gtk:<app id>/<id>` (as today), plus `tag:<app>/<stack tag>` when a client sets
`x-dunst-stack-tag` or `x-canonical-private-synchronous` (so a script that never keeps the id still
updates one notification), `launcher:<app id>`, `unit:<unit name>`, and `portal:<app id>/<id>` for
notifications droidc gets as the portal backend. Selkie scopes all of them by container as it does
today.

**The guest's notification settings** (What the platforms offer) are applied in droidc, because that is
where they live:

- host-link reads the global keys and the app's per-app keys through the same `gsettings`-compatible
  program it already uses for Do Not Disturb, and follows changes with `gsettings monitor`. The app is
  found by GNOME Shell's id rule. droidc never creates a per-app entry; an app with none gets the
  schema defaults, and a guest with no GNOME schema at all (some console images) gets the same defaults.
- An app whose `enable` is false is not sent to Android, as GNOME doesn't show it either.
- The app's `show-banners` or `enable-sound-alerts` turned off sets `silent`. The global
  `show-banners` is the exception: droidc turns it off itself for Android's Do Not Disturb, so it
  only counts while droidc hasn't changed it. droidc should also put back the user's own value when Do
  Not Disturb ends; today it always sets `true`.
- `lock_screen` is the most private of what the global and per-app keys say and what the
  notification's portal `display-hint` asks for (section 8).
- `force-expanded` is ignored; Android expands on its own.

### 3. Field mapping

| freedesktop / portal | Android |
| --- | --- |
| `summary` / `title` | `setContentTitle` (cut at 256 characters) |
| `body` / `markup-body` | `setContentText` + `BigTextStyle`; markup reduced to `<b>`, `<i>`, `<u>` as spans; `<a>` keeps its text, drops the link; `<img>` dropped (cut at 4096 characters) |
| `app_name`, `desktop-entry`, portal app id | per-app channel (section 4); `setSubText` = app name · container |
| `app_icon`, `image-path`, `image-data`, portal `icon` | large icon (bounded decode, ≤ 512 px, ≤ 2 MB file); the small icon stays Selkie's monochrome mark (Selkie #134) |
| `urgency` 0 / 1 / 2, portal `priority` | channel: app's default channel with `setSilent(true)` for low; default channel for normal; app's urgent channel for high and urgent |
| `category` | `setCategory` (existing table, plus `call.*` → `CATEGORY_CALL`, `alarm.*` → `CATEGORY_ALARM`, `os.battery.low` → `CATEGORY_SYSTEM`, `browser.web-notification` → none) |
| `replaces_id`, stack tag, portal id reused | same tag on Android: an update, with `setOnlyAlertOnce(true)` unless `show_as_new` |
| `expire_timeout` > 0 | `setTimeoutAfter(ms)` |
| `expire_timeout` 0 or -1 | stays until dismissed or withdrawn |
| `transient` | `setTimeoutAfter(10 s)` unless a shorter timeout is set; never on the lock screen |
| `resident` | `setAutoCancel(false)`: a button press doesn't take it down |
| `suppress-sound`, portal sound `silent` | `setSilent(true)` |
| `sound-name`, `sound-file`, portal sound fd | ignored: the channel's sound applies (the user owns it) |
| `actions` (fd.o, pairs of key and label) | buttons, first three that aren't `default`; `default` → the content intent. Runnable when droidc is the server or #65 is done; until then left off, as today |
| portal `buttons` with `purpose` `im.reply-with-text`, KDE `inline-reply` | `RemoteInput` with `SEMANTIC_ACTION_REPLY`; text back as `notification-action` `text` |
| portal `call.accept` / `call.decline` | plain buttons for now (no `CallStyle` from the guest, see Privacy) |
| portal `display-hint` `hide-on-lock-screen` | `VISIBILITY_SECRET` |
| portal `display-hint` `hide-content-on-lock-screen` | `VISIBILITY_PRIVATE` with a public version |
| `value` hint, LauncherEntry `progress` | progress (section 6) |
| LauncherEntry `count` | `setNumber` on the app's newest notification (launcher badges) |
| `x`, `y`, `action-icons` | ignored |

### 4. Per-app channels

Today all guest notifications share three channels, so muting one noisy guest app mutes them all.
Android's answer is a channel per source, which is also what users expect in Settings.

- One **channel group per container**: "Linux apps · <container>" (the container name is part of the
  badge Selkie #134 asks for).
- Per guest app, two channels: `guest/<container>/<app id>` at `IMPORTANCE_DEFAULT` and
  `guest/<container>/<app id>/urgent` at `IMPORTANCE_HIGH`, named from the app's `.desktop` `Name`
  (`droidc apps --json` already reads it) with "Urgent" appended for the second. Made on the app's first
  notification, not up front.
- Apps with no usable id (an fd.o `Notify` with no `desktop-entry` and an `app_name` that matches no
  desktop file) fall back to a per-container "Other Linux apps" pair.
- Jobs (section 6) get their own per-container channel, "Running tasks · <container>", at
  `IMPORTANCE_LOW` (no sound, still eligible for promotion: only `MIN` is excluded).
- Channels are deleted only when the app is uninstalled from the deployment or the container is removed,
  since Android shows deleted channels as a count in the app's settings. The three old shared channels
  are kept as the fallback until a release later, then deleted.
- Selkie never changes a channel's importance or sound after creating it; the user owns them.

### 5. Seeing it twice: when the desktop or the terminal is on screen

When the guest desktop is on screen, GNOME or Phosh shows its own banner. Android showing a heads-up
banner on top of it, with sound, is noise.

- Selkie knows when a container's desktop is visible: `DesktopScreen` resumed, its `Surface` exists, and
  the screen is on. Same for a terminal tab.
- While the notification's container desktop is visible, Selkie posts it with `setSilent(true)` (no
  heads-up, sound or vibration), so it is still in the shade and on the watch later. While it isn't
  visible, it alerts normally. Live Updates are posted either way: the status bar chip is not a second
  banner.
- A terminal sequence from the tab on screen is shown silently the same way; kitty's `o=unfocused` and
  `o=invisible` are honoured literally (not posted at all while the tab is on screen).
- Dismissing in one place dismisses in the other: Android dismissal → `notification-closed` (exists);
  guest dismissal → `NotificationClosed` reason 2 for fd.o (seen by the monitor today, by the server in
  console sessions, by droidc as the portal backend for portal notifications). The `GNotification` gap
  for apps that don't go through the portal (GNOME sends nothing on the bus when one is closed in its
  list) stays a known gap.

### 6. What becomes a Live Update

Google's rules decide most of this, and every guest app shares Selkie's one permission: a guest that
spams Live Updates makes the user turn them off for Selkie as a whole. So promotion is **narrow, and
opt-in per app for guest apps**.

**Promoted (when `canPostPromotedNotifications()` and Android 16+):**

1. **Selkie's own operations**: install, upgrade, switch and rollback, started by the user, from the
   droidc progress events Selkie already reads. `ProgressStyle` with one **segment per phase**
   (download, unpack, deploy) and a point at each phase boundary; the chip shows the percentage
   (`setShortCriticalText("42%")`). A failed operation ends as a plain notification with the error.
   This includes an in-guest `bootc upgrade`, `ujust update` or the System Update app, once #84's bootc
   shim hands those to the host: the user asked for it, it has a start and an end, and it is the same
   host operation. Background update checks (Selkie #137) are **not** promoted.
2. **Terminal jobs** that report progress with `OSC 9;4` while their tab isn't on screen. The chip
   shows the percentage, or the chronometer when indeterminate.
3. **systemd user units the image or the user marks** with `X-Droidc-LiveUpdate=true` in the
   `[Unit]` section (systemd ignores `X-` keys by design). While such a unit is `activating` or
   `active` and not yet done, it shows as a job: description as title, `StatusText` (from `sd_notify
   STATUS=`) as text, chronometer from its start, indeterminate progress. Units of `Type=oneshot` end it
   when they exit. Read from `org.freedesktop.systemd1` (the image's `systemd --user`, or the rookery
   stand-in once it serves `systemd1`, #129).
4. **Guest app progress** (`value` hint, LauncherEntry `progress-visible`) only for apps the user has
   turned on, one app at a time (decided, following GNOME's per-app model). Selkie's settings get a
   "Live Updates from Linux apps" page laid out like GNOME Settings' per-app notification list: one
   switch per app that has sent progress, grouped by container, **all off by default**. No GNOME or XDG
   setting covers promotion, so this switch is Selkie's own and lives on the Android side; nothing is
   added to the guest's schemas. An app whose GNOME `enable` is off never gets this far, and Android's
   own Live Updates switch for Selkie (`Settings.ACTION_MANAGE_APP_PROMOTED_NOTIFICATIONS`) turns all of
   it off. Apps that stay off get the same progress as an ordinary ongoing `ProgressStyle` notification
   in the "Running tasks" channel, not promoted.

**Never promoted:** chat and email (`im.*`, `email.*`), alerts, calendar reminders, anything without
progress or an end, the "N sessions running" foreground notification (ambient), calls (until there is a
trust level for it, see Privacy).

**Rules for every promoted notification:**

- At most two promoted per container and three in total; the rest are plain ongoing notifications.
  Oldest promoted keeps its place.
- If the user dismisses or demotes a Live Update (its delete intent), that job is not promoted again;
  later updates go to the plain notification only.
- When the job ends (100 %, `OSC 9;4;0`, unit inactive, LauncherEntry hides progress), the Live Update is
  replaced by a plain, auto-cancelling "done" or "failed" notification with a 10-minute timeout, or
  removed if the source also withdraws it.
- Below Android 16, the same jobs are ordinary ongoing notifications with
  `NotificationCompat.setProgress`.

### 7. Console sessions without a compositor

Two paths, both standard:

1. **The bus** (section 1): in a container with no desktop running, host-link is the server, so
   `notify-send`, `droidc notify`, `GNotification` and scripts work unchanged and reach Android.
2. **The terminal** (Selkie's tabs). Selkie's emulator learns to read:
   - `OSC 9 ; text` and `OSC 777 ; notify ; title ; body` as notifications from that tab;
   - `OSC 99` (kitty) with its id (so updates replace), urgency, title and body, and its `o=` occasion;
   - `OSC 9 ; 4 ; st ; pr` as the tab's progress (section 6);
   - `OSC 133 ; C` and `OSC 133 ; D ; exit` to time commands: when a command that ran at least
     **30 seconds** ends while its tab isn't on screen, a plain "Command finished" (or "failed, exit N")
     notification names the tab and the command line, if known.
   Notifications from a tab use the per-container "Terminal" channel, tap opens that tab, and they are
   never promoted except for `OSC 9;4` progress.

   Termux's emulator 0.118.3 drops unknown OSC codes and has no client hook for them. Decided: fork
   `termux/termux-app` into the droidc-dev org as `droidc-dev/termux-app`, add
   `TerminalSessionClient.onOsc(code, payload)` there, tag it, and have Selkie depend on the fork's
   `terminal-emulator` and `terminal-view` through JitPack
   (`com.github.droidc-dev.termux-app:terminal-emulator:<tag>`, the same scheme as today's
   `com.github.termux.termux-app` coordinates). No Termux code is vendored into Selkie. Offering the
   hook upstream stays possible later. The fork doesn't exist yet. Sequences reach the emulator through
   tmux only with `allow-passthrough on`; that's tmux's to configure, not Selkie's.

   For shells without native `OSC 133` (bash, zsh), droidc can ship a profile script in the shim image,
   `/etc/profile.d/droidc-shell-integration.sh`, that emits `OSC 133` only when
   `TERM_PROGRAM=Selkie` (which Selkie sets, the convention other terminals use). fish 4 emits it
   itself.

### 8. Privacy and the lock screen

Guest text is unvetted, and the lock screen is visible to anyone holding the device.

- **Default (decided): content hidden.** This is also GNOME's own default (`details-in-lock-screen`
  is false), so Selkie follows the guest's settings rather than adding its own:

  | Guest says | Android |
  | --- | --- |
  | global or app `show-in-lock-screen` false, or portal `hide-on-lock-screen` | `VISIBILITY_SECRET` |
  | otherwise, app `details-in-lock-screen` false (the default), or portal `hide-content-on-lock-screen` | `VISIBILITY_PRIVATE` with a public version |
  | otherwise (the user turned details on for that app in GNOME Settings) | `VISIBILITY_PUBLIC` |

  The public version shows only the app's name, the container and "New notification" (or "Running"
  plus progress for jobs, which shows no guest text). Android's own settings apply on top and can only
  make it more private: the channel's lock-screen setting and the system-wide "sensitive
  notifications" switch. An app with no per-app entry, or a guest with no GNOME schema, gets the
  defaults above, so content stays hidden. A `transient` notification never shows on the lock screen.
- **Spoofing:** the small icon is always Selkie's and the sub-text always names the container
  (Selkie #134), so a guest can't pass as Android or another app. No full-screen intents, no
  `CallStyle`, no `setColorized` and no custom views from the guest. These can come back per container
  with the trust levels in droidc #105.
- **Links:** markup links are reduced to their text. A tap only opens Selkie (the desktop or the tab), it
  never opens a URI from the notification.
- **Logs:** notification titles and bodies are never written to logcat or Selkie's logs, at any log
  level; keys and counts only.
- **Images:** decoded with a size bound in Selkie's process, from a path inside the container's guest
  directory only (no `..`, no symlinks out).
- **Do Not Disturb:** unchanged (Android's filter turns GNOME's banners off). Android applies its own
  filter to what Selkie posts, per channel, so nothing more is needed.

### 9. Rate limits

All guest apps share Selkie's budget of about 5 posts a second and 50 active notifications (cited,
AOSP), so the limit is enforced before Android drops anything silently.

- **droidc:** coalesce updates per key and send at most one `notify` per key per second (the last one
  wins; a state change such as done or error always goes at once). Progress only goes when it moved by at
  least 1 %.
- **Selkie:** a token bucket of 4 posts a second across all containers, leaving room for Selkie's own;
  updates to an existing key are queued and coalesced, new ones wait. More than 10 new notifications
  from one app in a minute collapse into one summary notification per app ("N more from App") until the
  minute passes.
- **Active cap:** at most 40 guest notifications on Android at once (10 left for Selkie's own); past
  that the oldest low and normal ones are cancelled on Android only (they stay in the guest's list).
- **Live Updates:** at most one update a second per promoted notification (Android 16 does not publish a
  number; this keeps the chip stable).

### 10. Form factors

In Kepler's order of priority.

- **Tablet / Googlebook:** the main target. The desktop is often on screen, so section 5 matters most.
  The chip sits in the status bar; on a large screen with the taskbar, tapping a Live Update returns to
  the desktop.
- **Phone (Phosh):** same as the tablet, plus Phosh's own lock-screen list. Check on the Razr whether
  Phosh owns `org.gtk.Notifications`; if not, fd.o actions (#65) are what makes buttons work there.
- **TV:** Google TV barely shows notifications. Post nothing for ordinary notifications; show Selkie
  operations in its own UI. Revisit if a TV build happens.
- **XR:** Android XR shows the normal shade; nothing special beyond the tablet.
- **Watch:** Wear OS bridges ordinary notifications (and replies) already; some watches bridge Live
  Updates. Progress-only updates for non-promoted jobs use `setLocalOnly(true)` so the watch doesn't
  buzz on each step. Selkie's own watch app could show running jobs next to the containers it lists
  (an ongoing activity on the watch); that is a follow-up, not part of this.
- **Automotive (AAOS):** while `CarDriving` says driving, guest notifications post silently with no
  heads-up except Selkie's own operations, and Selkie hides their content (its existing driving screen
  rule). Parked, as the tablet.
- **Android Auto:** only `MessagingStyle` notifications with reply and mark-as-read show in the car.
  That is Selkie #100's design (guest chat messages read aloud), built on the inline-reply path here;
  Live Updates don't appear in Auto.

## Test plan

**droidc unit tests** (`notifications.rs`, new `notify_server.rs`, no bus):

- `Notify` hints → `notify` fields: `value`, stack tags, `transient`, `resident`, `expire_timeout`,
  `suppress-sound`, `image-data` written to a file, markup reduction.
- Portal `display-hint`, `markup-body`, `buttons` purposes and v2 icon forms through
  `org.gtk.Notifications` as GNOME's portal backend forwards them.
- Coalescing: 100 updates in a second on one key give at most 2 lines; a state change is never held.
- LauncherEntry signal → `launcher:` key with progress and count; hidden progress → close.
- `X-Droidc-LiveUpdate` read from a unit's `FragmentPath`; `StatusText` changes become updates.

**droidc integration tests** (`tests/ci-integration.sh`, a private `dbus-daemon` and `dbus-broker`):

- Console mode: host-link takes `org.freedesktop.Notifications`; `notify-send -A ok=OK -p` shows a
  `notify` line; a host `notification-action` makes `notify-send --wait` print `ok`; a reply produces
  `NotificationReplied`; a host `notification-closed` emits `NotificationClosed` reason 2.
- Hand-over: a second owner asking with `REPLACE` takes the name and host-link keeps mirroring as a
  monitor; `supervise --session` releases it before the shell starts.
- `droidc notify` matches `notify-send` for the options above.

**Selkie unit tests** (JVM, `GuestNotificationTest` style):

- Parsing every new field; mapping table rows (category, visibility, timeout, silent, number).
- Channel ids and names per container and app; fallback channel; no importance change after creation.
- Promotion policy: allowed and refused sources, the 2-per-container and 3-total caps, no re-promotion
  after dismissal, demotion to "done".
- Rate limiter: bucket, coalescing, per-app burst summary, the 40 active cap.
- Terminal OSC parser: `OSC 9` text versus `OSC 9;4`, `777`, `99` with ids and occasions, `133` timing,
  ST and BEL terminators, sequences split across reads.

**Selkie instrumented tests** (emulator, API 36 image):

- A Selkie operation posts a notification with `hasPromotableCharacteristics()` true and, with the
  permission on, `FLAG_PROMOTED_ONGOING` (`adb shell dumpsys notification --noredact` for the flags).
- End to end with a Monk image: `notify-send` in a terminal shows on Android; tapping a button reaches
  `notify-send --wait`; `printf '\e]9;4;1;50\e\\'` in a background tab shows 50 % progress.
- Desktop visible versus not: the same `notify-send` is silent in one case and alerts in the other.
- Lock screen: with the keyguard up, the public version shows and the body doesn't. Each row of the
  table in section 8, driven by `gsettings set` on the global and per-app keys, gives the expected
  visibility, and Android's channel setting can only lower it.
- Guest settings: an app with `enable` false never reaches Android; `show-banners` or
  `enable-sound-alerts` off posts silently; droidc's own Do Not Disturb change to the global
  `show-banners` is not mistaken for the user's.
- Portal backend: a Flatpak app's notification shows on Android and on the guest desktop once, and a
  button pressed in either place reaches the app as `ActionInvoked`.

**On devices** (Kepler's): Tab S11 with Harbor (GNOME), Razr with Hooded (Phosh), a Wear OS watch paired
to the phone. Check the chip, the lock screen, a reply from the watch, and a `bootc upgrade` from the
guest once #84 is in.

## Order of work

1. Selkie: Live Updates for its own operations (no guest change; proves the permission, chip and
   `ProgressStyle` on the Tab S11).
2. Selkie: lock-screen privacy defaults and per-app channels (changes what every user sees, so early).
3. droidc: the new `notify` fields and coalescing; Selkie: the rate limiter and the visible-desktop
   rule.
4. droidc: host-link as the server in console sessions, and `droidc notify`.
5. Selkie: terminal OSC sequences, after the hook lands in `droidc-dev/termux-app`.
6. droidc: the notification portal backend for desktop sessions (droidc #217).
7. Guest jobs: progress from apps, LauncherEntry and marked units, with the per-app Live Update
   switches.
8. Watch and car follow-ups.

Issues: droidc #211 (console-session server), #217 (notification portal backend), #212 (new `notify`
fields and coalescing), #213 (`droidc notify`), #214 (LauncherEntry), #215 (marked units), #216 (`OSC
133` shell integration), and #65 (fd.o actions in desktop sessions); Selkie #217 (operations as Live
Updates), #218 (lock screen), #219 (per-app channels), #220 (rate limits), #221 (silent while visible),
#222 (terminal sequences), #223 (job progress and promotion policy), #224 (watch, car and TV).

## Decisions

Kepler's calls on the four questions this draft asked, 2026-11-29:

1. **Lock screen default: content hidden.** Following the guest's GNOME settings, whose own default is
   the same (section 8).
2. **Live Updates from desktop apps: per app, off by default,** following GNOME's per-app model
   (section 6). On by default for Selkie's own operations, terminal progress and marked units.
3. **Desktop notifications in desktop sessions (#65): the portal route.** droidc is the notification
   portal backend, next to its file chooser backend (section 1, droidc #217).
4. **Terminal emulator hook: a fork in the droidc-dev org,** `droidc-dev/termux-app`, which Selkie
   depends on (section 7). Not created yet.

## Open questions

Engineering questions, to settle while building:

5. Whether promotion needs `targetSdk = 36`. Selkie targets 35; the docs don't say.
6. Which `androidx.core` release ships `NotificationCompat.ProgressStyle`, and the exact names of its
   indeterminate and start/end icon setters (only the platform class is confirmed for Android 16).
7. Which GNOME apps in Harbor and Bluefin send LauncherEntry progress, and whether Phosh owns
   `org.gtk.Notifications`.
8. Whether `StatusText` alone is enough for units, or a unit should be able to report a percentage
   (systemd's `sd_notify` reserves `X_` names for this, but systemd doesn't expose them on the bus, so
   droidc would need its own notify socket, which only the rookery stand-in can give it).
9. The 30-second threshold for "command finished" and whether to offer a per-tab switch.
10. Phosh: whether it honours GNOME's global and per-app lock-screen and banner keys, and what its own
    `sm.puri.phosh` notification keys are (its source couldn't be read for this draft).
11. Whether to set `GIO_USE_PORTALS=1` in the session so unsandboxed `GApplication`s reach droidc's
    portal backend, given that it also moves other GIO calls to portals.

## Sources

- Android: [Create a Live Update notification](https://developer.android.com/develop/ui/views/notifications/live-update),
  [Progress-centric notifications](https://developer.android.com/about/versions/16/features/progress-centric-notifications),
  [`Notification.ProgressStyle`](https://developer.android.com/reference/android/app/Notification.ProgressStyle),
  [`NotificationCompat.ProgressStyle`](https://developer.android.com/reference/androidx/core/app/NotificationCompat.ProgressStyle).
- freedesktop: [Desktop Notifications Specification 1.3](https://specifications.freedesktop.org/notification/latest/),
  [hints](https://specifications.freedesktop.org/notification/latest/hints.html),
  [protocol](https://specifications.freedesktop.org/notification/latest/protocol.html).
- Portal: [`org.freedesktop.portal.Notification`](https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.Notification.html),
  and `data/org.freedesktop.portal.Notification.xml` and `org.freedesktop.impl.portal.Notification.xml`
  in xdg-desktop-portal's repository.
- GNOME: `schemas/org.gnome.desktop.notifications.gschema.xml.in` in gsettings-desktop-schemas and
  `js/ui/messageTray.js` in gnome-shell (main branches, read 2026-11-29).
- GLib: `gio/gnotificationbackend.c`, `gio/gportalnotificationbackend.c`, `gio/gportalsupport.c`.
- AOSP `NotificationManagerService` for the per-package limits (cited, constants to re-check on the
  Android 16 branch).
