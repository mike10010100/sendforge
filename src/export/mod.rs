//! Standalone static site exporter for Sendforge repositories.

use std::fs;
use std::path::{Path, PathBuf};

use crate::error::{Result, SendforgeError};
use crate::hook::run_hook_update;
use crate::prerender::{
    discover_frontend_assets, inject_frontend_assets, AssetInjection, FrontendAssets,
};
use crate::repo::refs::atomic_write_file;

pub mod multi;

pub use multi::{
    build_repo_card, discover_repositories, export_multi_repository, DiscoveredRepo,
    ForgeCommitSummary, ForgeIndex, ForgeRepoCard, ForgeRepoStats,
};

/// Options for configuring the static site export.
#[derive(Debug, Clone, Default)]
pub struct ExportOptions {
    /// Path to compiled frontend SPA distribution assets to merge into export.
    pub frontend_dist: Option<PathBuf>,
    /// Base URL prefix for static links.
    pub base_url: Option<String>,
    /// Exclude Git objects directory from the exported folder.
    pub no_objects: bool,
}

/// Recursively copies a directory tree to a destination directory, optionally skipping
/// a root-level `index.html` so Vite's bare SPA shell never overwrites pre-rendered zero-JS HTML.
pub(crate) fn copy_dir_except_index(src: &Path, dst: &Path) -> Result<()> {
    copy_dir_filtered(src, dst, true)
}

fn copy_dir_filtered(src: &Path, dst: &Path, skip_root_index: bool) -> Result<()> {
    if !src.is_dir() {
        return Ok(());
    }

    fs::create_dir_all(dst)?;

    for entry_res in fs::read_dir(src)? {
        let entry = entry_res?;
        let file_type = entry.file_type()?;
        let src_path = entry.path();
        let file_name = entry.file_name();

        if skip_root_index && file_type.is_file() && file_name == "index.html" {
            continue;
        }

        let dst_path = dst.join(&file_name);

        if file_type.is_dir() {
            copy_dir_filtered(&src_path, &dst_path, false)?;
        } else if file_type.is_file() {
            let _ = fs::remove_file(&dst_path);
            fs::copy(&src_path, &dst_path)?;
        }
    }

    Ok(())
}

/// Recursively copies a directory tree to a destination directory.
pub(crate) fn copy_dir_all(src: &Path, dst: &Path) -> Result<()> {
    copy_dir_filtered(src, dst, false)
}

struct PackRestoreGuard<'a> {
    from: &'a Path,
    to: &'a Path,
}

impl Drop for PackRestoreGuard<'_> {
    fn drop(&mut self) {
        if self.from.exists() {
            let _ = fs::rename(self.from, self.to);
        }
    }
}

fn unpack_packfiles_if_present(repo_path: &Path) {
    let pack_dir = repo_path.join("objects").join("pack");
    let temp_pack_dir = repo_path.join("objects").join("pack_tmp_unpack");

    // Recover from any previous interrupted run if temporary directory is still present
    if temp_pack_dir.exists() && !pack_dir.exists() {
        let _ = fs::rename(&temp_pack_dir, &pack_dir);
    }

    if !pack_dir.is_dir() {
        return;
    }

    let Ok(entries) = fs::read_dir(&pack_dir) else {
        return;
    };

    let pack_files: Vec<std::path::PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("pack"))
        .collect();

    if pack_files.is_empty() {
        return;
    }

    // Move pack_dir temporarily so `git unpack-objects` expands loose objects
    // without skipping them due to perceived presence in packfiles.
    if fs::rename(&pack_dir, &temp_pack_dir).is_err() {
        return;
    }

    // RAII guard guarantees pack files are restored back to objects/pack even on early return
    let _guard = PackRestoreGuard {
        from: &temp_pack_dir,
        to: &pack_dir,
    };

    let Ok(temp_entries) = fs::read_dir(&temp_pack_dir) else {
        return;
    };

    let temp_pack_files: Vec<std::path::PathBuf> = temp_entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("pack"))
        .collect();

    for pack_path in temp_pack_files {
        if let Ok(pack_data) = fs::read(&pack_path) {
            if let Ok(mut child) = std::process::Command::new("git")
                .arg("--git-dir")
                .arg(repo_path)
                .arg("unpack-objects")
                .arg("-q")
                .stdin(std::process::Stdio::piped())
                .spawn()
            {
                if let Some(mut stdin) = child.stdin.take() {
                    use std::io::Write;
                    let _ = stdin.write_all(&pack_data);
                }
                let _ = child.wait();
            }
        }
    }
}

fn prepend_parent_dir(path: &str) -> String {
    if path.starts_with('/') || path.contains("://") {
        path.to_string()
    } else {
        format!("../{path}")
    }
}

fn rewrite_html_file(path: &Path, cfg: &AssetInjection<'_>) -> Result<()> {
    if !path.is_file() {
        return Ok(());
    }
    let html = fs::read_to_string(path)?;
    let updated = inject_frontend_assets(&html, cfg);
    if updated != html {
        atomic_write_file(path, updated.as_bytes())?;
    }
    Ok(())
}

