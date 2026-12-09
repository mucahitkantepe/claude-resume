use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use claude_resume::paths::Paths;
use claude_resume::search::{Mode, Searcher};
use claude_resume::settings::{self, Retention, Settings};
use claude_resume::store::{Progress, Store, SyncStats};
use claude_resume::{output, resume, tui};
use std::io::{self, IsTerminal, Write};
use std::process::ExitCode;
use std::time::Instant;

#[derive(Parser)]
#[command(
    name = "claude-resume",
    version,
    about = "Find, search and resume Claude Code sessions"
)]
struct Cli {
    /// Rebuild the index from scratch first
    #[arg(short, long)]
    force: bool,

    /// Use the index as it is, without syncing it first (or set CLAUDE_RESUME_NO_SYNC=1)
    #[arg(long, global = true)]
    no_sync: bool,

    /// Search mode the picker starts in
    #[arg(short, long, value_enum, default_value_t = Mode::Fuzzy)]
    mode: Mode,

    /// Draw the picker below the prompt in this many rows (20) or share of the screen (40%),
    /// instead of full screen
    #[arg(long, value_name = "HEIGHT")]
    height: Option<tui::Height>,

    /// Print the resume command for the chosen session instead of running it (for shell key
    /// bindings: the picker draws on the terminal, the command goes to stdout)
    #[arg(long)]
    print: bool,

    /// Initial query for the picker
    query: Vec<String>,

    #[command(subcommand)]
    command: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Search sessions and print the matches
    Search {
        /// Words to find (all must match; "quote phrases", -exclude)
        #[arg(required = true)]
        query: Vec<String>,
        /// Maximum results to show
        #[arg(short = 'n', long = "max", default_value_t = 10)]
        max: usize,
        #[arg(short, long, value_enum, default_value_t = Mode::Fuzzy)]
        mode: Mode,
        /// Print JSON instead of text
        #[arg(long)]
        json: bool,
    },
    /// Resume a session (by id or unique id prefix) in the directory it was started in
    Resume {
        id: String,
        /// Print the command instead of running it
        #[arg(long)]
        print: bool,
    },
    /// Update the index (every other command does this first)
    Sync {
        /// Rebuild the index from scratch
        #[arg(short, long)]
        force: bool,
        /// Print nothing
        #[arg(short, long)]
        quiet: bool,
    },
    /// Stop Claude Code from deleting old sessions (sets cleanupPeriodDays in settings.json)
    Init,
    /// Remove the index and what older versions added (sessions are kept)
    Uninstall,
}

fn main() -> ExitCode {
    let cli = Cli::parse_from(query_args(std::env::args_os().collect()));
    let paths = Paths::from_env();
    match run(cli, &paths) {
        Ok(code) => code,
        Err(e)
            if e.downcast_ref::<io::Error>()
                .is_some_and(|e| e.kind() == io::ErrorKind::BrokenPipe) =>
        {
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("claude-resume: {e:#}");
            ExitCode::FAILURE
        }
    }
}

/// Let `-word` exclusions through as query terms: `claude-resume search kafka -nightly` would
/// otherwise be read as `-n ightly` (and `-staging` as an unknown `-s`). Every argument of the
/// picker or of `search` that starts with `-` but isn't one of their options is moved after a
/// `--`, keeping the order of the terms. Other subcommands are left as they are.
fn query_args(args: Vec<std::ffi::OsString>) -> Vec<std::ffi::OsString> {
    const SUBCOMMANDS: &[&str] = &["search", "resume", "sync", "init", "uninstall", "help"];
    const MODES: &[&str] = &["exact", "fuzzy"];
    // (flags, options taking a value) of the picker and of `search`.
    let picker: (&[&str], &[&str]) = (
        &[
            "-f",
            "--force",
            "--no-sync",
            "-h",
            "--help",
            "-V",
            "--version",
            "--print",
        ],
        &["-m", "--mode", "--height"],
    );
    let search: (&[&str], &[&str]) = (
        &["--json", "--no-sync", "-h", "--help"],
        &["-n", "--max", "-m", "--mode"],
    );
    let mut iter = args.into_iter();
    let mut out: Vec<std::ffi::OsString> = iter.next().into_iter().collect();
    let mut terms: Vec<std::ffi::OsString> = Vec::new();
    let mut options = picker;
    let mut at_top = true;
    while let Some(arg) = iter.next() {
        let Some(s) = arg.to_str().map(str::to_owned) else {
            terms.push(arg);
            continue;
        };
        let s = s.as_str();
        if s == "--" {
            terms.extend(iter.by_ref());
            break;
        }
        if at_top && terms.is_empty() && SUBCOMMANDS.contains(&s) {
            out.push(arg);
            if s != "search" {
                out.extend(iter);
                return out;
            }
            options = search;
            at_top = false;
            continue;
        }
        if !s.starts_with('-') || s == "-" {
            terms.push(arg);
            continue;
        }
        let (flags, valued) = options;
        let attached = |name: &str, ok: &dyn Fn(&str) -> bool| {
            s.strip_prefix(name)
                .map(|v| v.strip_prefix('=').unwrap_or(v))
                .is_some_and(|v| !v.is_empty() && ok(v))
        };
        let is_mode = |v: &str| MODES.contains(&v);
        let is_count = |v: &str| v.chars().all(|c| c.is_ascii_digit());
        if flags.contains(&s) {
            out.push(arg);
        } else if valued.contains(&s) {
            out.push(arg);
            out.extend(iter.next());
        } else if attached("--height=", &|_| true)
            || attached("--mode=", &is_mode)
            || attached("-m", &is_mode)
            || (valued.contains(&"-n")
                && (attached("--max=", &is_count) || attached("-n", &is_count)))
        {
            out.push(arg);
        } else {
            terms.push(arg);
        }
    }
    if !terms.is_empty() {
        out.push("--".into());
        out.extend(terms);
    }
    out
}

