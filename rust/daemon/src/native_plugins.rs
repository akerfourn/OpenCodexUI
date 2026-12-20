mod mapping;

use std::collections::{HashMap, VecDeque};
use std::io;
use std::sync::{Arc, Mutex, Weak};

use icu_collator::{Collator, CollatorBorrowed, options::CollatorOptions};
use icu_locale_core::Locale;
use serde_json::{Value, json};

use crate::application_catalog::Source;
use crate::application_wire::invalid;
use crate::native_runtime::{Connected, Context, required};

const DEFAULT_PAGE_SIZE: usize = 50;
const MAX_PAGE_SIZE: usize = 100;
const MAX_CACHED_SOURCES: usize = 3;
const MAX_SAFE_OFFSET: u64 = 9_007_199_254_740_991;

/// Keeps sorted marketplace pages within one desktop connection.
#[derive(Default)]
pub(crate) struct Catalogs {
    entries: Mutex<VecDeque<Entry>>,
    source_updates: Mutex<HashMap<String, Weak<Mutex<()>>>>,
}

struct Entry {
    source_id: String,
    endpoint: Value,
    catalog: Arc<Catalog>,
}

struct Catalog {
    plugins: Vec<Value>,
    load_errors: Vec<String>,
}

impl Catalogs {
    /// Orders catalog loads and mutations for this source while other sources run independently.
    fn gate(&self, source_id: &str) -> Arc<Mutex<()>> {
        let mut updates = self.source_updates.lock().unwrap();
        updates.retain(|_, gate| gate.strong_count() > 0);
        if let Some(gate) = updates.get(source_id).and_then(Weak::upgrade) {
            return gate;
        }
        let gate = Arc::new(Mutex::new(()));
        updates.insert(source_id.into(), Arc::downgrade(&gate));
        gate
    }

    /// Uses an entry only if it was loaded from the currently configured endpoint.
    fn get(&self, source_id: &str, endpoint: &Value) -> Option<Arc<Catalog>> {
        self.entries
            .lock()
            .unwrap()
            .iter()
            .find(|entry| entry.source_id == source_id && entry.endpoint == *endpoint)
            .map(|entry| entry.catalog.clone())
    }

    /// Retains only the three most recently written source catalogs.
    fn insert(&self, source_id: String, endpoint: Value, catalog: Arc<Catalog>) {
        let mut entries = self.entries.lock().unwrap();
        entries.retain(|entry| entry.source_id != source_id);
        if entries.len() == MAX_CACHED_SOURCES {
            entries.pop_front();
        }
        entries.push_back(Entry {
            source_id,
            endpoint,
            catalog,
        });
    }

    /// Drops the browsing snapshot after Codex acknowledges a change.
    fn invalidate(&self, source_id: &str) {
        self.entries
            .lock()
            .unwrap()
            .retain(|entry| entry.source_id != source_id);
    }
}

/// Identifies the desktop marketplace contract owned by the daemon.
pub(crate) fn supports(method: &str) -> bool {
    matches!(
        method,
        "plugins.list"
            | "plugins.installed"
            | "plugins.search"
            | "plugins.refresh"
            | "plugins.read"
            | "plugins.install"
            | "plugins.uninstall"
    )
}

