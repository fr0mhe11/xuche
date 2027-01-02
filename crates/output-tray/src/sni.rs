//! `org.kde.StatusNotifierItem` D-Bus interface and `StatusNotifierWatcher` registration.

use std::future::poll_fn;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;

use protocol::InputMode;
use tokio::sync::watch;
use zbus::export::futures_core::Stream;
use zbus::fdo::DBusProxy;
use zbus::interface;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::OwnedObjectPath;
use zbus::Connection;

use crate::icons::{pixmaps_for_mode, tooltip_description, IconPixmap};
use crate::menu::MENU_OBJECT_PATH;

pub const SNI_OBJECT_PATH: &str = "/StatusNotifierItem";
pub const WATCHER_BUS_NAME: &str = "org.kde.StatusNotifierWatcher";
pub const WATCHER_OBJECT_PATH: &str = "/StatusNotifierWatcher";

/// SNI `ToolTip` D-Bus tuple: `(icon_name, icon_pixmap, title, description)`.
pub type ToolTip = (String, Vec<IconPixmap>, String, String);

const MODE_LATIN: u8 = 0;
const MODE_HANGUL: u8 = 1;

fn encode_mode(mode: InputMode) -> u8 {
    match mode {
        InputMode::Latin => MODE_LATIN,
        InputMode::Hangul => MODE_HANGUL,
    }
}

fn decode_mode(raw: u8) -> InputMode {
    match raw {
        MODE_HANGUL => InputMode::Hangul,
        _ => InputMode::Latin,
    }
}

/// Shared lock-free mode store read by `StatusNotifierItem` D-Bus property getters.
#[derive(Clone)]
pub struct ModeState {
    raw: Arc<AtomicU8>,
}

impl ModeState {
    pub fn new(initial: InputMode) -> Self {
        Self {
            raw: Arc::new(AtomicU8::new(encode_mode(initial))),
        }
    }

    pub fn get(&self) -> InputMode {
        decode_mode(self.raw.load(Ordering::Acquire))
    }

    pub fn set(&self, mode: InputMode) {
        self.raw.store(encode_mode(mode), Ordering::Release);
    }
}

pub struct StatusNotifierItem {
    mode: ModeState,
    menu_path: OwnedObjectPath,
}

impl StatusNotifierItem {
    pub fn new(mode: ModeState) -> Result<Self, zbus::zvariant::Error> {
        let menu_path = OwnedObjectPath::try_from(MENU_OBJECT_PATH)?;
        Ok(Self { mode, menu_path })
    }
}

#[interface(name = "org.kde.StatusNotifierItem", spawn = false)]
impl StatusNotifierItem {
    #[zbus(property, name = "Category")]
    fn category(&self) -> &str {
        "SystemServices"
    }

    #[zbus(property, name = "Id")]
    fn id(&self) -> &str {
        "xuche"
    }

    #[zbus(property, name = "Title")]
    fn title(&self) -> &str {
        "xuche"
    }

    #[zbus(property, name = "Status")]
    fn status(&self) -> &str {
        "Active"
    }

    #[zbus(property, name = "WindowId")]
    fn window_id(&self) -> i32 {
        0
    }

    #[zbus(property, name = "IconName")]
    fn icon_name(&self) -> &str {
        ""
    }

    #[zbus(property, name = "IconThemePath")]
    fn icon_theme_path(&self) -> &str {
        ""
    }

    #[zbus(property, name = "IconPixmap")]
    fn icon_pixmap(&self) -> Vec<IconPixmap> {
        pixmaps_for_mode(self.mode.get())
    }

    #[zbus(property, name = "OverlayIconName")]
    fn overlay_icon_name(&self) -> &str {
        ""
    }

    #[zbus(property, name = "OverlayIconPixmap")]
    fn overlay_icon_pixmap(&self) -> Vec<IconPixmap> {
        Vec::new()
    }

    #[zbus(property, name = "AttentionIconName")]
    fn attention_icon_name(&self) -> &str {
        ""
    }

    #[zbus(property, name = "AttentionIconPixmap")]
    fn attention_icon_pixmap(&self) -> Vec<IconPixmap> {
        Vec::new()
    }

    #[zbus(property, name = "AttentionMovieName")]
    fn attention_movie_name(&self) -> &str {
        ""
    }

    #[zbus(property, name = "ToolTip")]
    fn tool_tip(&self) -> ToolTip {
        (
            String::new(),
            Vec::new(),
            "xuche".to_string(),
            tooltip_description(self.mode.get()).to_string(),
        )
    }

    #[zbus(property, name = "ItemIsMenu")]
    fn item_is_menu(&self) -> bool {
        false
    }

    #[zbus(property, name = "Menu")]
    fn menu(&self) -> OwnedObjectPath {
        self.menu_path.clone()
    }

    #[zbus(name = "Activate")]
    fn activate(&self, _x: i32, _y: i32) {}

    #[zbus(name = "SecondaryActivate")]
    fn secondary_activate(&self, _x: i32, _y: i32) {}

    #[zbus(name = "ContextMenu")]
    fn context_menu(&self, _x: i32, _y: i32) {}

    #[zbus(name = "Scroll")]
    fn scroll(&self, _delta: i32, _orientation: &str) {}

