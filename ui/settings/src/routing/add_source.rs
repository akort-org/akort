//! What is typed on Add account, kept for the session; secrets are keychain or vault references, never raw tokens.

use std::sync::Arc;

use akort_accounts::account_name::{NamedAccount, account_home_path, named_account};

use super::*;
use crate::settings::needs_subscription;
use crate::settings::widgets::{is_open, toggle_open};
use account_setup::ProviderBinding;
use akort_ui_session::providers::{account_providers, descriptor, hooks};
use akort_ui_session::session::{NamedSignIn, NamedSignInPhase};
use client_key::KeyOwner;

/// How an account is connected without its provider's own sign-in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Way {
    Folder,
    Proxy,
    Custom,
    /// The account a provider offers without any sign-in.
    Keyless,
}

impl Way {
    pub(super) const ALL: [Self; 4] = [Self::Keyless, Self::Folder, Self::Proxy, Self::Custom];

    pub(super) const fn key(self) -> &'static str {
        match self {
            Self::Folder => "folder",
            Self::Proxy => "proxy",
            Self::Custom => "custom",
            Self::Keyless => "keyless",
        }
    }

    /// Key of its disclosure.
    pub(super) const fn row(self) -> &'static str {
        match self {
            Self::Folder => "add-way-folder",
            Self::Proxy => "add-way-proxy",
            Self::Custom => "add-way-custom",
            Self::Keyless => "add-way-keyless",
        }
    }

    const fn kind(self) -> v1::AccountSourceKind {
        match self {
            Self::Folder | Self::Keyless => v1::AccountSourceKind::Local,
            Self::Proxy => v1::AccountSourceKind::Cliproxy,
            Self::Custom => v1::AccountSourceKind::Custom,
        }
    }

    /// The way that fits a provider without a sign-in the host can run.
    pub(super) fn fitting(provider: &v1::ProviderDescriptor) -> Option<Self> {
        let hooks = hooks(provider);
        if hooks.browser_login {
            None
        } else if hooks.endpoint {
            Some(Self::Custom)
        } else {
            Some(Self::Folder)
        }
    }

    pub(super) fn connects(self, provider: &v1::ProviderDescriptor) -> bool {
        let hooks = hooks(provider);
        match self {
            Self::Folder => hooks.auth_import || hooks.isolated_home,
            Self::Proxy => true,
            Self::Custom => hooks.endpoint,
            Self::Keyless => !provider.keyless_label.is_empty(),
        }
    }

    /// Whether the way asks for the two keys of a CLIProxy account instead of a reference.
    pub(super) fn takes_two_keys(self, provider_key: &str) -> bool {
        self != Self::Keyless && add_source_draft::holds_two_keys(self.kind(), provider_key)
    }

    /// Whether the way can carry a stored key for the provider.
    pub(super) fn takes_key(self, provider: &v1::ProviderDescriptor) -> bool {
        match self {
            Self::Folder | Self::Keyless => false,
            Self::Proxy => true,
            Self::Custom => hooks(provider).endpoint_accepts_stored_key,
        }
    }

    /// The ways of the chosen provider; before a choice, of any that takes accounts.
    pub(super) fn offered(
        snapshot: &StoreSnapshot,
        binding: Option<&ProviderBinding>,
    ) -> Vec<Self> {
        let chosen = binding.map(|bound| descriptor(snapshot, &bound.provider));
        let providers: Vec<_> = match chosen {
            Some(chosen) => chosen.into_iter().collect(),
            None => account_providers(snapshot).collect(),
        };
        // A keyless account is named by its provider, so it needs one.
        let connects = |way: &Self| {
            (*way != Self::Keyless || binding.is_some())
                && providers.iter().any(|provider| way.connects(provider))
        };
        Self::ALL.into_iter().filter(connects).collect()
    }
}

/// `None` follows the name until the user types something else.
#[derive(Debug, Clone, Default)]
struct FolderDraft {
    id: Option<String>,
    home: Option<String>,
    signed_in_as: String,
}