fn apply_assets_to_exported_html(
    output_dir: &Path,
    assets: &FrontendAssets,
    root_asset_prefix: &str,
    hub_url: Option<&str>,
) -> Result<()> {
    let root_pages: [(&str, Option<&str>); 4] = [
        ("index.html", None),
        ("log.html", Some("#/commits")),
        ("pulls.html", Some("#/pulls")),
        ("issues.html", Some("#/issues")),
    ];

    for (filename, initial_route) in root_pages {
        rewrite_html_file(
            &output_dir.join(filename),
            &AssetInjection {
                assets,
                asset_prefix: root_asset_prefix,
                base_url_meta: None,
                initial_route,
                hub_url,
            },
        )?;
    }

    let nested_prefix = prepend_parent_dir(root_asset_prefix);
    let nested_hub = hub_url.map(prepend_parent_dir);

    for (subdir, route_prefix) in [("pulls", "#/pulls"), ("issues", "#/issues")] {
        let dir_path = output_dir.join(subdir);
        if !dir_path.is_dir() {
            continue;
        }
        for entry_res in fs::read_dir(&dir_path)? {
            let entry = entry_res?;
            let path = entry.path();
            if path.is_file() && path.extension().and_then(|s| s.to_str()) == Some("html") {
                let stem = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or_default();
                let route = format!("{route_prefix}/{stem}");
                rewrite_html_file(
                    &path,
                    &AssetInjection {
                        assets,
                        asset_prefix: &nested_prefix,
                        base_url_meta: Some(".."),
                        initial_route: Some(&route),
                        hub_url: nested_hub.as_deref(),
                    },
                )?;
            }
        }
    }

    Ok(())
}

/// Exports a self-contained static site directory ready for S3, Cloudflare Pages, Caddy, or Nginx.
///
/// # Errors
/// Returns `SendforgeError` if repository files cannot be read or output cannot be written.
pub fn export_static_site(
    repo_path: &Path,
    output_dir: &Path,
    options: &ExportOptions,
) -> Result<()> {
    export_static_site_internal(repo_path, output_dir, options, None, None)
}

pub(crate) fn export_static_site_internal(
    repo_path: &Path,
    output_dir: &Path,
    options: &ExportOptions,
    shared_assets: Option<(&FrontendAssets, &str)>,
    hub_url: Option<&str>,
) -> Result<()> {
    // 0. Automatically unpack any packfiles into loose objects BEFORE running hook & generating metadata
    if !options.no_objects {
        unpack_packfiles_if_present(repo_path);
    }

    // 1. Ensure repository metadata and pre-rendered pages are up-to-date
    run_hook_update(repo_path, None, true)?;

    fs::create_dir_all(output_dir)?;

    // 2. Copy static entrypoint files (index.html, log.html, meta.json)
    let static_src = repo_path.join("static");
    if static_src.is_dir() {
        copy_dir_all(&static_src, output_dir)?;
    }

    // 3. Copy Git Dumb HTTP essential files (HEAD, config, info/refs)
    let head_src = repo_path.join("HEAD");
    if head_src.is_file() {
        let dst_head = output_dir.join("HEAD");
        let _ = fs::remove_file(&dst_head);
        fs::copy(&head_src, dst_head)?;
    }

    let config_src = repo_path.join("config");
    if config_src.is_file() {
        let dst_config = output_dir.join("config");
        let _ = fs::remove_file(&dst_config);
        fs::copy(&config_src, dst_config)?;
    }

    let info_refs_src = repo_path.join("info").join("refs");
    if info_refs_src.is_file() {
        let dst_info = output_dir.join("info");
        fs::create_dir_all(&dst_info)?;
        let dst_refs = dst_info.join("refs");
        let _ = fs::remove_file(&dst_refs);
        fs::copy(&info_refs_src, dst_refs)?;
    }

    // 4. Copy Git objects unless excluded
    if !options.no_objects {
        let objects_src = repo_path.join("objects");
        if objects_src.is_dir() {
            let objects_dst = output_dir.join("objects");
            copy_dir_all(&objects_src, &objects_dst)?;
        }
    }

    // 5. Merge compiled frontend SPA distribution (preserving pre-rendered zero-JS index.html)
    // and inject real hashed CSS/JS/manifest tags into all pre-rendered HTML pages.
    if let Some((assets, asset_prefix)) = shared_assets {
        apply_assets_to_exported_html(output_dir, assets, asset_prefix, hub_url)?;
    } else if let Some(ref dist_path) = options.frontend_dist {
        if dist_path.is_dir() {
            let assets = discover_frontend_assets(dist_path);
            copy_dir_except_index(dist_path, output_dir)?;
            apply_assets_to_exported_html(output_dir, &assets, "", hub_url)?;
        } else {
            return Err(SendforgeError::InvalidArgument(format!(
                "Frontend dist directory does not exist: {}",
                dist_path.display()
            )));
        }
    } else {
        apply_assets_to_exported_html(output_dir, &FrontendAssets::default(), "", hub_url)?;
    }

    // 6. Generate Cloudflare Pages / Netlify _headers file
    let headers_content = r"/*
  Access-Control-Allow-Origin: *
  Access-Control-Allow-Methods: GET, HEAD, OPTIONS
  Access-Control-Allow-Headers: Range, Content-Type, Authorization, If-Modified-Since, If-None-Match
  Access-Control-Expose-Headers: Content-Length, Content-Range, Accept-Ranges, ETag

/objects/*
  Content-Type: application/x-git-loose-object
  Cache-Control: public, max-age=31536000, immutable

/objects/pack/*.pack
  Content-Type: application/x-git-packed-objects
  Cache-Control: public, max-age=31536000, immutable

/objects/pack/*.idx
  Content-Type: application/x-git-packed-objects-toc
  Cache-Control: public, max-age=31536000, immutable

/info/refs
  Content-Type: text/plain; charset=utf-8
  Cache-Control: no-cache

/HEAD
  Content-Type: text/plain; charset=utf-8
  Cache-Control: no-cache
";

    atomic_write_file(&output_dir.join("_headers"), headers_content.as_bytes())?;

    Ok(())
}