fn run(cli: Cli, paths: &Paths) -> Result<ExitCode> {
    let no_sync =
        cli.no_sync || std::env::var_os("CLAUDE_RESUME_NO_SYNC").is_some_and(|v| !v.is_empty());
    match cli.command {
        None => picker(
            paths,
            cli.force,
            no_sync,
            cli.mode,
            &cli.query.join(" "),
            cli.height.unwrap_or(tui::Height::Full),
            cli.print,
        ),
        Some(Cmd::Search {
            query,
            max,
            mode,
            json,
        }) => {
            let mut store = Store::open(&paths.db)?;
            if !no_sync {
                sync(&mut store, paths, false, true)?;
            }
            let query = query.join(" ");
            let searcher = Searcher::new(&store)?;
            let hits = searcher.search(&query, mode)?;
            let mut out = io::stdout().lock();
            if json {
                output::write_json(&mut out, &searcher, &query, &hits, max)?;
            } else {
                output::write_text(&mut out, &searcher, &query, &hits, max)?;
            }
            out.flush()?;
            Ok(ExitCode::SUCCESS)
        }
        Some(Cmd::Resume { id, print }) => {
            let mut store = Store::open(&paths.db)?;
            if !no_sync {
                sync(&mut store, paths, false, true)?;
            }
            let session = store
                .find(&id)?
                .with_context(|| format!("no session matches id {id:?}"))?;
            launch(&session.sid, &session.cwd, print)
        }
        Some(Cmd::Sync { force, quiet }) => {
            let mut store = Store::open(&paths.db)?;
            let stats = sync(&mut store, paths, force, quiet)?;
            Ok(if stats.failed.is_empty() {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            })
        }
        Some(Cmd::Init) => init(paths),
        Some(Cmd::Uninstall) => uninstall(paths),
    }
}

fn picker(
    paths: &Paths,
    force: bool,
    no_sync: bool,
    mode: Mode,
    query: &str,
    height: tui::Height,
    print: bool,
) -> Result<ExitCode> {
    let mut store = Store::open(&paths.db)?;
    let mut updates = None;
    if !no_sync || force {
        if force || store.is_empty()? {
            // From a key binding (--print) the "Indexed …" summary would land on the prompt line.
            sync(&mut store, paths, force, print)?;
        } else {
            // Syncing first made every picker wait for the sessions that changed since the last
            // run, seconds for a long one still being written. Show what the index has now and
            // bring in the changes as they are indexed.
            updates = Some(sync_in_background(paths.clone()));
        }
    }
    if store.is_empty()? {
        bail!("no sessions found in {}", paths.projects().display());
    }
    let searcher = Searcher::new(&store)?;
    match tui::run(searcher, mode, query, height, updates)? {
        Some(session) => launch(&session.sid, &session.cwd, print),
        // Like fzf: a cancelled pick is not a success, so a key binding can tell.
        None if print => Ok(ExitCode::from(130)),
        None => Ok(ExitCode::SUCCESS),
    }
}

/// Sync on another thread (and connection); the picker hears how many sessions changed, or why
/// it failed.
fn sync_in_background(paths: Paths) -> std::sync::mpsc::Receiver<Result<usize, String>> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let result = (|| -> Result<usize> {
            let mut store = Store::open(&paths.db)?;
            let stats = store.sync(&paths.projects(), false)?;
            Ok(stats.parsed + stats.removed)
        })();
        let _ = tx.send(result.map_err(|e| format!("{e:#}")));
    });
    rx
}

fn launch(sid: &str, cwd: &str, print: bool) -> Result<ExitCode> {
    let plan = resume::plan(sid, cwd)?;
    if print {
        println!("{}", plan.command_line());
        return Ok(ExitCode::SUCCESS);
    }
    match (&plan.dir, &plan.missing_dir) {
        (Some(dir), _) => eprintln!("Resuming {sid} in {}", dir.display()),
        (None, Some(gone)) => eprintln!("{gone} no longer exists; resuming {sid} from here"),
        (None, None) => eprintln!("Resuming {sid}"),
    }
    let status = plan.run().context("starting claude")?;
    Ok(ExitCode::from(
        status.code().unwrap_or(1).clamp(0, 255) as u8
    ))
}

