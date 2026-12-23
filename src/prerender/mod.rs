//! Zero-JS HTML pre-rendering engine, Forge Dashboard generator, and `CommonMark` markdown renderer.

pub mod dashboard;

pub use dashboard::render_dashboard_html;

use pulldown_cmark::{html, CowStr, Event, Options, Parser, Tag};
use std::fmt::Write as _;
use std::fs;
use std::path::Path;

use crate::collab::models::{Comment, Issue, IssueStatus, PullRequest, PullRequestStatus};
use crate::meta::SendforgeRepoMeta;
use crate::repo::objects::{CommitObject, TreeEntry};

/// Discovered frontend SPA asset paths relative to a distribution directory.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FrontendAssets {
    /// Relative stylesheet paths (e.g. `assets/index-HASH.css` or `style.css`).
    pub stylesheets: Vec<String>,
    /// Relative ES module script paths (e.g. `assets/index-HASH.js` or `app.js`).
    pub scripts: Vec<String>,
    /// Whether `manifest.json` exists in the frontend distribution directory.
    pub has_manifest: bool,
}

/// Parameters controlling how compiled frontend SPA assets and navigation metadata
/// are injected into a pre-rendered zero-JS HTML page.
#[derive(Debug, Clone)]
pub struct AssetInjection<'a> {
    /// Discovered frontend SPA stylesheets, scripts, and manifest presence.
    pub assets: &'a FrontendAssets,
    /// Relative or base-URL prefix prepended to asset paths (e.g. `""`, `"../"`, `"../../"`).
    pub asset_prefix: &'a str,
    /// Optional `<meta name="sendforge-base-url">` value for nested detail pages (e.g. `".."`).
    pub base_url_meta: Option<&'a str>,
    /// Optional `<meta name="sendforge-initial-route">` value (e.g. `"#/pulls/1"`).
    pub initial_route: Option<&'a str>,
    /// Optional `<meta name="sendforge-hub-url">` value for multi-repo hub breadcrumbs.
    pub hub_url: Option<&'a str>,
}

fn extract_html_attr(tag: &str, attr_name: &str) -> Option<String> {
    let bytes = tag.as_bytes();
    let needle = attr_name.as_bytes();
    let mut i = 0;

    while i + needle.len() + 1 < bytes.len() {
        let preceded_by_ws = i > 0 && bytes[i - 1].is_ascii_whitespace();
        if preceded_by_ws
            && bytes[i..i + needle.len()].eq_ignore_ascii_case(needle)
            && bytes[i + needle.len()] == b'='
        {
            let mut val_start = i + needle.len() + 1;
            while val_start < bytes.len() && bytes[val_start].is_ascii_whitespace() {
                val_start += 1;
            }
            if val_start >= bytes.len() {
                return None;
            }
            let quote = bytes[val_start];
            if quote == b'"' || quote == b'\'' {
                let inner_start = val_start + 1;
                if let Some(rel_end) = bytes[inner_start..].iter().position(|&b| b == quote) {
                    return Some(tag[inner_start..inner_start + rel_end].to_string());
                }
                return None;
            }
            let mut val_end = val_start;
            while val_end < bytes.len()
                && !bytes[val_end].is_ascii_whitespace()
                && bytes[val_end] != b'>'
                && bytes[val_end] != b'/'
            {
                val_end += 1;
            }
            return Some(tag[val_start..val_end].to_string());
        }
        i += 1;
    }
    None
}

fn normalize_rel_asset_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("//")
        || lower.starts_with("data:")
        || lower.starts_with("javascript:")
    {
        return None;
    }

    let mut clean = trimmed;
    loop {
        if let Some(rest) = clean.strip_prefix("./") {
            clean = rest;
        } else if let Some(rest) = clean.strip_prefix('/') {
            clean = rest;
        } else {
            break;
        }
    }

    if clean.is_empty() || clean.split('/').any(|seg| seg == "..") {
        return None;
    }

    Some(clean.to_string())
}

