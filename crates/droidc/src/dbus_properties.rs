//! `org.freedesktop.DBus.Properties` for droidc's D-Bus stand-ins, including an empty interface name.
//!
//! The D-Bus specification lets `Get`, `Set` and `GetAll` pass an empty interface name, meaning every
//! interface on the object, and sd-bus clients rely on it: `hostnamectl`, `timedatectl`, `localectl`
//! and `loginctl` read their properties with `GetAll("")`, as `systemctl` would. zbus's own
//! implementation takes the argument as an interface name and refuses `""` ("Invalid interface name").
//!
//! [`cover`] replaces the `Properties` of an object served with `connection::Builder::serve_at` by
//! [`Properties`], which answers for every interface covered on that object: an empty name merges the
//! properties of all of them (the first interface covered wins a name two share), and a named
//! interface is answered as zbus answers it. [`at`] serves and covers an interface in one step, for
//! objects added once the connection is up.
//!
//! Serve the connection's first objects with the builder (which, unlike `ObjectServer::at` on a fresh
//! connection, waits until calls are dispatched), cover them, and only then claim the bus name, so no
//! client sees zbus's `Properties` in between. The swap removes and adds an interface, which an
//! `ObjectManager` above the object would announce; objects under one (NetworkManager's devices) keep
//! zbus's.

use std::collections::HashMap;
use std::future::Future;
use std::marker::PhantomData;
use std::pin::Pin;
use zbus::fdo;
use zbus::message::Header;
use zbus::names::InterfaceName;
use zbus::object_server::{DispatchResult2, Interface, SignalEmitter};
use zbus::zvariant::{ObjectPath, OwnedValue, Value};
use zbus::{Connection, ObjectServer};

type Boxed<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
type Props = HashMap<String, OwnedValue>;

/// What a call to `Properties` was made with, passed on to the interface it reads.
struct Call<'a> {
    server: &'a ObjectServer,
    conn: &'a Connection,
    header: &'a Header<'a>,
    emitter: &'a SignalEmitter<'a>,
    path: &'a ObjectPath<'a>,
}

/// One interface served on the object. `None` when it isn't any more, or (for `get` and `set`) when it
/// has no such property.
trait Member: Send + Sync {
    fn name(&self) -> InterfaceName<'static>;
    fn get_all<'a>(&'a self, c: &'a Call<'a>) -> Boxed<'a, Option<fdo::Result<Props>>>;
    fn get<'a>(
        &'a self,
        c: &'a Call<'a>,
        name: &'a str,
    ) -> Boxed<'a, Option<fdo::Result<OwnedValue>>>;
    fn set<'a>(
        &'a self,
        c: &'a Call<'a>,
        name: &'a str,
        value: &'a Value<'a>,
    ) -> Boxed<'a, Option<fdo::Result<()>>>;
}

struct Of<I>(PhantomData<fn() -> I>);

impl<I: Interface> Member for Of<I> {
    fn name(&self) -> InterfaceName<'static> {
        I::name()
    }

    fn get_all<'a>(&'a self, c: &'a Call<'a>) -> Boxed<'a, Option<fdo::Result<Props>>> {
        Box::pin(async move {
            let r = c.server.interface::<_, I>(c.path).await.ok()?;
            let i = r.get().await;
            Some(Interface::get_all(&*i, c.server, c.conn, Some(c.header), c.emitter).await)
        })
    }

    fn get<'a>(
        &'a self,
        c: &'a Call<'a>,
        name: &'a str,
    ) -> Boxed<'a, Option<fdo::Result<OwnedValue>>> {
        Box::pin(async move {
            let r = c.server.interface::<_, I>(c.path).await.ok()?;
            let i = r.get().await;
            Interface::get(&*i, name, c.server, c.conn, Some(c.header), c.emitter).await
        })
    }

    fn set<'a>(
        &'a self,
        c: &'a Call<'a>,
        name: &'a str,
        value: &'a Value<'a>,
    ) -> Boxed<'a, Option<fdo::Result<()>>> {
        Box::pin(async move {
            let r = c.server.interface::<_, I>(c.path).await.ok()?;
            {
                let i = r.get().await;
                match Interface::set(
                    &*i,
                    name,
                    value,
                    c.server,
                    c.conn,
                    Some(c.header),
                    c.emitter,
                ) {
                    DispatchResult2::RequiresMut => {}
                    DispatchResult2::NotFound => return None,
                    DispatchResult2::Async(f) => return Some(f.await),
                };
            }
            let mut i = r.get_mut().await;
            Interface::set_mut(
                &mut *i,
                name,
                value,
                c.server,
                c.conn,
                Some(c.header),
                c.emitter,
            )
            .await
        })
    }
}