/// Incremental sync. Progress goes to stderr, and only when it is a terminal.
fn sync(store: &mut Store, paths: &Paths, force: bool, quiet: bool) -> Result<SyncStats> {
    let started = Instant::now();
    let interactive = !quiet && io::stderr().is_terminal();
    let mut shown = false;
    let stats = store.sync_with_progress(&paths.projects(), force, |progress| match progress {
        Progress::Waiting if interactive => {
            eprint!("\rWaiting for another claude-resume to finish indexing…");
            shown = true;
        }
        Progress::Parsed { done, total }
            if interactive && total >= 50 && (done % 25 == 0 || done == total) =>
        {
            eprint!("\r\x1b[2KIndexing sessions… {done}/{total}");
            shown = true;
        }
        _ => {}
    })?;
    if shown {
        eprint!("\r\x1b[2K");
    }
    for (path, err) in &stats.failed {
        eprintln!("claude-resume: could not read {}: {err}", path.display());
    }
    if !quiet && (stats.parsed + stats.removed > 0 || force) {
        eprintln!(
            "Indexed {} sessions ({} updated, {} unchanged, {} removed) in {:.1}s",
            stats.sessions,
            stats.parsed,
            stats.unchanged,
            stats.removed,
            started.elapsed().as_secs_f64()
        );
    }
    Ok(stats)
}

fn init(paths: &Paths) -> Result<ExitCode> {
    eprintln!("Configuring Claude Code for claude-resume…");
    let mut s = Settings::load(&paths.settings())?;
    match s.ensure_retention() {
        Retention::AlreadySet(days) => eprintln!("  ✓ cleanupPeriodDays is already {days}"),
        Retention::Set { previous } => eprintln!(
            "  ✓ cleanupPeriodDays: {} → {} (Claude Code no longer deletes old sessions)",
            previous.map_or("unset (30)".into(), |d| d.to_string()),
            settings::RETENTION_DAYS
        ),
    }
    let hooks = s.remove_legacy_hooks();
    if hooks > 0 {
        eprintln!(
            "  ✓ removed {hooks} SessionStart hook(s) an older claude-resume added (no longer needed)"
        );
    }
    if s.remove_marketplace_entry() {
        eprintln!("  ✓ removed the plugin marketplace an older claude-resume registered");
    }
    if let Some(backup) = s.save()? {
        eprintln!(
            "  ✓ backed up your previous settings to {}",
            backup.display()
        );
    }
    eprintln!("\nDone. Run `claude-resume` to browse sessions, or `claude-resume search <words>`.");
    Ok(ExitCode::SUCCESS)
}

fn uninstall(paths: &Paths) -> Result<ExitCode> {
    eprintln!("Removing claude-resume…");
    let mut s = Settings::load(&paths.settings())?;
    let hooks = s.remove_legacy_hooks();
    let marketplace = s.remove_marketplace_entry();
    if hooks > 0 || marketplace {
        s.save()?;
        eprintln!(
            "  ✓ removed claude-resume entries from {}",
            paths.settings().display()
        );
    }
    let mut removed = Vec::new();
    for db in [paths.db.clone(), paths.legacy_db()] {
        let db_name = db
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        for path in [
            db.clone(),
            db.with_file_name(format!("{db_name}-wal")),
            db.with_file_name(format!("{db_name}-shm")),
            db.with_extension("lock"),
            // Left by the background embedding of older versions' semantic search.
            db.with_extension("embed.lock"),
            db.with_extension("log"),
        ] {
            if path.exists() {
                std::fs::remove_file(&path)
                    .with_context(|| format!("removing {}", path.display()))?;
                removed.push(path);
            }
        }
    }
    if !removed.is_empty() {
        eprintln!("  ✓ removed the search index ({} files)", removed.len());
    }
    // The embedding model the semantic search of older versions downloaded. Only that model, and
    // only from claude-resume's own directory: one set with CLAUDE_RESUME_MODELS_DIR may be a
    // cache that other tools share.
    let model = paths.legacy_model();
    if model.exists() && paths.legacy_models == paths.claude_dir.join("models") {
        std::fs::remove_dir_all(&model).with_context(|| format!("removing {}", model.display()))?;
        let _ = std::fs::remove_dir(&paths.legacy_models); // fails, as intended, unless it is now empty
        eprintln!(
            "  ✓ removed the embedding model an older version downloaded to {}",
            paths.legacy_models.display()
        );
    } else if model.exists() {
        eprintln!(
            "  ℹ left the embedding model in {} (CLAUDE_RESUME_MODELS_DIR); delete it if nothing else uses it",
            model.display()
        );
    }
    eprintln!("  ℹ cleanupPeriodDays left as it is, so your sessions stay safe");
    Ok(ExitCode::SUCCESS)
}
