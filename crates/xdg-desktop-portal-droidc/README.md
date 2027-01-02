# xdg-desktop-portal-droidc

An [xdg-desktop-portal](https://flatpak.github.io/xdg-desktop-portal/) backend for Linux apps on Android.
Where a desktop's backend draws its own dialogs, this one hands each question to the Android app beside it:
the document picker, the print screen, "may this app use the camera?".

It is a library. An Android app's Linux side implements `Host`: it lists what it can do, takes requests and
gives answers. The crate does the rest.

| Portal | What the host does |
|---|---|
| FileChooser | Shows the document picker, and puts the files in a directory both sides reach |
| Documents | Nothing: files are handed to Flatpak apps without FUSE |
| Wallpaper, Print | Takes one file |
| Notification | Shows it, and says which button was pressed |
| ScreenCast | Asks, and brings up a PipeWire node |
| Settings | Says how it looks: dark mode, accent, contrast, animations, text size |
| Inhibit | Keeps its screen on, and says when it is locked |
| Access | Asks whether an app may have the camera, the location or the wallpaper |
| AppChooser | Asks which app opens something |

`Registration` writes the `.portal` file and the `portals.conf` lines. Access, AppChooser, Settings and
ScreenCast are to a desktop's own backend where the image has one.

droidc's `portal_host.rs` is the first host. Its requests are lines to
[Selkie](https://github.com/droidc-dev/Selkie), described in `docs/android-integration.md`. The design, and
what comes next, is in `docs/design/android-portal.md`.
