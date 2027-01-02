//! Minimal `com.canonical.dbusmenu` implementation exposed at `/MenuBar`.
//!
//! Provides two static context-menu actions (`Settings` and `Exit`) so SNI hosts
//! including KDE Plasma, Waybar, and GNOME AppIndicator can display a working
//! right-click menu.

use std::collections::HashMap;
use std::env;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;

use tokio::sync::watch;
use zbus::interface;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::{OwnedValue, StructureBuilder, Value};

pub const MENU_OBJECT_PATH: &str = "/MenuBar";
pub const MENU_ROOT_ID: i32 = 0;
pub const MENU_SETTINGS_ID: i32 = 1;
pub const MENU_EXIT_ID: i32 = 2;
const MENU_REVISION: u32 = 1;

/// D-Bus `com.canonical.dbusmenu` layout node: `(id, properties, children)`.
/// Wire signature: `(ia{sv}av)`.
pub type MenuLayout = (i32, HashMap<String, OwnedValue>, Vec<OwnedValue>);

/// Entry returned by `GetGroupProperties`: `(id, properties)`.
pub type GroupProperties = (i32, HashMap<String, OwnedValue>);

type SettingsLauncher = Arc<dyn Fn() + Send + Sync>;

pub struct DBusMenu {
    shutdown_tx: watch::Sender<bool>,
    on_settings: SettingsLauncher,
}

impl DBusMenu {
    pub fn new(shutdown_tx: watch::Sender<bool>, socket_dir: PathBuf) -> Self {
        Self {
            shutdown_tx,
            on_settings: Arc::new(move || launch_settings(&socket_dir)),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_settings_launcher(
        shutdown_tx: watch::Sender<bool>,
        on_settings: SettingsLauncher,
    ) -> Self {
        Self {
            shutdown_tx,
            on_settings,
        }
    }

    fn item_properties(id: i32) -> Option<HashMap<String, OwnedValue>> {
        let mut props = HashMap::new();
        match id {
            MENU_ROOT_ID => {
                props.insert(
                    "children-display".to_string(),
                    OwnedValue::from(zbus::zvariant::Str::from("submenu")),
                );
                Some(props)
            }
            MENU_SETTINGS_ID => {
                props.insert(
                    "label".to_string(),
                    OwnedValue::from(zbus::zvariant::Str::from("Settings")),
                );
                props.insert(
                    "icon-name".to_string(),
                    OwnedValue::from(zbus::zvariant::Str::from("preferences-system")),
                );
                props.insert("enabled".to_string(), OwnedValue::from(true));
                props.insert("visible".to_string(), OwnedValue::from(true));
                Some(props)
            }
            MENU_EXIT_ID => {
                props.insert(
                    "label".to_string(),
                    OwnedValue::from(zbus::zvariant::Str::from("Exit")),
                );
                props.insert(
                    "icon-name".to_string(),
                    OwnedValue::from(zbus::zvariant::Str::from("application-exit")),
                );
                props.insert("enabled".to_string(), OwnedValue::from(true));
                props.insert("visible".to_string(), OwnedValue::from(true));
                Some(props)
            }
            _ => None,
        }
    }

    fn filtered_properties(
        id: i32,
        property_names: &[String],
    ) -> Option<HashMap<String, OwnedValue>> {
        let mut props = Self::item_properties(id)?;
        if !property_names.is_empty() {
            props.retain(|key, _| property_names.iter().any(|wanted| wanted == key));
        }
        Some(props)
    }

    fn build_layout_node(
        id: i32,
        recursion_depth: i32,
        property_names: &[String],
    ) -> zbus::fdo::Result<MenuLayout> {
        let props = Self::filtered_properties(id, property_names)
            .ok_or_else(|| zbus::fdo::Error::InvalidArgs(format!("unknown menu item id: {id}")))?;

        let children = if id == MENU_ROOT_ID && recursion_depth != 0 {
            let child_depth = if recursion_depth < 0 {
                -1
            } else {
                recursion_depth - 1
            };
            let settings = Self::build_layout_node(MENU_SETTINGS_ID, child_depth, property_names)?;
            let exit = Self::build_layout_node(MENU_EXIT_ID, child_depth, property_names)?;
            vec![
                encode_layout_as_variant(settings)?,
                encode_layout_as_variant(exit)?,
            ]
        } else {
            Vec::new()
        };

        Ok((id, props, children))
    }

    fn handle_event(&self, id: i32, event_id: &str) -> bool {
        let known = matches!(id, MENU_ROOT_ID | MENU_SETTINGS_ID | MENU_EXIT_ID);
        if event_id == "clicked" {
            match id {
                MENU_SETTINGS_ID => (self.on_settings)(),
                MENU_EXIT_ID => {
                    let _ = self.shutdown_tx.send(true);
                }
                _ => {}
            }
        }
        known
    }
}

fn encode_layout_as_variant(layout: MenuLayout) -> zbus::fdo::Result<OwnedValue> {
    let (id, props, children) = layout;
    let structure = StructureBuilder::new()
        .add_field(id)
        .add_field(props)
        .add_field(children)
        .build()
        .map_err(|err| zbus::fdo::Error::Failed(format!("failed to build menu node: {err}")))?;
    OwnedValue::try_from(Value::from(structure))
        .map_err(|err| zbus::fdo::Error::Failed(format!("failed to encode menu node: {err}")))
}

/// Resolves the `xuche-settings` executable (sibling of `xuche-tray`, repo dev
/// checkout `apps/settings/xuche-settings`, or `$PATH`).
fn find_settings_binary() -> PathBuf {
    const NAME: &str = "xuche-settings";
    if let Ok(exe) = env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join(NAME);
            if sibling.is_file() {
                return sibling;
            }
            for ancestor in dir.ancestors().skip(1) {
                let repo_candidate = ancestor.join("apps").join("settings").join(NAME);
                if repo_candidate.is_file() {
                    return repo_candidate;
                }
            }
        }
    }
    PathBuf::from(NAME)
}

