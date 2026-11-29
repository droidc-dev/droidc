//! D-Bus Properties compatibility for clients that request `GetAll("")`.

use std::collections::HashMap;
use zbus::fdo;
use zbus::message::Header;
use zbus::object_server::{Interface, ObjectServer, SignalEmitter};
use zbus::zvariant::OwnedValue;
use zbus::Connection;

pub async fn get_all<I: Interface + 'static>(
    interface: &str,
    server: &ObjectServer,
    connection: &Connection,
    header: &Header<'_>,
    emitter: &SignalEmitter<'_>,
) -> fdo::Result<HashMap<String, OwnedValue>> {
    let path = header.path().ok_or(zbus::Error::MissingField)?;
    let iface = server
        .interface::<_, I>(path)
        .await
        .map_err(|_| fdo::Error::UnknownInterface(format!("Unknown interface '{interface}'")))?;
    let guard = iface.get().await;
    Interface::get_all(&*guard, server, connection, Some(header), emitter).await
}

pub async fn get<I: Interface + 'static>(
    interface: &str,
    property: &str,
    server: &ObjectServer,
    connection: &Connection,
    header: &Header<'_>,
    emitter: &SignalEmitter<'_>,
) -> fdo::Result<OwnedValue> {
    let path = header.path().ok_or(zbus::Error::MissingField)?;
    let iface = server
        .interface::<_, I>(path)
        .await
        .map_err(|_| fdo::Error::UnknownInterface(format!("Unknown interface '{interface}'")))?;
    let guard = iface.get().await;
    Interface::get(&*guard, property, server, connection, Some(header), emitter)
        .await
        .ok_or_else(|| fdo::Error::UnknownProperty(format!("Unknown property '{property}'")))?
}

#[allow(clippy::too_many_arguments)]
pub async fn set<I: Interface + 'static>(
    interface: &str,
    property: &str,
    server: &ObjectServer,
    connection: &Connection,
    header: &Header<'_>,
    emitter: &SignalEmitter<'_>,
) -> fdo::Result<()> {
    let path = header.path().ok_or(zbus::Error::MissingField)?;
    let iface = server
        .interface::<_, I>(path)
        .await
        .map_err(|_| fdo::Error::UnknownInterface(format!("Unknown interface '{interface}'")))?;
    let guard = iface.get().await;
    if Interface::get(&*guard, property, server, connection, Some(header), emitter)
        .await
        .is_some()
    {
        Err(fdo::Error::PropertyReadOnly(property.into()))
    } else {
        Err(fdo::Error::UnknownProperty(format!(
            "Unknown property '{property}'"
        )))
    }
}

pub fn replace<I: Interface + 'static>(
    connection: &zbus::blocking::Connection,
    path: &str,
    properties: I,
) -> zbus::Result<()> {
    let server = connection.object_server();
    server.remove::<fdo::Properties, _>(path)?;
    if !server.at(path, properties)? {
        return Err(zbus::Error::Failure(format!(
            "could not install Properties compatibility interface at {path}"
        )));
    }
    Ok(())
}
