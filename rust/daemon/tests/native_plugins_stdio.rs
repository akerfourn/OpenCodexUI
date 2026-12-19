use std::fs;
use std::path::Path;

use serde_json::{Value, json};

#[path = "support/application.rs"]
mod application;
#[allow(dead_code)]
#[path = "support/native_chat.rs"]
mod native_chat;

use application::{Application, TemporaryProfile};
use native_chat::{prepare_profile, until_reply};

#[test]
fn test_plugin_catalog_should_keep_browsing_bounded_and_forward_server_search() {
    let profile = TemporaryProfile::new();
    let (source, _) = prepare_profile(&profile.0);
    configure_plugins(&profile.0, "primary");
    let mut app = boot(&profile);
    assert_eq!(
        search(
            &mut app,
            2,
            Value::Null,
            json!(" "),
            json!(2.9),
            Value::Null
        ),
        json!({
            "sourceId":null, "plugins": [initial_summary("gallery", "Fixture Gallery", "Utilities", false),
            initial_summary("ready", "Fixture Ready", "Analytics", true)],
            "nextCursor":"browse:2", "loadErrors":["Fixture partial marketplace failure."]
        })
    );

    let second = search(
        &mut app,
        3,
        json!(source),
        json!(""),
        json!(1_000),
        json!("browse:2"),
    );
    assert_eq!(second["plugins"].as_array().unwrap().len(), 100);
    assert_eq!(second["plugins"][0]["id"], "primary:local");
    assert_eq!(second["plugins"][0]["category"], Value::Null);
    assert_eq!(second["plugins"][0]["availability"], "disabledByAdmin");
    assert_eq!(second["plugins"][0]["installPolicy"], "installedByDefault");
    assert_eq!(second["nextCursor"], "browse:102");
    assert_eq!(
        requests(&profile.0),
        vec![json!({"method":"plugin/list","params":{}})]
    );
    let invalid = search(
        &mut app,
        4,
        json!(source),
        json!("\u{feff}"),
        json!(0),
        json!("browse:+2"),
    );
    assert_eq!(invalid["plugins"].as_array().unwrap().len(), 1);
    assert_eq!(invalid["plugins"][0]["id"], "primary:gallery");

    let query = search(
        &mut app,
        5,
        json!(source),
        json!("  gallery  "),
        json!(0),
        Value::Null,
    );
    assert_eq!(query["nextCursor"], "server-cursor");
    assert_eq!(
        query["plugins"][0]["marketplaceDisplayName"],
        "fixture-market"
    );
    assert_eq!(query["plugins"][0]["isFeatured"], false);
    let last = search(
        &mut app,
        6,
        json!(source),
        json!("  gallery  "),
        json!(11),
        query["nextCursor"].clone(),
    );
    assert_eq!(last["nextCursor"], Value::Null);
    let installed = checked(
        &mut app,
        7,
        json!({"type":"plugins.installed","sourceId":source}),
    );
    assert_eq!(installed["plugins"].as_array().unwrap().len(), 1);
    assert_eq!(installed["plugins"][0]["id"], "primary:ready");
    let refreshed = checked(
        &mut app,
        8,
        json!({"type":"plugins.refresh","sourceId":source}),
    );
    assert_eq!(
        refreshed,
        json!({"ok":true,"loadErrors":["Fixture partial marketplace failure."]})
    );
    search(
        &mut app,
        9,
        json!(source),
        json!(""),
        Value::Null,
        Value::Null,
    );
    assert_eq!(
        requests(&profile.0)[1..],
        [
            json!({"method":"plugin/search","params":{"searchTerm":"  gallery  ","cursor":null,"limit":1}}),
            json!({"method":"plugin/search","params":{"searchTerm":"  gallery  ","cursor":"server-cursor","limit":11}}),
            json!({"method":"plugin/installed","params":{}}),
            json!({"method":"plugin/list","params":{"forceRefetch":true}}),
        ]
    );
    let list = checked(
        &mut app,
        10,
        json!({"type":"plugins.list","sourceId":source}),
    );
    assert_eq!(list["categories"], json!(["Analytics", "Utilities"]));
    assert_eq!(list["featuredPluginIds"], json!(["primary:gallery"]));
    assert_eq!(
        list["marketplaces"][0]["plugins"].as_array().unwrap().len(),
        119
    );
    app.expect_clean_shutdown();
}

