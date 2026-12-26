use zbus::zvariant::ObjectPath;
use zbus::{Connection, SignalContext, interface};

use super::{Shared, menu};
use crate::icon;
use crate::menu::APP_NAME;

pub(super) const PATH: &str = "/StatusNotifierItem";

/// Width, height, ARGB32 in network byte order.
type Pixmap = (i32, i32, Vec<u8>);

pub(super) struct Item {
    shared: Shared,
    icons: Vec<Pixmap>,
}

impl Item {
    pub(super) fn new(shared: Shared) -> Self {
        let icons = icon::bitmaps().filter_map(|image| match image {
            Ok(image) => {
                let size = image.size as i32;
                Some((size, size, icon::argb32_be(&image)))
            }
            Err(error) => {
                tracing::warn!(code = "tray_icon_unreadable", %error, "a tray icon size is missing");
                None
            }
        });
        Self {
            icons: icons.collect(),
            shared,
        }
    }

    fn open(&self) {
        self.shared.clicks.icon(self.shared.take_token());
    }
}

/// The status text lives in the tooltip; nothing else of the item changes.
pub(super) async fn announce(connection: &Connection) -> zbus::Result<()> {
    Item::new_tool_tip(&SignalContext::new(connection, PATH)?).await
}

#[interface(name = "org.kde.StatusNotifierItem")]
impl Item {
    #[zbus(property(emits_changed_signal = "const"))]
    fn category(&self) -> &str {
        "ApplicationStatus"
    }

    #[zbus(property(emits_changed_signal = "const"))]
    fn id(&self) -> &str {
        "akort"
    }

    #[zbus(property(emits_changed_signal = "const"))]
    fn title(&self) -> &str {
        APP_NAME
    }

    #[zbus(property(emits_changed_signal = "const"))]
    fn status(&self) -> &str {
        "Active"
    }

    #[zbus(property(emits_changed_signal = "const"))]
    fn window_id(&self) -> i32 {
        0
    }

    #[zbus(property(emits_changed_signal = "const"))]
    fn icon_name(&self) -> &str {
        ""
    }

    #[zbus(property(emits_changed_signal = "const"))]
    fn icon_pixmap(&self) -> Vec<Pixmap> {
        self.icons.clone()
    }

    #[zbus(property(emits_changed_signal = "false"))]
    fn tool_tip(&self) -> (String, Vec<Pixmap>, String, String) {
        let status = self.shared.clicks.view().status;
        (String::new(), Vec::new(), APP_NAME.to_owned(), status)
    }

    #[zbus(property(emits_changed_signal = "const"))]
    fn item_is_menu(&self) -> bool {
        false
    }

    #[zbus(property(emits_changed_signal = "const"))]
    fn menu(&self) -> ObjectPath<'_> {
        ObjectPath::from_static_str_unchecked(menu::PATH)
    }

    fn activate(&self, _x: i32, _y: i32) {
        self.open();
    }

    fn secondary_activate(&self, _x: i32, _y: i32) {
        self.open();
    }

    /// The host draws the menu from the `Menu` property.
    fn context_menu(&self, _x: i32, _y: i32) {}

    fn scroll(&self, _delta: i32, _orientation: String) {}

    fn provide_xdg_activation_token(&self, token: String) {
        self.shared.offer_token(token);
    }

    #[zbus(signal)]
    async fn new_title(context: &SignalContext<'_>) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn new_icon(context: &SignalContext<'_>) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn new_tool_tip(context: &SignalContext<'_>) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn new_status(context: &SignalContext<'_>, status: &str) -> zbus::Result<()>;
}