/// Discovers hashed CSS/JS/manifest assets from a compiled Vite `dist/` directory,
/// falling back to legacy `style.css` / `app.js` if `index.html` is absent.
#[must_use]
pub fn discover_frontend_assets(dist_dir: &Path) -> FrontendAssets {
    let mut assets = FrontendAssets {
        stylesheets: Vec::new(),
        scripts: Vec::new(),
        has_manifest: dist_dir.join("manifest.json").is_file(),
    };

    if let Ok(index_html) = fs::read_to_string(dist_dir.join("index.html")) {
        let mut cursor = index_html.as_str();
        while let Some(lt) = cursor.find('<') {
            let after_lt = &cursor[lt..];
            let Some(gt) = after_lt.find('>') else {
                break;
            };
            let tag = &after_lt[..=gt];
            let lower_prefix = tag.get(..8).unwrap_or(tag).to_ascii_lowercase();

            if lower_prefix.starts_with("<link ") || lower_prefix.starts_with("<link\t") {
                if let (Some(rel), Some(href)) = (
                    extract_html_attr(tag, "rel"),
                    extract_html_attr(tag, "href"),
                ) {
                    if rel.eq_ignore_ascii_case("stylesheet") {
                        if let Some(clean_href) = normalize_rel_asset_path(&href) {
                            if !assets.stylesheets.contains(&clean_href) {
                                assets.stylesheets.push(clean_href);
                            }
                        }
                    }
                }
            } else if lower_prefix.starts_with("<script ") || lower_prefix.starts_with("<script\t")
            {
                if let (Some(script_type), Some(src)) = (
                    extract_html_attr(tag, "type"),
                    extract_html_attr(tag, "src"),
                ) {
                    if script_type.eq_ignore_ascii_case("module") {
                        if let Some(clean_src) = normalize_rel_asset_path(&src) {
                            if !assets.scripts.contains(&clean_src) {
                                assets.scripts.push(clean_src);
                            }
                        }
                    }
                }
            }

            cursor = &after_lt[gt + 1..];
        }
    }

    if assets.stylesheets.is_empty() && dist_dir.join("style.css").is_file() {
        assets.stylesheets.push("style.css".to_string());
    }
    if assets.scripts.is_empty() && dist_dir.join("app.js").is_file() {
        assets.scripts.push("app.js".to_string());
    }

    assets
}

fn is_placeholder_asset_line(trimmed: &str) -> bool {
    matches!(
        trimmed,
        r#"<link rel="stylesheet" href="/style.css">"#
            | r#"<link rel="stylesheet" href="style.css">"#
            | r#"<link rel="stylesheet" href="../style.css">"#
            | r#"<script type="module" src="/app.js"></script>"#
            | r#"<script type="module" src="app.js"></script>"#
            | r#"<script type="module" src="../app.js"></script>"#
    )
}

/// Injects discovered Vite SPA assets and navigation metadata into a pre-rendered HTML document,
/// preserving the complete zero-JS HTML body inside `<div id="app">`.
#[must_use]
pub fn inject_frontend_assets(html: &str, cfg: &AssetInjection<'_>) -> String {
    let has_real_assets = !cfg.assets.stylesheets.is_empty() || !cfg.assets.scripts.is_empty();
    let mut head_additions = String::new();

    if cfg.assets.has_manifest && !html.contains(r#"rel="manifest""#) {
        let manifest_href = escape_html(&format!("{}manifest.json", cfg.asset_prefix));
        let _ = writeln!(
            head_additions,
            r#"  <link rel="manifest" href="{manifest_href}">"#
        );
        if !html.contains(r#"name="theme-color""#) {
            let _ = writeln!(
                head_additions,
                r##"  <meta name="theme-color" content="#161b22">"##
            );
        }
    }

    if let Some(base_meta) = cfg.base_url_meta {
        if !base_meta.is_empty() && !html.contains(r#"name="sendforge-base-url""#) {
            let base_esc = escape_html(base_meta);
            let _ = writeln!(
                head_additions,
                r#"  <meta name="sendforge-base-url" content="{base_esc}">"#
            );
        }
    }

    if let Some(route) = cfg.initial_route {
        if !route.is_empty() && !html.contains(r#"name="sendforge-initial-route""#) {
            let route_esc = escape_html(route);
            let _ = writeln!(
                head_additions,
                r#"  <meta name="sendforge-initial-route" content="{route_esc}">"#
            );
        }
    }

    if let Some(hub) = cfg.hub_url {
        if !hub.is_empty() && !html.contains(r#"name="sendforge-hub-url""#) {
            let hub_esc = escape_html(hub);
            let _ = writeln!(
                head_additions,
                r#"  <meta name="sendforge-hub-url" content="{hub_esc}">"#
            );
        }
    }

    if has_real_assets {
        for css in &cfg.assets.stylesheets {
            let href = escape_html(&format!("{}{css}", cfg.asset_prefix));
            let _ = writeln!(head_additions, r#"  <link rel="stylesheet" href="{href}">"#);
        }
        for js in &cfg.assets.scripts {
            let src = escape_html(&format!("{}{js}", cfg.asset_prefix));
            let _ = writeln!(
                head_additions,
                r#"  <script type="module" src="{src}"></script>"#
            );
        }
    }

    if head_additions.is_empty() && !has_real_assets {
        return html.to_string();
    }

    let mut out = String::with_capacity(html.len() + head_additions.len());
    let mut injected = false;
    for line in html.split_inclusive('\n') {
        let trimmed = line.trim();
        if has_real_assets && is_placeholder_asset_line(trimmed) {
            continue;
        }
        if !injected && trimmed.eq_ignore_ascii_case("</head>") {
            out.push_str(&head_additions);
            injected = true;
        }
        out.push_str(line);
    }

    out
}

/// Active navigation tab indicator for pre-rendered pages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NavTab {
    Code,
    Commits,
    Issues,
    Pulls,
}

/// Safely escapes special HTML characters in text.
#[must_use]
pub fn escape_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

