use super::*;

/// Removing a source disables it; `account_sources_never_deleted` keeps the row for history.
#[doc(hidden)]
pub fn remove_account_source(
    tx: &mut Tx,
    request: &v1::RemoveAccountSourceRequest,
    admitted: AdmittedAccountOp,
) -> Decision {
    let Admitted::Remove = admitted.admitted()? else {
        return Err(crate::error::invalid());
    };
    if request.source_id.is_empty() {
        return Err(crate::error::invalid());
    }
    let row = disable(tx.sql, &request.source_id, tx.now.timestamp_millis()).map_err(rejection)?;
    sync_routable_account_in_tx(tx, &row);
    Ok(Accepted::completed(row.generation, Some(source_ref(&row))))
}

/// `source_ids` is the complete new priority order of `harness_key`'s sources.
#[doc(hidden)]
pub fn reorder_account_sources(
    tx: &mut Tx,
    request: &v1::ReorderAccountSourcesRequest,
) -> Decision {
    reorder(tx.sql, request, tx.now.timestamp_millis()).map_err(rejection)
}

fn reorder(
    sql: &Connection,
    request: &v1::ReorderAccountSourcesRequest,
    now_ms: i64,
) -> Result<Accepted, AccountError> {
    if !akort_proto::ACCOUNT_PROVIDERS.contains(&request.harness_key.as_str()) {
        return Err(AccountError::Invalid {
            field: "harness_key",
            reason: "not a supported account provider".into(),
        });
    }
    let mut named = HashSet::new();
    if !request
        .source_ids
        .iter()
        .all(|id| named.insert(id.as_str()))
    {
        return Err(AccountError::Invalid {
            field: "source_ids",
            reason: "names a source twice".into(),
        });
    }
    atomic(sql, || {
        let rows = list(sql, &request.harness_key)?;
        let existing: HashSet<&str> = rows.iter().map(|row| row.account_id.as_str()).collect();
        if existing != named {
            return Err(AccountError::Invalid {
                field: "source_ids",
                reason: format!(
                    "must name every {} account source exactly once",
                    request.harness_key
                ),
            });
        }
        for (priority, account_id) in request.source_ids.iter().enumerate() {
            set_priority(sql, account_id, priority as u32, now_ms)?;
        }
        Ok(Accepted::completed(1, None))
    })
}

pub fn list_account_sources(
    sql: &Connection,
    request: &v1::ListAccountSourcesRequest,
) -> Result<v1::ListAccountSourcesResponse, DaemonError> {
    let filter = request
        .window
        .as_ref()
        .map(|window| window.filter.trim())
        .unwrap_or_default();
    let provider = filter.strip_prefix("harness_key=").unwrap_or(filter);
    let scoped = (!provider.is_empty()).then_some(provider);
    let page = request
        .window
        .as_ref()
        .and_then(|window| window.page.as_ref());
    let size = page
        .map(|page| page.page_size as usize)
        .filter(|size| *size > 0)
        .unwrap_or(crate::paging::DEFAULT_PAGE_SIZE)
        .min(crate::paging::MAX_PAGE_SIZE);
    let scope = format!(
        "{:016x}",
        crate::clock::fnv64(&[b"account_sources".as_slice(), provider.as_bytes()])
    );
    let token = page.map_or("", |page| page.page_token.as_str());
    let after = match token {
        "" => None,
        token => Some(
            token
                .split_once('.')
                .filter(|(hash, _)| *hash == scope)
                .and_then(|(_, key)| decode_page_key(key))
                .ok_or_else(|| {
                    DaemonError::Invalid("malformed account source page_token".into())
                })?,
        ),
    };
    let sql_error = |error: rusqlite::Error| DaemonError::Invalid(error.to_string());
    let total: i64 = sql
        .query_row(
            "SELECT COUNT(*) FROM account_sources WHERE ?1 IS NULL OR provider = ?1",
            params![scoped],
            |row| row.get(0),
        )
        .map_err(sql_error)?;
    let (after_provider, after_priority, after_id) = match &after {
        Some((provider, priority, id)) => (Some(provider.as_str()), *priority, Some(id.as_str())),
        None => (None, 0, None),
    };
    let mut stmt = sql
        .prepare(&format!(
            "SELECT {COLUMNS} FROM account_sources
             WHERE (?1 IS NULL OR provider = ?1)
               AND (?2 IS NULL OR provider > ?2 OR (provider = ?2
                 AND (priority > ?3 OR (priority = ?3 AND account_id > ?4))))
             ORDER BY provider, priority, account_id LIMIT ?5"
        ))
        .map_err(sql_error)?;
    let rows = stmt
        .query_map(
            params![
                scoped,
                after_provider,
                after_priority,
                after_id,
                (size + 1) as i64
            ],
            read_row,
        )
        .map_err(sql_error)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(sql_error)?
        .into_iter()
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| DaemonError::Invalid(error.to_string()))?;
    let (mut out, mut bytes) = (Vec::new(), 0usize);
    for row in rows.iter().take(size) {
        let wire = to_wire(row);
        let len = prost::Message::encoded_len(&wire);
        if out.is_empty() && len > crate::paging::MAX_PAGE_BYTES {
            return Err(DaemonError::Invalid(
                "account source row exceeds page byte limit".into(),
            ));
        }
        if bytes + len > crate::paging::MAX_PAGE_BYTES {
            break;
        }
        bytes += len;
        out.push(wire);
    }
    let has_more = rows.len() > out.len();
    let next_page_token = match has_more {
        true => {
            let last = page_key(&rows[out.len() - 1]);
            let hex: String = last.bytes().map(|b| format!("{b:02x}")).collect();
            format!("{scope}.{hex}")
        }
        false => String::new(),
    };
    Ok(v1::ListAccountSourcesResponse {
        page: Some(v1::PageInfo {
            next_page_token,
            has_more,
            total_count_hint: Some(total as u64),
        }),
        rows: out,
        at: None,
        accounts_root: None,
        ..Default::default()
    })
}