#[derive(Debug, Clone, Default)]
struct RemoteDraft {
    address: String,
    scheme: Option<&'static str>,
    secret_ref: String,
}

/// Belongs to one provider and never follows the user to another.
#[derive(Debug, Clone, Default)]
struct ProviderDraft {
    folder: FolderDraft,
    proxy: RemoteDraft,
    custom: RemoteDraft,
}

impl ProviderDraft {
    fn remote(&mut self, way: Way) -> &mut RemoteDraft {
        match way {
            Way::Custom => &mut self.custom,
            Way::Folder | Way::Proxy | Way::Keyless => &mut self.proxy,
        }
    }
}

/// One window's Add account page; its provider changes only through [`bind_for_visit`].
#[derive(Debug, Clone, Default)]
pub(super) struct AddSourceForm {
    /// The visit of Add account the binding was made in.
    visit: Option<u64>,
    binding: Option<ProviderBinding>,
    pub(super) name: String,
    drafts: HashMap<Arc<str>, ProviderDraft>,
    /// The way the last submission was made from.
    pub(super) sent: Option<Way>,
}

impl AddSourceForm {
    pub(super) fn binding(&self) -> Option<ProviderBinding> {
        self.binding.clone()
    }

    fn draft_for_edit(&mut self) -> Option<&mut ProviderDraft> {
        let provider = self.binding.as_ref()?.provider.clone();
        Some(self.drafts.entry(provider).or_default())
    }

    fn provider_draft(&self) -> ProviderDraft {
        self.binding
            .as_ref()
            .and_then(|bound| self.drafts.get(&bound.provider).cloned())
            .unwrap_or_default()
    }

    pub(super) fn named(&self) -> Option<NamedAccount> {
        named_account(&self.binding.as_ref()?.provider, &self.name).ok()
    }

    /// The sign-in for the provider and name on screen.
    pub(super) fn sign_in<'a>(&self, session: &'a DesktopSession) -> Option<&'a NamedSignIn> {
        let (provider, named) = (&self.binding.as_ref()?.provider, self.named()?);
        session
            .named_sign_ins()
            .iter()
            .find(|sign_in| sign_in.is_for(provider, &named.account_id))
    }

    fn folder_id(&self) -> String {
        self.provider_draft()
            .folder
            .id
            .or_else(|| Some(self.named()?.account_id))
            .unwrap_or_default()
    }

    fn folder_home(&self, accounts_root: Option<&str>) -> String {
        if let Some(home) = self.provider_draft().folder.home {
            return home;
        }
        let id = self.folder_id();
        match (accounts_root, &self.binding) {
            (Some(root), Some(bound)) if !id.trim().is_empty() => {
                account_home_path(root, &bound.provider, id.trim())
            }
            _ => String::new(),
        }
    }

    pub(super) fn scheme(&self, way: Way) -> Option<&'static str> {
        self.provider_draft().remote(way).scheme
    }

    pub(super) fn toggle_scheme(&mut self, way: Way, scheme: &'static str) {
        if let Some(draft) = self.draft_for_edit() {
            let current = &mut draft.remote(way).scheme;
            *current = (*current != Some(scheme)).then_some(scheme);
        }
    }

    fn clear_way(&mut self, way: Way) {
        if let Some(draft) = self.draft_for_edit() {
            match way {
                Way::Folder => draft.folder = FolderDraft::default(),
                Way::Proxy | Way::Custom => *draft.remote(way) = RemoteDraft::default(),
                Way::Keyless => {}
            }
        }
    }

    /// What `way` would send; `None` until a provider is chosen.
    fn draft(&self, way: Way, snapshot: &StoreSnapshot) -> Option<AddSourceDraft> {
        let provider = &self.binding.as_ref()?.provider;
        let takes_key = !way.takes_two_keys(provider)
            && descriptor(snapshot, provider).is_some_and(|d| way.takes_key(d));
        let mut typed = self.provider_draft();
        let mut draft = AddSourceDraft {
            source_id: String::new(),
            harness_key: provider.to_string(),
            kind: way.kind(),
            label: self.name.clone(),
            upstream_identity: String::new(),
            base_url: String::new(),
            secret_scheme: None,
            secret_ref_override: String::new(),
            client_key_ref: None,
            home_path: String::new(),
        };
        if way == Way::Folder {
            draft.source_id = self.folder_id();
            draft.home_path = self
                .folder_home(snapshot.accounts_root.as_deref())
                .trim()
                .to_owned();
            draft.upstream_identity = typed.folder.signed_in_as;
        } else {
            let remote = typed.remote(way);
            draft.source_id = self.named().map(|n| n.account_id).unwrap_or_default();
            // The host keeps one account per identity, and a proxied one has none of its own.
            draft.upstream_identity = format!("{}:{}", way.key(), draft.source_id);
            draft.base_url = remote.address.trim().to_owned();
            if takes_key {
                draft.secret_scheme = remote.scheme.map(str::to_owned);
                draft.secret_ref_override = remote.secret_ref.clone();
            }
        }
        Some(draft)
    }
}

