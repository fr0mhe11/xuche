//! `/org/freedesktop/IBus` factory interfaces (`org.freedesktop.IBus.Portal` and `org.freedesktop.IBus`).

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use zbus::zvariant::OwnedObjectPath;
use zbus::{interface, ObjectServer};

use crate::context::{InputContext, InputContextService, SharedContextState};
use crate::log::log_info;

const CONTEXT_PATH_PREFIX: &str = "/org/freedesktop/IBus/InputContext_";

async fn create_input_context_impl(
    counter: &AtomicU64,
    client_name: &str,
    object_server: &ObjectServer,
) -> zbus::fdo::Result<OwnedObjectPath> {
    let id = counter.fetch_add(1, Ordering::Relaxed);
    let path_str = format!("{CONTEXT_PATH_PREFIX}{id}");
    let path = OwnedObjectPath::try_from(path_str)
        .map_err(|err| zbus::fdo::Error::Failed(format!("invalid object path: {err}")))?;

    let state = SharedContextState::new(path.clone());
    object_server
        .at(&path, InputContext::new(state.clone()))
        .await
        .map_err(|err| zbus::fdo::Error::Failed(format!("failed to register context: {err}")))?;
    object_server
        .at(&path, InputContextService::new(state))
        .await
        .map_err(|err| {
            zbus::fdo::Error::Failed(format!("failed to register IBus.Service on context: {err}"))
        })?;

    log_info!("created InputContext {} for client '{}'", path, client_name);
    Ok(path)
}

/// `org.freedesktop.IBus.Portal` interface at `/org/freedesktop/IBus`.
pub struct IBusPortal {
    next_id: Arc<AtomicU64>,
}

impl IBusPortal {
    pub fn new(next_id: Arc<AtomicU64>) -> Self {
        Self { next_id }
    }
}

#[interface(name = "org.freedesktop.IBus.Portal")]
impl IBusPortal {
    #[zbus(name = "CreateInputContext")]
    async fn create_input_context(
        &self,
        client_name: &str,
        #[zbus(object_server)] object_server: &ObjectServer,
    ) -> zbus::fdo::Result<OwnedObjectPath> {
        create_input_context_impl(&self.next_id, client_name, object_server).await
    }
}

/// `org.freedesktop.IBus` interface at `/org/freedesktop/IBus`.
pub struct IBusService {
    next_id: Arc<AtomicU64>,
}

impl IBusService {
    pub fn new(next_id: Arc<AtomicU64>) -> Self {
        Self { next_id }
    }
}

#[interface(name = "org.freedesktop.IBus")]
impl IBusService {
    #[zbus(name = "CreateInputContext")]
    async fn create_input_context(
        &self,
        client_name: &str,
        #[zbus(object_server)] object_server: &ObjectServer,
    ) -> zbus::fdo::Result<OwnedObjectPath> {
        create_input_context_impl(&self.next_id, client_name, object_server).await
    }
}