/// Formats a Unix epoch timestamp safely into an ISO 8601 UTC string.
#[must_use]
pub fn format_timestamp_iso(timestamp: i64) -> String {
    chrono::DateTime::from_timestamp(timestamp, 0).map_or_else(
        || "1970-01-01T00:00:00Z".to_string(),
        |dt| dt.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
    )
}

/// Derives canonical Open Graph URL for a repository subpath.
#[must_use]
pub fn get_og_url(meta: &SendforgeRepoMeta, subpath: &str) -> String {
    if let Some(ref clone_url) = meta.clone_url {
        if clone_url.starts_with("http://") || clone_url.starts_with("https://") {
            let base = clone_url.trim_end_matches(".git").trim_end_matches('/');
            if subpath.is_empty() {
                return format!("{base}/");
            }
            return format!("{base}/{subpath}");
        }
    }
    if subpath.is_empty() {
        "./".to_string()
    } else {
        format!("./{subpath}")
    }
}

/// Derives absolute Open Graph image URL based on repository clone URL or fallback.
#[must_use]
pub fn get_og_image(meta: &SendforgeRepoMeta) -> String {
    if let Some(ref clone_url) = meta.clone_url {
        if let Some(rest) = clone_url.strip_prefix("https://") {
            let host = rest.split('/').next().unwrap_or(rest);
            return format!("https://{host}/og-card.png");
        } else if let Some(rest) = clone_url.strip_prefix("http://") {
            let host = rest.split('/').next().unwrap_or(rest);
            return format!("http://{host}/og-card.png");
        }
    }
    "/og-card.png".to_string()
}