/// A text field of the page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Field {
    Name,
    FolderId,
    FolderHome,
    SignedInAs,
    Address(Way),
    SecretRef(Way),
}

impl Field {
    pub(super) const fn key(self) -> &'static str {
        match self {
            Self::Name => "add-account-name",
            Self::FolderId => "add-folder-id",
            Self::FolderHome => "add-folder-home",
            Self::SignedInAs => "add-folder-signed-in-as",
            Self::Address(Way::Custom) => "add-custom-address",
            Self::Address(_) => "add-proxy-address",
            Self::SecretRef(Way::Custom) => "add-custom-secret",
            Self::SecretRef(_) => "add-proxy-secret",
        }
    }

    fn placeholder(self, form: &AddSourceForm) -> String {
        let bound = form.binding.as_ref();
        let provider = bound.map_or("<provider>", |bound| &*bound.provider);
        match self {
            Self::Name => "Work".to_owned(),
            Self::FolderId => format!("{provider}-work"),
            Self::FolderHome => format!("Full path ending in accounts/{provider}/<short id>"),
            Self::SignedInAs => "you@example.com".to_owned(),
            Self::Address(Way::Custom) => "https://gateway.example/v1".to_owned(),
            Self::Address(_) => "https://proxy.example".to_owned(),
            Self::SecretRef(way) => match (form.scheme(way), form.named()) {
                (Some(scheme), Some(named)) => {
                    format!(
                        "{scheme}:akort/account/{provider}/{}/api-key",
                        named.account_id
                    )
                }
                _ => "keychain: or vault: reference (never a raw token)".to_owned(),
            },
        }
    }

    fn text(self, form: &AddSourceForm, accounts_root: Option<&str>) -> String {
        match self {
            Self::Name => form.name.clone(),
            Self::FolderId => form.folder_id(),
            Self::FolderHome => form.folder_home(accounts_root),
            Self::SignedInAs => form.provider_draft().folder.signed_in_as,
            Self::Address(way) => form.provider_draft().remote(way).address.clone(),
            Self::SecretRef(way) => form.provider_draft().remote(way).secret_ref.clone(),
        }
    }

    fn set(self, form: &mut AddSourceForm, text: String) {
        if self == Self::Name {
            form.name = text;
            return;
        }
        let Some(draft) = form.draft_for_edit() else {
            return;
        };
        match self {
            Self::Name => {}
            Self::FolderId => draft.folder.id = Some(text),
            Self::FolderHome => draft.folder.home = Some(text),
            Self::SignedInAs => draft.folder.signed_in_as = text,
            Self::Address(way) => draft.remote(way).address = text,
            Self::SecretRef(way) => draft.remote(way).secret_ref = text,
        }
    }
}

pub(super) fn with_form<R>(session_id: EntityId, edit: impl FnOnce(&mut AddSourceForm) -> R) -> R {
    edit(
        ui_state()
            .lock()
            .add_source_forms
            .entry(session_id)
            .or_default(),
    )
}

