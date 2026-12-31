# What the portal frontend does with no desktop's backend

Evidence for [`docs/design/android-portal.md`](../../design/android-portal.md). `./run.sh` builds an
Ubuntu 26.04 guest with the upstream `xdg-desktop-portal` and no desktop's backend, puts a mock backend on
the session bus and prints what happens. It needs docker and about ten seconds after the build. Nothing
here runs Android, proot or droidc.

Run on x86-64 on 2026-12-31, with xdg-desktop-portal 1.21.1, GTK 4.22.4 and GLib 2.88.0:

| Backend interfaces | Portals the frontend offers beyond the seven it always does |
|---|---|
| none | none |
| FileChooser, Wallpaper, Print, ScreenCast (what droidc serves) | FileChooser, Print, ScreenCast |
| the same and Access | also Wallpaper, Camera and Location |
| AppChooser | OpenURI |
| Access, AppChooser and Background | OpenURI, Background, Camera, Location |

The seven are GameMode, MemoryMonitor, NetworkMonitor, PowerProfileMonitor, ProxyResolver, Realtime
and Trash. `Registry` is the frontend's own, and `WebExtensions` isn't in the upstream release (it looks
like Ubuntu's patch).

- The camera portal asks through `Access` once. With `yes` already in the permission store for the caller's
  app ID (empty here), it doesn't ask.
- GTK used the FileChooser portal with nothing set to make it. The backend was told the app's ID only when a
  desktop file of that name was installed, and an empty string otherwise.
- With the frontend gone and a mock serving `org.freedesktop.portal.FileChooser` itself, GTK ignored it
  until the name was activatable. It then registered its ID, asked, and took the answer. It ignored the
  same answer when the signal was broadcast rather than sent to it.
- The frontend and the permission store with every library they load are 12.8 MB, and started from
  that bundle on Alpine, which has musl and no portal.