fn sanitize_markdown_url(dest_url: CowStr<'_>) -> CowStr<'_> {
    let cleaned: String = dest_url
        .chars()
        .filter(|&c| (c as u32) >= 32 && (c as u32) != 127)
        .collect();
    let trimmed = cleaned.trim();
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("javascript:")
        || lower.starts_with("vbscript:")
        || lower.starts_with("data:")
        || lower.starts_with("//")
    {
        CowStr::Borrowed("#")
    } else {
        dest_url
    }
}

/// Renders a `CommonMark` Markdown document into sanitized HTML.
#[must_use]
pub fn render_markdown(markdown_text: &str) -> String {
    let mut options = Options::empty();
    options.insert(Options::ENABLE_TABLES);
    options.insert(Options::ENABLE_FOOTNOTES);
    options.insert(Options::ENABLE_STRIKETHROUGH);
    options.insert(Options::ENABLE_TASKLISTS);
    options.insert(Options::ENABLE_HEADING_ATTRIBUTES);

    let parser = Parser::new_ext(markdown_text, options);
    let sanitized_events = parser.map(|event| match event {
        Event::Html(text) => Event::Html(CowStr::Boxed(escape_html(&text).into_boxed_str())),
        Event::InlineHtml(text) => {
            Event::InlineHtml(CowStr::Boxed(escape_html(&text).into_boxed_str()))
        }
        Event::Start(Tag::Link {
            link_type,
            dest_url,
            title,
            id,
        }) => Event::Start(Tag::Link {
            link_type,
            dest_url: sanitize_markdown_url(dest_url),
            title,
            id,
        }),
        Event::Start(Tag::Image {
            link_type,
            dest_url,
            title,
            id,
        }) => Event::Start(Tag::Image {
            link_type,
            dest_url: sanitize_markdown_url(dest_url),
            title,
            id,
        }),
        other => other,
    });

    let mut html_output = String::new();
    html::push_html(&mut html_output, sanitized_events);
    html_output
}

/// Renders the 4-tab repository navigation bar with active state and count badges.
#[must_use]
pub fn render_nav_bar(active_tab: NavTab, meta: &SendforgeRepoMeta, depth: usize) -> String {
    let prefix = if depth == 0 { "" } else { "../" };
    let code_cls = if active_tab == NavTab::Code {
        " class=\"active\""
    } else {
        ""
    };
    let commits_cls = if active_tab == NavTab::Commits {
        " class=\"active\""
    } else {
        ""
    };
    let issues_cls = if active_tab == NavTab::Issues {
        " class=\"active\""
    } else {
        ""
    };
    let pulls_cls = if active_tab == NavTab::Pulls {
        " class=\"active\""
    } else {
        ""
    };

    let commit_count = meta.stats.commit_count;
    let open_issue_count = meta.stats.open_issue_count;
    let open_pull_count = meta.stats.open_pull_count;

    format!(
        r#"    <!-- Navigation Tabs -->
    <nav class="repo-nav">
      <a href="{prefix}./"{code_cls}>📁 Code</a>
      <a href="{prefix}log.html"{commits_cls}>📜 Commits ({commit_count})</a>
      <a href="{prefix}issues.html"{issues_cls}>🎯 Issues ({open_issue_count})</a>
      <a href="{prefix}pulls.html"{pulls_cls}>🔀 Pull Requests ({open_pull_count})</a>
    </nav>"#
    )
}

fn build_latest_commit_section(meta: &SendforgeRepoMeta) -> String {
    if let Some(ref commit) = meta.latest_commit {
        let summary_esc = escape_html(&commit.summary);
        let author_name_esc = escape_html(&commit.author.name);
        let author_date_esc = escape_html(&commit.author.date);
        let short_id_esc = escape_html(&commit.short_id);

        format!(
            r#"<section class="latest-commit-bar">
      <div class="commit-summary">
        <strong>{summary_esc}</strong>
      </div>
      <div class="commit-meta">
        <span>{author_name_esc} committed on {author_date_esc}</span>
        <span class="commit-hash"><code>{short_id_esc}</code></span>
      </div>
    </section>"#
        )
    } else {
        String::new()
    }
}

fn build_tree_table_rows(tree_entries: &[TreeEntry]) -> String {
    if tree_entries.is_empty() {
        return r#"<tr><td colspan="3" class="empty-tree-msg">No files in default branch or repository is empty.</td></tr>"#.to_string();
    }

    let mut rows = String::new();
    for entry in tree_entries {
        let name_esc = escape_html(&entry.name);
        let type_str = if entry.is_dir { "tree" } else { "blob" };
        let icon = if entry.is_dir { "📁" } else { "📄" };
        let slash = if entry.is_dir { "/" } else { "" };
        let hash_href = if entry.is_dir {
            format!("#/tree/{name_esc}")
        } else {
            format!("#/blob/{name_esc}")
        };
        let short_sha_esc = escape_html(&entry.short_sha);

        let _ = writeln!(
            rows,
            r#"          <tr>
            <td class="entry-type">{type_str}</td>
            <td class="entry-name">
              <a href="{hash_href}">{icon} {name_esc}{slash}</a>
            </td>
            <td class="entry-id"><code>{short_sha_esc}</code></td>
          </tr>"#
        );
    }
    rows
}

fn build_readme_section(meta: &SendforgeRepoMeta, rendered_readme_html: Option<&str>) -> String {
    if let (true, Some(readme_html)) = (meta.has_readme, rendered_readme_html) {
        let readme_filename_esc = meta
            .readme_filename
            .as_deref()
            .map_or_else(|| "README.md".to_string(), escape_html);

        format!(
            r#"    <!-- Pre-rendered README section -->
    <article class="readme-container">
      <div class="readme-header">
        <span>📖 {readme_filename_esc}</span>
      </div>
      <div class="readme-content markdown-body">
        {readme_html}
      </div>
    </article>"#
        )
    } else {
        String::new()
    }
}

/// Pre-renders the zero-JS `index.html` landing page fallback.
#[must_use]
pub fn render_index_html(
    meta: &SendforgeRepoMeta,
    tree_entries: &[TreeEntry],
    rendered_readme_html: Option<&str>,
) -> String {
    let repo_name_esc = escape_html(&meta.name);
    let desc_esc = meta
        .description
        .as_deref()
        .map_or_else(String::new, escape_html);
    let default_branch_esc = escape_html(&meta.default_branch);
    let clone_url = meta.clone_url.as_deref().unwrap_or("");
    let clone_url_esc = escape_html(clone_url);
    let updated_at_esc = escape_html(&meta.updated_at);

    let clone_box_html = if clone_url.is_empty() {
        String::new()
    } else {
        format!(r#"<div class="clone-box"><code>git clone {clone_url_esc}</code></div>"#)
    };

    let latest_commit_html = build_latest_commit_section(meta);
    let tree_table_body = build_tree_table_rows(tree_entries);
    let readme_section = build_readme_section(meta, rendered_readme_html);
    let nav_html = render_nav_bar(NavTab::Code, meta, 0);
    let og_url = get_og_url(meta, "");
    let og_image = get_og_image(meta);

    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1.0">
  <title>{repo_name_esc} - Sendforge</title>
  <meta name="description" content="{desc_esc}">
  <meta property="og:type" content="website">
  <meta property="og:url" content="{og_url}">
  <meta property="og:site_name" content="{repo_name_esc}">
  <meta property="og:title" content="{repo_name_esc} — The Static-First Git Forge">
  <meta property="og:description" content="{desc_esc}">
  <meta property="og:image" content="{og_image}">
  <meta property="og:image:width" content="1200">
  <meta property="og:image:height" content="630">
  <meta name="twitter:card" content="summary_large_image">
  <meta name="twitter:title" content="{repo_name_esc} — The Static-First Git Forge">
  <meta name="twitter:description" content="{desc_esc}">
  <meta name="twitter:image" content="{og_image}">
  <link rel="stylesheet" href="/style.css">
  <script type="module" src="/app.js"></script>
</head>
<body>
  <div id="app">
    <!-- Static Header -->
    <header class="forge-header">
      <div class="repo-title">
        <h1><a href="./">{repo_name_esc}</a></h1>
        <span class="badge">{default_branch_esc}</span>
      </div>
      <p class="repo-desc">{desc_esc}</p>
      {clone_box_html}
    </header>

{nav_html}

    {latest_commit_html}

    <!-- File Tree Table -->
    <main class="tree-container">
      <table class="tree-table">
        <thead>
          <tr>
            <th>Type</th>
            <th>Name</th>
            <th>SHA</th>
          </tr>
        </thead>
        <tbody>
{tree_table_body}        </tbody>
      </table>
    </main>

{readme_section}

    <!-- Static Footer -->
    <footer class="forge-footer">
      <span>Powered by <strong>Sendforge</strong> (Static-First Git Forge)</span>
      <span>Last updated: {updated_at_esc}</span>
    </footer>
  </div>
</body>
</html>"#
    )
}

/// Renders a pre-rendered static `log.html` commit log page.
#[must_use]
pub fn render_log_html(meta: &SendforgeRepoMeta, commits: &[CommitObject]) -> String {
    let repo_name_esc = escape_html(&meta.name);
    let updated_at_esc = escape_html(&meta.updated_at);
    let nav_html = render_nav_bar(NavTab::Commits, meta, 0);
    let og_url = get_og_url(meta, "log.html");
    let og_image = get_og_image(meta);

    let commit_items = if commits.is_empty() {
        "        <li class=\"commit-item empty\">No commits found.</li>\n".to_string()
    } else {
        let mut list_html = String::new();
        for commit in commits {
            let msg_esc = escape_html(&commit.summary);
            let author_esc =
                escape_html(&format!("{} <{}>", commit.author.name, commit.author.email));
            let short_id_esc = escape_html(&commit.short_id);
            let date_esc = escape_html(&commit.author.date);

            let _ = write!(
                list_html,
                r#"        <li class="commit-item">
          <div class="commit-msg">{msg_esc}</div>
          <div class="commit-meta">
            <span class="commit-author">{author_esc}</span>
            <time class="commit-date">{date_esc}</time>
            <code class="commit-sha">{short_id_esc}</code>
          </div>
        </li>
"#
            );
        }
        list_html
    };

    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1.0">
  <title>Commit History - {repo_name_esc} - Sendforge</title>
  <meta property="og:type" content="website">
  <meta property="og:url" content="{og_url}">
  <meta property="og:site_name" content="{repo_name_esc}">
  <meta property="og:title" content="Commit History — {repo_name_esc}">
  <meta property="og:image" content="{og_image}">
  <meta name="twitter:card" content="summary_large_image">
  <meta name="twitter:title" content="Commit History — {repo_name_esc}">
  <meta name="twitter:image" content="{og_image}">
  <link rel="stylesheet" href="/style.css">
  <script type="module" src="/app.js"></script>
</head>
<body>
  <div id="app">
    <header class="forge-header">
      <h1><a href="./">{repo_name_esc}</a> / Commits</h1>
    </header>
{nav_html}
    <main class="commit-log">
      <ul class="commit-list">
{commit_items}      </ul>
    </main>
    <footer class="forge-footer">
      <span>Powered by <strong>Sendforge</strong> (Static-First Git Forge)</span>
      <span>Last updated: {updated_at_esc}</span>
    </footer>
  </div>
</body>
</html>
"#
    )
}