/// A row's `(provider, priority, account_id)` position as a page token key.
fn page_key(account: &AccountSource) -> String {
    format!(
        "{}\0{}\0{}",
        account.provider, account.priority, account.account_id
    )
}

/// The hex `page_key` a token carries, back as `(provider, priority, account_id)`.
fn decode_page_key(hex: &str) -> Option<(String, u32, String)> {
    let bytes = (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok())
        .collect::<Option<Vec<u8>>>()?;
    let key = String::from_utf8(bytes).ok()?;
    let mut parts = key.splitn(3, '\0');
    let (provider, priority, account_id) = (parts.next()?, parts.next()?, parts.next()?);
    if provider.is_empty() || account_id.is_empty() {
        return None;
    }
    Some((
        provider.to_owned(),
        priority.parse().ok()?,
        account_id.to_owned(),
    ))
}

pub(super) fn to_wire(account: &AccountSource) -> v1::AccountSource {
    let (owner, _) = account.binding.refresh_owner();
    v1::AccountSource {
        r#ref: Some(source_ref(account)),
        kind: Some(account.binding.kind() as i32),
        harness_key: account.provider.clone(),
        priority: account.priority,
        enabled: account.enabled,
        base_url: account.binding.base_url().map(str::to_owned),
        secret_ref: account.binding.secret_ref().map(str::to_owned),
        upstream_identity: account.provider_account_id.clone(),
        refresh_owner: Some(owner as i32),
        home_path: account.binding.home_path(),
        generation: account.generation,
        label: account.label.clone(),
        client_key_ref: account.client_secret_ref.clone(),
    }
}

#[doc(hidden)]
pub fn source_ref(account: &AccountSource) -> v1::Ref {
    v1::Ref {
        kind: "account_sources".into(),
        id: account.account_id.clone(),
        revision: account.generation,
        ..Default::default()
    }
}

#[doc(hidden)]
pub fn wire_source(source: Option<&v1::AccountSource>) -> Result<&v1::AccountSource, AccountError> {
    source.ok_or(AccountError::Invalid {
        field: "source",
        reason: "missing".into(),
    })
}

/// A wire source as a pool account; with `mint_id`, an empty `ref.id` gets a fresh UUIDv7.
#[doc(hidden)]
pub fn new_account_from_wire(
    source: &v1::AccountSource,
    mint_id: bool,
) -> Result<NewAccount, AccountError> {
    new_account_from_wire_with_pool(source, mint_id, None)
}