/// Fills in the name a capture shows.
pub(super) fn prefill_account_name(session_id: EntityId, name: &str) {
    with_form(session_id, |form| form.name = name.to_owned());
}

/// Forgets a session's page, as entity ids repeat across test apps.
pub fn reset_add_account_for_test(session_id: EntityId) {
    with_form(session_id, |form| *form = AddSourceForm::default());
    reset_add_source_submission_state(session_id);
}

/// The input of `field`, showing what the form holds for the provider on screen.
pub(super) fn text_input(
    field: Field,
    accounts_root: Option<&str>,
    cx: &mut Context<DesktopSession>,
) -> Entity<TextInput> {
    let session_id = cx.entity_id();
    let (placeholder, text) = with_form(session_id, |form| {
        (field.placeholder(form), field.text(form, accounts_root))
    });
    let mut cfg = TextInputConfig::single_line(placeholder);
    if field == Field::Name {
        cfg.font_size = theme::size::NODE_TITLE;
    } else {
        cfg.monospace = true;
        cfg.font_size = theme::size::MONO_LOG;
        cfg.line_height = theme::size::MONO_LOG_LINE;
    }
    let input = text_input::input_for(&format!("{}-{session_id}", field.key()), cfg, cx);
    if needs_subscription(&input, cx) {
        cx.subscribe(&input, move |_, _entity, event, cx| {
            if let TextInputEvent::Change(next) = event {
                with_form(session_id, |form| field.set(form, next.clone()));
                cx.notify();
            }
        })
        .detach();
    }
    input.update(cx, |input, cx| input.sync_external(&text, cx));
    input
}

/// Forgets the last outcome; a request still running keeps its slot so its result is handled.
pub(super) fn drop_settled_outcome(session_id: EntityId) {
    let pending = matches!(
        add_source_submission_state(session_id),
        AddSourceSubmissionState::Pending { .. }
    );
    if !pending {
        reset_add_source_submission_state(session_id);
    }
}

/// A sign-in the last visit saw through makes room for the next account.
fn forget_connected(session: &DesktopSession, cx: &mut Context<DesktopSession>) {
    let session_id = cx.entity_id();
    let Some(sign_in) = with_form(session_id, |form| form.sign_in(session).cloned()) else {
        return;
    };
    if session.named_sign_in_phase(&sign_in) != NamedSignInPhase::Added {
        return;
    }
    with_form(session_id, |form| form.name.clear());
    let this = cx.weak_entity();
    cx.defer(move |cx| {
        this.update(cx, |session, cx| {
            session.dismiss_named_sign_in(&sign_in.provider, &sign_in.account.account_id, cx);
        })
        .ok();
    });
}

/// The binding of the form on screen. Opening the page binds it anew; the registry changing under it does not.
pub(super) fn bind_for_visit(
    session: &DesktopSession,
    provider_key: Option<&str>,
    cx: &mut Context<DesktopSession>,
) -> Option<ProviderBinding> {
    let (session_id, visit) = (cx.entity_id(), session.settings_visit_seq());
    let snapshot = &session.snapshot;
    let binding = provider_key.and_then(|key| ProviderBinding::new(snapshot, key));
    let (last_visit, last) = with_form(session_id, |form| (form.visit, form.binding.clone()));
    let same_provider = last.as_ref().map(|b| &b.provider) == binding.as_ref().map(|b| &b.provider);
    if last_visit == Some(visit) && same_provider {
        return last;
    }
    forget_connected(session, cx);
    with_form(session_id, |form| {
        form.binding = binding.clone();
        form.visit = Some(visit);
    });
    drop_settled_outcome(session_id);
    if !same_provider {
        let chosen = binding.as_ref();
        let chosen = chosen.and_then(|bound| descriptor(snapshot, &bound.provider));
        let fitting = chosen.and_then(Way::fitting);
        for way in Way::ALL {
            if is_open(way.row(), cx) != (fitting == Some(way)) {
                toggle_open(way.row().into(), cx);
            }
        }
    }
    binding
}

