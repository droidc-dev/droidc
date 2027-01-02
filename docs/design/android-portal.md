# A portal of its own: `xdg-desktop-portal-droidc`

Design note, 2026-12-31. Status: **accepted**. Kepler chose all three picks below the same day. Nothing here is
built yet, and no code has moved: the work is tracked in #412.

The question, in Kepler's words: "Should we formalize/generalize an xdg-portal-droidc like we did for
rookery? I'd love for it to be as feature rich as possible for Linux apps running directly on Android
with droidc. I can see it being valuable for repacking Flatpaks and AppImages as Android APKs."

Evidence is labelled: **tested** (run for this note, see
[`docs/spikes/portal-frontend`](../spikes/portal-frontend/README.md)), **read** (in the source of droidc or
Selkie at a7e671f and 0cc7a52, xdg-desktop-portal at 383383e, GTK, GLib, Qt or Electron), **cited** (a
document says so) or **inferred**. Nothing was tried on a device.

Guiding rule, in Kepler's words: "We should adhere to existing Linux standards wherever possible, like XDG
and LSB".

## Recommendation

Yes. Build it as a portal **backend** and keep upstream's `xdg-desktop-portal` as the frontend, carried
along where an image has none.

1. Before any split, serve two small interfaces, `Access` and `AppChooser`. Without them the frontend
   hides the camera, location, wallpaper and link portals in an image with no desktop's backend (tested),
   as an APK's base image will usually be, even though droidc and Selkie already do that work.
2. Move the portal code into its own crate in this workspace, behind a `Host` trait, then to its own
   repository, as rookery went.
3. Move the Android half out of Selkie as well. The APK of a repackaged app needs that Kotlin code just as
   much, and today only Selkie has it.

## Decisions

Made by Kepler on 2026-12-31.

