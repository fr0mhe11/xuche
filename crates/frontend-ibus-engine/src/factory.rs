//! `/org/freedesktop/IBus/Factory` interfaces (`org.freedesktop.IBus.Factory` + `Service`).

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use tokio::sync::Notify;
use zbus::zvariant::OwnedObjectPath;
use zbus::{interface, ObjectServer};

use crate::bus::WriteBatcher;
use crate::engine::{IBusEngine, IBusEngineService, SharedEngineState};
use crate::log::log_info;

pub const FACTORY_OBJECT_PATH: &str = "/org/freedesktop/IBus/Factory";
const ENGINE_PATH_PREFIX: &str = "/org/freedesktop/IBus/Engine/";

/// `org.freedesktop.IBus.Factory` interface at `/org/freedesktop/IBus/Factory`.
pub struct IBusFactory {
    next_id: Arc<AtomicU64>,
    batcher: WriteBatcher,
}

impl IBusFactory {
    pub fn new(batcher: WriteBatcher) -> Self {
        Self {
            next_id: Arc::new(AtomicU64::new(1)),
            batcher,
        }
    }
}

#[interface(name = "org.freedesktop.IBus.Factory", spawn = false)]
impl IBusFactory {
    #[zbus(name = "CreateEngine")]
    async fn create_engine(
        &self,
        engine_name: &str,
        #[zbus(object_server)] object_server: &ObjectServer,
    ) -> zbus::fdo::Result<OwnedObjectPath> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let path_str = format!("{ENGINE_PATH_PREFIX}{id}");
        let path = OwnedObjectPath::try_from(path_str).map_err(|err| {
            zbus::fdo::Error::Failed(format!("invalid engine object path: {err}"))
        })?;

        let state = SharedEngineState::new(path.clone(), self.batcher.clone());

        // Register BOTH `org.freedesktop.IBus.Engine` and `org.freedesktop.IBus.Service`
        // BEFORE returning the ObjectPath to `ibus-daemon`.
        object_server
            .at(&path, IBusEngine::new(state.clone()))
            .await
            .map_err(|err| {
                zbus::fdo::Error::Failed(format!("failed to register IBus.Engine: {err}"))
            })?;

        if let Err(err) = object_server.at(&path, IBusEngineService::new(state)).await {
            let _ = object_server.remove::<IBusEngine, _>(&path).await;
            return Err(zbus::fdo::Error::Failed(format!(
                "failed to register IBus.Service on engine: {err}"
            )));
        }

        log_info!("created IBus Engine {} for '{}'", path, engine_name);
        Ok(path)
    }
}

/// `org.freedesktop.IBus.Service` interface registered on `/org/freedesktop/IBus/Factory`.
///
/// Invoked by `ibus-daemon` on shutdown/restart (`ibus exit`, `ibus restart`).
pub struct IBusFactoryService {
    shutdown: Arc<Notify>,
}

impl IBusFactoryService {
    pub fn new(shutdown: Arc<Notify>) -> Self {
        Self { shutdown }
    }
}

#[interface(name = "org.freedesktop.IBus.Service", spawn = false)]
impl IBusFactoryService {
    #[zbus(name = "Destroy")]
    async fn destroy(&self, #[zbus(object_server)] object_server: &ObjectServer) {
        let _ = object_server
            .remove::<IBusFactory, _>(FACTORY_OBJECT_PATH)
            .await;
        let _ = object_server
            .remove::<IBusFactoryService, _>(FACTORY_OBJECT_PATH)
            .await;
        log_info!("received Service.Destroy on {FACTORY_OBJECT_PATH}, shutting down");
        self.shutdown.notify_waiters();
    }
}

#[cfg(test)]
mod tests {
    use zbus::object_server::Interface;

    use super::*;

    fn introspect_xml(iface: &impl Interface) -> String {
        let mut xml = String::new();
        iface.introspect_to_writer(&mut xml, 0);
        xml
    }

    #[test]
    fn factory_and_service_interfaces_expose_expected_methods() {
        let factory = IBusFactory::new(WriteBatcher::new());
        let factory_service = IBusFactoryService::new(Arc::new(Notify::new()));
        assert!(!factory.spawn_tasks_for_methods());
        assert!(!factory_service.spawn_tasks_for_methods());

        let factory_xml = introspect_xml(&factory);
        assert!(factory_xml.contains(r#"interface name="org.freedesktop.IBus.Factory""#));
        assert!(factory_xml.contains(r#"method name="CreateEngine""#));
        assert!(!factory_xml.contains(r#"method name="Destroy""#));

        let service_xml = introspect_xml(&factory_service);
        assert!(service_xml.contains(r#"interface name="org.freedesktop.IBus.Service""#));
        assert!(service_xml.contains(r#"method name="Destroy""#));
    }
}