fn build_labels_badge_list(labels: &[String]) -> String {
    let mut labels_html = String::new();
    for label in labels {
        let label_esc = escape_html(label);
        let _ = write!(
            labels_html,
            r#"<span class="badge badge-label">{label_esc}</span> "#
        );
    }
    labels_html
}

fn build_pr_list_items(pulls: &[PullRequest]) -> String {
    if pulls.is_empty() {
        return r#"        <li class="collab-item empty-collab empty-pulls"><p>No pull requests found.</p></li>"#.to_string();
    }

    let mut out = String::new();
    for pull in pulls {
        let id_esc = escape_html(&pull.id);
        let title_esc = escape_html(&pull.title);
        let author_name_esc = escape_html(&pull.author.name);
        let target_branch_esc = escape_html(&pull.target_branch);
        let source_branch_esc = escape_html(&pull.source_branch);
        let created_at_iso = format_timestamp_iso(pull.created_at);

        let (status_badge, status_class) = match pull.status {
            PullRequestStatus::Open => ("🟢 Open", "badge-open"),
            PullRequestStatus::Merged => ("🟣 Merged", "badge-merged"),
            PullRequestStatus::Closed => ("🔴 Closed", "badge-closed"),
        };

        let labels_html = build_labels_badge_list(&pull.labels);
        let comment_badge = if pull.comments.is_empty() {
            String::new()
        } else {
            format!(
                r#"<span class="comment-count">💬 {}</span>"#,
                pull.comments.len()
            )
        };

        let _ = writeln!(
            out,
            r#"        <li class="collab-item pr-item">
          <div class="collab-item-header">
            <span class="badge badge-status {status_class}">{status_badge}</span>
            <a href="pulls/{id_esc}.html" class="collab-title">#{number} {title_esc}</a>
            {labels_html}
          </div>
          <div class="collab-item-meta">
            <span>#{number} opened on <time datetime="{created_at_iso}">{created_at_iso}</time> by <strong>{author_name_esc}</strong></span>
            <span class="branch-flow"><code>{target_branch_esc}</code> ← <code>{source_branch_esc}</code></span>
            {comment_badge}
          </div>
        </li>"#,
            number = pull.number
        );
    }
    out
}