fn launch_settings(socket_dir: &std::path::Path) {
    let binary = find_settings_binary();
    match Command::new(&binary)
        .arg("--socket-dir")
        .arg(socket_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(mut child) => {
            // Reap the GUI process once it exits so `xuche-tray` never leaks zombies.
            let _ = std::thread::Builder::new()
                .name("xuche-settings-reap".to_string())
                .spawn(move || {
                    let _ = child.wait();
                });
        }
        Err(err) => {
            eprintln!("xuche-tray: failed to launch {}: {err}", binary.display());
        }
    }
}

#[interface(name = "com.canonical.dbusmenu", spawn = false)]
impl DBusMenu {
    #[zbus(property, name = "Version")]
    fn version(&self) -> u32 {
        3
    }

    #[zbus(property, name = "TextDirection")]
    fn text_direction(&self) -> &str {
        "ltr"
    }

    #[zbus(property, name = "Status")]
    fn status(&self) -> &str {
        "normal"
    }

    #[zbus(property, name = "IconThemePath")]
    fn icon_theme_path(&self) -> Vec<String> {
        Vec::new()
    }

    #[zbus(name = "GetLayout")]
    fn get_layout(
        &self,
        parent_id: i32,
        recursion_depth: i32,
        property_names: Vec<String>,
    ) -> zbus::fdo::Result<(u32, MenuLayout)> {
        let layout = Self::build_layout_node(parent_id, recursion_depth, &property_names)?;
        Ok((MENU_REVISION, layout))
    }

    #[zbus(name = "GetGroupProperties")]
    fn get_group_properties(
        &self,
        ids: Vec<i32>,
        property_names: Vec<String>,
    ) -> zbus::fdo::Result<Vec<GroupProperties>> {
        let target_ids = if ids.is_empty() {
            vec![MENU_ROOT_ID, MENU_SETTINGS_ID, MENU_EXIT_ID]
        } else {
            ids
        };
        let mut out = Vec::with_capacity(target_ids.len());
        for id in target_ids {
            if let Some(props) = Self::filtered_properties(id, &property_names) {
                out.push((id, props));
            }
        }
        Ok(out)
    }

    #[zbus(name = "GetProperty")]
    fn get_property(&self, id: i32, name: String) -> zbus::fdo::Result<OwnedValue> {
        let mut props = Self::item_properties(id)
            .ok_or_else(|| zbus::fdo::Error::InvalidArgs(format!("unknown menu item id: {id}")))?;
        props.remove(&name).ok_or_else(|| {
            zbus::fdo::Error::InvalidArgs(format!("unknown property '{name}' for item {id}"))
        })
    }

