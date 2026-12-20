use std::fs;

use serde_json::json;

use super::{Fixture, link_directory};

#[test]
fn test_native_entry_operations_should_move_and_copy_without_overwriting_names() {
    let mut fixture = Fixture::open();
    fs::create_dir(fixture.path.join("folder")).unwrap();
    fs::write(fixture.path.join("folder/file.txt"), "Source\n").unwrap();
    fs::write(fixture.path.join("existing.txt"), "Keep\n").unwrap();
    let target = fixture.target("folder");
    let copied = fixture.request(json!({
        "type":"workspaceFiles.copy", "target":target, "destinationPath":"", "name":"new folder"
    }));
    assert_eq!(copied, json!({"ok":true,"value":{"path":"new folder"}}));
    assert_eq!(
        fs::read_to_string(fixture.path.join("new folder/file.txt")).unwrap(),
        "Source\n"
    );
    let nested = fixture.request(json!({
        "type":"workspaceFiles.copy", "target":target, "destinationPath":"folder", "name":"inner"
    }));
    assert_eq!(nested["code"], "invalidPath");
    let conflict = fixture.request(json!({
        "type":"workspaceFiles.rename", "target":target, "name":"existing.txt"
    }));
    assert_eq!(conflict["code"], "alreadyExists");
    assert_eq!(
        fs::read_to_string(fixture.path.join("existing.txt")).unwrap(),
        "Keep\n"
    );
    let renamed = fixture.request(json!({
        "type":"workspaceFiles.rename", "target":target, "name":"renamed"
    }));
    assert_eq!(renamed, json!({"ok":true,"value":{"path":"renamed"}}));
    assert!(!fixture.path.join("folder").exists());
    let target = fixture.target("renamed");
    let removed = fixture.file("workspaceFiles.delete", &target);
    assert_eq!(removed, json!({"ok":true,"value":{"path":"renamed"}}));
    assert!(!fixture.path.join("renamed").exists());
    assert_eq!(fs::read_dir(&fixture.path).unwrap().count(), 2);
    fixture.app.expect_clean_shutdown();
}

#[test]
fn test_native_entry_operations_should_unlink_directory_aliases_without_touching_the_target() {
    let mut fixture = Fixture::open();
    let outside = fixture.profile.0.join("ignored outside directory");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("keep.txt"), "Preserve\n").unwrap();
    link_directory(&fixture.path.join("external"), &outside);
    let link = fixture.target("external");
    let renamed = fixture.request(json!({
        "type":"workspaceFiles.rename", "target":link, "name":"renamed link"
    }));
    assert_eq!(renamed, json!({"ok":true,"value":{"path":"renamed link"}}));
    let entry = fixture.target("renamed link/keep.txt");
    assert_eq!(
        fixture.file("workspaceFiles.delete", &entry)["code"],
        "accessDenied"
    );
    let link = fixture.target("renamed link");
    assert_eq!(fixture.file("workspaceFiles.delete", &link)["ok"], true);
    assert!(!fixture.path.join("renamed link").exists());
    assert_eq!(
        fs::read_to_string(outside.join("keep.txt")).unwrap(),
        "Preserve\n"
    );
    fixture.app.expect_clean_shutdown();
}

#[test]
fn test_native_entry_operations_should_enforce_destination_names_and_workspace_roots() {
    let mut fixture = Fixture::open();
    fs::write(fixture.path.join("original.txt"), "Keep\n").unwrap();
    let entry = fixture.target("original.txt");
    for name in ["..", "com1.txt", "name.", "folder/name", "buffer:stream"] {
        let reply = fixture.request(json!({
            "type":"workspaceFiles.rename", "target":entry, "name":name
        }));
        assert_eq!(reply["code"], "invalidPath", "{reply}");
    }
    let root = fixture.target("");
    assert_eq!(
        fixture.file("workspaceFiles.delete", &root)["code"],
        "invalidPath"
    );
    assert_eq!(
        fs::read_to_string(fixture.path.join("original.txt")).unwrap(),
        "Keep\n"
    );
    fixture.app.expect_clean_shutdown();
}