/// Opens Add account for a provider the host takes accounts for.
pub fn open_add_source_form(
    session: &mut DesktopSession,
    provider_key: &str,
    cx: &mut Context<DesktopSession>,
) {
    if let Err(reason) = account_setup::account_provider(&session.snapshot, provider_key) {
        tracing::warn!(provider_key, reason, "no account form for this provider");
        return;
    }
    accounts::open_add_account(session, Some(provider_key), cx);
}

/// Leaves the page with its draft kept.
pub(super) fn close_form(session: &mut DesktopSession, cx: &mut Context<DesktopSession>) {
    drop_settled_outcome(cx.entity_id());
    session.open_settings(SettingsPage::Accounts, cx);
}

/// Clears what was typed for `way`; the name stays.
pub(super) fn clear_way(way: Way, cx: &mut Context<DesktopSession>) {
    drop_settled_outcome(cx.entity_id());
    let binding = with_form(cx.entity_id(), |form| {
        form.clear_way(way);
        form.binding()
    });
    if let Some(bound) = binding.filter(|bound| way.takes_two_keys(&bound.provider)) {
        client_key::forget(&KeyOwner::new_account(&bound.provider), cx);
    }
    cx.notify();
}

/// Empties the form after `sent` was stored, unless the user changed anything since sending it.
pub(super) fn clear_sent_draft(
    sent: &AddSourceDraft,
    snapshot: &StoreSnapshot,
    cx: &mut Context<DesktopSession>,
) {
    with_form(cx.entity_id(), |form| {
        let way = form
            .sent
            .filter(|way| form.draft(*way, snapshot).as_ref() == Some(sent));
        if let Some(way) = way {
            form.clear_way(way);
            form.name.clear();
        }
    });
    cx.notify();
}

/// True when an account or sign-in source already has `id`; the host compares them without case.
#[doc(hidden)]
pub fn id_taken(snapshot: &StoreSnapshot, id: &str) -> bool {
    let mut ids = snapshot
        .accounts
        .keys()
        .chain(snapshot.account_sources.keys());
    ids.any(|other| other.eq_ignore_ascii_case(id))
}

/// Sends the draft for the provider it is bound to, if that provider still takes accounts.
pub(super) fn submit_way(session: &mut DesktopSession, way: Way, cx: &mut Context<DesktopSession>) {
    let session_id = cx.entity_id();
    if matches!(
        add_source_submission_state(session_id),
        AddSourceSubmissionState::Pending { .. }
    ) {
        return;
    }
    let form = with_form(session_id, |form| {
        form.sent = Some(way);
        form.clone()
    });
    let snapshot = &session.snapshot;
    let draft = form.draft(way, snapshot);
    let (Some(binding), Some(draft)) = (form.binding, draft) else {
        return;
    };
    let next_priority = account_setup::next_source_priority(snapshot, &binding.provider);
    let refusal = binding.refusal(snapshot).or_else(|| {
        let offered = Way::offered(snapshot, Some(&binding)).contains(&way);
        (!offered).then(|| "This provider no longer takes accounts this way.".to_owned())
    });
    if way == Way::Keyless {
        match refusal {
            Some(reason) => fail_add_source(reason, cx),
            None => {
                add_source_submit::submit_keyless(session, &binding.provider, next_priority, cx)
            }
        }
        return;
    }
    let refusal = refusal.or_else(|| {
        named_account(&binding.provider, &form.name)
            .err()
            .map(str::to_owned)
    });
    let refusal = refusal.or_else(|| {
        id_taken(snapshot, draft.source_id.trim())
            .then(|| "Another account already uses this name or short id.".to_owned())
    });
    if let Some(reason) = refusal {
        fail_add_source(reason, cx);
        return;
    }
    if way.takes_two_keys(&binding.provider) {
        proxy_keys::save(session, draft, next_priority, cx);
    } else {
        submit_add_account_source(session, draft, next_priority, cx);
    }
}