    #[zbus(name = "Event")]
    fn event(
        &self,
        id: i32,
        event_id: String,
        _data: OwnedValue,
        _timestamp: u32,
    ) -> zbus::fdo::Result<()> {
        if !self.handle_event(id, &event_id) {
            return Err(zbus::fdo::Error::InvalidArgs(format!(
                "unknown menu item id: {id}"
            )));
        }
        Ok(())
    }

    #[zbus(name = "EventGroup")]
    fn event_group(
        &self,
        events: Vec<(i32, String, OwnedValue, u32)>,
    ) -> zbus::fdo::Result<Vec<i32>> {
        let mut id_errors = Vec::new();
        for (id, event_id, _data, _timestamp) in events {
            if !self.handle_event(id, &event_id) {
                id_errors.push(id);
            }
        }
        Ok(id_errors)
    }

    #[zbus(name = "AboutToShow")]
    fn about_to_show(&self, _id: i32) -> zbus::fdo::Result<bool> {
        Ok(false)
    }

    #[zbus(name = "AboutToShowGroup")]
    fn about_to_show_group(&self, _ids: Vec<i32>) -> zbus::fdo::Result<(Vec<i32>, Vec<i32>)> {
        Ok((Vec::new(), Vec::new()))
    }

    #[zbus(signal, name = "LayoutUpdated")]
    async fn layout_updated(
        emitter: &SignalEmitter<'_>,
        revision: u32,
        parent: i32,
    ) -> zbus::Result<()>;
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use zbus::object_server::Interface;
    use zbus::zvariant::Type;

    use super::*;

