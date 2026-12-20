use std::collections::HashSet;
use std::io;

use icu_collator::CollatorBorrowed;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MarketplacesReply {
    marketplaces: Vec<RawMarketplace>,
    marketplace_load_errors: Vec<MarketplaceError>,
    #[serde(default)]
    featured_plugin_ids: Vec<String>,
}

#[derive(Deserialize)]
struct RawMarketplace {
    name: String,
    path: Option<String>,
    interface: Option<MarketplaceInterface>,
    plugins: Vec<Plugin>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MarketplaceInterface {
    display_name: Option<String>,
}

#[derive(Deserialize)]
struct MarketplaceError {
    message: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SearchReply {
    data: Vec<SearchEntry>,
    next_cursor: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SearchEntry {
    marketplace_name: String,
    marketplace_path: Option<String>,
    plugin: Plugin,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Plugin {
    id: String,
    name: String,
    interface: Option<PluginInterface>,
    #[serde(default)]
    keywords: Vec<String>,
    installed: bool,
    enabled: bool,
    install_policy: Option<String>,
    availability: Option<String>,
    auth_policy: String,
    source: PluginSource,
}

#[derive(Deserialize)]
struct PluginSource {
    #[serde(rename = "type")]
    kind: String,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PluginInterface {
    display_name: Option<String>,
    short_description: Option<String>,
    long_description: Option<String>,
    developer_name: Option<String>,
    category: Option<String>,
    capabilities: Option<Vec<String>>,
    logo_url: Option<String>,
    composer_icon_url: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DetailReply {
    plugin: Detail,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Detail {
    marketplace_name: String,
    marketplace_path: Option<String>,
    summary: Plugin,
    description: Option<String>,
    skills: Vec<Skill>,
    #[serde(default)]
    hooks: Vec<Hook>,
    apps: Vec<App>,
    mcp_servers: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Skill {
    name: String,
    description: String,
    short_description: Option<String>,
    enabled: bool,
    interface: Option<SkillInterface>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SkillInterface {
    display_name: Option<String>,
    short_description: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Hook {
    key: String,
    event_name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct App {
    id: String,
    name: String,
    description: Option<String>,
    install_url: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct InstallReply {
    auth_policy: Option<String>,
    apps_needing_auth: Vec<App>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Marketplace {
    name: String,
    display_name: String,
    path: Option<String>,
    pub plugins: Vec<Value>,
}

/// Groups mapped summaries in the same form used by the desktop contract.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct List {
    source_id: Option<String>,
    pub marketplaces: Vec<Marketplace>,
    featured_plugin_ids: Vec<String>,
    categories: Vec<String>,
    pub load_errors: Vec<String>,
}

impl List {
    /// Returns the full catalog only for an explicit list request.
    pub fn result(&self) -> Value {
        json!(self)
    }
}

/// Preserves marketplace order and sorts distinct category names by locale.
pub(super) fn list(
    raw: Value,
    source: Option<&str>,
    sort: &CollatorBorrowed<'_>,
) -> io::Result<List> {
    let reply: MarketplacesReply = decode(raw)?;
    let featured: HashSet<&str> = reply
        .featured_plugin_ids
        .iter()
        .map(String::as_str)
        .collect();
    let marketplaces = reply
        .marketplaces
        .into_iter()
        .map(|raw| marketplace(raw, &featured))
        .collect::<Vec<_>>();
    let mut seen = HashSet::new();
    let mut categories = marketplaces
        .iter()
        .flat_map(|marketplace| &marketplace.plugins)
        .filter_map(|plugin| plugin["category"].as_str())
        .filter(|category| seen.insert(*category))
        .map(str::to_owned)
        .collect::<Vec<_>>();
    categories.sort_by(|left, right| sort.compare(left, right));
    Ok(List {
        source_id: source.map(str::to_owned),
        marketplaces,
        featured_plugin_ids: reply.featured_plugin_ids,
        categories,
        load_errors: error_messages(reply.marketplace_load_errors),
    })
}

/// Flattens the lightweight installed response without marking any entries as featured.
pub(super) fn installed(raw: Value, source: Option<&str>) -> io::Result<Value> {
    let reply: MarketplacesReply = decode(raw)?;
    let featured = HashSet::new();
    let plugins = reply
        .marketplaces
        .into_iter()
        .flat_map(|raw| marketplace(raw, &featured).plugins)
        .collect::<Vec<_>>();
    Ok(
        json!({"sourceId":source,"plugins":plugins,"loadErrors":error_messages(reply.marketplace_load_errors)}),
    )
}

/// Preserves server page order and the continuation token returned by Codex.
pub(super) fn search(raw: Value, source: Option<&str>) -> io::Result<Value> {
    let reply: SearchReply = decode(raw)?;
    let plugins = reply
        .data
        .into_iter()
        .map(|entry| {
            summary(
                entry.plugin,
                &entry.marketplace_name,
                &entry.marketplace_name,
                entry.marketplace_path.as_deref(),
                false,
            )
        })
        .collect::<Vec<_>>();
    Ok(json!({"sourceId":source,"plugins":plugins,"nextCursor":reply.next_cursor,"loadErrors":[]}))
}

/// Projects the plugin details rendered by the desktop, including skills and hooks.
pub(super) fn detail(raw: Value) -> io::Result<Value> {
    let DetailReply { plugin } = decode(raw)?;
    let display = plugin
        .summary
        .interface
        .as_ref()
        .and_then(|value| value.display_name.clone());
    let summary = summary(
        plugin.summary,
        &plugin.marketplace_name,
        display.as_deref().unwrap_or(&plugin.marketplace_name),
        plugin.marketplace_path.as_deref(),
        false,
    );
    Ok(json!({
        "marketplaceName":plugin.marketplace_name, "marketplacePath":plugin.marketplace_path, "summary":summary,
        "description":plugin.description, "skills":plugin.skills.into_iter().map(skill).collect::<Vec<_>>(),
        "hooks":plugin.hooks, "apps":plugin.apps.into_iter().map(app).collect::<Vec<_>>(), "mcpServers":plugin.mcp_servers,
    }))
}

/// Preserves the install authorization policy and the connectors reported by Codex.
pub(super) fn install(raw: Value) -> io::Result<Value> {
    let reply: InstallReply = decode(raw)?;
    Ok(json!({"ok":true,"authPolicy":reply.auth_policy,
        "appsNeedingAuth":reply.apps_needing_auth.into_iter().map(app).collect::<Vec<_>>() }))
}

/// Treats the same Unicode characters as blank as the desktop's String.trim().
pub(super) fn blank(value: &str) -> bool {
    value.chars().all(|character| {
        character == '\u{feff}' || (character != '\u{0085}' && character.is_whitespace())
    })
}

/// Adds marketplace metadata to each summary without exposing raw Codex objects.
fn marketplace(raw: RawMarketplace, featured: &HashSet<&str>) -> Marketplace {
    let display_name = raw
        .interface
        .and_then(|value| value.display_name)
        .unwrap_or_else(|| raw.name.clone());
    let plugins = raw
        .plugins
        .into_iter()
        .map(|plugin| {
            let is_featured = featured.contains(plugin.id.as_str());
            summary(
                plugin,
                &raw.name,
                &display_name,
                raw.path.as_deref(),
                is_featured,
            )
        })
        .collect();
    Marketplace {
        name: raw.name,
        display_name,
        path: raw.path,
        plugins,
    }
}

/// Maps recognized policy discriminators and only the fields consumed by the application.
fn summary(
    plugin: Plugin,
    marketplace: &str,
    display: &str,
    path: Option<&str>,
    featured: bool,
) -> Value {
    let metadata = plugin.interface.unwrap_or_default();
    let category = metadata.category.filter(|value| !blank(value));
    let install_policy = match plugin.install_policy.as_deref() {
        Some("AVAILABLE") => "available",
        Some("INSTALLED_BY_DEFAULT") => "installedByDefault",
        Some("NOT_AVAILABLE") => "notAvailable",
        _ => "unknown",
    };
    let availability = match plugin.availability.as_deref() {
        Some("AVAILABLE") => "available",
        Some("DISABLED_BY_ADMIN") => "disabledByAdmin",
        _ => "unknown",
    };
    let source_type = match plugin.source.kind.as_str() {
        "local" | "git" | "remote" => &plugin.source.kind,
        _ => "unknown",
    };
    json!({
        "id":plugin.id, "name":plugin.name, "marketplaceName":marketplace, "marketplaceDisplayName":display,
        "marketplacePath":path, "displayName":metadata.display_name.as_ref().unwrap_or(&plugin.name),
        "shortDescription":metadata.short_description, "longDescription":metadata.long_description,
        "developerName":metadata.developer_name, "category":category, "capabilities":metadata.capabilities.unwrap_or_default(),
        "keywords":plugin.keywords, "installed":plugin.installed, "enabled":plugin.enabled, "installPolicy":install_policy,
        "availability":availability, "authPolicy":plugin.auth_policy, "sourceType":source_type,
        "logoUrl":metadata.logo_url, "composerIconUrl":metadata.composer_icon_url, "isFeatured":featured,
    })
}

/// Maps the display metadata shared by installed and installable connectors.
fn app(app: App) -> Value {
    json!({"id":app.id,"name":app.name,"description":app.description,"installUrl":app.install_url,"needsAuth":false})
}

/// Prefers the skill's display metadata when Codex supplies it.
fn skill(skill: Skill) -> Value {
    let (display, short) = skill.interface.map_or((None, None), |value| {
        (value.display_name, value.short_description)
    });
    json!({"name":skill.name,"displayName":display.as_ref().unwrap_or(&skill.name),
        "description":skill.description,"shortDescription":short.or(skill.short_description),"enabled":skill.enabled})
}

/// Exposes non-fatal marketplace messages in the same order as Codex.
fn error_messages(errors: Vec<MarketplaceError>) -> Vec<String> {
    errors.into_iter().map(|error| error.message).collect()
}

/// Reports an incompatible response rather than pretending the catalog is empty.
fn decode<T: DeserializeOwned>(raw: Value) -> io::Result<T> {
    serde_json::from_value(raw)
        .map_err(|error| io::Error::other(format!("Invalid Codex plugin response: {error}")))
}