/// Pre-renders the zero-JS `pulls.html` pull request list page fallback.
#[must_use]
pub fn render_pulls_html(meta: &SendforgeRepoMeta, pulls: &[PullRequest]) -> String {
    let repo_name_esc = escape_html(&meta.name);
    let desc_esc = meta
        .description
        .as_deref()
        .map_or_else(String::new, escape_html);
    let default_branch_esc = escape_html(&meta.default_branch);
    let updated_at_esc = escape_html(&meta.updated_at);
    let nav_html = render_nav_bar(NavTab::Pulls, meta, 0);

    let open_count = pulls
        .iter()
        .filter(|p| p.status == PullRequestStatus::Open)
        .count();
    let merged_count = pulls
        .iter()
        .filter(|p| p.status == PullRequestStatus::Merged)
        .count();
    let closed_count = pulls
        .iter()
        .filter(|p| p.status == PullRequestStatus::Closed)
        .count();

    let items_html = build_pr_list_items(pulls);
    let og_url = get_og_url(meta, "pulls.html");
    let og_image = get_og_image(meta);

    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1.0">
  <title>Pull Requests - {repo_name_esc} - Sendforge</title>
  <meta name="description" content="{desc_esc}">
  <meta property="og:type" content="website">
  <meta property="og:url" content="{og_url}">
  <meta property="og:site_name" content="{repo_name_esc}">
  <meta property="og:title" content="Pull Requests — {repo_name_esc}">
  <meta property="og:description" content="{desc_esc}">
  <meta property="og:image" content="{og_image}">
  <meta name="twitter:card" content="summary_large_image">
  <meta name="twitter:title" content="Pull Requests — {repo_name_esc}">
  <meta name="twitter:description" content="{desc_esc}">
  <meta name="twitter:image" content="{og_image}">
  <link rel="stylesheet" href="/style.css">
  <script type="module" src="/app.js"></script>
</head>
<body>
  <div id="app">
    <header class="forge-header">
      <div class="repo-title">
        <h1><a href="./">{repo_name_esc}</a> / Pull Requests</h1>
        <span class="badge">{default_branch_esc}</span>
      </div>
      <p class="repo-desc">{desc_esc}</p>
    </header>

{nav_html}

    <main class="collab-container">
      <div class="collab-filter-bar">
        <span class="filter-pill active">🟢 {open_count} Open</span>
        <span class="filter-pill">🟣 {merged_count} Merged</span>
        <span class="filter-pill">🔴 {closed_count} Closed</span>
      </div>
      <ul class="collab-list pr-list">
{items_html}      </ul>
    </main>

    <footer class="forge-footer">
      <span>Powered by <strong>Sendforge</strong> (Static-First Git Forge)</span>
      <span>Last updated: {updated_at_esc}</span>
    </footer>
  </div>
</body>
</html>
"#
    )
}

fn build_issue_list_items(issues: &[Issue]) -> String {
    if issues.is_empty() {
        return r#"        <li class="collab-item empty-collab empty-issues"><p>No issues found.</p></li>"#
            .to_string();
    }

    let mut out = String::new();
    for issue in issues {
        let id_esc = escape_html(&issue.id);
        let title_esc = escape_html(&issue.title);
        let author_name_esc = escape_html(&issue.author.name);
        let created_at_iso = format_timestamp_iso(issue.created_at);

        let (status_badge, status_class) = match issue.status {
            IssueStatus::Open => ("🟢 Open", "badge-open"),
            IssueStatus::Closed => ("🔴 Closed", "badge-closed"),
        };

        let labels_html = build_labels_badge_list(&issue.labels);
        let comment_badge = if issue.comments.is_empty() {
            String::new()
        } else {
            format!(
                r#"<span class="comment-count">💬 {}</span>"#,
                issue.comments.len()
            )
        };

        let _ = writeln!(
            out,
            r#"        <li class="collab-item issue-item">
          <div class="collab-item-header">
            <span class="badge badge-status {status_class}">{status_badge}</span>
            <a href="issues/{id_esc}.html" class="collab-title">#{number} {title_esc}</a>
            {labels_html}
          </div>
          <div class="collab-item-meta">
            <span>#{number} opened on <time datetime="{created_at_iso}">{created_at_iso}</time> by <strong>{author_name_esc}</strong></span>
            {comment_badge}
          </div>
        </li>"#,
            number = issue.number
        );
    }
    out
}

