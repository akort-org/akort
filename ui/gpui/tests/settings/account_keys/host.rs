//! The in-memory host with the daemon's rules for the two keys of a CLIProxy account, which it does not have itself.

use std::any::Any;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use akort_client::v1::{self, AccountSecretKind as Kind, IssueCode, ReceiptPhase};
use akort_client::{AkortClient, ClientError, Inbound, Rpc};
use akort_client_core::{for_each_extended_unary_rpc, for_each_unary_rpc};
use parking_lot::Mutex;
use tokio_stream::wrappers::ReceiverStream;

const SAME_KEYS: &str =
    "account source field secret is invalid: the client key must differ from the management key";

#[derive(Default)]
pub struct KeyHost {
    /// CLIProxy accounts by id, listed with those of the in-memory host.
    pub sources: Mutex<BTreeMap<String, v1::AccountSource>>,
    /// Accounts the provider or proxy rejects, with the text for it.
    pub marks: Mutex<BTreeMap<String, String>>,
    /// The keys the host holds.
    pub held: Mutex<BTreeMap<(String, i32), String>>,
    /// Every key it was asked to store.
    pub asked: Mutex<Vec<(Kind, String)>>,
    pub added: Mutex<Vec<v1::AddAccountSourceRequest>>,
    pub updated: Mutex<Vec<v1::AccountSource>>,
    pub statuses: Mutex<Vec<v1::SetAccountStatusRequest>>,
    pub reads_fail: AtomicBool,
    pub refuse_add: Mutex<Option<IssueCode>>,
    pub refuse_status: Mutex<Option<IssueCode>>,
}