/// The `org.freedesktop.DBus.Properties` of an object served through [`at`].
pub struct Properties {
    members: Vec<Box<dyn Member>>,
}

impl Properties {
    /// The interfaces a call names: all of them for `""`. zbus's standard interfaces are on every
    /// object and have no properties; any other name not served here is unknown, as with zbus.
    fn select(&self, interface: &str) -> fdo::Result<Vec<&dyn Member>> {
        let picked: Vec<&dyn Member> = self
            .members
            .iter()
            .map(AsRef::as_ref)
            .filter(|m| interface.is_empty() || m.name().as_str() == interface)
            .collect();
        let standard = [
            "org.freedesktop.DBus.Peer",
            "org.freedesktop.DBus.Introspectable",
            "org.freedesktop.DBus.Properties",
        ];
        if picked.is_empty() && !interface.is_empty() && !standard.contains(&interface) {
            return Err(unknown_interface(interface));
        }
        Ok(picked)
    }
}

fn unknown_interface(name: &str) -> fdo::Error {
    fdo::Error::UnknownInterface(format!("Unknown interface '{name}'"))
}

fn unknown_property(name: &str) -> fdo::Error {
    fdo::Error::UnknownProperty(format!("Unknown property '{name}'"))
}

#[zbus::interface(name = "org.freedesktop.DBus.Properties", introspection_docs = false)]
impl Properties {
    /// Get a property value.
    async fn get(
        &self,
        interface_name: &str,
        property_name: &str,
        #[zbus(connection)] conn: &Connection,
        #[zbus(object_server)] server: &ObjectServer,
        #[zbus(header)] header: Header<'_>,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<OwnedValue> {
        let path = header.path().ok_or(zbus::Error::MissingField)?;
        let c = Call {
            server,
            conn,
            header: &header,
            emitter: &emitter,
            path,
        };
        for m in self.select(interface_name)? {
            if let Some(r) = m.get(&c, property_name).await {
                return r;
            }
        }
        Err(unknown_property(property_name))
    }

    /// Set a property value.
    #[allow(clippy::too_many_arguments)] // the call's own three, and what zbus passes along
    async fn set(
        &self,
        interface_name: &str,
        property_name: &str,
        value: Value<'_>,
        #[zbus(object_server)] server: &ObjectServer,
        #[zbus(connection)] conn: &Connection,
        #[zbus(header)] header: Header<'_>,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        let path = header.path().ok_or(zbus::Error::MissingField)?;
        let c = Call {
            server,
            conn,
            header: &header,
            emitter: &emitter,
            path,
        };
        for m in self.select(interface_name)? {
            if let Some(r) = m.set(&c, property_name, &value).await {
                return r;
            }
        }
        Err(unknown_property(property_name))
    }

    /// Get all properties.
    async fn get_all(
        &self,
        interface_name: &str,
        #[zbus(object_server)] server: &ObjectServer,
        #[zbus(connection)] conn: &Connection,
        #[zbus(header)] header: Header<'_>,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<Props> {
        let path = header.path().ok_or(zbus::Error::MissingField)?;
        let c = Call {
            server,
            conn,
            header: &header,
            emitter: &emitter,
            path,
        };
        let mut all = Props::new();
        for m in self.select(interface_name)? {
            match m.get_all(&c).await {
                Some(props) => {
                    for (k, v) in props? {
                        all.entry(k).or_insert(v);
                    }
                }
                None if !interface_name.is_empty() => {
                    return Err(unknown_interface(interface_name))
                }
                None => {}
            }
        }
        Ok(all)
    }

    /// Emit the `org.freedesktop.DBus.Properties.PropertiesChanged` signal.
    #[zbus(signal)]
    async fn properties_changed(
        emitter: &SignalEmitter<'_>,
        interface_name: InterfaceName<'_>,
        changed_properties: HashMap<&str, Value<'_>>,
        invalidated_properties: Vec<&str>,
    ) -> zbus::Result<()>;
}