/// Pre-renders the zero-JS `issues.html` issue list page fallback.
#[must_use]
pub fn render_issues_html(meta: &SendforgeRepoMeta, issues: &[Issue]) -> String {
    let repo_name_esc = escape_html(&meta.name);
    let desc_esc = meta
        .description
        .as_deref()
        .map_or_else(String::new, escape_html);
    let default_branch_esc = escape_html(&meta.default_branch);
    let updated_at_esc = escape_html(&meta.updated_at);
    let nav_html = render_nav_bar(NavTab::Issues, meta, 0);

    let open_count = issues
        .iter()
        .filter(|i| i.status == IssueStatus::Open)
        .count();
    let closed_count = issues
        .iter()
        .filter(|i| i.status == IssueStatus::Closed)
        .count();

    let items_html = build_issue_list_items(issues);
    let og_url = get_og_url(meta, "issues.html");
    let og_image = get_og_image(meta);

    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1.0">
  <title>Issues - {repo_name_esc} - Sendforge</title>
  <meta name="description" content="{desc_esc}">
  <meta property="og:type" content="website">
  <meta property="og:url" content="{og_url}">
  <meta property="og:site_name" content="{repo_name_esc}">
  <meta property="og:title" content="Issues — {repo_name_esc}">
  <meta property="og:description" content="{desc_esc}">
  <meta property="og:image" content="{og_image}">
  <meta name="twitter:card" content="summary_large_image">
  <meta name="twitter:title" content="Issues — {repo_name_esc}">
  <meta name="twitter:description" content="{desc_esc}">
  <meta name="twitter:image" content="{og_image}">
  <link rel="stylesheet" href="/style.css">
  <script type="module" src="/app.js"></script>
</head>
<body>
  <div id="app">
    <header class="forge-header">
      <div class="repo-title">
        <h1><a href="./">{repo_name_esc}</a> / Issues</h1>
        <span class="badge">{default_branch_esc}</span>
      </div>
      <p class="repo-desc">{desc_esc}</p>
    </header>

{nav_html}

    <main class="collab-container">
      <div class="collab-filter-bar">
        <span class="filter-pill active">🟢 {open_count} Open</span>
        <span class="filter-pill">🔴 {closed_count} Closed</span>
      </div>
      <ul class="collab-list issue-list">
{items_html}      </ul>
    </main>

    <footer class="forge-footer">
      <span>Powered by <strong>Sendforge</strong> (Static-First Git Forge)</span>
      <span>Last updated: {updated_at_esc}</span>
    </footer>
  </div>
</body>
</html>
"#
    )
}

fn build_comments_html(comments: &[Comment], empty_msg: &str) -> String {
    if comments.is_empty() {
        return format!(r#"<p class="no-comments">{empty_msg}</p>"#);
    }

    let mut comments_html = String::new();
    for comment in comments {
        let c_author_esc = escape_html(&comment.author.name);
        let c_date_iso = format_timestamp_iso(comment.created_at);
        let c_body_html = render_markdown(&comment.body);

        let _ = writeln!(
            comments_html,
            r#"        <div class="collab-comment-card">
          <div class="comment-header">
            <strong>{c_author_esc}</strong> commented on <time datetime="{c_date_iso}">{c_date_iso}</time>
          </div>
          <div class="comment-body markdown-body">
            {c_body_html}
          </div>
        </div>"#
        );
    }
    comments_html
}

/// Pre-renders individual zero-JS `pulls/<id>.html` PR detail fallback.
#[must_use]
pub fn render_pull_detail_html(meta: &SendforgeRepoMeta, pull: &PullRequest) -> String {
    let repo_name_esc = escape_html(&meta.name);
    let title_esc = escape_html(&pull.title);
    let author_name_esc = escape_html(&pull.author.name);
    let target_branch_esc = escape_html(&pull.target_branch);
    let source_branch_esc = escape_html(&pull.source_branch);
    let head_commit_esc = escape_html(&pull.head_commit);
    let updated_at_esc = escape_html(&meta.updated_at);
    let created_at_iso = format_timestamp_iso(pull.created_at);
    let nav_html = render_nav_bar(NavTab::Pulls, meta, 1);

    let (status_badge, status_class) = match pull.status {
        PullRequestStatus::Open => ("🟢 Open", "badge-open"),
        PullRequestStatus::Merged => ("🟣 Merged", "badge-merged"),
        PullRequestStatus::Closed => ("🔴 Closed", "badge-closed"),
    };

    let labels_html = build_labels_badge_list(&pull.labels);
    let rendered_desc = if pull.description.trim().is_empty() {
        "<p class=\"empty-desc\"><em>No description provided.</em></p>".to_string()
    } else {
        render_markdown(&pull.description)
    };

    let comments_html =
        build_comments_html(&pull.comments, "No comments on this pull request yet.");
    let og_image = get_og_image(meta);

    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1.0">
  <title>#{number} {title_esc} - Pull Requests - {repo_name_esc} - Sendforge</title>
  <meta property="og:type" content="website">
  <meta property="og:site_name" content="{repo_name_esc}">
  <meta property="og:title" content="PR #{number}: {title_esc} — {repo_name_esc}">
  <meta property="og:image" content="{og_image}">
  <meta name="twitter:card" content="summary_large_image">
  <meta name="twitter:title" content="PR #{number}: {title_esc} — {repo_name_esc}">
  <meta name="twitter:image" content="{og_image}">
  <link rel="stylesheet" href="../style.css">
  <script type="module" src="../app.js"></script>
</head>
<body>
  <div id="app">
    <header class="forge-header">
      <div class="repo-title">
        <h1><a href="../">{repo_name_esc}</a> / <a href="../pulls.html">Pull Requests</a> / #{number}</h1>
      </div>
    </header>

{nav_html}

    <main class="collab-detail-container">
      <div class="collab-detail-header">
        <h2 class="collab-detail-title">{title_esc} <span class="collab-id-badge">#{number}</span></h2>
        <div class="collab-detail-meta">
          <span class="badge badge-status {status_class}">{status_badge}</span>
          <span><strong>{author_name_esc}</strong> wants to merge into <code>{target_branch_esc}</code> from <code>{source_branch_esc}</code></span>
          <span class="head-sha">Commit: <code>{head_commit_esc}</code></span>
          {labels_html}
        </div>
      </div>

      <article class="collab-description-card">
        <div class="card-header">
          <strong>{author_name_esc}</strong> opened this pull request on <time datetime="{created_at_iso}">{created_at_iso}</time>
        </div>
        <div class="card-body markdown-body">
          {rendered_desc}
        </div>
      </article>

      <section class="collab-timeline">
        <h3>Discussion ({comments_count})</h3>
{comments_html}      </section>
    </main>

    <footer class="forge-footer">
      <span>Powered by <strong>Sendforge</strong> (Static-First Git Forge)</span>
      <span>Last updated: {updated_at_esc}</span>
    </footer>
  </div>
</body>
</html>
"#,
        number = pull.number,
        comments_count = pull.comments.len()
    )
}

