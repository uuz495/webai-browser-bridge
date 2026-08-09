use executor::{
    apply_patch, extract_diffs_from_reply, git_root, parse_sha_table, reconcile_sha_table,
    reconcile_zip_against_worktree, rollback_to_clean, ApplyError, WorktreeLock,
};
use serde_json::json;
use std::env;
use std::fs;
use std::path::PathBuf;
use std::process;

#[derive(Debug, Default)]
struct Args {
    worktree: Option<PathBuf>,
    reply: Option<PathBuf>,
    out_dir: Option<PathBuf>,
    zip: Option<PathBuf>,
    lock_timeout_seconds: f64,
}

fn main() {
    match run() {
        Ok(()) => {}
        Err(CliError::Usage(message)) => {
            eprintln!("{message}");
            process::exit(2);
        }
        Err(CliError::Apply(err)) => {
            let payload = json!({
                "status": "manual-apply",
                "kind": err.kind,
                "message": err.message,
            });
            println!("{}", serde_json::to_string(&payload).unwrap());
            process::exit(3);
        }
    }
}

fn run() -> Result<(), CliError> {
    let args = parse_args(env::args().skip(1))?;
    let worktree = args.worktree.ok_or_else(|| CliError::Usage(usage()))?;
    let reply_path = args.reply.ok_or_else(|| CliError::Usage(usage()))?;
    let out_dir = args.out_dir.ok_or_else(|| CliError::Usage(usage()))?;

    let reply_text = fs::read_to_string(&reply_path).map_err(|err| {
        CliError::Usage(format!(
            "Could not read --reply {}: {err}",
            reply_path.display()
        ))
    })?;
    let diff_text = extract_diffs_from_reply(&reply_text)?;
    if diff_text.is_empty() {
        return Err(ApplyError::new("Empty diff.", "apply-no-diff").into());
    }

    let root = git_root(&worktree)?;
    let _lock = WorktreeLock::new(&root, args.lock_timeout_seconds, 0.5)?;
    let report = apply_patch(&root, &diff_text, &out_dir)?;

    let sha_table = parse_sha_table(&reply_text);
    if !sha_table.is_empty() {
        if let Err(err) = reconcile_sha_table(&root, &sha_table, &report.applied_files) {
            rollback_to_clean(&root);
            return Err(err.into());
        }
    }
    if let Some(zip_path) = args.zip {
        if let Err(err) = reconcile_zip_against_worktree(
            &root,
            &zip_path,
            &report.applied_files,
            &out_dir.join("zip-cross-check"),
        ) {
            rollback_to_clean(&root);
            return Err(err.into());
        }
    }

    println!(
        "{}",
        serde_json::to_string_pretty(&report)
            .map_err(|err| CliError::Usage(format!("Could not serialize report: {err}")))?
    );
    Ok(())
}

fn parse_args<I>(iter: I) -> Result<Args, CliError>
where
    I: IntoIterator<Item = String>,
{
    let mut args = Args::default();
    let mut it = iter.into_iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--worktree" => args.worktree = Some(PathBuf::from(next_value(&mut it, "--worktree")?)),
            "--reply" => args.reply = Some(PathBuf::from(next_value(&mut it, "--reply")?)),
            "--out-dir" => args.out_dir = Some(PathBuf::from(next_value(&mut it, "--out-dir")?)),
            "--zip" => args.zip = Some(PathBuf::from(next_value(&mut it, "--zip")?)),
            "--lock-timeout-seconds" => {
                let raw = next_value(&mut it, "--lock-timeout-seconds")?;
                args.lock_timeout_seconds = raw.parse::<f64>().map_err(|_| {
                    CliError::Usage(format!("Invalid --lock-timeout-seconds value: {raw}"))
                })?;
            }
            "-h" | "--help" => return Err(CliError::Usage(usage())),
            _ => {
                return Err(CliError::Usage(format!(
                    "Unknown argument: {arg}\n{}",
                    usage()
                )))
            }
        }
    }
    Ok(args)
}

fn next_value<I>(it: &mut I, flag: &str) -> Result<String, CliError>
where
    I: Iterator<Item = String>,
{
    it.next()
        .ok_or_else(|| CliError::Usage(format!("Missing value for {flag}\n{}", usage())))
}

fn usage() -> String {
    "Usage: webai-apply --worktree <path> --reply <reply.md> --out-dir <dir> [--zip <path>] [--lock-timeout-seconds N]".to_string()
}

enum CliError {
    Usage(String),
    Apply(ApplyError),
}

impl From<ApplyError> for CliError {
    fn from(err: ApplyError) -> Self {
        Self::Apply(err)
    }
}