/// Serves `iface` at `path` as [`ObjectServer::at`] does, with [`Properties`] on the object answering
/// for it too. Returns false, changing nothing, if `path` already has that interface.
pub async fn serve_at<'p, P, I>(server: &ObjectServer, path: P, iface: I) -> zbus::Result<bool>
where
    I: Interface,
    P: TryInto<ObjectPath<'p>>,
    P::Error: Into<zbus::Error>,
{
    let path = path.try_into().map_err(Into::into)?;
    if !server.at(path.as_ref(), iface).await? {
        return Ok(false);
    }
    cover_async::<_, I>(server, path).await?;
    Ok(true)
}

/// Answers `Properties` calls for `I`, already served at `path` (by `connection::Builder::serve_at`,
/// which, unlike [`serve_at`] after `build`, waits until the object server receives calls).
pub async fn cover_async<'p, P, I>(server: &ObjectServer, path: P) -> zbus::Result<()>
where
    I: Interface,
    P: TryInto<ObjectPath<'p>>,
    P::Error: Into<zbus::Error>,
{
    let path = path.try_into().map_err(Into::into)?;
    // Errors if `I` isn't there.
    server.interface::<_, I>(path.as_ref()).await?;
    let member = || Box::new(Of::<I>(PhantomData)) as Box<dyn Member>;
    if let Ok(p) = server.interface::<_, Properties>(path.as_ref()).await {
        let mut p = p.get_mut().await;
        if !p.members.iter().any(|m| m.name() == I::name()) {
            p.members.push(member());
        }
        return Ok(());
    }
    // The object keeps `I`, so taking zbus's `Properties` away doesn't remove it.
    server.remove::<fdo::Properties, _>(path.as_ref()).await?;
    server
        .at(
            path.as_ref(),
            Properties {
                members: vec![member()],
            },
        )
        .await?;
    Ok(())
}

/// [`cover_async`] for a blocking connection's object server.
pub fn cover<'p, I, P>(server: &zbus::blocking::ObjectServer, path: P) -> zbus::Result<()>
where
    I: Interface,
    P: TryInto<ObjectPath<'p>>,
    P::Error: Into<zbus::Error>,
{
    zbus::block_on(cover_async::<_, I>(server.inner(), path))
}

/// [`serve_at`] for a blocking connection's object server.
pub fn at<'p, P, I>(server: &zbus::blocking::ObjectServer, path: P, iface: I) -> zbus::Result<bool>
where
    I: Interface,
    P: TryInto<ObjectPath<'p>>,
    P::Error: Into<zbus::Error>,
{
    zbus::block_on(serve_at(server.inner(), path, iface))
}

