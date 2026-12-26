use crate::{TrayCommand, TrayView};

pub(crate) const APP_NAME: &str = "Akort";

/// Stable ids of the menu items; 0 is the menu itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i32)]
pub(crate) enum ItemId {
    Header = 1,
    HeaderSeparator = 2,
    Open = 3,
    QuitSeparator = 4,
    Quit = 5,
}

impl ItemId {
    pub(crate) const ALL: [Self; 5] = [
        Self::Header,
        Self::HeaderSeparator,
        Self::Open,
        Self::QuitSeparator,
        Self::Quit,
    ];

    pub(crate) const fn raw(self) -> i32 {
        self as i32
    }

    pub(crate) fn from_raw(raw: i32) -> Option<Self> {
        Self::ALL.into_iter().find(|id| id.raw() == raw)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ItemKind {
    /// `label` is plain text: a backend escapes the mnemonic character of its system.
    Text {
        label: String,
        enabled: bool,
    },
    Separator,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MenuItem {
    pub(crate) id: ItemId,
    pub(crate) kind: ItemKind,
}

/// The item a click on the icon stands for.
#[cfg(any(windows, test))]
pub(crate) const DEFAULT_ITEM: ItemId = ItemId::Open;

pub(crate) fn items(view: &TrayView) -> [MenuItem; 5] {
    ItemId::ALL.map(|id| MenuItem {
        id,
        kind: kind(id, view),
    })
}

fn kind(id: ItemId, view: &TrayView) -> ItemKind {
    let text = |label: &str, enabled| ItemKind::Text {
        label: label.to_owned(),
        enabled,
    };
    match id {
        ItemId::Header if view.status.is_empty() => text(APP_NAME, false),
        ItemId::Header => text(&view.status, false),
        ItemId::HeaderSeparator | ItemId::QuitSeparator => ItemKind::Separator,
        ItemId::Open => text("Open Akort", view.actions.open()),
        ItemId::Quit => text("Quit Akort", view.actions.quit()),
    }
}

/// What a click on `id` asks for; `None` for a disabled item or a separator.
pub(crate) fn command(
    id: ItemId,
    view: &TrayView,
    activation_token: Option<String>,
) -> Option<TrayCommand> {
    match id {
        ItemId::Open if view.actions.open() => Some(TrayCommand::Open { activation_token }),
        ItemId::Quit if view.actions.quit() => Some(TrayCommand::Quit),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TrayActions;

    /// The actions with whether Open and Quit work.
    const ACTIONS: [(TrayActions, bool, bool); 3] = [
        (TrayActions::All, true, true),
        (TrayActions::QuitOnly, false, true),
        (TrayActions::None, false, false),
    ];

    fn view(actions: TrayActions) -> TrayView {
        TrayView {
            visible: true,
            status: "Akort · Running".to_owned(),
            actions,
        }
    }

    fn text(label: &str, enabled: bool) -> ItemKind {
        ItemKind::Text {
            label: label.to_owned(),
            enabled,
        }
    }

    #[test]
    fn the_menu_is_header_open_quit() {
        for (actions, open, quit) in ACTIONS {
            let kinds = items(&view(actions)).map(|item| item.kind);
            let expected = [
                text("Akort · Running", false),
                ItemKind::Separator,
                text("Open Akort", open),
                ItemKind::Separator,
                text("Quit Akort", quit),
            ];
            assert_eq!(kinds, expected);
        }
        assert_eq!(items(&TrayView::default())[0].kind, text("Akort", false));
        assert_eq!(DEFAULT_ITEM, ItemId::Open);
    }

    #[test]
    fn ids_survive_the_round_trip_through_a_number() {
        for id in ItemId::ALL {
            assert_eq!(ItemId::from_raw(id.raw()), Some(id));
        }
        assert_eq!(ItemId::from_raw(0), None);
        assert_eq!(ItemId::from_raw(6), None);
    }

    #[test]
    fn only_enabled_items_are_commands() {
        for (actions, open, quit) in ACTIONS {
            for id in ItemId::ALL {
                let expected = match id {
                    ItemId::Open => open.then(|| TrayCommand::Open {
                        activation_token: Some("t".to_owned()),
                    }),
                    ItemId::Quit => quit.then_some(TrayCommand::Quit),
                    _ => None,
                };
                let got = command(id, &view(actions), Some("t".to_owned()));
                assert_eq!(got, expected, "{actions:?} {id:?}");
            }
        }
    }
}
