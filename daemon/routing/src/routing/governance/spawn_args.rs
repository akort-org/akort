use super::*;

/// F184: why a spawn call's arguments would bypass server-side routing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpawnBypass {
    OverrideKey(String),
    UnadvertisedPool(String),
    /// A `route_ref` in any shape or kind other than an exact `{kind: pool|pools, id}` object.
    UnsupportedRouteRef,
}

fn normalized_key(key: &str) -> String {
    key.chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

pub(super) fn is_override_key(key: &str) -> bool {
    let normalized = normalized_key(key);
    OVERRIDE_EXACT.contains(&normalized.as_str())
        || OVERRIDE_STEMS
            .iter()
            .any(|stem| normalized.starts_with(stem) || normalized.ends_with(stem))
}

/// F227: nested or aliased `route_ref` spellings are refused wherever they appear.
fn is_route_ref_alias(key: &str) -> bool {
    let normalized = normalized_key(key);
    normalized.starts_with("routeref") || normalized.ends_with("routeref")
}

fn scan_overrides(value: &Value) -> Result<(), SpawnBypass> {
    match value {
        Value::Object(map) => map.iter().try_for_each(|(key, nested)| {
            if is_override_key(key) || is_route_ref_alias(key) {
                Err(SpawnBypass::OverrideKey(key.clone()))
            } else {
                scan_overrides(nested)
            }
        }),
        Value::Array(items) => items.iter().try_for_each(scan_overrides),
        _ => Ok(()),
    }
}

/// F184 typed check on the decoded `route_ref`, whatever wire form produced it.
pub fn authorize_route_ref(
    route_ref: Option<&v1::Ref>,
    advertised_pools: &BTreeSet<String>,
) -> Result<(), SpawnBypass> {
    let Some(route_ref) = route_ref else {
        return Ok(());
    };
    if !matches!(route_ref.kind.as_str(), "pool" | "pools")
        || route_ref.id.is_empty()
        || route_ref.id.trim() != route_ref.id
    {
        return Err(SpawnBypass::UnsupportedRouteRef);
    }
    if advertised_pools.contains(&route_ref.id) {
        Ok(())
    } else {
        Err(SpawnBypass::UnadvertisedPool(route_ref.id.clone()))
    }
}

fn raw_route_ref(raw: &Map<String, Value>) -> Result<v1::Ref, SpawnBypass> {
    let unsupported = || SpawnBypass::UnsupportedRouteRef;
    if raw
        .keys()
        .any(|key| !ROUTE_REF_FIELDS.contains(&key.as_str()))
    {
        return Err(unsupported());
    }
    let text = |field: &str| match raw.get(field) {
        None => Ok(String::new()),
        Some(Value::String(value)) => Ok(value.clone()),
        Some(_) => Err(unsupported()),
    };
    let revision = match raw.get("revision") {
        None => 0,
        Some(value) => value.as_u64().ok_or_else(unsupported)?,
    };
    Ok(v1::Ref {
        kind: text("kind")?,
        id: text("id")?,
        revision,
        environment_id: text("environment_id")?,
    })
}

/// F227: no override key or `route_ref` alias at any depth and only an exactly understood top-level `route_ref`.
pub fn check_spawn_args(
    args: &Map<String, Value>,
    advertised_pools: &BTreeSet<String>,
) -> Result<(), SpawnBypass> {
    for (key, value) in args {
        if key == "route_ref" {
            scan_overrides(value)?;
        } else if is_override_key(key) || is_route_ref_alias(key) {
            return Err(SpawnBypass::OverrideKey(key.clone()));
        } else {
            scan_overrides(value)?;
        }
    }
    match args.get("route_ref") {
        None => Ok(()),
        Some(Value::Null) => Err(SpawnBypass::UnsupportedRouteRef),
        Some(Value::Object(raw)) => {
            authorize_route_ref(Some(&raw_route_ref(raw)?), advertised_pools)
        }
        Some(_) => Err(SpawnBypass::UnsupportedRouteRef),
    }
}
