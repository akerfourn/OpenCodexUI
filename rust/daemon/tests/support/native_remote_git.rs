use std::fs;

use serde_json::json;

use super::{
    CODEX_COMMAND, PROJECT_PATH, TemporaryProfile, boot, checked, create_ssh, open_project,
    prepare_launchers, rejected,
};
use crate::native_chat::git;

#[test]
fn test_remote_git_should_commit_only_in_the_explicit_source_when_paths_collide() {
    let profile = TemporaryProfile::new();
    let mut environment = prepare_launchers(&profile.0);
    environment.push((
        "OPENCODEX_TEST_GIT_ROOT".into(),
        profile.0.as_os_str().into(),
    ));
    let mut app = boot(&profile.0, &environment);
    let ssh = create_ssh(&mut app, 2, "first.invalid");
    let other = if cfg!(windows) {
        checked(
            &mut app,
            3,
            json!({"type":"sources.create","kind":"wsl","name":"WSL Fixture",
            "settings":{"distro":"Fixture Linux","codexCommand":CODEX_COMMAND}}),
        )
    } else {
        create_ssh(&mut app, 3, "second.invalid")
    };
    let source = ssh["id"].as_str().unwrap();
    let second = other["id"].as_str().unwrap();
    let project = open_project(&mut app, 4, source, PROJECT_PATH);
    let other_project = open_project(&mut app, 5, second, PROJECT_PATH);
    let second_fixture = if cfg!(windows) {
        "wsl-second"
    } else {
        "ssh-second"
    };
    let mut sequence = 5;
    for (owner, project, folder, contents) in [
        (source, project, "ssh-first", "SSH contents\n"),
        (
            second,
            other_project,
            second_fixture,
            "Other source contents\n",
        ),
    ] {
        let project_id = &project["id"];
        sequence += 1;
        let workspace = checked(
            &mut app,
            sequence,
            json!({"type":"projectWorkspaces.list","projectId":project_id}),
        )[0]["id"]
            .clone();
        let checkout = profile
            .0
            .join(folder)
            .join("filesystem/workspaces/Shared Project");
        sequence += 1;
        checked(
            &mut app,
            sequence,
            json!({"type":"git.init","workspaceId":workspace,
            "projectPath":PROJECT_PATH,"sourceId":owner}),
        );
        git(
            &checkout,
            &["config", "--local", "user.name", "Remote Fixture"],
        );
        git(
            &checkout,
            &["config", "--local", "user.email", "remote@example.invalid"],
        );
        git(&checkout, &["config", "--local", "commit.gpgSign", "false"]);
        fs::write(checkout.join("remote file.txt"), contents).unwrap();
        let ignore = if owner == source {
            "*.ssh.data"
        } else {
            "*.other.data"
        };
        fs::write(checkout.join(".gitignore"), format!("{ignore}\n")).unwrap();
        fs::create_dir(checkout.join("nested")).unwrap();
        fs::create_dir(checkout.join("node_modules")).unwrap();
        let candidate = if owner == source {
            "alpha report.ssh.data"
        } else {
            "beta report.other.data"
        };
        fs::write(checkout.join("nested").join(candidate), "Nested").unwrap();
        fs::write(checkout.join("node_modules").join(candidate), "Excluded").unwrap();

        sequence += 1;
        let root = checked(
            &mut app,
            sequence,
            json!({"type":"files.search","workspaceId":workspace,"projectPath":PROJECT_PATH,
                "sourceId":owner,"query":"","limit":2}),
        );
        assert_eq!(root[0]["matchType"], "directory");
        assert!(root[0]["path"].as_str().unwrap().starts_with(PROJECT_PATH));
        sequence += 1;
        let files = checked(
            &mut app,
            sequence,
            json!({"type":"files.search","workspaceId":workspace,"projectPath":PROJECT_PATH,
                "sourceId":owner,"query":"report","searchMode":"filesystem"}),
        );
        assert_eq!(
            files,
            json!([{"root":PROJECT_PATH,"path":format!("{PROJECT_PATH}/nested/{candidate}"),
            "relativePath":format!("nested/{candidate}"),"fileName":candidate,"matchType":"file"}])
        );
        sequence += 1;
        let ignored = checked(
            &mut app,
            sequence,
            json!({"type":"workspaceFiles.ignored",
                "target":{"workspaceId":workspace,"projectId":project_id,"sourceId":owner,"path":"","workspacePath":PROJECT_PATH},
                "paths":["nested/alpha report.ssh.data","nested/beta report.other.data"]}),
        );
        assert_eq!(
            ignored,
            json!({"ok":true,"value":[format!("nested/{candidate}")]})
        );

        let wrong_source = if owner == source { second } else { source };
        sequence += 1;
        rejected(
            &mut app,
            sequence,
            json!({"type":"git.stage","workspaceId":workspace,
            "projectPath":PROJECT_PATH,"sourceId":wrong_source,"paths":["remote file.txt"]}),
            "does not own",
        );
        sequence += 1;
        let staged = checked(
            &mut app,
            sequence,
            json!({"type":"git.stage","workspaceId":workspace,
            "projectPath":PROJECT_PATH,"sourceId":owner,"paths":["remote file.txt"]}),
        );
        assert_eq!(staged["stagedFiles"][0]["path"], "remote file.txt");
        sequence += 1;
        let diff = checked(
            &mut app,
            sequence,
            json!({"type":"git.fileDiff.read","projectId":project_id,
            "workspaceId":workspace,"projectPath":PROJECT_PATH,"sourceId":owner,
            "path":"remote file.txt","comparison":"staged"}),
        );
        assert_eq!(diff["modifiedContent"], contents);
        sequence += 1;
        checked(
            &mut app,
            sequence,
            json!({"type":"git.commit","projectId":project_id,
            "workspaceId":workspace,"projectPath":PROJECT_PATH,"sourceId":owner,"message":"Remote commit"}),
        );
        assert_eq!(
            git(&checkout, &["show", "HEAD:remote file.txt"]),
            contents.trim_end()
        );
    }
    app.expect_clean_shutdown();
}
