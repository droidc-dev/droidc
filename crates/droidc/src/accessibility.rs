//! Start the guest image's accessibility bus using standard D-Bus activation.

use std::future::{poll_fn, Future};
use std::os::unix::fs::FileTypeExt;
use std::path::Path;
use std::pin::pin;
use std::task::Poll;
use std::time::Duration;
use zbus::address::transport::{Transport, UnixSocket};
use zbus::{connection::Builder, Address, Connection, Proxy};

const BUS: &str = "org.a11y.Bus";
const PATH: &str = "/org/a11y/bus";
const REGISTRY: &str = "org.a11y.atspi.Registry";
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(3);

/// Accept only filesystem sockets in the given runtime tree. D-Bus also supports transports such
/// as TCP and unixexec. Never connect to those or hand them to the host as a guest bus address.
fn scoped_address(address: &str, directory: &Path) -> Option<Address> {
    if address.contains(';') {
        return None;
    }
    let address: Address = address.parse().ok()?;
    let Transport::Unix(unix) = address.transport() else {
        return None;
    };
    let UnixSocket::File(path) = unix.path() else {
        return None;
    };
    if !path.is_absolute() || !path.starts_with(directory) {
        return None;
    }
    let directory = directory.canonicalize().ok()?;
    let canonical = path.canonicalize().ok()?;
    if !canonical.starts_with(directory) || !canonical.metadata().ok()?.file_type().is_socket() {
        return None;
    }
    Some(address)
}

async fn connect(address: Address) -> Option<Connection> {
    Builder::address(address).ok()?.build().await.ok()
}

/// D-Bus activates the image's launcher on the session bus. GetAddress starts its dedicated bus,
/// and calling its registry activates the image's registry daemon there. The user services own both.
pub(crate) fn enable(runtime: &Path) -> Option<String> {
    // A socket may accept a connection and never finish the D-Bus authentication handshake.
    // Apply one deadline to both handshakes and the requests that follow.
    let mut deadline = pin!(async_io::Timer::after(DISCOVERY_TIMEOUT));
    let mut activation = pin!(activate(runtime));
    async_io::block_on(poll_fn(|cx| {
        if deadline.as_mut().poll(cx).is_ready() {
            return Poll::Ready(None);
        }
        activation.as_mut().poll(cx)
    }))
}

async fn activate(runtime: &Path) -> Option<String> {
    let session = std::env::var("DBUS_SESSION_BUS_ADDRESS").ok()?;
    let session = connect(scoped_address(&session, runtime)?).await?;
    let bus = Proxy::new(&session, BUS, PATH, BUS).await.ok()?;
    let address: String = bus.call("GetAddress", &()).await.ok()?;
    let address = scoped_address(&address, runtime)?;
    let accessibility = connect(address.clone()).await?;
    accessibility
        .call_method(
            Some(REGISTRY),
            "/org/a11y/atspi/registry",
            Some("org.freedesktop.DBus.Peer"),
            "Ping",
            &(),
        )
        .await
        .ok()?;
    Proxy::new(&session, BUS, PATH, "org.a11y.Status")
        .await
        .ok()?
        .set_property("IsEnabled", true)
        .await
        .ok()?;
    Some(address.to_string())
}

/// Host links also run for terminals, and survive desktop restarts. A request only reports a bus
/// while the same graphical session is still live.
pub(crate) fn desktop_address() -> Option<String> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR").filter(|s| !s.is_empty())?;
    let runtime = Path::new(&runtime);
    let session = crate::session_env::live_session(runtime)?;
    let address = enable(runtime)?;
    (crate::session_env::live_session(runtime).as_ref() == Some(&session)).then_some(address)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::{fs::symlink, net::UnixListener};

    #[test]
    fn accepts_only_sockets_inside_the_runtime_directory() {
        let runtime = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let safe = runtime.path().join("bus");
        let unsafe_path = outside.path().join("bus");
        let _safe_socket = UnixListener::bind(&safe).unwrap();
        let _outside_socket = UnixListener::bind(&unsafe_path).unwrap();
        let redirected = runtime.path().join("redirected");
        symlink(&unsafe_path, &redirected).unwrap();
        let regular = runtime.path().join("file");
        std::fs::write(&regular, "").unwrap();

        let addr = format!("unix:path={}", safe.display());
        assert_eq!(
            scoped_address(&addr, runtime.path()).unwrap().to_string(),
            addr
        );
        for addr in [
            format!("unix:path={}", unsafe_path.display()),
            format!("unix:path={}", redirected.display()),
            format!("unix:path={}", regular.display()),
            format!("{addr};unixexec:path=/bin/false"),
            "unix:abstract=/guest".into(),
            "tcp:host=localhost,port=5000".into(),
        ] {
            assert!(scoped_address(&addr, runtime.path()).is_none(), "{addr}");
        }
    }
}