/// `GetAll("")` on `name`'s object at `path`, as sd-bus clients call it.
#[cfg(test)]
pub(crate) fn get_all(conn: &zbus::blocking::Connection, name: &str, path: &str) -> Props {
    conn.call_method(
        Some(name),
        path,
        Some("org.freedesktop.DBus.Properties"),
        "GetAll",
        &("",),
    )
    .unwrap()
    .body()
    .deserialize()
    .unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufRead;

    struct First;

    #[zbus::interface(name = "org.example.First")]
    impl First {
        #[zbus(property)]
        fn shared(&self) -> &str {
            "first"
        }
        #[zbus(property)]
        fn one(&self) -> u32 {
            1
        }
    }

    struct Second {
        two: u32,
    }

    #[zbus::interface(name = "org.example.Second")]
    impl Second {
        #[zbus(property)]
        fn shared(&self) -> &str {
            "second"
        }
        #[zbus(property)]
        fn two(&self) -> u32 {
            self.two
        }
        #[zbus(property)]
        fn set_two(&mut self, v: u32) {
            self.two = v;
        }
    }

    const PATH: &str = "/org/example/Object";

    /// A call to the object's `Properties`, whatever its arguments.
    trait Body {
        fn call(
            &self,
            c: &zbus::blocking::Connection,
            name: &str,
            method: &str,
        ) -> zbus::Result<zbus::Message>;
    }

    impl<T: serde::Serialize + zbus::zvariant::DynamicType> Body for T {
        fn call(
            &self,
            c: &zbus::blocking::Connection,
            name: &str,
            method: &str,
        ) -> zbus::Result<zbus::Message> {
            c.call_method(
                Some(name),
                PATH,
                Some("org.freedesktop.DBus.Properties"),
                method,
                self,
            )
        }
    }

    fn private_bus() -> Option<(std::process::Child, String)> {
        let mut daemon = std::process::Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address"])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .ok()?;
        let mut addr = String::new();
        std::io::BufReader::new(daemon.stdout.take()?)
            .read_line(&mut addr)
            .ok()?;
        Some((daemon, addr.trim().to_string()))
    }

    /// Every interface covered answers for an empty interface name, and a named one answers
    /// as zbus's own `Properties` does.
    #[test]
    fn an_empty_interface_name_means_all_of_them() {
        let Some((mut daemon, addr)) = private_bus() else {
            eprintln!("skipped: no dbus-daemon");
            return;
        };
        let conn = || {
            zbus::blocking::connection::Builder::address(addr.as_str())
                .unwrap()
                .build()
                .unwrap()
        };
        let server = zbus::blocking::connection::Builder::address(addr.as_str())
            .unwrap()
            .serve_at(PATH, First)
            .unwrap()
            .build()
            .unwrap();
        let os = server.object_server();
        cover::<First, _>(&os, PATH).unwrap();
        cover::<First, _>(&os, PATH).unwrap();
        assert!(cover::<Second, _>(&os, PATH).is_err(), "not served");
        assert!(at(&os, PATH, Second { two: 2 }).unwrap());
        assert!(!at(&os, PATH, First).unwrap(), "already served");
        let name = server.unique_name().unwrap().to_string();
        let client = conn();
        let call = |method: &str, body: &dyn Body| body.call(&client, &name, method);

        let all = get_all(&client, &name, PATH);
        assert_eq!(all.len(), 3);
        assert_eq!(String::try_from(all["Shared"].clone()).unwrap(), "first");
        assert_eq!(u32::try_from(all["One"].clone()).unwrap(), 1);
        assert_eq!(u32::try_from(all["Two"].clone()).unwrap(), 2);

        let named: Props = call("GetAll", &("org.example.Second",))
            .unwrap()
            .body()
            .deserialize()
            .unwrap();
        assert_eq!(named.len(), 2);
        assert_eq!(String::try_from(named["Shared"].clone()).unwrap(), "second");
        let standard: Props = call("GetAll", &("org.freedesktop.DBus.Peer",))
            .unwrap()
            .body()
            .deserialize()
            .unwrap();
        assert!(standard.is_empty());
        let e = call("GetAll", &("org.example.Nope",)).unwrap_err();
        assert!(
            matches!(&e, zbus::Error::MethodError(n, _, _) if n.as_str() == "org.freedesktop.DBus.Error.UnknownInterface"),
            "{e}"
        );

        let get = |iface: &str, prop: &str| -> zbus::Result<OwnedValue> {
            call("Get", &(iface, prop)).map(|r| r.body().deserialize().unwrap())
        };
        assert_eq!(u32::try_from(get("", "Two").unwrap()).unwrap(), 2);
        assert_eq!(
            String::try_from(get("org.example.Second", "Shared").unwrap()).unwrap(),
            "second"
        );
        assert!(get("org.example.First", "Two").is_err());
        assert!(get("", "Nope").is_err());

        call("Set", &("", "Two", Value::from(5u32))).unwrap();
        assert_eq!(
            u32::try_from(get("org.example.Second", "Two").unwrap()).unwrap(),
            5
        );
        call("Set", &("org.example.Second", "Two", Value::from(6u32))).unwrap();
        assert_eq!(u32::try_from(get("", "Two").unwrap()).unwrap(), 6);
        assert!(call("Set", &("org.example.First", "One", Value::from(3u32))).is_err());
        assert!(call("Set", &("", "Nope", Value::from(3u32))).is_err());

        // Introspection still shows the standard interface, as zbus's own.
        let xml: String = client
            .call_method(
                Some(name.as_str()),
                PATH,
                Some("org.freedesktop.DBus.Introspectable"),
                "Introspect",
                &(),
            )
            .unwrap()
            .body()
            .deserialize()
            .unwrap();
        assert!(xml.contains("<interface name=\"org.freedesktop.DBus.Properties\">"));
        assert!(xml.contains("<signal name=\"PropertiesChanged\">"));

        // An interface that goes leaves the others answering.
        os.remove::<Second, _>(PATH).unwrap();
        let all = get_all(&client, &name, PATH);
        assert_eq!(all.len(), 2);
        assert!(call("GetAll", &("org.example.Second",)).is_err());
        let _ = daemon.kill();
        let _ = daemon.wait();
    }
}
