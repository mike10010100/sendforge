//! Integration and unit tests for the native pure-Rust Git Packfile v2 (`.idx` + `.pack`) engine.

use std::fs;
use std::path::Path;
use std::process::Command;

use tempfile::tempdir;

use sendforge::error::SendforgeError;
use sendforge::export::{export_static_site, ExportOptions};
use sendforge::hook::run_hook_update;
use sendforge::meta::generate_repo_metadata;
use sendforge::repo::objects::{read_object, write_loose_object, ObjectType};
use sendforge::repo::pack::{apply_git_delta, read_packed_object, PackIndex};
use sendforge::repo::{init_bare_repo, InitOptions};

fn count_loose_fanout_dirs(objects_dir: &Path) -> usize {
    let Ok(entries) = fs::read_dir(objects_dir) else {
        return 0;
    };
    entries
        .flatten()
        .filter(|e| {
            let name = e.file_name();
            let s = name.to_string_lossy();
            s.len() == 2 && s.bytes().all(|b| b.is_ascii_hexdigit()) && e.path().is_dir()
        })
        .count()
}

fn git_cmd(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .expect("git command should execute");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

#[test]
fn test_native_packfile_hook_and_readonly_export_with_deltas_and_collab(
) -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempdir()?;
    let bare_repo = dir.path().join("packed_full.git");
    let work_tree = dir.path().join("work_tree");
    let export_dir = dir.path().join("exported_site");

    init_bare_repo(
        &bare_repo,
        &InitOptions {
            name: Some("Packed Native Repo".into()),
            description: Some("100% packfile native test".into()),
            default_branch: Some("main".into()),
            owner: Some("packdev".into()),
            clone_url: None,
            force: false,
        },
    )?;

    git_cmd(
        dir.path(),
        &[
            "clone",
            bare_repo.to_str().unwrap(),
            work_tree.to_str().unwrap(),
        ],
    );
    git_cmd(&work_tree, &["config", "user.name", "Pack Dev"]);
    git_cmd(&work_tree, &["config", "user.email", "pack@example.com"]);

    // Create multiple commits modifying a large file so `git repack -a -d` generates OFS_DELTA chains
    let mut base_content = String::new();
    for i in 0..400 {
        base_content.push_str(&format!(
            "line {i:04}: Sendforge native Rust packfile delta verification payload\n"
        ));
    }
    fs::write(
        work_tree.join("README.md"),
        "# Native Packfile Support\n\nRendered directly from `.pack`.\n",
    )?;
    fs::write(work_tree.join("large.txt"), &base_content)?;
    git_cmd(&work_tree, &["add", "."]);
    git_cmd(&work_tree, &["commit", "-m", "feat: commit 1 base"]);

    for round in 2..=6 {
        let modified = format!("{base_content}delta round {round} appended content\n");
        fs::write(work_tree.join("large.txt"), &modified)?;
        git_cmd(&work_tree, &["add", "large.txt"]);
        git_cmd(
            &work_tree,
            &["commit", "-m", &format!("feat: commit {round} delta")],
        );
    }

    git_cmd(&work_tree, &["push", "origin", "main"]);
    git_cmd(
        &work_tree,
        &["tag", "-a", "v2.0.0", "-m", "Packed annotated release"],
    );
    git_cmd(&work_tree, &["push", "origin", "v2.0.0"]);

    let tip_sha = git_cmd(&work_tree, &["rev-parse", "HEAD"]);
    let large_blob_sha = git_cmd(&work_tree, &["rev-parse", "HEAD:large.txt"]);

    // Add a Git-native Issue & PR before repacking so collaboration blobs also live exclusively in the packfile
    let issue_json = serde_json::json!({
        "id": "1",
        "number": 1,
        "title": "Packed Issue Title",
        "description": "Issue stored inside a Git packfile.",
        "author": { "name": "Pack Dev", "email": "pack@example.com" },
        "status": "open",
        "created_at": 1_760_000_000,
        "updated_at": 1_760_000_000,
        "labels": ["packfile"],
        "comments": []
    });
    let issue_oid = write_loose_object(
        &bare_repo,
        ObjectType::Blob,
        issue_json.to_string().as_bytes(),
    )?;
    fs::create_dir_all(bare_repo.join("refs/issues"))?;
    fs::write(bare_repo.join("refs/issues/1"), format!("{issue_oid}\n"))?;

    fs::create_dir_all(bare_repo.join("refs/pull/1"))?;
    fs::write(bare_repo.join("refs/pull/1/head"), format!("{tip_sha}\n"))?;

    // Repack EVERYTHING aggressively and delete ALL loose objects!
    git_cmd(
        &bare_repo,
        &["repack", "-a", "-d", "--window=50", "--depth=50"],
    );
    assert_eq!(
        count_loose_fanout_dirs(&bare_repo.join("objects")),
        0,
        "All loose objects must be deleted after git repack -a -d"
    );

    // 1. Verify direct packfile object read matches `git cat-file -p` byte-for-byte
    let packed_blob = read_packed_object(&bare_repo, &large_blob_sha)?;
    assert_eq!(packed_blob.object_type, ObjectType::Blob);
    let expected_blob = Command::new("git")
        .current_dir(&bare_repo)
        .args(["cat-file", "blob", &large_blob_sha])
        .output()?;
    assert!(expected_blob.status.success());
    assert_eq!(packed_blob.data, expected_blob.stdout);

    // 2. Verify unified read_object resolves packed commits/blobs/tags seamlessly
    let commit_raw = read_object(&bare_repo, &tip_sha)?;
    assert_eq!(commit_raw.object_type, ObjectType::Commit);

    // 3. Verify `run_hook_update` (post-receive) works directly on a 100% packed repo
    run_hook_update(&bare_repo, None, true)?;
    let meta = generate_repo_metadata(&bare_repo, None)?;
    assert_eq!(meta.stats.commit_count, 6);
    assert!(meta.has_readme);
    assert_eq!(meta.readme_filename.as_deref(), Some("README.md"));
    assert_eq!(meta.stats.issue_count, 1);
    assert_eq!(meta.stats.pull_count, 1);
    assert_eq!(meta.tags.len(), 1);
    assert!(meta.tags[0].is_annotated);
    assert_eq!(meta.tags[0].peeled.as_deref(), Some(tip_sha.as_str()));

    // 4. Verify `export_static_site` does NOT unpack or mutate the source repo!
    export_static_site(&bare_repo, &export_dir, &ExportOptions::default())?;
    assert_eq!(
        count_loose_fanout_dirs(&bare_repo.join("objects")),
        0,
        "Source bare repository must remain packfile-only (not mutated by export)"
    );
    assert_eq!(
        count_loose_fanout_dirs(&export_dir.join("objects")),
        0,
        "Exported site must stay packfile-only without duplicating loose objects"
    );

    let exported_index = fs::read_to_string(export_dir.join("index.html"))?;
    assert!(exported_index.contains("Native Packfile Support"));
    let exported_issues = fs::read_to_string(export_dir.join("issues.json"))?;
    assert!(exported_issues.contains("Packed Issue Title"));

    Ok(())
}