/// Pre-renders individual zero-JS `issues/<id>.html` Issue detail fallback.
#[must_use]
pub fn render_issue_detail_html(meta: &SendforgeRepoMeta, issue: &Issue) -> String {
    let repo_name_esc = escape_html(&meta.name);
    let title_esc = escape_html(&issue.title);
    let author_name_esc = escape_html(&issue.author.name);
    let updated_at_esc = escape_html(&meta.updated_at);
    let created_at_iso = format_timestamp_iso(issue.created_at);
    let nav_html = render_nav_bar(NavTab::Issues, meta, 1);
    let og_image = get_og_image(meta);

    let (status_badge, status_class) = match issue.status {
        IssueStatus::Open => ("🟢 Open", "badge-open"),
        IssueStatus::Closed => ("🔴 Closed", "badge-closed"),
    };

    let labels_html = build_labels_badge_list(&issue.labels);
    let rendered_desc = if issue.description.trim().is_empty() {
        "<p class=\"empty-desc\"><em>No description provided.</em></p>".to_string()
    } else {
        render_markdown(&issue.description)
    };

    let comments_html = build_comments_html(&issue.comments, "No comments on this issue yet.");

    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1.0">
  <title>#{number} {title_esc} - Issues - {repo_name_esc} - Sendforge</title>
  <meta property="og:type" content="website">
  <meta property="og:site_name" content="{repo_name_esc}">
  <meta property="og:title" content="Issue #{number}: {title_esc} — {repo_name_esc}">
  <meta property="og:image" content="{og_image}">
  <meta name="twitter:card" content="summary_large_image">
  <meta name="twitter:title" content="Issue #{number}: {title_esc} — {repo_name_esc}">
  <meta name="twitter:image" content="{og_image}">
  <link rel="stylesheet" href="../style.css">
  <script type="module" src="../app.js"></script>
</head>
<body>
  <div id="app">
    <header class="forge-header">
      <div class="repo-title">
        <h1><a href="../">{repo_name_esc}</a> / <a href="../issues.html">Issues</a> / #{number}</h1>
      </div>
    </header>

{nav_html}

    <main class="collab-detail-container">
      <div class="collab-detail-header">
        <h2 class="collab-detail-title">{title_esc} <span class="collab-id-badge">#{number}</span></h2>
        <div class="collab-detail-meta">
          <span class="badge badge-status {status_class}">{status_badge}</span>
          <span>Opened on <time datetime="{created_at_iso}">{created_at_iso}</time> by <strong>{author_name_esc}</strong></span>
          {labels_html}
        </div>
      </div>

      <article class="collab-description-card">
        <div class="card-header">
          <strong>{author_name_esc}</strong> opened this issue on <time datetime="{created_at_iso}">{created_at_iso}</time>
        </div>
        <div class="card-body markdown-body">
          {rendered_desc}
        </div>
      </article>

      <section class="collab-timeline">
        <h3>Discussion ({comments_count})</h3>
{comments_html}      </section>
    </main>

    <footer class="forge-footer">
      <span>Powered by <strong>Sendforge</strong> (Static-First Git Forge)</span>
      <span>Last updated: {updated_at_esc}</span>
    </footer>
  </div>
</body>
</html>
"#,
        number = issue.number,
        comments_count = issue.comments.len()
    )
}
