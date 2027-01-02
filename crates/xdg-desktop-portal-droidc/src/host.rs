//! What the backend needs of the Android app beside it.

use crate::error::Result;
use crate::{
    access, app_chooser, file_chooser, inhibit, notification, print, screencast, settings,
    wallpaper,
};

/// Something a host can do for Linux apps, and the portal interface it stands behind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Feature {
    /// Open and Save dialogs.
    FileChooser,
    Wallpaper,
    Print,
    /// Notifications, whose buttons work from Android too.
    Notification,
    /// The whole screen, shared with an app.
    ScreenCast,
    /// Dark mode, the accent colour and the like ([`crate::Backend::set_appearance`]).
    Settings,
    /// Apps that keep the screen on.
    Inhibit,
    /// "May this app ...?".
    Access,
    /// "Which app opens this?".
    AppChooser,
}

impl Feature {
    pub const ALL: [Feature; 9] = [
        Feature::FileChooser,
        Feature::Wallpaper,
        Feature::Print,
        Feature::Notification,
        Feature::ScreenCast,
        Feature::Settings,
        Feature::Inhibit,
        Feature::Access,
        Feature::AppChooser,
    ];

    /// The backend interface it is served as.
    #[must_use]
    pub fn interface(self) -> &'static str {
        match self {
            Feature::FileChooser => file_chooser::INTERFACE,
            Feature::Wallpaper => wallpaper::INTERFACE,
            Feature::Print => print::INTERFACE,
            Feature::Notification => notification::INTERFACE,
            Feature::ScreenCast => screencast::INTERFACE,
            Feature::Settings => settings::INTERFACE,
            Feature::Inhibit => inhibit::INTERFACE,
            Feature::Access => access::INTERFACE,
            Feature::AppChooser => app_chooser::INTERFACE,
        }
    }

    /// Whether a desktop's own backend does it better, where the image has one: it knows its own desktop,
    /// while Android's picker, printers, wallpaper and notifications are the device's in any image.
    #[must_use]
    pub fn is_fallback(self) -> bool {
        matches!(
            self,
            Feature::ScreenCast
                | Feature::Settings
                | Feature::Inhibit
                | Feature::Access
                | Feature::AppChooser
        )
    }
}

/// Something for the host to do. Those with an `id` wait for an [`Answer`] with the same one.
#[derive(Debug, Clone, PartialEq)]
pub enum Request {
    /// Show the document picker and put what is picked in the request's directory.
    ChooseFiles(file_chooser::Request),
    /// An app finished writing a file saved through the picker: copy it back to the document.
    FileSaved { id: String, path: String },
    /// Set the wallpaper to the image `name` in the files directory's [`wallpaper::DIR`]; `on` is
    /// `background`, `lockscreen` or `both`.
    SetWallpaper { name: String, on: &'static str },
    /// Print the PDF `name` in the files directory's [`print::DIR`].
    Print { name: String, title: String },
    /// Show a notification, or a changed one in its place. What is done with it comes back through
    /// [`crate::Backend::notification_action`] and [`crate::Backend::notification_dismissed`].
    Notify(notification::Notification),
    /// Take the notification down.
    Withdraw { app_id: String, id: String },
    /// Ask the person to share the screen and bring up its PipeWire node ([`Host::screen_node`]), or
    /// stop sharing.
    ShareScreen { on: bool },
    /// An app wants the screen to stay on, or none does any more.
    KeepAwake { on: bool },
    /// Ask the person whether an app may have something.
    Access(access::Request),
    /// Ask the person which app opens something.
    ChooseApp(app_chooser::Request),
}

/// The host's answer to a [`Request`].
#[derive(Debug, Clone, PartialEq)]
pub enum Answer {
    ChooseFiles(file_chooser::Answer),
    Access(access::Answer),
    ChooseApp(app_chooser::Answer),
}

/// The Android app beside the Linux one.
pub trait Host: Send + Sync + 'static {
    /// What it can do. Read once, when the backend is made: only these are offered to apps. An app
    /// waits for an answer without a limit, so leave out what would never be answered.
    fn features(&self) -> Vec<Feature>;

    /// Takes a request and returns at once. Its answer, if it has one, comes back through
    /// [`crate::Backend::answer`]. An error means that there will be none.
    fn request(&self, request: Request) -> Result<()>;

    /// The PipeWire id of the shared screen's node, once it is up. Asked again and again after
    /// [`Request::ShareScreen`], for up to a minute.
    fn screen_node(&self) -> Option<u32> {
        None
    }
}
