//! Global GPUI keyboard actions, root keybindings, platform keycaps, and Escape unwind precedence.

use gpui::{KeyBinding, Modifiers, SharedString, actions};

pub const ROOT_KEY_CONTEXT: &str = "AkortRoot";

actions!(
    akort,
    [
        TogglePalette,
        ToggleSidebar,
        TogglePanel,
        DismissTopLayer,
        SwitchTab1,
        SwitchTab2,
        SwitchTab3,
        SwitchTab4,
        SwitchTab5,
        SwitchTab6,
        NewThread,
        OpenRoutePicker,
        OpenSettings,
        PopOutActive,
        QuoteSelection,
        ZoomReset,
        ZoomIn,
        ZoomOut,
    ]
);

pub const fn mod_symbol() -> &'static str {
    #[cfg(target_os = "macos")]
    {
        "⌘"
    }
    #[cfg(not(target_os = "macos"))]
    {
        "Ctrl+"
    }
}

pub fn chord(key: &str) -> SharedString {
    format!("{}{key}", mod_symbol()).into()
}

pub fn shift_chord(key: &str) -> SharedString {
    #[cfg(target_os = "macos")]
    {
        format!("⌘⇧{key}").into()
    }
    #[cfg(not(target_os = "macos"))]
    {
        format!("Ctrl+⇧+{key}").into()
    }
}

