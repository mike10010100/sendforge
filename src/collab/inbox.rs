//! Maintainer Git-Sync importer for Sendforge Edge Write Inbox JSON bundles.
//!
//! Converts edge-submitted issues and pull requests into canonical zlib-compressed
//! Git loose blob objects and properly typed `refs/issues/*` & `refs/pull/*` refs.

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::collab::models::{sanitize_id, Issue, PullRequest};
use crate::error::{Result, SendforgeError};
use crate::hook::{run_hook_update, validate_path_containment};
use crate::repo::is_bare_repo;
use crate::repo::objects::{read_object, write_loose_object, ObjectType};
use crate::repo::refs::atomic_write_file;

/// Discriminator for Edge Write Inbox entries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InboxItemKind {
    Issue,
    Pr,
}

/// A single pending item exported from `GET /api/inbox/export`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxImportItem {
    #[serde(default)]
    pub inbox_id: String,
    pub kind: InboxItemKind,
    #[serde(default)]
    pub repo: String,
    #[serde(default)]
    pub submitted_at: i64,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub oid: String,
    #[serde(default)]
    pub issue: Option<Issue>,
    #[serde(default)]
    pub pull: Option<PullRequest>,
    #[serde(default)]
    pub patch: Option<String>,
}

const fn default_bundle_version() -> u32 {
    1
}

/// Export bundle emitted by `GET /api/inbox/export`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxBundle {
    #[serde(default = "default_bundle_version")]
    pub version: u32,
    #[serde(default)]
    pub exported_at: String,
    #[serde(default)]
    pub repo: String,
    #[serde(default)]
    pub items: Vec<InboxImportItem>,
}

/// Summary counters returned after importing an Edge Write Inbox bundle into Git.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InboxImportSummary {
    pub issues_imported: usize,
    pub pulls_imported: usize,
    pub skipped_existing: usize,
    pub head_refs_linked: usize,
    pub patch_refs_written: usize,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum InboxInputShape {
    Bundle(InboxBundle),
    Items(Vec<InboxImportItem>),
}

fn import_issue_item(
    repo_path: &Path,
    mut issue: Issue,
    overwrite: bool,
    summary: &mut InboxImportSummary,
) -> Result<()> {
    let safe_id = sanitize_id(&issue.id);
    let final_id = if safe_id.is_empty() {
        if issue.number > 0 {
            issue.number.to_string()
        } else {
            return Err(SendforgeError::InvalidArgument(
                "Inbox issue is missing a valid id/number".into(),
            ));
        }
    } else {
        safe_id
    };
    issue.id.clone_from(&final_id);

    let refs_issues_dir = repo_path.join("refs").join("issues");
    let ref_path = refs_issues_dir.join(&final_id);
    validate_path_containment(&refs_issues_dir, &ref_path)?;

    if !overwrite && ref_path.is_file() {
        summary.skipped_existing += 1;
        return Ok(());
    }

    let serialized = format!("{}\n", serde_json::to_string_pretty(&issue)?);
    let oid = write_loose_object(repo_path, ObjectType::Blob, serialized.as_bytes())?;
    atomic_write_file(&ref_path, format!("{oid}\n").as_bytes())?;
    summary.issues_imported += 1;
    Ok(())
}

fn import_pull_item(
    repo_path: &Path,
    mut pull: PullRequest,
    patch: Option<&str>,
    overwrite: bool,
    summary: &mut InboxImportSummary,
) -> Result<()> {
    let safe_id = sanitize_id(&pull.id);
    let final_id = if safe_id.is_empty() {
        if pull.number > 0 {
            pull.number.to_string()
        } else {
            return Err(SendforgeError::InvalidArgument(
                "Inbox pull request is missing a valid id/number".into(),
            ));
        }
    } else {
        safe_id
    };
    pull.id.clone_from(&final_id);

    let refs_pull_root = repo_path.join("refs").join("pull");
    let pr_dir = refs_pull_root.join(&final_id);
    let meta_ref_path = pr_dir.join("meta");
    validate_path_containment(&refs_pull_root, &meta_ref_path)?;

    if !overwrite && meta_ref_path.is_file() {
        summary.skipped_existing += 1;
        return Ok(());
    }

    // Write canonical zlib-compressed PR metadata blob to refs/pull/<id>/meta
    let serialized = format!("{}\n", serde_json::to_string_pretty(&pull)?);
    let meta_oid = write_loose_object(repo_path, ObjectType::Blob, serialized.as_bytes())?;
    atomic_write_file(&meta_ref_path, format!("{meta_oid}\n").as_bytes())?;

    // Only write refs/pull/<id>/head when head_commit resolves to an actual Commit object
    // (preserving strict Git commit typing and clean `git fsck`).
    let clean_head = pull.head_commit.trim().to_ascii_lowercase();
    if clean_head.len() == 40 && clean_head.bytes().all(|b| b.is_ascii_hexdigit()) {
        if let Ok(raw) = read_object(repo_path, &clean_head) {
            if raw.object_type == ObjectType::Commit {
                let head_ref_path = pr_dir.join("head");
                validate_path_containment(&refs_pull_root, &head_ref_path)?;
                atomic_write_file(&head_ref_path, format!("{clean_head}\n").as_bytes())?;
                summary.head_refs_linked += 1;
            }
        }
    }

    // Store optional patch text cleanly under refs/pull/<id>/patch (never polluting /head)
    if let Some(patch_text) = patch {
        if !patch_text.trim().is_empty() {
            let patch_oid = write_loose_object(repo_path, ObjectType::Blob, patch_text.as_bytes())?;
            let patch_ref_path = pr_dir.join("patch");
            validate_path_containment(&refs_pull_root, &patch_ref_path)?;
            atomic_write_file(&patch_ref_path, format!("{patch_oid}\n").as_bytes())?;
            summary.patch_refs_written += 1;
        }
    }

    summary.pulls_imported += 1;
    Ok(())
}

/// Imports an Edge Write Inbox JSON bundle into a bare Git repository as valid Git objects & refs.
///
/// # Errors
/// Returns `SendforgeError::RepoNotFound` if `repo_path` is not a bare Git repository,
/// `SendforgeError::Json` if `json_input` cannot be parsed, or I/O / containment errors.
pub fn import_inbox_json(
    repo_path: &Path,
    json_input: &str,
    overwrite: bool,
    run_update: bool,
) -> Result<InboxImportSummary> {
    if !is_bare_repo(repo_path) {
        return Err(SendforgeError::RepoNotFound(repo_path.to_path_buf()));
    }

    let items = match serde_json::from_str::<InboxInputShape>(json_input)? {
        InboxInputShape::Bundle(bundle) => bundle.items,
        InboxInputShape::Items(list) => list,
    };

    let mut summary = InboxImportSummary::default();

    for item in items {
        match item.kind {
            InboxItemKind::Issue => {
                if let Some(issue) = item.issue {
                    import_issue_item(repo_path, issue, overwrite, &mut summary)?;
                }
            }
            InboxItemKind::Pr => {
                if let Some(pull) = item.pull {
                    import_pull_item(
                        repo_path,
                        pull,
                        item.patch.as_deref(),
                        overwrite,
                        &mut summary,
                    )?;
                }
            }
        }
    }

    if run_update && (summary.issues_imported > 0 || summary.pulls_imported > 0) {
        run_hook_update(repo_path, None, true)?;
    }

    Ok(summary)
}