/// Dispatches a marketplace request to the selected Codex app-server generation.
pub(crate) fn execute(context: &Context, request: &Value, method: &str) -> io::Result<Value> {
    let requested = optional_string(request, "sourceId")?;
    let source = Source::select(&context.cache, requested, &context.settings)?;
    let source_id = source.id.as_str();
    match method {
        "plugins.search" if !mapping::blank(search_term(request)?) => {
            let client = context.connect(Some(source_id), false, false, false)?;
            return search(&client, request);
        }
        "plugins.installed" | "plugins.read" => {
            let client = context.connect(Some(source_id), false, false, false)?;
            if method == "plugins.installed" {
                return mapping::installed(
                    client.call("opencodex/plugin/installed", json!({}))?,
                    requested,
                );
            }
            return mapping::detail(client.call("opencodex/plugin/read", target(request)?)?);
        }
        _ => {}
    }

    let catalogs = &context.plugin_catalogs;
    let gate = catalogs.gate(source_id);
    let _operation = gate.lock().unwrap();
    let endpoint = catalog_endpoint(context, &source);
    if method == "plugins.search"
        && let Some(catalog) = catalogs.get(source_id, &endpoint)
    {
        return Ok(page(&catalog, request));
    }
    let client = context.connect(Some(source_id), false, false, false)?;
    match method {
        "plugins.list" | "plugins.refresh" | "plugins.search" => {
            load(context, &client, request, method, endpoint)
        }
        "plugins.install" => {
            let raw = change(
                &client,
                catalogs,
                "opencodex/plugin/install",
                target(request)?,
            )?;
            mapping::install(raw)
        }
        "plugins.uninstall" => {
            change(
                &client,
                catalogs,
                "opencodex/plugin/uninstall",
                json!({"pluginId":required(request,"pluginId")?}),
            )?;
            Ok(json!({"ok":true}))
        }
        _ => Err(invalid("Unknown plugin request.")),
    }
}

/// Refreshes installed state after an acknowledgement or a transport failure with an unknown outcome.
fn change(
    client: &Connected<'_>,
    catalogs: &Catalogs,
    method: &'static str,
    params: Value,
) -> io::Result<Value> {
    let result = client.call(method, params);
    if !matches!(&result, Err(error) if error.kind() == io::ErrorKind::InvalidInput) {
        catalogs.invalidate(&client.source_id);
    }
    result
}

/// Refreshes one source, saving only the data used by bounded browsing.
fn load(
    context: &Context,
    client: &Connected<'_>,
    request: &Value,
    method: &str,
    endpoint: Value,
) -> io::Result<Value> {
    let params = if method == "plugins.refresh" {
        json!({"forceRefetch":true})
    } else {
        json!({})
    };
    let raw = client.call("opencodex/plugin/list", params)?;
    let locale = context.options["locale"]
        .as_str()
        .and_then(|value| Locale::try_from_str(value).ok());
    let sort = collator(locale);
    let list = mapping::list(raw, request["sourceId"].as_str(), &sort)?;
    let result = if method == "plugins.list" {
        list.result()
    } else {
        Value::Null
    };
    let catalog = Arc::new(Catalog::new(list, &sort));
    let reply = match method {
        "plugins.refresh" => json!({"ok":true,"loadErrors":catalog.load_errors}),
        "plugins.search" => page(&catalog, request),
        _ => result,
    };
    context
        .plugin_catalogs
        .insert(client.source_id.clone(), endpoint, catalog);
    Ok(reply)
}

impl Catalog {
    /// Flattens and sorts a catalog once, preserving insertion order for equivalent names.
    fn new(list: mapping::List, sort: &CollatorBorrowed<'_>) -> Self {
        let mut plugins = list
            .marketplaces
            .into_iter()
            .flat_map(|marketplace| marketplace.plugins)
            .collect::<Vec<_>>();
        plugins.sort_by(|left, right| {
            right["isFeatured"]
                .as_bool()
                .cmp(&left["isFeatured"].as_bool())
                .then_with(|| {
                    right["installed"]
                        .as_bool()
                        .cmp(&left["installed"].as_bool())
                })
                .then_with(|| {
                    sort.compare(
                        left["displayName"].as_str().unwrap_or_default(),
                        right["displayName"].as_str().unwrap_or_default(),
                    )
                })
        });
        Self {
            plugins,
            load_errors: list.load_errors,
        }
    }
}

/// Applies locale-aware ordering with Unicode root order when no locale is available.
fn collator(locale: Option<Locale>) -> CollatorBorrowed<'static> {
    let preferences = locale.map(Into::into).unwrap_or_default();
    Collator::try_new(preferences, CollatorOptions::default())
        .unwrap_or_else(|_| Collator::try_new(Default::default(), Default::default()).unwrap())
}

/// Preserves the protocol source selector while caching by its actual connection identity.
fn catalog_endpoint(context: &Context, source: &Source) -> Value {
    let connection = source.connection_key();
    if source.kind == "local" {
        return json!([connection, context.settings["codexCommand"]]);
    }
    connection
}