    fn extract_method_xml<'a>(xml: &'a str, method_name: &str) -> &'a str {
        let marker = format!(r#"method name="{method_name}""#);
        let start = xml.find(&marker).expect("method present in XML");
        let tail = &xml[start..];
        let end = tail.find("</method>").expect("closing method tag");
        &tail[..end]
    }

    #[test]
    fn dbusmenu_introspection_matches_canonical_spec_and_get_layout_signature() {
        let (shutdown_tx, _shutdown_rx) = watch::channel(false);
        let menu = DBusMenu::new(shutdown_tx, PathBuf::from("/tmp"));
        let mut xml = String::new();
        menu.introspect_to_writer(&mut xml, 0);

        assert!(xml.contains(r#"interface name="com.canonical.dbusmenu""#));
        assert!(xml.contains(r#"property name="Version" type="u" access="read""#));
        assert!(xml.contains(r#"property name="TextDirection" type="s" access="read""#));
        assert!(xml.contains(r#"property name="Status" type="s" access="read""#));
        assert!(xml.contains(r#"property name="IconThemePath" type="as" access="read""#));
        assert!(xml.contains(r#"signal name="LayoutUpdated""#));

        // Verify GetLayout wire signature `(u(ia{sv}av))` both at type level and XML level.
        assert_eq!(<(u32, MenuLayout) as Type>::SIGNATURE, "(u(ia{sv}av))");
        let get_layout_xml = extract_method_xml(&xml, "GetLayout");
        assert!(get_layout_xml.contains(r#"type="i" direction="in""#));
        assert!(get_layout_xml.contains(r#"type="as" direction="in""#));
        assert!(get_layout_xml.contains(r#"type="u" direction="out""#));
        assert!(get_layout_xml.contains(r#"type="(ia{sv}av)" direction="out""#));
    }

    #[test]
    fn get_layout_returns_root_with_settings_and_exit_children() {
        let (shutdown_tx, _shutdown_rx) = watch::channel(false);
        let menu = DBusMenu::new(shutdown_tx, PathBuf::from("/tmp"));
        let (revision, (root_id, root_props, children)) = menu
            .get_layout(MENU_ROOT_ID, -1, Vec::new())
            .expect("GetLayout");

        assert_eq!(revision, MENU_REVISION);
        assert_eq!(root_id, MENU_ROOT_ID);
        let display: String = root_props
            .get("children-display")
            .expect("children-display")
            .try_clone()
            .expect("clone")
            .try_into()
            .expect("string");
        assert_eq!(display, "submenu");
        assert_eq!(children.len(), 2);
        assert_eq!(children[0].value_signature(), "(ia{sv}av)");
        assert_eq!(children[1].value_signature(), "(ia{sv}av)");

        let (id1, props1, grand1): MenuLayout = children[0]
            .try_clone()
            .expect("clone child 1")
            .try_into()
            .expect("decode child 1 as (ia{sv}av)");
        assert_eq!(id1, MENU_SETTINGS_ID);
        assert!(grand1.is_empty());
        let label1: String = props1
            .get("label")
            .expect("label")
            .try_clone()
            .expect("clone")
            .try_into()
            .expect("string");
        assert_eq!(label1, "Settings");
        let enabled1: bool = props1
            .get("enabled")
            .expect("enabled")
            .try_clone()
            .expect("clone")
            .try_into()
            .expect("bool");
        assert!(enabled1);

        let (id2, props2, grand2): MenuLayout = children[1]
            .try_clone()
            .expect("clone child 2")
            .try_into()
            .expect("decode child 2 as (ia{sv}av)");
        assert_eq!(id2, MENU_EXIT_ID);
        assert!(grand2.is_empty());
        let label2: String = props2
            .get("label")
            .expect("label")
            .try_clone()
            .expect("clone")
            .try_into()
            .expect("string");
        assert_eq!(label2, "Exit");

        // Recursion depth 0 returns root without children.
        let (_, (_, _, no_children)) = menu
            .get_layout(MENU_ROOT_ID, 0, Vec::new())
            .expect("depth 0");
        assert!(no_children.is_empty());

        // Property filtering keeps only requested keys.
        let (_, (_, _, filtered_children)) = menu
            .get_layout(MENU_ROOT_ID, 1, vec!["label".to_string()])
            .expect("filtered");
        let (_, filtered_props, _): MenuLayout = filtered_children[0]
            .try_clone()
            .expect("clone")
            .try_into()
            .expect("decode");
        assert_eq!(filtered_props.len(), 1);
        assert!(filtered_props.contains_key("label"));

        // Even with empty filtered properties and empty grandchildren, child
        // variant signature must remain exact `(ia{sv}av)`.
        let (_, (_, _, empty_props_children)) = menu
            .get_layout(MENU_ROOT_ID, 1, vec!["nonexistent".to_string()])
            .expect("empty filtered props");
        assert_eq!(empty_props_children[0].value_signature(), "(ia{sv}av)");

        // Verify GetGroupProperties, GetProperty, and AboutToShow.
        let group = menu
            .get_group_properties(
                vec![MENU_SETTINGS_ID, MENU_EXIT_ID],
                vec!["label".to_string()],
            )
            .expect("GetGroupProperties");
        assert_eq!(group.len(), 2);
        let prop_label: String = menu
            .get_property(MENU_EXIT_ID, "label".to_string())
            .expect("GetProperty")
            .try_into()
            .expect("string");
        assert_eq!(prop_label, "Exit");
        assert!(!menu.about_to_show(MENU_ROOT_ID).expect("AboutToShow"));
    }

    #[tokio::test]
    async fn click_events_trigger_settings_and_graceful_shutdown() {
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let settings_calls = Arc::new(AtomicUsize::new(0));
        let calls_clone = Arc::clone(&settings_calls);
        let menu = DBusMenu::with_settings_launcher(
            shutdown_tx,
            Arc::new(move || {
                calls_clone.fetch_add(1, Ordering::SeqCst);
            }),
        );

        let dummy_data = OwnedValue::from(0i32);
        menu.event(
            MENU_SETTINGS_ID,
            "clicked".to_string(),
            dummy_data.try_clone().expect("clone"),
            0,
        )
        .expect("settings click");
        assert_eq!(settings_calls.load(Ordering::SeqCst), 1);

        // Non-click events are ignored without error.
        menu.event(
            MENU_SETTINGS_ID,
            "hovered".to_string(),
            dummy_data.try_clone().expect("clone"),
            0,
        )
        .expect("hover");
        assert_eq!(settings_calls.load(Ordering::SeqCst), 1);

        // Exit click sets sticky shutdown flag (never lost even if awaited later).
        menu.event(
            MENU_EXIT_ID,
            "clicked".to_string(),
            dummy_data.try_clone().expect("clone"),
            0,
        )
        .expect("exit click");
        assert!(*shutdown_rx.borrow_and_update());

        // Unknown item IDs are rejected by Event and reported by EventGroup.
        assert!(menu
            .event(
                999,
                "clicked".to_string(),
                dummy_data.try_clone().expect("clone"),
                0
            )
            .is_err());
        let errs = menu
            .event_group(vec![(999, "clicked".to_string(), dummy_data, 0)])
            .expect("event_group");
        assert_eq!(errs, vec![999]);
    }
}