fn receipt(request_id: String, refused: Option<IssueCode>) -> v1::Receipt {
    let phase = match refused {
        Some(_) => ReceiptPhase::Rejected,
        None => ReceiptPhase::Completed,
    };
    v1::Receipt {
        client_request_id: request_id,
        phase: Some(phase as i32),
        issue: refused.map(|code| v1::Issue {
            code: Some(code as i32),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn request_id(meta: Option<&v1::CommandMeta>) -> String {
    meta.map_or_else(String::new, |meta| meta.client_request_id.clone())
}

fn id_of(source: &v1::AccountSource) -> String {
    let own = source.r#ref.as_ref();
    own.map_or_else(String::new, |own| own.id.clone())
}

pub fn set_generation(source: &mut v1::AccountSource, generation: u64) {
    source.generation = generation;
    source.r#ref.get_or_insert_default().revision = generation;
}

impl KeyHost {
    pub fn hold(&self, id: &str, kind: Kind, key: &str) {
        let mut held = self.held.lock();
        held.insert((id.to_owned(), kind as i32), key.to_owned());
    }

    fn store(
        &self,
        request: &v1::StoreAccountSecretRequest,
    ) -> Result<v1::StoreAccountSecretResponse, ClientError> {
        let kind = request.kind.and_then(|kind| Kind::try_from(kind).ok());
        let kind = kind.expect("a kind");
        let other = match kind {
            Kind::Management => Kind::Client,
            Kind::Client => Kind::Management,
        };
        let key = String::from_utf8(request.secret.clone()).expect("text");
        self.asked.lock().push((kind, key.clone()));
        let id = request.source_id.clone();
        let mut held = self.held.lock();
        if held.get(&(id.clone(), other as i32)) == Some(&key) {
            return Err(ClientError::InvalidArgument(SAME_KEYS.into()));
        }
        let name = |entry: &str| format!("vault:akort/account/claude/{id}/{entry}");
        let is_known = held.insert((id.clone(), kind as i32), key.clone()) == Some(key);
        let secret_ref = match (kind, self.sources.lock().get_mut(&id)) {
            (Kind::Management, _) => name("api-key"),
            (Kind::Client, None) => name("client-key/a"),
            (Kind::Client, Some(row)) => match row.client_key_ref.clone() {
                Some(active) if is_known => active,
                active => {
                    let is_first = active.is_some_and(|active| active.ends_with("/a"));
                    let fresh = name(if is_first {
                        "client-key/b"
                    } else {
                        "client-key/a"
                    });
                    row.client_key_ref = Some(fresh.clone());
                    let next = row.generation + 1;
                    set_generation(row, next);
                    fresh
                }
            },
        };
        Ok(v1::StoreAccountSecretResponse { secret_ref })
    }

    /// `None` for an account the in-memory host holds.
    fn update(&self, request: &v1::UpdateAccountSourceRequest) -> Option<v1::Receipt> {
        let wanted = request.source.as_ref()?;
        let mut sources = self.sources.lock();
        let row = sources.get_mut(&id_of(wanted))?;
        self.updated.lock().push(wanted.clone());
        let id = request_id(request.meta.as_ref());
        if wanted.generation != row.generation {
            return Some(receipt(id, Some(IssueCode::RevisionConflict)));
        }
        row.enabled = wanted.enabled;
        Some(receipt(id, None))
    }

    fn add(&self, request: &v1::AddAccountSourceRequest) -> Option<v1::Receipt> {
        self.added.lock().push(request.clone());
        if let Some(code) = self.refuse_add.lock().take() {
            return Some(receipt(request_id(request.meta.as_ref()), Some(code)));
        }
        let source = request.source.as_ref()?;
        if source.kind == Some(v1::AccountSourceKind::Cliproxy as i32) {
            let mut row = source.clone();
            set_generation(&mut row, 1);
            self.sources.lock().insert(id_of(source), row);
        }
        None
    }

    fn list_sources(&self, page: &mut v1::ListAccountSourcesResponse) {
        let own = self.sources.lock();
        page.rows.retain(|row| !own.contains_key(&id_of(row)));
        page.rows.extend(own.values().cloned());
    }

    fn list_accounts(&self, page: &mut v1::ListAccountsResponse) {
        for (id, text) in self.marks.lock().iter() {
            let is_it = |row: &v1::Account| row.r#ref.as_ref().is_some_and(|own| own.id == *id);
            let at = page.rows.iter().position(is_it).unwrap_or_else(|| {
                let mut claude = page.rows.iter().filter(|row| row.harness_key == "claude");
                let mut row = claude.next().expect("a Claude account").clone();
                row.label = "Office proxy".to_owned();
                row.r#ref.get_or_insert_default().id = id.clone();
                page.rows.push(row);
                page.rows.len() - 1
            });
            page.rows[at].sign_in_required = Some(text.clone());
        }
    }
}

pub struct KeyClient {
    pub inner: Arc<dyn AkortClient>,
    pub host: Arc<KeyHost>,
}

fn reply<R: Send + 'static, T: 'static>(answer: Result<T, ClientError>) -> Rpc<R> {
    let answer = answer.map(|answer| {
        let answer: Box<dyn Any> = Box::new(answer);
        *answer.downcast::<R>().expect("the answer of this call")
    });
    Box::pin(async move { answer })
}

impl KeyClient {
    fn answer<R: Send + 'static>(&self, request: &dyn Any, ask: impl FnOnce() -> Rpc<R>) -> Rpc<R> {
        if let Some(request) = request.downcast_ref::<v1::StoreAccountSecretRequest>() {
            return reply(self.host.store(request));
        }
        if let Some(request) = request.downcast_ref::<v1::AddAccountSourceRequest>()
            && let Some(refused) = self.host.add(request)
        {
            return reply(Ok(refused));
        }
        if let Some(request) = request.downcast_ref::<v1::UpdateAccountSourceRequest>()
            && let Some(answer) = self.host.update(request)
        {
            return reply(Ok(answer));
        }
        if let Some(request) = request.downcast_ref::<v1::SetAccountStatusRequest>() {
            self.host.statuses.lock().push(request.clone());
            if let Some(code) = self.host.refuse_status.lock().take() {
                return reply(Ok(receipt(request.idempotency_key.clone(), Some(code))));
            }
        }
        let is_read = request.is::<v1::ListAccountSourcesRequest>();
        if is_read && self.host.reads_fail.load(Ordering::Relaxed) {
            return Box::pin(async { Err(ClientError::Transport("host down".into())) });
        }
        let (answer, host) = (ask(), Arc::clone(&self.host));
        Box::pin(async move {
            let mut answer = answer.await?;
            let page: &mut dyn Any = &mut answer;
            if let Some(page) = page.downcast_mut::<v1::ListAccountSourcesResponse>() {
                host.list_sources(page);
            } else if let Some(page) = page.downcast_mut::<v1::ListAccountsResponse>() {
                host.list_accounts(page);
            }
            Ok(answer)
        })
    }
}

macro_rules! impl_extended {
    ($( $module:ident :: $client:ident { $( $method:ident => $rpc:ident ( $req:ident ) -> $resp:ident ; )* } )*) => {
        $($(
            fn $method(&self, request: v1::$req) -> Rpc<v1::$resp> {
                let asked = request.clone();
                self.answer(&asked, || self.inner.$method(request))
            }
        )*)*
    };
}

macro_rules! impl_key_client {
    ($( $module:ident :: $client:ident { $( $method:ident ( $req:ident ) -> $resp:ident ; )* } )*) => {
        impl AkortClient for KeyClient {
            $($(
                fn $method(&self, request: v1::$req) -> Rpc<v1::$resp> {
                    let asked = request.clone();
                    self.answer(&asked, || self.inner.$method(request))
                }
            )*)*

            for_each_extended_unary_rpc!(impl_extended);

            fn sync_events(&self, outbound: ReceiverStream<v1::ClientFrame>) -> Rpc<Inbound> {
                self.inner.sync_events(outbound)
            }
        }
    };
}
for_each_unary_rpc!(impl_key_client);