/// Forwards a textual query and its opaque Codex cursor unchanged.
fn search(client: &Connected<'_>, request: &Value) -> io::Result<Value> {
    let raw = client.call("opencodex/plugin/search", json!({
        "searchTerm":search_term(request)?, "cursor":request["cursor"].as_str(), "limit":limit(request),
    }))?;
    mapping::search(raw, request["sourceId"].as_str())
}

/// Allows an empty search term to request a local catalog page.
fn search_term(request: &Value) -> io::Result<&str> {
    request["searchTerm"]
        .as_str()
        .ok_or_else(|| invalid("A plugin search term is required."))
}

/// Mirrors the desktop page bounds for both local browsing and Codex searches.
fn limit(request: &Value) -> usize {
    request["limit"]
        .as_f64()
        .filter(|value| value.is_finite())
        .map_or(DEFAULT_PAGE_SIZE, |value| {
            value.trunc().clamp(1.0, MAX_PAGE_SIZE as f64) as usize
        })
}

/// Reads only the unsigned integer cursors emitted by local catalog browsing.
fn offset(request: &Value) -> usize {
    request["cursor"]
        .as_str()
        .and_then(|value| value.strip_prefix("browse:"))
        .filter(|value| value.bytes().all(|byte| byte.is_ascii_digit()))
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|number| *number <= MAX_SAFE_OFFSET)
        .and_then(|number| usize::try_from(number).ok())
        .unwrap_or(0)
}

/// Slices a stable snapshot without treating the local cursor as a Codex cursor.
fn page(catalog: &Catalog, request: &Value) -> Value {
    let length = catalog.plugins.len();
    let start = offset(request).min(length);
    let end = start.saturating_add(limit(request)).min(length);
    let next = (end < length).then(|| format!("browse:{end}"));
    json!({"sourceId":request["sourceId"].as_str(),"plugins":catalog.plugins[start..end],
        "nextCursor":next,"loadErrors":catalog.load_errors})
}

/// Matches the marketplace identity to exactly one selector in Codex requests.
fn target(request: &Value) -> io::Result<Value> {
    let plugin = required(request, "pluginName")?;
    if let Some(path) = optional_string(request, "marketplacePath")? {
        return Ok(
            json!({"pluginName":plugin,"marketplacePath":path,"remoteMarketplaceName":null}),
        );
    }
    let marketplace = required(request, "marketplaceName")?;
    Ok(json!({"pluginName":plugin,"marketplacePath":null,"remoteMarketplaceName":marketplace}))
}

/// Distinguishes a missing selector from a malformed one before issuing source mutations.
fn optional_string<'a>(request: &'a Value, field: &str) -> io::Result<Option<&'a str>> {
    match &request[field] {
        Value::Null => Ok(None),
        Value::String(value) => Ok(Some(value)),
        _ => Err(invalid(&format!(
            "Expected {field} to be a string or null."
        ))),
    }
}

#[cfg(test)]
mod tests {
    use std::cmp::Ordering;

    use super::*;

    #[test]
    fn test_catalog_order_should_follow_the_application_locale() {
        let french = collator(Some("fr-FR".parse().unwrap()));
        let swedish = collator(Some("sv-SE".parse().unwrap()));

        assert_eq!(french.compare("Ålpha", "Zulu"), Ordering::Less);
        assert_eq!(swedish.compare("Ålpha", "Zulu"), Ordering::Greater);
    }

    #[test]
    fn test_catalog_should_evict_oldest_written_source_and_reject_a_changed_endpoint() {
        let catalogs = Catalogs::default();
        let catalog = Arc::new(Catalog {
            plugins: Vec::new(),
            load_errors: Vec::new(),
        });
        for id in ["one", "two", "three"] {
            catalogs.insert(id.into(), json!("endpoint"), catalog.clone());
        }
        assert!(catalogs.get("one", &json!("endpoint")).is_some());

        catalogs.insert("four".into(), json!("endpoint"), catalog);

        assert!(catalogs.get("one", &json!("endpoint")).is_none());
        assert!(catalogs.get("two", &json!("endpoint")).is_some());
        assert!(catalogs.get("two", &json!("changed endpoint")).is_none());
    }
}
