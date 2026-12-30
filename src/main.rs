use anyhow::Result;
use clap::{Parser, Subcommand};
use photodedupe::cache;
use photodedupe::matcher::{
    MatchOptions, apply_exact_moves, format_apply_outcome, format_match_preflight,
    format_match_report, plan_match,
};
use photodedupe::mover;
use photodedupe::scanner::{ScanOptions, format_scan_summary, run_scan};
use std::io::Write;
use std::path::PathBuf;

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
        Command::Match {
            organized,
            backlog,
            apply,
            out,
            workers,
        } => {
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
