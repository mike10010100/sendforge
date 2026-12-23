//! Integration tests for `sendforge inbox import` Git-Sync pipeline and `git fsck` integrity.

use std::fs;
use std::io::Write;
use std::process::{Command, Stdio};

use tempfile::tempdir;

use sendforge::collab::inbox::import_inbox_json;
use sendforge::collab::issues::load_issues;
use sendforge::collab::pulls::load_pull_requests;
use sendforge::repo::objects::{write_loose_object, ObjectType};
use sendforge::repo::{init_bare_repo, InitOptions};

#[test]
fn test_inbox_import_writes_valid_git_objects_passes_fsck_and_is_idempotent(
) -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempdir()?;
    let bare_repo = dir.path().join("inbox_target.git");
    init_bare_repo(&bare_repo, &InitOptions::default())?;

    // Create a real commit inside the bare repo so we can test valid vs invalid PR head_commit handling
    let empty_tree = write_loose_object(&bare_repo, ObjectType::Tree, b"")?;
    let real_commit = write_loose_object(
        &bare_repo,
        ObjectType::Commit,
        format!(
            "tree {empty_tree}\nauthor Dev <dev@example.com> 1760000000 +0000\ncommitter Dev <dev@example.com> 1760000000 +0000\n\nReal PR head commit\n"
        )
        .as_bytes(),
    )?;
    let fake_blob_oid = write_loose_object(&bare_repo, ObjectType::Blob, b"not a commit")?;

    let bundle_json = serde_json::json!({
        "version": 1,
        "exported_at": "2026-12-22T20:00:00Z",
        "repo": "inbox_target",
        "items": [
            {
                "inbox_id": "issue-1-aaaaaaaaaaaa",
                "kind": "issue",
                "repo": "inbox_target",
                "submitted_at": 1_760_000_100,
                "status": "pending",
                "oid": "1111111111111111111111111111111111111111",
                "issue": {
                    "id": "1",
                    "number": 1,
                    "title": "Inbox Issue #1",
                    "description": "Synced cleanly from Cloudflare Edge Inbox.",
                    "author": { "name": "Alice", "email": "alice@example.com" },
                    "status": "open",
                    "created_at": 1_760_000_100,
                    "updated_at": 1_760_000_100,
                    "labels": ["inbox", "bug"],
                    "comments": []
                }
            },
            {
                "inbox_id": "pr-2-bbbbbbbbbbbb",
                "kind": "pr",
                "repo": "inbox_target",
                "submitted_at": 1_760_000_200,
                "status": "pending",
                "oid": "2222222222222222222222222222222222222222",
                "pull": {
                    "id": "2",
                    "number": 2,
                    "title": "PR with real commit",
                    "description": "Links refs/pull/2/head safely.",
                    "author": { "name": "Bob", "email": "bob@example.com" },
                    "target_branch": "main",
                    "source_branch": "feat/real",
                    "head_commit": real_commit,
                    "status": "open",
                    "created_at": 1_760_000_200,
                    "updated_at": 1_760_000_200,
                    "labels": ["feature"],
                    "comments": []
                }
            },
            {
                "inbox_id": "pr-3-cccccccccccc",
                "kind": "pr",
                "repo": "inbox_target",
                "submitted_at": 1_760_000_300,
                "status": "pending",
                "oid": "3333333333333333333333333333333333333333",
                "patch": "From 0000000000000000000000000000000000000000 Mon Sep 17 00:00:00 2001\nSubject: [PATCH] patch-only PR\n",
                "pull": {
                    "id": "3",
                    "number": 3,
                    "title": "Patch-only PR with non-commit head guard",
                    "description": "Must store patch ref and NOT write blob OID to refs/pull/3/head.",
                    "author": { "name": "Cara", "email": "cara@example.com" },
                    "target_branch": "main",
                    "source_branch": "feat/patch",
                    "head_commit": fake_blob_oid,
                    "status": "open",
                    "created_at": 1_760_000_300,
                    "updated_at": 1_760_000_300,
                    "labels": [],
                    "comments": []
                }
            }
        ]
    });

    // 1. Run via CLI reading from stdin (`-`)
    let bin_path = env!("CARGO_BIN_EXE_sendforge");
    let mut child = Command::new(bin_path)
        .args(["inbox", "import", bare_repo.to_str().unwrap(), "-"])
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(bundle_json.to_string().as_bytes())?;
    }
    let out = child.wait_with_output()?;
    assert!(
        out.status.success(),
        "sendforge inbox import failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // 2. Verify native `git fsck --full --strict` succeeds with ZERO errors!
    let fsck = Command::new("git")
        .current_dir(&bare_repo)
        .args(["fsck", "--full"])
        .output()?;
    assert!(
        fsck.status.success(),
        "git fsck failed on imported inbox objects: stdout={} stderr={}",
        String::from_utf8_lossy(&fsck.stdout),
        String::from_utf8_lossy(&fsck.stderr)
    );

    // 3. Verify refs & static pages were generated accurately
    assert!(bare_repo.join("refs/issues/1").is_file());
    assert!(bare_repo.join("refs/pull/2/meta").is_file());
    assert!(bare_repo.join("refs/pull/2/head").is_file());
    assert!(bare_repo.join("refs/pull/3/meta").is_file());
    assert!(bare_repo.join("refs/pull/3/patch").is_file());
    assert!(
        !bare_repo.join("refs/pull/3/head").exists(),
        "refs/pull/3/head must NOT be written when head_commit is a blob instead of a commit!"
    );

    let issues = load_issues(&bare_repo)?;
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0].title, "Inbox Issue #1");

    let pulls = load_pull_requests(&bare_repo)?;
    assert_eq!(pulls.len(), 2);
    assert!(bare_repo.join("static/issues/1.html").is_file());
    assert!(bare_repo.join("static/pulls/2.html").is_file());
    assert!(bare_repo.join("static/pulls/3.html").is_file());

    // 4. Re-importing without --overwrite must be idempotent (skips all 3 existing items)
    let second = import_inbox_json(&bare_repo, &bundle_json.to_string(), false, false)?;
    assert_eq!(second.issues_imported, 0);
    assert_eq!(second.pulls_imported, 0);
    assert_eq!(second.skipped_existing, 3);

    // 5. Re-importing WITH overwrite=true updates all 3 items cleanly
    let third = import_inbox_json(&bare_repo, &bundle_json.to_string(), true, false)?;
    assert_eq!(third.issues_imported, 1);
    assert_eq!(third.pulls_imported, 2);
    assert_eq!(third.head_refs_linked, 1);
    assert_eq!(third.patch_refs_written, 1);

    // Verify generated static JSON reflects imported issues/PRs
    let issues_json = fs::read_to_string(bare_repo.join("static/issues.json"))?;
    assert!(issues_json.contains("Inbox Issue #1"));

    Ok(())
}