#[test]
fn test_pack_index_validation_and_64bit_large_offset() -> Result<(), Box<dyn std::error::Error>> {
    // Reject invalid magic
    assert!(matches!(
        PackIndex::parse(vec![0u8; 1100]),
        Err(SendforgeError::InvalidObject(_))
    ));

    // Build valid synthetic v2 .idx with 1 object using a 64-bit large offset (0x1_0000_1234)
    let target_sha = [0xab; 20];
    let mut raw = Vec::new();
    raw.extend_from_slice(&[0xff, 0x74, 0x4f, 0x63]); // magic
    raw.extend_from_slice(&2u32.to_be_bytes()); // version 2

    // 256-entry fanout
    for i in 0u32..256 {
        let count = if i >= u32::from(target_sha[0]) {
            1u32
        } else {
            0u32
        };
        raw.extend_from_slice(&count.to_be_bytes());
    }
    raw.extend_from_slice(&target_sha); // OID
    raw.extend_from_slice(&0x1234_5678u32.to_be_bytes()); // CRC32
    raw.extend_from_slice(&0x8000_0000u32.to_be_bytes()); // 32-bit offset MSB set -> index 0 in large table
    raw.extend_from_slice(&0x0000_0001_0000_1234u64.to_be_bytes()); // 64-bit large offset
    raw.extend_from_slice(&[0u8; 40]); // pack + idx SHA-1 trailers

    let idx = PackIndex::parse(raw)?;
    assert_eq!(idx.object_count(), 1);
    assert_eq!(idx.find_offset(&target_sha)?, Some(0x0000_0001_0000_1234));
    assert_eq!(idx.find_offset(&[0x01; 20])?, None);

    Ok(())
}

#[test]
fn test_apply_git_delta_copy_insert_and_error_guards() -> Result<(), Box<dyn std::error::Error>> {
    let base = b"Hello Sendforge World!";
    // Delta: base_len=22, target_len=24, COPY(offset=0, size=6) "Hello ", INSERT(12) "Packed Rust ", COPY(offset=16, size=6) "World!"
    let mut delta = vec![
        22,          // base len
        24,          // target len
        0x80 | 0x10, // COPY: size byte 0 present, offset=0
        6,
        12, // INSERT 12 bytes
    ];
    delta.extend_from_slice(b"Packed Rust ");
    delta.push(0x80 | 0x01 | 0x10); // COPY: offset byte 0 + size byte 0
    delta.push(16);
    delta.push(6);

    let reconstructed = apply_git_delta(base, &delta)?;
    assert_eq!(reconstructed, b"Hello Packed Rust World!");

    // Reserved opcode 0x00 must fail
    let bad_opcode = [22u8, 1, 0x00];
    assert!(matches!(
        apply_git_delta(base, &bad_opcode),
        Err(SendforgeError::InvalidObject(_))
    ));

    // Out-of-bounds COPY must fail
    let oob_copy = [22u8, 10, 0x80 | 0x01 | 0x10, 20, 10];
    assert!(matches!(
        apply_git_delta(base, &oob_copy),
        Err(SendforgeError::InvalidObject(_))
    ));

    // Base size mismatch must fail
    let wrong_base = [5u8, 1, 1, b'x'];
    assert!(matches!(
        apply_git_delta(base, &wrong_base),
        Err(SendforgeError::InvalidObject(_))
    ));

    Ok(())
}
