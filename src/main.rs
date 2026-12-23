//! Sendforge CLI application binary.

#![forbid(unsafe_code)]
#![deny(
    clippy::all,
    clippy::pedantic,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented
)]

use std::env;
use std::io::Read;
use std::path::PathBuf;

use anyhow::Context;
use clap::{Parser, Subcommand};

use sendforge::collab::inbox::import_inbox_json;
use sendforge::export::{export_multi_repository, export_static_site, ExportOptions};
use sendforge::hook::{handle_post_receive_stdin, run_hook_update};
use sendforge::repo::{init_bare_repo, InitOptions};
use sendforge::server::{run_server, ServerOptions};

#[derive(Parser, Debug)]
#[command(
    name = "sendforge",
    author = "Sendforge Contributors",
    version = "0.1.0",
    about = "High-performance static-first Git forge CLI, hook, exporter, and server",
    propagate_version = true
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Initialize a bare Git repository configured for Sendforge
    Init {
        /// Path to create or configure the bare Git repository
        #[arg(value_name = "PATH")]
        path: PathBuf,

        /// Repository display name
        #[arg(short, long)]
        name: Option<String>,

        /// Repository description
        #[arg(short, long)]
        description: Option<String>,

        /// Default branch name (default: "main")
        #[arg(short = 'b', long = "default-branch")]
        default_branch: Option<String>,

        /// Repository owner handle
        #[arg(short, long)]
        owner: Option<String>,

        /// Public clone URL
        #[arg(short = 'u', long = "clone-url")]
        clone_url: Option<String>,

        /// Initialize as a bare repository (Sendforge repositories are bare by default; flag accepted for Git CLI compatibility)
        #[arg(long)]
        bare: bool,

        /// Overwrite or reinitialize if directory already exists
        #[arg(short, long)]
        force: bool,
    },

    /// Run the Git post-receive hook routine (reads stdin ref updates)
    Hook {
        /// Path to the bare repository (default: current directory or `$GIT_DIR`)
        #[arg(short, long)]
        repo: Option<PathBuf>,

        /// Output directory for static assets (default: <REPO>/static)
        #[arg(short, long)]
        output: Option<PathBuf>,

        /// Suppress progress messages, printing errors only
        #[arg(short, long)]
        quiet: bool,
    },

    /// Manually scan a bare repository and regenerate metadata and static HTML fallbacks
    Update {
        /// Path to the bare Git repository
        #[arg(value_name = "PATH")]
        path: PathBuf,

        /// Output directory for static assets (default: <PATH>/static)
        #[arg(short, long)]
        output: Option<PathBuf>,

        /// Suppress progress messages, printing errors only
        #[arg(short, long)]
        quiet: bool,
    },

    /// Export a standalone static directory ready for S3, Cloudflare Pages, Caddy, or Nginx
    Export {
        /// Primary path argument: path to source bare repo (single-repo) or destination output directory (multi-repo --all)
        #[arg(value_name = "PATH")]
        path: Option<PathBuf>,

        /// Discover and export all bare Git repositories within a directory into a portfolio forge
        #[arg(long = "all", value_name = "REPOS_DIR")]
        all: Option<PathBuf>,

        /// Destination directory for the exported static site (when exporting a single repository)
        #[arg(value_name = "OUTPUT_DIR")]
        output_dir: Option<PathBuf>,

        /// Path to compiled frontend SPA distribution assets to merge
        #[arg(long = "frontend-dist")]
        frontend_dist: Option<PathBuf>,

        /// Base URL prefix for static links
        #[arg(long = "base-url")]
        base_url: Option<String>,

        /// Exclude Git objects directory from export
        #[arg(long = "no-objects")]
        no_objects: bool,
    },

    /// Run a local static HTTP server with CORS, dumb HTTP, and Range header support
    Serve {
        /// Directory to serve (default: current directory)
        #[arg(value_name = "SERVE_DIR")]
        serve_dir: Option<PathBuf>,

        /// TCP port to bind
        #[arg(short, long, default_value_t = 8080)]
        port: u16,

        /// Host address to bind
        #[arg(short = 'H', long, default_value = "127.0.0.1")]
        host: String,

        /// Enable permissive CORS headers
        #[arg(long, default_value_t = true)]
        cors: bool,

        /// Route missing paths to index.html for client-side routing
        #[arg(long)]
        spa: bool,

        /// Path to compiled frontend SPA distribution assets to serve alongside repositories
        #[arg(long = "frontend-dist")]
        frontend_dist: Option<PathBuf>,
    },

    /// Synchronize submissions from an opt-in Edge Write Inbox into a bare Git repository
    Inbox {
        #[command(subcommand)]
        command: InboxCommands,
    },
}

#[derive(Subcommand, Debug)]
enum InboxCommands {
    /// Import an exported Edge Write Inbox JSON bundle into Git refs and loose objects
    Import {
        /// Path to the target bare Git repository
        #[arg(value_name = "REPO_PATH")]
        repo: PathBuf,

        /// Path to inbox JSON bundle file, or "-" to read from stdin
        #[arg(value_name = "INPUT")]
        input: PathBuf,

        /// Overwrite existing issue/PR refs with the same ID
        #[arg(long)]
        overwrite: bool,

        /// Skip running post-import static metadata and HTML regeneration
        #[arg(long = "no-update")]
        no_update: bool,
    },
}