    #[zbus(signal, name = "NewIcon")]
    pub async fn new_icon(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;

    #[zbus(signal, name = "NewToolTip")]
    pub async fn new_tool_tip(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
}

/// Calls `org.kde.StatusNotifierWatcher.RegisterStatusNotifierItem(bus_name)`.
///
/// Missing watcher is non-fatal: `watch_watcher_owner` re-registers automatically
/// once a panel/watcher claims `org.kde.StatusNotifierWatcher`.
pub async fn register_with_watcher(conn: &Connection, bus_name: &str) {
    if let Err(err) = conn
        .call_method(
            Some(WATCHER_BUS_NAME),
            WATCHER_OBJECT_PATH,
            Some(WATCHER_BUS_NAME),
            "RegisterStatusNotifierItem",
            &(bus_name,),
        )
        .await
    {
        eprintln!("xuche-tray: StatusNotifierWatcher registration deferred ({err})");
    }
}

/// Subscribes to `org.freedesktop.DBus.NameOwnerChanged` for
/// `org.kde.StatusNotifierWatcher` *before* performing initial registration so
/// a watcher starting concurrently cannot be missed, then re-registers whenever
/// Waybar, Plasma, or GNOME Shell restarts.
pub async fn spawn_watcher_registration(
    conn: Connection,
    bus_name: String,
    mut shutdown_rx: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    let stream = match DBusProxy::new(&conn).await {
        Ok(proxy) => match proxy
            .receive_name_owner_changed_with_args(&[(0, WATCHER_BUS_NAME)])
            .await
        {
            Ok(s) => Some(s),
            Err(err) => {
                eprintln!("xuche-tray: failed to subscribe to NameOwnerChanged: {err}");
                None
            }
        },
        Err(err) => {
            eprintln!("xuche-tray: failed to create DBusProxy for watcher tracking: {err}");
            None
        }
    };

    register_with_watcher(&conn, &bus_name).await;

    tokio::spawn(async move {
        let Some(mut stream) = stream else {
            return;
        };

        while !*shutdown_rx.borrow() {
            let next = tokio::select! {
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        break;
                    }
                    continue;
                }
                item = poll_fn(|cx| std::pin::Pin::new(&mut stream).poll_next(cx)) => item,
            };

            let Some(signal) = next else {
                break;
            };

            if let Ok(args) = signal.args() {
                if args.new_owner().is_some() {
                    register_with_watcher(&conn, &bus_name).await;
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use zbus::object_server::Interface;

    use super::*;

    #[test]
    fn sni_introspection_exposes_all_required_and_compat_members() {
        let item = StatusNotifierItem::new(ModeState::new(InputMode::Latin)).expect("create sni");
        let mut xml = String::new();
        item.introspect_to_writer(&mut xml, 0);

        assert!(xml.contains(r#"interface name="org.kde.StatusNotifierItem""#));
        assert!(xml.contains(r#"property name="Category" type="s" access="read""#));
        assert!(xml.contains(r#"property name="Id" type="s" access="read""#));
        assert!(xml.contains(r#"property name="Title" type="s" access="read""#));
        assert!(xml.contains(r#"property name="Status" type="s" access="read""#));
        assert!(xml.contains(r#"property name="WindowId" type="i" access="read""#));
        assert!(xml.contains(r#"property name="IconName" type="s" access="read""#));
        assert!(xml.contains(r#"property name="IconThemePath" type="s" access="read""#));
        assert!(xml.contains(r#"property name="IconPixmap" type="a(iiay)" access="read""#));
        assert!(xml.contains(r#"property name="OverlayIconName" type="s" access="read""#));
        assert!(xml.contains(r#"property name="OverlayIconPixmap" type="a(iiay)" access="read""#));
        assert!(xml.contains(r#"property name="AttentionIconName" type="s" access="read""#));
        assert!(xml.contains(r#"property name="AttentionIconPixmap" type="a(iiay)" access="read""#));
        assert!(xml.contains(r#"property name="AttentionMovieName" type="s" access="read""#));
        assert!(xml.contains(r#"property name="ToolTip" type="(sa(iiay)ss)" access="read""#));
        assert!(xml.contains(r#"property name="ItemIsMenu" type="b" access="read""#));
        assert!(xml.contains(r#"property name="Menu" type="o" access="read""#));

        assert!(xml.contains(r#"method name="Activate""#));
        assert!(xml.contains(r#"method name="SecondaryActivate""#));
        assert!(xml.contains(r#"method name="ContextMenu""#));
        assert!(xml.contains(r#"method name="Scroll""#));
        assert!(xml.contains(r#"signal name="NewIcon""#));
        assert!(xml.contains(r#"signal name="NewToolTip""#));
    }

    #[test]
    fn mode_state_updates_pixmap_and_tooltip() {
        let mode = ModeState::new(InputMode::Latin);
        let item = StatusNotifierItem::new(mode.clone()).expect("create sni");

        assert_eq!(item.menu().as_str(), MENU_OBJECT_PATH);
        assert_eq!(item.icon_theme_path(), "");
        assert!(item.overlay_icon_pixmap().is_empty());
        assert!(item.attention_icon_pixmap().is_empty());
        assert_eq!(item.tool_tip().3, "English (Latin)");
        let latin_pixmap = item.icon_pixmap();

        mode.set(InputMode::Hangul);
        assert_eq!(item.tool_tip().3, "한글 (Hangul)");
        let hangul_pixmap = item.icon_pixmap();
        assert_ne!(latin_pixmap, hangul_pixmap);
    }
}