pub fn is_primary_mod(mods: &Modifiers) -> bool {
    #[cfg(target_os = "macos")]
    {
        mods.platform
    }
    #[cfg(not(target_os = "macos"))]
    {
        mods.control
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DismissTarget {
    SettingsSearch,
    ContextMenu,
    AccountPopover,
    NewThreadPopover,
    RoutePicker,
    CommandPalette,
    ImportModal,
    ActionPromptModal,
    CommandCenterDrawer,
    ShellDropdown,
    RecoveryDrawer,
    QueueEditor,
    SettingsMenu,
    SidebarDrawer,
    Settings,
    ManagementView,
    InlineAgent,
    FocusedSubtree,
    SelectedAgent,
}

impl DismissTarget {
    /// Every layer from top to bottom: the one order for painting, Escape, keys and what counts as covered.
    pub const LAYERS: [Self; 19] = [
        Self::ContextMenu,
        Self::AccountPopover,
        Self::NewThreadPopover,
        Self::RoutePicker,
        Self::CommandPalette,
        Self::ImportModal,
        Self::ActionPromptModal,
        Self::ShellDropdown,
        Self::RecoveryDrawer,
        Self::CommandCenterDrawer,
        Self::QueueEditor,
        Self::SettingsMenu,
        Self::SettingsSearch,
        Self::SidebarDrawer,
        Self::Settings,
        Self::ManagementView,
        Self::InlineAgent,
        Self::FocusedSubtree,
        Self::SelectedAgent,
    ];

    /// Whether this layer is painted over every page: the Command Center drawer and all above it.
    pub fn lies_over_page(self) -> bool {
        let place = |layer| Self::LAYERS.iter().position(|other| *other == layer);
        place(self) <= place(Self::CommandCenterDrawer)
    }

    /// Overlays that cover the page behind them, so they own the keyboard while open.
    pub const fn covers_page(self) -> bool {
        matches!(
            self,
            Self::ContextMenu
                | Self::AccountPopover
                | Self::NewThreadPopover
                | Self::RoutePicker
                | Self::CommandPalette
                | Self::ImportModal
                | Self::ActionPromptModal
                | Self::CommandCenterDrawer
        )
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DismissState {
    pub settings_search_active: bool,
    pub context_menu_open: bool,
    pub account_popover_open: bool,
    pub new_thread_popover_open: bool,
    pub route_picker_open: bool,
    pub command_palette_open: bool,
    pub import_modal_open: bool,
    pub action_prompt_modal_open: bool,
    pub command_center_drawer_open: bool,
    pub shell_dropdown_open: bool,
    pub recovery_drawer_open: bool,
    pub queue_editor_open: bool,
    pub settings_menu_open: bool,
    pub drawer_open: bool,
    pub inline_agent_open: bool,
    pub focused_subtree_active: bool,
    pub selected_agent_active: bool,
    pub settings_open: bool,
    pub management_open: bool,
}

impl DismissState {
    const fn is_open(&self, target: DismissTarget) -> bool {
        match target {
            DismissTarget::ContextMenu => self.context_menu_open,
            DismissTarget::AccountPopover => self.account_popover_open,
            DismissTarget::NewThreadPopover => self.new_thread_popover_open,
            DismissTarget::RoutePicker => self.route_picker_open,
            DismissTarget::CommandPalette => self.command_palette_open,
            DismissTarget::ImportModal => self.import_modal_open,
            DismissTarget::ActionPromptModal => self.action_prompt_modal_open,
            DismissTarget::ShellDropdown => self.shell_dropdown_open,
            DismissTarget::RecoveryDrawer => self.recovery_drawer_open,
            DismissTarget::CommandCenterDrawer => self.command_center_drawer_open,
            DismissTarget::QueueEditor => self.queue_editor_open,
            DismissTarget::SettingsMenu => self.settings_menu_open,
            DismissTarget::SettingsSearch => self.settings_search_active,
            DismissTarget::SidebarDrawer => self.drawer_open,
            DismissTarget::Settings => self.settings_open,
            DismissTarget::ManagementView => self.management_open,
            DismissTarget::InlineAgent => self.inline_agent_open,
            DismissTarget::FocusedSubtree => self.focused_subtree_active,
            DismissTarget::SelectedAgent => self.selected_agent_active,
        }
    }
}

/// The topmost open layer, which Escape unwinds.
pub fn resolve_dismiss_state(state: &DismissState) -> Option<DismissTarget> {
    let mut layers = DismissTarget::LAYERS.into_iter();
    layers.find(|target| state.is_open(*target))
}

/// The topmost open layer that covers the page, also below a menu or banner that does not.
pub fn resolve_page_cover(state: &DismissState) -> Option<DismissTarget> {
    let mut layers = DismissTarget::LAYERS.into_iter();
    layers.find(|target| target.covers_page() && state.is_open(*target))
}

pub fn root_keybindings() -> Vec<KeyBinding> {
    let ctx = Some(ROOT_KEY_CONTEXT);
    vec![
        KeyBinding::new("ctrl-k", TogglePalette, ctx),
        KeyBinding::new("cmd-k", TogglePalette, ctx),
        KeyBinding::new("ctrl-b", ToggleSidebar, ctx),
        KeyBinding::new("cmd-b", ToggleSidebar, ctx),
        KeyBinding::new("ctrl-j", TogglePanel, ctx),
        KeyBinding::new("cmd-j", TogglePanel, ctx),
        KeyBinding::new("escape", DismissTopLayer, ctx),
        KeyBinding::new("ctrl-1", SwitchTab1, ctx),
        KeyBinding::new("cmd-1", SwitchTab1, ctx),
        KeyBinding::new("ctrl-2", SwitchTab2, ctx),
        KeyBinding::new("cmd-2", SwitchTab2, ctx),
        KeyBinding::new("ctrl-3", SwitchTab3, ctx),
        KeyBinding::new("cmd-3", SwitchTab3, ctx),
        KeyBinding::new("ctrl-4", SwitchTab4, ctx),
        KeyBinding::new("cmd-4", SwitchTab4, ctx),
        KeyBinding::new("ctrl-5", SwitchTab5, ctx),
        KeyBinding::new("cmd-5", SwitchTab5, ctx),
        KeyBinding::new("ctrl-6", SwitchTab6, ctx),
        KeyBinding::new("cmd-6", SwitchTab6, ctx),
        KeyBinding::new("ctrl-n", NewThread, ctx),
        KeyBinding::new("cmd-n", NewThread, ctx),
        KeyBinding::new("ctrl-m", OpenRoutePicker, ctx),
        KeyBinding::new("cmd-m", OpenRoutePicker, ctx),
        KeyBinding::new("ctrl-,", OpenSettings, ctx),
        KeyBinding::new("cmd-,", OpenSettings, ctx),
        KeyBinding::new("ctrl-shift-o", PopOutActive, ctx),
        KeyBinding::new("cmd-shift-o", PopOutActive, ctx),
        KeyBinding::new("ctrl-shift-q", QuoteSelection, ctx),
        KeyBinding::new("cmd-shift-q", QuoteSelection, ctx),
        KeyBinding::new("ctrl-0", ZoomReset, ctx),
        KeyBinding::new("cmd-0", ZoomReset, ctx),
        KeyBinding::new("ctrl-=", ZoomIn, ctx),
        KeyBinding::new("cmd-=", ZoomIn, ctx),
        KeyBinding::new("ctrl--", ZoomOut, ctx),
        KeyBinding::new("cmd--", ZoomOut, ctx),
    ]
}

pub fn register_keybindings(cx: &mut gpui::App) {
    cx.bind_keys(root_keybindings());
}

#[cfg(test)]
mod tests {
    use gpui::{Action, KeyContext, Keystroke};

    use super::*;

    #[test]
    fn root_bindings_cover_ctrl_and_cmd_without_duplicate_dispatch() {
        let bindings = root_keybindings();
        assert_eq!(bindings.len(), 35);

        let root_ctx = [KeyContext::parse(ROOT_KEY_CONTEXT).expect("valid root context")];
        let other_ctx = [KeyContext::parse("OtherView").expect("valid other context")];
        for binding in &bindings {
            let pred = binding
                .predicate()
                .expect("every root binding must be scoped to AkortRoot");
            assert!(pred.eval(&root_ctx));
            assert!(!pred.eval(&other_ctx));
        }

        let expected = [
            ("ctrl-k", TogglePalette.name()),
            ("cmd-k", TogglePalette.name()),
            ("ctrl-b", ToggleSidebar.name()),
            ("cmd-b", ToggleSidebar.name()),
            ("ctrl-j", TogglePanel.name()),
            ("cmd-j", TogglePanel.name()),
            ("escape", DismissTopLayer.name()),
            ("ctrl-1", SwitchTab1.name()),
            ("cmd-1", SwitchTab1.name()),
            ("ctrl-2", SwitchTab2.name()),
            ("cmd-2", SwitchTab2.name()),
            ("ctrl-3", SwitchTab3.name()),
            ("cmd-3", SwitchTab3.name()),
            ("ctrl-4", SwitchTab4.name()),
            ("cmd-4", SwitchTab4.name()),
            ("ctrl-5", SwitchTab5.name()),
            ("cmd-5", SwitchTab5.name()),
            ("ctrl-6", SwitchTab6.name()),
            ("cmd-6", SwitchTab6.name()),
            ("ctrl-n", NewThread.name()),
            ("cmd-n", NewThread.name()),
            ("ctrl-m", OpenRoutePicker.name()),
            ("cmd-m", OpenRoutePicker.name()),
            ("ctrl-,", OpenSettings.name()),
            ("cmd-,", OpenSettings.name()),
            ("ctrl-shift-o", PopOutActive.name()),
            ("cmd-shift-o", PopOutActive.name()),
            ("ctrl-shift-q", QuoteSelection.name()),
            ("cmd-shift-q", QuoteSelection.name()),
            ("ctrl-0", ZoomReset.name()),
            ("cmd-0", ZoomReset.name()),
            ("ctrl-=", ZoomIn.name()),
            ("cmd-=", ZoomIn.name()),
            ("ctrl--", ZoomOut.name()),
            ("cmd--", ZoomOut.name()),
        ];

        for (stroke_src, action_name) in expected {
            let stroke = Keystroke::parse(stroke_src).expect("valid keystroke");
            let matches: Vec<&str> = bindings
                .iter()
                .filter(|b| b.match_keystrokes(std::slice::from_ref(&stroke)) == Some(false))
                .map(|b| b.action().name())
                .collect();
            assert_eq!(
                matches,
                vec![action_name],
                "keystroke `{stroke_src}` should dispatch `{action_name}` exactly once"
            );
        }
    }

    #[test]
    fn escape_precedence_unwinds_all_nineteen_layers_in_order() {
        let mut state = DismissState {
            settings_search_active: true,
            context_menu_open: true,
            account_popover_open: true,
            new_thread_popover_open: true,
            route_picker_open: true,
            command_palette_open: true,
            import_modal_open: true,
            action_prompt_modal_open: true,
            command_center_drawer_open: true,
            shell_dropdown_open: true,
            recovery_drawer_open: true,
            queue_editor_open: true,
            settings_menu_open: true,
            drawer_open: true,
            inline_agent_open: true,
            focused_subtree_active: true,
            selected_agent_active: true,
            settings_open: true,
            management_open: true,
        };

        let mut unwound = Vec::new();
        while let Some(target) = resolve_dismiss_state(&state) {
            unwound.push(target);
            match target {
                DismissTarget::SettingsSearch => state.settings_search_active = false,
                DismissTarget::SettingsMenu => state.settings_menu_open = false,
                DismissTarget::ContextMenu => state.context_menu_open = false,
                DismissTarget::AccountPopover => state.account_popover_open = false,
                DismissTarget::NewThreadPopover => state.new_thread_popover_open = false,
                DismissTarget::RoutePicker => state.route_picker_open = false,
                DismissTarget::CommandPalette => state.command_palette_open = false,
                DismissTarget::ImportModal => state.import_modal_open = false,
                DismissTarget::ActionPromptModal => state.action_prompt_modal_open = false,
                DismissTarget::CommandCenterDrawer => state.command_center_drawer_open = false,
                DismissTarget::ShellDropdown => state.shell_dropdown_open = false,
                DismissTarget::RecoveryDrawer => state.recovery_drawer_open = false,
                DismissTarget::QueueEditor => state.queue_editor_open = false,
                DismissTarget::SidebarDrawer => state.drawer_open = false,
                DismissTarget::InlineAgent => state.inline_agent_open = false,
                DismissTarget::FocusedSubtree => state.focused_subtree_active = false,
                DismissTarget::SelectedAgent => state.selected_agent_active = false,
                DismissTarget::Settings => state.settings_open = false,
                DismissTarget::ManagementView => state.management_open = false,
            }
        }

        assert_eq!(unwound, DismissTarget::LAYERS);
        assert_eq!(resolve_dismiss_state(&DismissState::default()), None);
    }

    #[test]
    fn the_drawer_and_all_above_it_lie_over_the_page() {
        let over = DismissTarget::LAYERS.map(DismissTarget::lies_over_page);
        let drawer = over.iter().filter(|over| **over).count();
        assert!(over[..drawer].iter().all(|over| *over));
        assert_eq!(
            DismissTarget::LAYERS[drawer - 1],
            DismissTarget::CommandCenterDrawer
        );
        let covering = DismissTarget::LAYERS
            .into_iter()
            .filter(|l| l.covers_page());
        assert!(covering.into_iter().all(DismissTarget::lies_over_page));
    }

    #[test]
    fn a_layer_above_the_drawer_goes_first_and_leaves_it_the_page() {
        let drawer = DismissState {
            command_center_drawer_open: true,
            ..Default::default()
        };
        let with_menu = DismissState {
            shell_dropdown_open: true,
            ..drawer
        };
        let with_recovery = DismissState {
            recovery_drawer_open: true,
            ..drawer
        };
        for (state, top) in [
            (drawer, DismissTarget::CommandCenterDrawer),
            (with_menu, DismissTarget::ShellDropdown),
            (with_recovery, DismissTarget::RecoveryDrawer),
        ] {
            assert_eq!(resolve_dismiss_state(&state), Some(top));
            let cover = resolve_page_cover(&state);
            assert_eq!(cover, Some(DismissTarget::CommandCenterDrawer));
        }
    }

    #[test]
    fn platform_chords_and_primary_mod_match_target_os() {
        let plat = Modifiers {
            platform: true,
            ..Modifiers::none()
        };
        let ctrl = Modifiers::control();
        #[cfg(target_os = "macos")]
        {
            assert_eq!(mod_symbol(), "⌘");
            assert_eq!(chord("K").as_ref(), "⌘K");
            assert_eq!(shift_chord("↵").as_ref(), "⌘⇧↵");
            assert!(is_primary_mod(&plat));
            assert!(!is_primary_mod(&ctrl));
        }
        #[cfg(not(target_os = "macos"))]
        {
            assert_eq!(mod_symbol(), "Ctrl+");
            assert_eq!(chord("K").as_ref(), "Ctrl+K");
            assert_eq!(shift_chord("↵").as_ref(), "Ctrl+⇧+↵");
            assert!(is_primary_mod(&ctrl));
            assert!(!is_primary_mod(&plat));
        }
    }
}