| | Decision | Chosen | Considered |
|---|---|---|---|
| 1 | Frontend | Ship upstream's with an image that lacks it: 12.8 MB, no code of ours | Serve `org.freedesktop.portal.*` ourselves: smaller, but a second implementation of a security boundary to keep up with upstream |
| 2 | Where it lives | A crate here first, its own repository once the `Host` trait has settled, with the Kotlin half beside it | Its own repository from the first commit, or a crate here for good |
| 3 | Name | `xdg-desktop-portal-droidc` | `xdg-desktop-portal-android`, or a seal name (see [Name](#name)) |

## What an app needs to reach Android

```
app ──org.freedesktop.portal.*──▶ xdg-desktop-portal ──org.freedesktop.impl.portal.*──▶ backend ──▶ Android half
                                  (upstream's frontend)                                  (droidc)     (Selkie, or the APK)
                                        │
                                        └── NetworkManager, GeoClue, PipeWire, ... (droidc's stand-ins)
```

The frontend offers a portal only if something can answer it. Some it answers from system services, which
droidc already stands in for. The rest need a backend interface. Where the image has a desktop's own backend
(GNOME's, KDE's, GTK's), that gives them, in a session and, since #405, to an app opened on its own (read).
Where it has none, as an image made for one app won't, there is only droidc's.

**Two gates** (tested, except Screenshot, which is read). droidc serves FileChooser, Wallpaper, Print and
ScreenCast. With only those, the frontend offers FileChooser, Print and ScreenCast. An app opened on its own
didn't even get ScreenCast: the frontend looks for a preference or a matching desktop name, and it had neither
(tested while building step 1, which adds the preference).

- `Access` is the "may this app ...?" question. The frontend leaves out **Camera, Location, Wallpaper,
  Background and Screenshot** when no backend has it.
- `AppChooser` is "which app opens this?". **OpenURI** is left out without it, so links from a Flatpak
  have nowhere to go.

GNOME's, KDE's and GTK's backends all have both (read), which is why this hasn't shown in desktop images. An
app on its own there should get GTK's or KDE's question, drawn in the guest. `tests/portals.sh` checks dark mode
and an Open dialog for such an app, and not these two, so that is inferred.

## Every portal

The 31 public interfaces in upstream's `data/` at 383383e (read). `experimental` is upstream's word. What
Android offers is from its documentation or common knowledge of the platform (cited where linked, otherwise
inferred), and wants checking when each is built.

**Working today, through droidc and Selkie**

| Portal | Android | What is there | Missing |
|---|---|---|---|
| FileChooser | Document picker | `file_chooser.rs`, `FilePicker.kt`: open and save | Folders, `SaveFiles` |
| Print | Print screen | `print.rs`, `GuestPrint.kt` | |
| Wallpaper | `WallpaperManager` | `wallpaper.rs`, `GuestWallpaper.kt` | `Access`, without a desktop's backend |
| ScreenCast | [Media projection](https://developer.android.com/media/grow/media-projection), asked every time | `screencast.rs`, `ScreenShare.kt`: the whole screen | One window (#95) |
| NetworkMonitor | `ConnectivityManager` | `network.rs`, as NetworkManager | |
| PowerProfileMonitor | Battery saver | `power_profiles.rs` | |
| MemoryMonitor | `ActivityManager` | `memory.rs`, as low-memory-monitor | |
| Documents | None needed | `documents.rs`, without FUSE | One app per document, no folders |
| Trash | None needed | The frontend does it in the guest's own files | |

**Partly there**

| Portal | Android | What is there | Missing |
|---|---|---|---|
| OpenURI | `ACTION_VIEW` | `open.rs`, for links | `AppChooser`; files, which need a content URI |
| Camera | Camera2 | `camera_in.rs`, `GuestCamera.kt` | `Access`; front and back as two cameras (#93) |
| Location | `LocationManager` | `geoclue.rs`, as GeoClue (#79) | `Access` |
| Settings | Night mode, accent, contrast | GSettings writes that a desktop's backend reads back, and `settings.rs` for an image without one | |
| Notification | `NotificationManager` | `notification.rs`; a bus monitor, `notifications.rs`, for apps that ask no portal | |
| Inhibit | Keep the screen on | `awake.rs`, for GNOME's session manager, and `inhibit.rs` | |
| Secret | Keystore | `secrets.rs`, as the Secret Service | The backend: one secret per app, kept the same way |

**Not there, and Android has something for it**

| Portal | Android | Note |
|---|---|---|
| Email | `ACTION_SEND`, with attachments | `mailto:` links work today, attachments don't |
| DynamicLauncher | Pinned shortcuts | Selkie pins shortcuts already |
| Background | Foreground service, start at boot | Needs a visible notification. "Start at login" can only mean "when the phone starts" |
| Screenshot | One media projection frame | Asked every time. Picking a colour needs no capture on [Android 17](https://developer.android.com/blog/posts/the-second-beta-of-android-17) (`ACTION_OPEN_EYE_DROPPER`) |
| Account | None that an app can read | Android's own dialog, prefilled with what the person typed last |
| FileTransfer | Clipboard and drag and drop | Served beside Documents. For files between guest apps (Selkie#241 is the Android side) |
| ProxyResolver | The network's proxy | The frontend asks GLib, which doesn't know Android's |
| Usb | `UsbManager` | The frontend lists devices through udev, which has nothing to say on Android. Waits on #150 |
| GameMode | Game Mode, performance hints | A `com.feralinteractive.GameMode` stand-in. Low value |
| Realtime | Thread priority only | A RealtimeKit stand-in could raise priority. Real-time scheduling is refused to apps |

**Android can't, or hardly**

| Portal | Why |
|---|---|
| GlobalShortcuts | An app gets no keys while another is in front, short of an accessibility service |
| RemoteDesktop, InputCapture | An app can't send input to other apps or take the pointer from the system. Inside a guest desktop, that desktop's own backend serves both for its own windows |
| Clipboard | Exists only for sessions of the two above. The ordinary clipboard is the compositor's |
| Credential (experimental) | Android ties a passkey to the app's signature and the site's list of apps, so it would serve an APK's own site and nothing else |

An interface Android can't back must stay out of `droidc.portal`. Apps check what is offered and fall back,
and one that is offered and always fails is worse than none.

## The frontend: carry upstream's

**AppImages don't bring one** (inferred). The frontend is a D-Bus service that the session starts from a
system directory, which an AppImage has no way to install. The AppImage project's list of libraries to leave to
the host includes PipeWire's, the portal's other half (read). I didn't unpack a sample of AppImages to count.

**But something has to be under an AppImage anyway.** It expects a distribution's glibc, fonts and graphics
libraries, so its APK carries a base image, and that image can hold the frontend as a package. The same goes
for a Flatpak, which needs Flatpak around it. Only a plain image that someone else built can lack one.

**For those, a bundle works** (tested). The frontend and the permission store with every library they load are
19 libraries and 12.8 MB, before compression. Started through the bundle's own loader, they ran on Alpine,
which has musl and no portal. droidc can bind that directory in as it does its shims. The camera also needs
PipeWire's plugins and configuration, which weren't in the test.

Done in step 5: `bundles/portal` builds it from Ubuntu's packages as they were on the day of the pinned base
image, with the licences and a list of the sources, 4.4 MB packed. The host binds it at
`/usr/lib/droidc/portal.tar.zst`, and droidc offers it to the session bus only where the image has no frontend
(`portal_bundle.rs`). It is unpacked to the user's cache the first time an app asks for a portal. The image
still has to bring a `dbus-daemon` or `dbus-broker`. A notification's picture is left out with it, as the
frontend's check of pictures isn't in the bundle.

Compared with serving `org.freedesktop.portal.*` ourselves:

| | Upstream's frontend | Ours |
|---|---|---|
| Size | 12.8 MB, less where the image has GLib | Almost nothing |
| Code | None | About 29,000 lines of C to match for everything (read), a few thousand for one app's needs |
| Who is calling | Flatpak's metadata, the systemd unit, or the app's own `Register` call | The same three, written again. In a one-app APK the question goes away |
| Permissions | The permission store, and `Access` | Ours to write |
| Documents | Used if there, only a warning if not (tested on 1.21.1) | The same |
| New portals | Arrive with the package | Chased by hand |
| Bugs at the trust boundary | Upstream's | Ours |

Serving directly does work: GTK took a file from a mock that owned the name (tested). It is worth keeping in
mind for one case, a watch or TV APK where 12.8 MB matters, and the backend's code would carry over. I
wouldn't start there.

Three things the tests showed that either way must respect:

- GTK looks for the portal in the bus's list of **activatable** names. A frontend that is only running is
  ignored, so a service file has to be there.
- An unsandboxed app has an app ID only when a **desktop file of that name** is installed and its program
  exists. A packager has to install the AppImage's desktop file into the image.
- The frontend started without a document portal. The note in `documents.rs` that it won't is out of date
  for 1.21.1, and 1.20.3's source agrees.

## How each kind of app gets there

| App | Uses portals | What the launcher does |
|---|---|---|
| Flatpak | Always | Nothing. droidc already makes its identity readable (#344) |
| GTK 4.18 and later | By default, when the portal is there (tested on 4.22) | Nothing. Older GTK 4 needs `GDK_DEBUG=portals` |
| GTK 3 | When told | `GTK_USE_PORTAL=1` |
| GLib (network, memory, proxy, notifications) | In a sandbox, or when told | `GIO_USE_PORTALS=1` |
| Qt | In Flatpak and Snap, or when told | `QT_QPA_PLATFORMTHEME=xdgdesktopportal`, if the app ships that plugin |
| Electron, Chromium | File dialogs, when the portal is version 3 or later | Nothing |
| Firefox | When told, outside a sandbox | The `widget.use-xdg-desktop-portal.*` preferences |

The variables are from the toolkits' own sources and notes (read), except Firefox's, which are from memory and
want a test. They belong in the launch environment of an app **on its own**. In a desktop session the desktop's
defaults stay.

An AppImage brings its toolkits, so what it does depends on their age, and the variables reach it because it
inherits them. It also can't mount itself without FUSE, so a packager unpacks it at build time (inferred).

The direct launcher (#388) changes nothing here: it is the same bus and the same frontend. What it does need
is the frontend to read `/proc/PID/root`, which `procshim` answers.

**Choosing the backend.** With `XDG_CURRENT_DESKTOP=droidc`, the frontend reads `droidc-portals.conf`, which
says `default=droidc;gtk`. That is upstream's own way for a desktop to pick its backends (cited,
`portals.conf(5)`). An image made for an APK has it in `/usr/share/xdg-desktop-portal`. In a Selkie container it
has to be in the user's directory, next to the `portals.conf` droidc edits today, because that directory wins
over the system's and the desktop's own file wins within it (tested). In a session nothing changes: droidc is
preferred for what it is preferred for now, and `Access` and `AppChooser` stay the desktop's. Outside one,
`portal_start.rs` names the image's default desktop where GTK's backend is missing (#405), and would name
`droidc` where there is no desktop's backend at all.

## Permissions

Two askers can meet here, the portal and Android, and one question should be enough.

**An APK with one app.** Android's prompt is the only one. The packager puts `yes` in the portal's permission
store for that app, so the frontend doesn't ask (tested for the camera). Android's own prompt then comes when
the camera or the location is first used. The backend ignores the app ID, because the APK *is* the app.

**Selkie, with many.** `Access` becomes Selkie's per-container question (Selkie#133), and Android's prompt
follows if Selkie itself doesn't have the permission yet. The app's name is shown as a hint, since an
unsandboxed app can claim any.

What the code says (read), and the backend must allow for:

- `Access` carries a title, a text and an icon, and no field that says *what* is asked. Only the icon name
  (`camera-web-symbolic`, `find-location-symbolic`) tells the camera from the location. The backend maps those
  names and shows the text as it came for any other.
- A "no" is stored for good, and the frontend won't ask again. If Android's prompt was dismissed rather than
  refused, the backend should answer with an error, which the frontend doesn't store.
- For an unsandboxed app the frontend grants the location without asking. Android's prompt, or Selkie's, is
  then the only one.

**The manifest.** An APK has to declare its permissions at build time. Upstream's main has Flatpaks list the
portals they use (`[Policy entitlement]`, not in a release yet), from which a packager could derive `CAMERA` or
`ACCESS_FINE_LOCATION`. Until apps have that, and for an AppImage, the developer has to say.

## The boundary to Android

Today the backend writes JSON lines to `droidc host-link`'s output and Selkie answers on its input. The portal
lines are a few kinds among about forty, in both directions.

**Another APK should not call Selkie.** It has another uid, Selkie would need an exported service, and the
person would be asked by an app they didn't open. Each APK carries the Android half itself, in its own process,
beside the droidc it bundles. So the thing to share is a **library**, not a service.

That gives two layers:

1. **A `Host` trait in the crate.** Requests (`choose files`, `open`, `print`, `ask access`, ...) with an answer
   or a refusal, cancellation, and a stream of state (appearance, lock). It starts with a list of what the
   host can do, and the backend registers only those interfaces. droidc's host-link is the first
   implementation, with the lines it has now, so **Selkie doesn't change**.
2. **A wire protocol, when a second host exists.** I'd use [Varlink](https://uapi-group.org/specifications/specs/varlink/)
   then: JSON over a Unix socket, now a specification of the Linux userspace API group. It has an interface
   file that is the documentation, errors, introspection, and streamed replies for state. In Kotlin it is a
   socket, a JSON parser and a NUL byte.

| | Kept | Costs |
|---|---|---|
| host-link's lines | Working, and Selkie speaks them | No schema, ids and errors differ per kind |
| D-Bus, peer to peer | A Linux standard, passes file descriptors | A D-Bus library in every APK |
| Varlink | A Linux standard, small, documented by its interface file | One call at a time per connection, so a dialog takes its own |
| Binder (AIDL) | Android's own | Not reachable from the guest without native Android code |

The second layer can wait. Its design will be better with a second caller to test it on.

The Kotlin half is spread through Selkie's `link/`, `camera/` and `screen/`, tied to its service and its trust
levels. It becomes an Android library with no Selkie types: the activities (picker, print, permission) and the
handlers. Trust stays Selkie's, as a check around the library.

## Where the code lives

Done in step 2: `crates/xdg-desktop-portal-droidc`, with droidc's `portal_host.rs` as its first host.

**What moves**: `file_chooser.rs`, `documents.rs`, `wallpaper.rs`, `print.rs`, `screencast.rs` and
`dbus_properties.rs`, about 2,400 lines and their tests. They touch the rest of droidc in few places: the
line sender, the error type, and one PipeWire lookup (read).

**What stays**: `portal_start.rs` and the units, since they are about running systemd in a guest (#305, #399),
the system-bus stand-ins, which serve desktops as much as portals, and `camera_in.rs`, which is a PipeWire
source.

**One repository for both halves.** The Rust crate and the Android library change together, and a test can then
run one against the other. droidc pins the crate by revision as it does rookery, Selkie takes the library, and
Renovate proposes both. Kepler creates the repository.

Why not at once: #405 has just changed this code, #217 will next, and the trait will move while the first new
interfaces land. rookery was a crate here first too, and moved with its history.

**The crate** is a library that droidc links, so nothing new ships in the guest. A small binary for hosts
without droidc can come with the protocol. [`ashpd`](https://github.com/bilelmoussaoui/ashpd) (MIT) has
traits for writing backends, and could replace most of the D-Bus code. It wants zbus 6 and Rust 1.89, where
droidc has zbus 5 (#35) and 1.85, and has no Notification, Inhibit or DynamicLauncher backend (0.13, read). Worth
another look after the zbus bump.

### Name

- **`xdg-desktop-portal-droidc`** is the name. It follows `-gnome`, `-kde` and `-gtk`, a packager will guess it, and
  the backend is `droidc` in people's `portals.conf` already.
- `xdg-desktop-portal-android` says what it is for rather than whose it is, and suits a project that hosts other
  than droidc would use. It also reads as Google's.
- `haulout`, for the place where seals come ashore, would sit well beside rookery. It would need explaining
  everywhere, and the bus name would stay `droidc`.

## Order of work

Each step stands on its own. #412 tracks them. Steps without a ticket get one when they are next.

| | Step | Done when | Tickets |
|---|---|---|---|
| 1 | `Access` and `AppChooser`, for an image with no desktop's backend | The camera, location, wallpaper and links portals exist there | #407, for #93 and #79 |
| 2 | The crate and its `Host` trait, no change in behaviour | droidc's portal tests pass against the crate, with a fake host | #408 |
| 3 | Settings, Notification, Inhibit | A GTK app follows dark mode in an image with no desktop's backend (#405 did the others), and a notification's button works | #409, #217, #410 |
| 4 | Its own repository | droidc pins it | |
| 5 | The frontend bundle | An app in an image without a portal opens Android's picker | #411 |
| 6 | The Android library, out of Selkie | A sample app without Selkie's code answers the picker | Selkie#421 |
| 7 | One AppImage as an APK, by hand | It installs, opens a file and takes a picture on the tablet | #64, #388 |
| 8 | Email, Secret, DynamicLauncher, Background, Account | | |
| 9 | Folders, Screenshot and colours, window sharing, two cameras | | #95, #93 |
| 10 | Usb, proxy, GameMode, Realtime | | #150 |

Step 7 is where the plan meets the goal, and it needs only 1, 5 and 6. If the APK matters more than the desktop,
do 3 and 4 after it.

By form factor (inferred): tablet and phone get all of it. Many TVs have no document picker, so the host leaves
that out of its list and the backend leaves FileChooser out of the portal. XR is like the tablet. A watch wants
notifications and location. A car limits dialogs while driving, which the Android library has to know.

### Tests

On plain Linux in CI, with no Android:

- **The backend against a fake host**, for each request, refusal and cancellation.
- **The real frontend in front of it**: which portals it offers, for the frontends in use (1.18 in Ubuntu 24.04, 1.21
  in 26.04, Fedora's), and a GTK app that opens a file. The spike's `run.sh` is a start on both.
- **An image without a portal**, with the bundle.
- Selkie's emulator job for the Android library. Runtime permissions and camera indicators need a device.

## Not covered

- Whether the frontend's bundle runs under proot and the direct launcher. It was tested in docker only.
- Its size on arm64, which should be close.
- How an APK is built, signed and updated, which is #64.
- Play's rules on an APK that contains a whole userland.
