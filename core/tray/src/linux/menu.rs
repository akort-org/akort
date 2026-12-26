use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use zbus::zvariant::Value;
use zbus::{Connection, SignalContext, fdo, interface};

use super::Shared;
use crate::TrayView;
use crate::menu::{self, ItemId, ItemKind, MenuItem};

pub(super) const PATH: &str = "/MenuBar";
const ROOT: i32 = 0;

/// Counts the layouts announced so far.
pub(super) type Revision = Arc<AtomicU32>;
type Properties = HashMap<String, Value<'static>>;
type Layout = (i32, Properties, Vec<Value<'static>>);

pub(super) struct Menu {
    shared: Shared,
    revision: Revision,
}

impl Menu {
    pub(super) fn new(shared: Shared, revision: Revision) -> Self {
        Self { shared, revision }
    }

    fn click(&self, id: i32, event: &str) -> fdo::Result<()> {
        if id == ROOT {
            return Ok(());
        }
        let item = ItemId::from_raw(id).ok_or_else(|| unknown(id))?;
        if event == "clicked" {
            self.shared.clicks.item(item, self.shared.take_token());
        }
        Ok(())
    }

    fn properties_of(&self, id: i32, wanted: &[String]) -> fdo::Result<Properties> {
        let all = if id == ROOT {
            root_properties()
        } else {
            let items = menu::items(&self.shared.clicks.view());
            let item = items.into_iter().find(|item| item.id.raw() == id);
            item_properties(&item.ok_or_else(|| unknown(id))?)
        };
        Ok(only(all, wanted))
    }
}

fn unknown(id: i32) -> fdo::Error {
    fdo::Error::InvalidArgs(format!("no menu item {id}"))
}

fn root_properties() -> Properties {
    HashMap::from([("children-display".to_owned(), Value::from("submenu"))])
}

fn item_properties(item: &MenuItem) -> Properties {
    match &item.kind {
        ItemKind::Separator => HashMap::from([("type".to_owned(), Value::from("separator"))]),
        ItemKind::Text { label, enabled } => HashMap::from([
            // A single underscore would mark the access key.
            ("label".to_owned(), Value::from(label.replace('_', "__"))),
            ("enabled".to_owned(), Value::from(*enabled)),
        ]),
    }
}

/// No names mean all properties.
fn only(mut properties: Properties, wanted: &[String]) -> Properties {
    if !wanted.is_empty() {
        properties.retain(|name, _| wanted.contains(name));
    }
    properties
}

pub(super) async fn announce(
    connection: &Connection,
    revision: &Revision,
    view: &TrayView,
) -> zbus::Result<()> {
    let revision = revision.fetch_add(1, Ordering::SeqCst) + 1;
    let context = SignalContext::new(connection, PATH)?;
    let texts = menu::items(view)
        .into_iter()
        .filter(|item| matches!(item.kind, ItemKind::Text { .. }));
    let updated = texts
        .map(|item| (item.id.raw(), item_properties(&item)))
        .collect();
    Menu::items_properties_updated(&context, updated, Vec::new()).await?;
    Menu::layout_updated(&context, revision, ROOT).await
}

#[interface(name = "com.canonical.dbusmenu")]
impl Menu {
    #[zbus(property(emits_changed_signal = "const"))]
    fn version(&self) -> u32 {
        3
    }

    #[zbus(property(emits_changed_signal = "const"))]
    fn text_direction(&self) -> &str {
        "ltr"
    }

    #[zbus(property(emits_changed_signal = "const"))]
    fn status(&self) -> &str {
        "normal"
    }

    #[zbus(property(emits_changed_signal = "const"))]
    fn icon_theme_path(&self) -> Vec<String> {
        Vec::new()
    }

    fn get_layout(
        &self,
        parent_id: i32,
        recursion_depth: i32,
        property_names: Vec<String>,
    ) -> fdo::Result<(u32, Layout)> {
        // Read first: a change in between then announces a newer revision.
        let revision = self.revision.load(Ordering::SeqCst);
        let properties = self.properties_of(parent_id, &property_names)?;
        let mut children = Vec::new();
        if parent_id == ROOT && recursion_depth != 0 {
            for item in menu::items(&self.shared.clicks.view()) {
                let properties = only(item_properties(&item), &property_names);
                let no_children: Vec<Value<'static>> = Vec::new();
                children.push(Value::from((item.id.raw(), properties, no_children)));
            }
        }
        Ok((revision, (parent_id, properties, children)))
    }

    fn get_group_properties(
        &self,
        ids: Vec<i32>,
        property_names: Vec<String>,
    ) -> Vec<(i32, Properties)> {
        let ids = if ids.is_empty() {
            let items = ItemId::ALL.map(ItemId::raw);
            [ROOT].into_iter().chain(items).collect()
        } else {
            ids
        };
        ids.into_iter()
            .filter_map(|id| Some((id, self.properties_of(id, &property_names).ok()?)))
            .collect()
    }

    fn get_property(&self, id: i32, name: String) -> fdo::Result<Value<'static>> {
        self.properties_of(id, &[])?
            .remove(&name)
            .ok_or_else(|| fdo::Error::InvalidArgs(format!("menu item {id} has no {name:?}")))
    }

    fn event(
        &self,
        id: i32,
        event_id: String,
        _data: Value<'_>,
        _timestamp: u32,
    ) -> fdo::Result<()> {
        self.click(id, &event_id)
    }

    /// Returns the ids that do not exist.
    fn event_group(&self, events: Vec<(i32, String, Value<'_>, u32)>) -> fdo::Result<Vec<i32>> {
        let sent = events.len();
        let unknown: Vec<i32> = events
            .into_iter()
            .filter_map(|(id, event, _, _)| self.click(id, &event).is_err().then_some(id))
            .collect();
        if sent > 0 && unknown.len() == sent {
            return Err(fdo::Error::InvalidArgs(format!(
                "no menu items {unknown:?}"
            )));
        }
        Ok(unknown)
    }

    /// Whether the host must fetch the layout again; changes are announced when they happen.
    fn about_to_show(&self, id: i32) -> fdo::Result<bool> {
        self.properties_of(id, &[]).map(|_| false)
    }

    /// Returns the ids to fetch again and those that do not exist.
    fn about_to_show_group(&self, ids: Vec<i32>) -> (Vec<i32>, Vec<i32>) {
        let missing = |id: &i32| self.properties_of(*id, &[]).is_err();
        (Vec::new(), ids.into_iter().filter(missing).collect())
    }

    #[zbus(signal)]
    async fn items_properties_updated(
        context: &SignalContext<'_>,
        updated: Vec<(i32, Properties)>,
        removed: Vec<(i32, Vec<String>)>,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn layout_updated(
        context: &SignalContext<'_>,
        revision: u32,
        parent: i32,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn item_activation_requested(
        context: &SignalContext<'_>,
        id: i32,
        timestamp: u32,
    ) -> zbus::Result<()>;
}
