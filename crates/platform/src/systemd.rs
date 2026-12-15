use std::future::Future;

use camino::{Utf8Path, Utf8PathBuf};
use futures_util::StreamExt;
use zbus::names::BusName;
use zbus::proxy::CacheProperties;
use zbus::zvariant::OwnedObjectPath;
use zbus::{Connection, Proxy, connection, proxy};

use crate::clock::{self, Limit};

use crate::PlatformError;
use crate::helper::linux as root_files;

const PV_MARKER: &str = "# Managed by PV";

pub(crate) fn read_owned_unit(path: &Utf8Path) -> Result<Option<Vec<u8>>, PlatformError> {
    let content = root_files::read_root_file(path, 0o644)?;
    if let Some(content) = &content
        && !std::str::from_utf8(content)
            .ok()
            .is_some_and(|content| content.lines().any(|line| line.trim() == PV_MARKER))
    {
        return Err(PlatformError::SystemIntegration(format!(
            "systemd unit is not PV-owned: {path}; inspect it with an administrator before retrying"
        )));
    }
    Ok(content)
}

/// Deletes a candidate file an interrupted write left beside `path`.
pub(crate) fn remove_leftover_candidate(path: &Utf8Path) -> Result<(), PlatformError> {
    let candidate = Utf8PathBuf::from(format!("{path}.candidate"));
    state::fs::remove_file_if_exists(&candidate).map_err(Into::into)
}

pub(crate) fn write_owned_unit(path: &Utf8Path, content: &str) -> Result<(), PlatformError> {
    read_owned_unit(path)?;
    remove_leftover_candidate(path)?;
    let candidate = Utf8PathBuf::from(format!("{path}.candidate"));
    root_files::write_root_file(&candidate, content.as_bytes(), 0o644)?;
    root_files::rename(&candidate, path)
}

pub(crate) async fn native_proxy(
    connection: &Connection,
    path: OwnedObjectPath,
    interface: &'static str,
) -> zbus::Result<Proxy<'static>> {
    uncached_proxy(
        connection,
        "org.freedesktop.systemd1".try_into()?,
        path,
        interface,
    )
    .await
}

pub(crate) async fn uncached_proxy(
    connection: &Connection,
    destination: BusName<'static>,
    path: OwnedObjectPath,
    interface: &'static str,
) -> zbus::Result<Proxy<'static>> {
    proxy::Builder::new(connection)
        .destination(destination)?
        .path(path)?
        .interface(interface)?
        .cache_properties(CacheProperties::No)
        .build()
        .await
}

pub(crate) async fn manager_proxy(connection: &Connection) -> zbus::Result<Proxy<'static>> {
    native_proxy(
        connection,
        "/org/freedesktop/systemd1".try_into()?,
        "org.freedesktop.systemd1.Manager",
    )
    .await
}

pub(crate) async fn subscribed_manager(connection: &Connection) -> zbus::Result<Proxy<'static>> {
    let manager = manager_proxy(connection).await?;
    manager.call::<_, _, ()>("Subscribe", &()).await?;
    Ok(manager)
}

pub(crate) fn no_such_unit(error: &zbus::Error) -> bool {
    is_method_error(error, "org.freedesktop.systemd1.NoSuchUnit")
}

pub(crate) async fn load_unit(
    manager: &Proxy<'_>,
    name: &str,
) -> zbus::Result<Option<Proxy<'static>>> {
    let path = match manager.call("LoadUnit", &(name,)).await {
        Ok(path) => path,
        Err(error) if no_such_unit(&error) => return Ok(None),
        Err(error) => return Err(error),
    };
    native_proxy(manager.connection(), path, "org.freedesktop.systemd1.Unit")
        .await
        .map(Some)
}

type UnitFileChanges = Vec<(String, String, String)>;

pub(crate) async fn enable_unit(manager: &Proxy<'_>, name: &str) -> zbus::Result<()> {
    let _: (bool, UnitFileChanges) = manager
        .call("EnableUnitFiles", &([name].as_slice(), false, false))
        .await?;
    Ok(())
}

pub(crate) async fn disable_unit(manager: &Proxy<'_>, name: &str) -> zbus::Result<()> {
    let _: UnitFileChanges = manager
        .call("DisableUnitFiles", &([name].as_slice(), false))
        .await?;
    Ok(())
}

pub(crate) async fn reset_failed_unit(manager: &Proxy<'_>, name: &str) -> zbus::Result<()> {
    match manager.call("ResetFailedUnit", &(name,)).await {
        Err(error) if no_such_unit(&error) => Ok(()),
        result => result,
    }
}

pub(crate) async fn unit_job(
    manager: &Proxy<'_>,
    operation: &str,
    unit: &str,
) -> zbus::Result<String> {
    let mut removed = manager.receive_signal("JobRemoved").await?;
    let job: OwnedObjectPath = match manager.call(operation, &(unit, "replace")).await {
        Ok(job) => job,
        Err(error) if operation == "StopUnit" && no_such_unit(&error) => {
            return Ok("done".to_owned());
        }
        Err(error) => return Err(error),
    };
    while let Some(message) = removed.next().await {
        let (_, completed, _, result): (u32, OwnedObjectPath, String, String) =
            message.body().deserialize()?;
        if completed == job {
            return Ok(result);
        }
    }
    Err(zbus::Error::Failure(
        "systemd disconnected before job completion".to_owned(),
    ))
}

pub(crate) fn is_method_error(error: &zbus::Error, expected: &str) -> bool {
    matches!(error, zbus::Error::MethodError(name, _, _) if name.as_str() == expected)
}

pub(crate) async fn within<T>(limit: &Limit, future: impl Future<Output = T>) -> Option<T> {
    clock::timeout(limit, future).await.ok()
}

pub(crate) async fn system_manager() -> zbus::Result<Proxy<'static>> {
    let connection = connection::Builder::address("unix:path=/run/dbus/system_bus_socket")?
        .build()
        .await?;
    subscribed_manager(&connection).await
}