#[test]
fn test_plugin_mutations_should_invalidate_only_the_selected_source_after_acknowledgement() {
    let primary = TemporaryProfile::new();
    let secondary = TemporaryProfile::new();
    let (primary_id, _) = prepare_profile(&primary.0);
    prepare_profile(&secondary.0);
    configure_plugins(&primary.0, "primary");
    configure_plugins(&secondary.0, "secondary");
    let settings: Value =
        serde_json::from_slice(&fs::read(secondary.0.join("settings.json")).unwrap()).unwrap();

    let mut app = boot(&primary);
    let source = checked(
        &mut app,
        2,
        json!({"type":"sources.create", "kind":"custom", "name":"Fixture source",
        "settings":{"command":settings["codexCommand"],"hasLocalAccess":true}}),
    );
    let secondary_id = &source["id"];
    let primary_page = search(
        &mut app,
        3,
        json!(primary_id),
        json!(""),
        json!(1),
        Value::Null,
    );
    assert_eq!(primary_page["plugins"][0]["id"], "primary:gallery");
    let secondary_page = search(
        &mut app,
        4,
        secondary_id.clone(),
        json!(""),
        json!(1),
        Value::Null,
    );
    assert_eq!(secondary_page["plugins"][0]["id"], "secondary:gallery");
    assert_eq!(secondary_page["plugins"][0]["installed"], false);

    let detail = checked(
        &mut app,
        5,
        json!({"type":"plugins.read", "sourceId":secondary_id,
        "marketplaceName":"fixture-local", "marketplacePath":"/fixture/.agents/plugins/marketplace.json", "pluginName":"local"}),
    );
    assert_eq!(detail["summary"]["sourceType"], "local");
    assert_eq!(
        detail["skills"],
        json!([{"name":"fixture-skill","displayName":"Fixture Skill",
        "description":"Fixture skill","shortDescription":"Display hint","enabled":true}])
    );
    assert_eq!(
        detail["hooks"],
        json!([{"key":"fixture-hook","eventName":"sessionStart"}])
    );
    assert_eq!(detail["mcpServers"], json!(["fixture-mcp"]));
    let install = json!({"type":"plugins.install","sourceId":secondary_id,
        "marketplaceName":"fixture-market", "marketplacePath":null,"pluginName":"gallery"});
    let rejection = request(
        &mut app,
        6,
        json!({"type":"plugins.uninstall","sourceId":secondary_id,"pluginId":"missing"}),
    );
    assert_eq!(rejection["ok"], false);
    assert_eq!(rejection["message"], "Fixture plugin request rejected.");
    assert_eq!(
        search(
            &mut app,
            7,
            secondary_id.clone(),
            json!(""),
            json!(1),
            Value::Null
        ),
        secondary_page
    );
    assert_eq!(calls_to(&secondary.0, "plugin/list"), 1);

    let receipt = checked(&mut app, 8, install);
    assert_eq!(
        receipt,
        json!({"ok":true,"authPolicy":"ON_INSTALL","appsNeedingAuth":[
            {"id":"fixture-app","name":"Fixture connector","description":null,"installUrl":null,"needsAuth":false}
        ]})
    );
    let installed = search(
        &mut app,
        9,
        secondary_id.clone(),
        json!(""),
        json!(1),
        Value::Null,
    );
    assert_eq!(installed["plugins"][0]["installed"], true);
    assert_eq!(
        search(
            &mut app,
            10,
            json!(primary_id),
            json!(""),
            json!(1),
            Value::Null
        ),
        primary_page
    );
    assert_eq!(calls_to(&primary.0, "plugin/list"), 1);

    let removed = checked(
        &mut app,
        11,
        json!({"type":"plugins.uninstall","sourceId":secondary_id,"pluginId":"secondary:gallery"}),
    );
    assert_eq!(removed, json!({"ok":true}));
    assert_eq!(
        search(
            &mut app,
            12,
            secondary_id.clone(),
            json!(""),
            json!(1),
            Value::Null
        ),
        secondary_page
    );
    assert_eq!(calls_to(&secondary.0, "plugin/list"), 3);
    let wrong = request(
        &mut app,
        13,
        json!({"type":"plugins.installed","sourceId":"unknown-source"}),
    );
    assert_eq!(wrong["ok"], false);
    assert!(wrong["message"].as_str().unwrap().contains("source"));
    app.expect_clean_shutdown();
}

/// Supplies a full DTO expectation for the first two catalog entries.
fn initial_summary(name: &str, title: &str, category: &str, installed: bool) -> Value {
    json!({"id":format!("primary:{name}"),"name":name,"marketplaceName":"fixture-market",
        "marketplaceDisplayName":"Fixture Marketplace","marketplacePath":null,"displayName":title,
        "shortDescription":null,"longDescription":null,"developerName":null,"category":category,
        "capabilities":["interactive"],"keywords":[name],"installed":installed,"enabled":true,
        "installPolicy":"available","availability":"available","authPolicy":"ON_USE","sourceType":"remote",
        "logoUrl":null,"composerIconUrl":null,"isFeatured":name=="gallery"})
}

/// Enables deterministic app-server marketplace behavior for this temporary source.
fn configure_plugins(directory: &Path, prefix: &str) {
    fs::write(
        directory.join("docker-containers.json"),
        json!({"plugins":{"prefix":prefix}}).to_string(),
    )
    .unwrap();
}

/// Returns only the plugin RPCs observed by the external fixture.
fn requests(directory: &Path) -> Vec<Value> {
    fs::read_to_string(directory.join("plugin-requests.jsonl"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

/// Counts observed calls to the specified marketplace RPC.
fn calls_to(directory: &Path, method: &str) -> usize {
    requests(directory)
        .iter()
        .filter(|request| request["method"] == method)
        .count()
}

/// Starts the application without any Node compatibility worker.
fn boot(profile: &TemporaryProfile) -> Application {
    let app = Application::spawn(&profile.0, &[]);
    assert_eq!(app.receive()["ok"], true);
    app
}

/// Sends a plugin search or bounded browse request over the desktop wire.
fn search(
    app: &mut Application,
    id: u64,
    source: Value,
    term: Value,
    limit: Value,
    cursor: Value,
) -> Value {
    checked(
        app,
        id,
        json!({"type":"plugins.search", "sourceId":source,"searchTerm":term,"limit":limit,"cursor":cursor}),
    )
}

/// Returns an acknowledged result, printing the reply on failure.
fn checked(app: &mut Application, id: u64, message: Value) -> Value {
    let mut reply = request(app, id, message);
    assert_eq!(reply["ok"], true, "{reply}");
    reply["result"].take()
}

/// Sends one renderer request and returns its correlated reply.
fn request(app: &mut Application, id: u64, message: Value) -> Value {
    app.request(id, message);
    until_reply(app, id).0
}