#[doc(hidden)]
pub fn new_account_from_wire_with_pool(
    source: &v1::AccountSource,
    mint_id: bool,
    pool: Option<&AccountPool>,
) -> Result<NewAccount, AccountError> {
    let id = source.r#ref.as_ref().map_or("", |r| r.id.as_str());
    let account_id = match (id.is_empty(), mint_id) {
        (false, _) => id.to_owned(),
        (true, true) => uuid::Uuid::now_v7().to_string(),
        (true, false) => {
            return Err(AccountError::Invalid {
                field: "ref",
                reason: "must name the account source".into(),
            });
        }
    };
    let missing = |field| AccountError::Invalid {
        field,
        reason: "missing".into(),
    };
    let kind = source
        .kind
        .and_then(|kind| v1::AccountSourceKind::try_from(kind).ok())
        .ok_or_else(|| missing("kind"))?;
    let binding = match kind {
        v1::AccountSourceKind::Local => {
            let home_path = match source.home_path.as_deref().filter(|home| !home.is_empty()) {
                Some(explicit) => PathBuf::from(explicit),
                None => match pool {
                    Some(pool) => {
                        single_component("harness_key", &source.harness_key)?;
                        single_component("account_id", &account_id)?;
                        pool.local_home(&source.harness_key, &account_id)
                    }
                    None => return Err(missing("home_path")),
                },
            };
            Binding::Local { home_path }
        }
        v1::AccountSourceKind::Cliproxy => Binding::Cliproxy {
            base_url: source.base_url.clone().ok_or_else(|| missing("base_url"))?,
            secret_ref: source
                .secret_ref
                .clone()
                .ok_or_else(|| missing("secret_ref"))?,
        },
        v1::AccountSourceKind::Custom => Binding::Custom {
            base_url: source.base_url.clone().ok_or_else(|| missing("base_url"))?,
            secret_ref: source.secret_ref.clone(),
        },
    };
    Ok(NewAccount {
        account_id,
        provider: source.harness_key.clone(),
        provider_account_id: source.upstream_identity.clone(),
        priority: source.priority,
        binding,
    })
}

#[doc(hidden)]
pub fn rejection(error: AccountError) -> Rejection {
    use crate::error::{invalid, issue, not_found};
    use v1::IssueCode;
    tracing::debug!(%error, "account source command refused");
    match error {
        AccountError::NotFound(_) => not_found(),
        AccountError::Duplicate(_) | AccountError::MoveTokenMismatch(_) => {
            issue(IssueCode::RevisionConflict)
        }
        AccountError::AliasConflict {
            active_account_id, ..
        } => issue(IssueCode::GateBlocked)
            .with_blockers(v1::Ref {
                kind: "account_sources".into(),
                id: active_account_id,
                ..Default::default()
            })
            .with_count(1),
        AccountError::MoveInProgress { .. }
        | AccountError::RefreshFenced { .. }
        | AccountError::FenceMismatch { .. }
        | AccountError::OwnerNotQuiesced { .. }
        | AccountError::RemoteNotEnabled { .. }
        | AccountError::UpstreamReactivated { .. }
        | AccountError::UnsupportedBinding { .. }
        | AccountError::Exhausted(_) => issue(IssueCode::GateBlocked),
        AccountError::Invalid { .. }
        | AccountError::LoginConflict { .. }
        | AccountError::HomeContainment { .. }
        | AccountError::LiveHome { .. }
        | AccountError::InvalidMove(_)
        | AccountError::Sql(_)
        | AccountError::Daemon(_)
        | AccountError::Credential(_)
        | AccountError::Session(_) => invalid(),
    }
}

/// Nests in the caller's transaction (or opens one), so a rejection rolls back every write it made.
#[doc(hidden)]
pub fn atomic<T>(
    sql: &Connection,
    body: impl FnOnce() -> Result<T, AccountError>,
) -> Result<T, AccountError> {
    sql.execute_batch("SAVEPOINT account_pool")?;
    match body() {
        Ok(value) => {
            sql.execute_batch("RELEASE account_pool")?;
            Ok(value)
        }
        Err(error) => {
            sql.execute_batch("ROLLBACK TO account_pool; RELEASE account_pool")?;
            Err(error)
        }
    }
}

/// The `v1::Harness` key an `account_sources.provider` routes under.
pub fn harness_for_provider(provider: &str) -> &str {
    match provider {
        "local_v1" => super::super::governance::LOCAL_V1_ADAPTER,
        other => other,
    }
}

/// The `account_sources.provider` of a `v1::Harness` key; the inverse of [`harness_for_provider`].
pub fn provider_for_harness(harness_key: &str) -> &str {
    match harness_key {
        super::super::governance::LOCAL_V1_ADAPTER => "local_v1",
        other => other,
    }
}
