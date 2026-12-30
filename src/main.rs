use anyhow::{Result, bail};
use clap::{Parser, Subcommand};
use photodedupe::cache;
use photodedupe::matcher::{
    MatchOptions, apply_exact_moves, format_apply_outcome, format_match_preflight,
    format_match_report, plan_match,
};
use photodedupe::mover;
use photodedupe::scanner::{ScanOptions, format_scan_summary, run_scan};
use photodedupe::server::{ServerOptions, start_server};
use photodedupe::session::{self, PreparedSession};
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command as ProcessCommand, Stdio};

#[derive(Parser)]
#[command(
    name = "photodedupe",
    version,
    about = "Find and safely collapse duplicate photos across directory trees"
)]
struct Cli {
    /// Cache directory (default: ~/.cache/photodedupe, env PHOTODEDUPE_CACHE_DIR)
    #[arg(long, global = true, env = "PHOTODEDUPE_CACHE_DIR", value_name = "DIR")]
    cache_dir: Option<PathBuf>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Index directory trees into the SQLite cache and print a pre-flight summary
    Scan {
        /// Directories to index
        #[arg(required = true, value_name = "DIR")]
        dirs: Vec<PathBuf>,
        /// Worker threads (default 4)
        #[arg(long, default_value_t = 4)]
        workers: usize,
        /// Custom dedupe root to exclude and check for cross-filesystem moves
        #[arg(long, value_name = "DIR")]
        out: Option<PathBuf>,
    },
    /// Flow A: scan, group duplicates and serve the local review UI
    Review {
        /// Directories to scan and review
        #[arg(required = true, value_name = "DIR")]
        dirs: Vec<PathBuf>,
        /// Dedupe root (default: <first root>/_photodedupe/dedupe)
        #[arg(long, value_name = "DIR")]
        out: Option<PathBuf>,
        /// Port to bind on 127.0.0.1 (0 = ephemeral, default 0)
        #[arg(long, default_value_t = 0)]
        port: u16,
        /// Do not open the browser with xdg-open
        #[arg(long)]
        no_open: bool,
        /// Worker threads (default 4)
        #[arg(long, default_value_t = 4)]
        workers: usize,
    },
    /// Flow B: match backlog photos against an organised tree (dry-run by default)
    Match {
        /// Organised (authoritative) tree
        #[arg(long, value_name = "DIR")]
        organized: PathBuf,
        /// Backlog tree to check for duplicates
        #[arg(long, value_name = "DIR")]
        backlog: PathBuf,
        /// Move exact sha256 matches (near matches are never moved)
        #[arg(long)]
        apply: bool,
        /// Serve the review UI for perceptual near matches (cannot combine with --apply)
        #[arg(long)]
        ui: bool,
        /// Port to bind on 127.0.0.1 for --ui (0 = ephemeral, default 0)
        #[arg(long, default_value_t = 0)]
        port: u16,
        /// Do not open the browser with xdg-open (--ui)
        #[arg(long)]
        no_open: bool,
        /// Dedupe root (default: <backlog>/_photodedupe/dedupe)
        #[arg(long, value_name = "DIR")]
        out: Option<PathBuf>,
        /// Worker threads (default 4)
        #[arg(long, default_value_t = 4)]
        workers: usize,
    },
    /// Restore moves recorded in a manifest (reverse order, no overwrite)
    Undo {
        /// Path to moves.jsonl (or the run directory containing it)
        #[arg(value_name = "MANIFEST")]
        manifest: PathBuf,
    },
}

fn open_browser(url: &str) {
    let _ = ProcessCommand::new("xdg-open")
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

fn serve_prepared(
    prepared: PreparedSession,
    cache_dir: PathBuf,
    port: u16,
    no_open: bool,
) -> Result<()> {
    println!("{}", prepared.preflight);
    if prepared.resumed {
        println!(
            "Resuming review session {} ({} group(s), {} open).",
            prepared.session.session_id,
            prepared.session.groups.len(),
            prepared.session.summary.open_groups
        );
    }
    let token = session::make_token();
    let server = start_server(ServerOptions {
        session: prepared.session,
        session_path: prepared.session_path,
        cache_dir,
        port,
        token,
    })?;
    let url = server.url();
    println!("Review UI: {url}");
    let _ = std::io::stdout().flush();
    if !no_open {
        open_browser(&url);
    }
    server.join();
    Ok(())
}

fn run(cli: Cli) -> Result<()> {
    let cache_dir = cache::resolve_cache_dir(cli.cache_dir.as_deref());
    match cli.command {
        Command::Scan { dirs, workers, out } => {
            let outcome = run_scan(&ScanOptions {
                dirs,
                workers,
                cache_dir,
                dedupe_root: out,
                warn_dedupe_dev: true,
            })?;
            println!("{}", format_scan_summary(&outcome.summary));
            Ok(())
        }
        Command::Review {
            dirs,
            out,
            port,
            no_open,
            workers,
        } => {
            let prepared = session::prepare_flow_a(&dirs, out.as_deref(), workers, &cache_dir)?;
            serve_prepared(prepared, cache_dir, port, no_open)
        }
        Command::Match {
            organized,
            backlog,
            apply,
            ui,
            port,
            no_open,
            out,
            workers,
        } => {
            if ui && apply {
                bail!(
                    "--ui cannot be combined with --apply: --apply moves exact matches, while --ui reviews near matches; run them separately"
                );
            }
            if ui {
                let prepared = session::prepare_flow_b(
                    &organized,
                    &backlog,
                    out.as_deref(),
                    workers,
                    &cache_dir,
                )?;
                return serve_prepared(prepared, cache_dir, port, no_open);
            }
            let opts = MatchOptions {
                organized,
                backlog,
                apply,
                out,
                workers,
                cache_dir: cache_dir.clone(),
            };
            let plan = plan_match(&opts)?;
            println!("{}", format_scan_summary(&plan.organized_summary));
            println!("{}", format_scan_summary(&plan.backlog_summary));
            if apply {
                // Print the full pre-flight report (and flush) before moving anything.
                println!("{}", format_match_preflight(&plan));
                let _ = std::io::stdout().flush();
                let (applied, manifest) = apply_exact_moves(&plan, &cache_dir)?;
                print!(
                    "{}",
                    format_apply_outcome(&applied, manifest.as_deref())
                );
            } else {
                let report = plan.into_report(false, Vec::new(), None);
                println!("{}", format_match_report(&report));
            }
            Ok(())
        }
        Command::Undo { manifest } => {
            let report = mover::undo(&manifest)?;
            if report.restored.is_empty() && report.failures.is_empty() {
                println!(
                    "Nothing to undo: {} move(s) already undone.",
                    report.already_undone
                );
            } else {
                println!(
                    "Restored {} file(s) ({} already undone, {} failure(s)).",
                    report.restored.len(),
                    report.already_undone,
                    report.failures.len()
                );
            }
            for (src, err) in &report.failures {
                eprintln!("error: {}: {}", src, err);
            }
            if !report.failures.is_empty() {
                anyhow::bail!("undo completed with {} failure(s)", report.failures.len());
            }
            Ok(())
        }
    }
}

fn main() {
    let cli = Cli::parse();
    if let Err(e) = run(cli) {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}