fn resolve_repo_path(repo_arg: Option<PathBuf>) -> anyhow::Result<PathBuf> {
    if let Some(p) = repo_arg {
        return Ok(p);
    }

    if let Ok(git_dir) = env::var("GIT_DIR") {
        return Ok(PathBuf::from(git_dir));
    }

    let cwd = env::current_dir().context("Failed to get current working directory")?;
    Ok(cwd)
}

fn run_export(
    path: Option<&PathBuf>,
    all: Option<&PathBuf>,
    output_dir: Option<&PathBuf>,
    options: &ExportOptions,
) -> anyhow::Result<()> {
    if let Some(repos_dir) = all {
        let dest = output_dir.or(path);
        let Some(output_dir) = dest else {
            anyhow::bail!("Missing required output directory argument");
        };
        export_multi_repository(repos_dir, output_dir, options).with_context(|| {
            format!(
                "Failed to export multi-repository portfolio from {} to {}",
                repos_dir.display(),
                output_dir.display()
            )
        })?;
        eprintln!(
            "[sendforge] Successfully exported multi-repository portfolio to {}",
            output_dir.display()
        );
    } else if let Some(single_repo) = path {
        let Some(output_dir) = output_dir else {
            anyhow::bail!("Missing required output directory argument");
        };
        export_static_site(single_repo, output_dir, options)
            .with_context(|| format!("Failed to export static site to {}", output_dir.display()))?;
        eprintln!(
            "[sendforge] Successfully exported static site to {}",
            output_dir.display()
        );
    } else {
        anyhow::bail!("Must specify either a repository path or --all <REPOS_DIR>");
    }
    Ok(())
}

fn run_inbox_import(
    repo: &std::path::Path,
    input: &std::path::Path,
    overwrite: bool,
    no_update: bool,
) -> anyhow::Result<()> {
    let raw_json = if input.as_os_str() == "-" {
        let mut buf = String::new();
        std::io::stdin()
            .read_to_string(&mut buf)
            .context("Failed to read inbox JSON bundle from stdin")?;
        buf
    } else {
        std::fs::read_to_string(input)
            .with_context(|| format!("Failed to read inbox JSON file: {}", input.display()))?
    };

    let summary = import_inbox_json(repo, &raw_json, overwrite, !no_update)
        .with_context(|| format!("Failed to import inbox bundle into {}", repo.display()))?;

    eprintln!(
        "[sendforge inbox] Imported {} issue(s), {} PR(s) ({} head ref(s) linked, {} patch(es) stored, {} skipped)",
        summary.issues_imported,
        summary.pulls_imported,
        summary.head_refs_linked,
        summary.patch_refs_written,
        summary.skipped_existing
    );
    Ok(())
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();

    match cli.command {
        Commands::Init {
            path,
            name,
            description,
            default_branch,
            owner,
            clone_url,
            bare: _,
            force,
        } => {
            let options = InitOptions {
                name,
                description,
                default_branch,
                owner,
                clone_url,
                force,
            };
            init_bare_repo(&path, &options).with_context(|| {
                format!("Failed to initialize bare repository at {}", path.display())
            })?;
            eprintln!(
                "[sendforge] Initialized bare repository at {}",
                path.display()
            );
        }

        Commands::Hook {
            repo,
            output,
            quiet,
        } => {
            let repo_path = resolve_repo_path(repo)?;
            handle_post_receive_stdin(&repo_path, output.as_deref(), quiet).with_context(|| {
                format!(
                    "Failed to execute post-receive hook for {}",
                    repo_path.display()
                )
            })?;
        }

        Commands::Update {
            path,
            output,
            quiet,
        } => {
            run_hook_update(&path, output.as_deref(), quiet)
                .with_context(|| format!("Failed to update repository at {}", path.display()))?;
        }

        Commands::Export {
            path,
            all,
            output_dir,
            frontend_dist,
            base_url,
            no_objects,
        } => {
            let options = ExportOptions {
                frontend_dist,
                base_url,
                no_objects,
            };
            run_export(path.as_ref(), all.as_ref(), output_dir.as_ref(), &options)?;
        }

        Commands::Serve {
            serve_dir,
            port,
            host,
            cors,
            spa,
            frontend_dist,
        } => {
            let target_dir = serve_dir.unwrap_or_else(|| PathBuf::from("."));
            let options = ServerOptions {
                host,
                port,
                cors,
                spa,
                frontend_dist,
            };
            run_server(&target_dir, &options).with_context(|| {
                format!("Static HTTP server error serving {}", target_dir.display())
            })?;
        }

        Commands::Inbox { command } => match command {
            InboxCommands::Import {
                repo,
                input,
                overwrite,
                no_update,
            } => run_inbox_import(&repo, &input, overwrite, no_update)?,
        },
    }

    Ok(())
}
