use std::fs;

use serde_json::{Value, json};

use super::{Fixture, git, until_reply};

#[test]
fn test_native_commit_prompt_should_preserve_saved_markdown_across_backend_modes() {
    let mut fixture = Fixture::open();
    let path = fixture.profile.0.join("prompt-commit.user.md");
    let original = "## Règles existantes\r\n\r\nUtiliser la langue du projet.\r\n";
    fs::write(&path, original).unwrap();
    let loaded = fixture.checked(json!({"type":"commitPrompt.get"}));
    assert_eq!(loaded["prompt"], original);
    assert_eq!(loaded["isDefault"], false);
    assert_eq!(fs::read_to_string(&path).unwrap(), original);

    let updated = fixture.checked(json!({"type":"commitPrompt.update","prompt":""}));
    assert_eq!(updated["prompt"], "");
    assert_eq!(fs::read(&path).unwrap(), b"");
    let reset = fixture.checked(json!({"type":"commitPrompt.reset"}));
    assert_eq!(reset["prompt"], loaded["defaultPrompt"]);
    assert_eq!(reset["isDefault"], true);
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        reset["prompt"].as_str().unwrap()
    );
    fixture.app.expect_clean_shutdown();
}

#[test]
fn test_native_commit_message_should_use_staged_context_without_persisting_a_conversation() {
    let mut fixture = Fixture::open();
    fs::write(fixture.path.join("tracked.txt"), "Staged file\n").unwrap();
    fs::write(fixture.path.join("unstaged.txt"), "Unstaged file\n").unwrap();
    fixture.checked(json!({"type":"git.stage","paths":["tracked.txt"]}));
    fixture.checked(json!({"type":"commitPrompt.update","prompt":"Faire des phrases brèves."}));

    fixture.sequence += 1;
    let request = json!({
        "type":"git.commitMessage.generate","sourceId":fixture.source,"workspaceId":"workspace","projectPath":fixture.path,
        "instruction":"Éviter le jargon.","model":"fixture","reasoningEffort":"low","language":"fr"
    });
    fixture.app.request(fixture.sequence, request.clone());
    let (reply, events) = until_reply(&fixture.app, fixture.sequence);
    assert_eq!(
        reply["result"],
        json!({"message":"Documenter les changements"}),
        "{reply}"
    );
    assert!(
        events.iter().all(|event| !matches!(
            event["type"].as_str(),
            Some(
                "message.started"
                    | "message.delta"
                    | "turn.started"
                    | "turn.completed"
                    | "thread.created"
            )
        )),
        "{events:#?}"
    );
    let turn: Value = serde_json::from_slice(
        &fs::read(fixture.profile.0.join("fixture-commit-turn.json")).unwrap(),
    )
    .unwrap();
    let text = turn["input"][0]["text"].as_str().unwrap();
    assert!(text.contains("Output language: French."));
    assert!(text.contains("Faire des phrases brèves."));
    assert!(text.contains("Éviter le jargon."));
    assert!(text.contains("tracked.txt"));
    assert!(!text.contains("unstaged.txt"));
    assert_eq!(turn["effort"], "low");
    assert_eq!(turn["outputSchema"]["required"], json!(["message"]));
    assert!(git(&fixture.path, &["diff", "--cached", "--name-only"]).contains("tracked.txt"));
    let count: i64 = fixture
        .database()
        .query_row("SELECT COUNT(*) FROM threads", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 0);

    let mut failing = request;
    failing["model"] = json!("fixture-failed-generation");
    fixture.rejected(failing, "The test model could not generate a message.");
    fixture.app.expect_clean_shutdown();
}
