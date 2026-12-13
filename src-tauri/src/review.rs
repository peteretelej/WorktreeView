use crate::cache;
use crate::store::repo_default_base_in_pool;
use crate::git::{
    acceptable_diff_exit, batch_fragment, classify_work_tree_probe, configured_filter_names,
    effective_head_ref, ensure_no_applicable_filters, ensure_work_tree, filter_override_args,
    fragment_sha, git_args, git_execution_error, has_git_dir_segment, no_index_diff_fragment,
    parse_commits, parse_configured_filter_names, parse_name_status, parse_numstat,
    parse_remote_toplevel, parse_untracked_paths, partial_clone_blob_failure,
    partial_clone_failure, partial_clone_tree_failure, primary_branch_preferring, read_target,
    read_worktree_target, reject_applicable_filters, resolve_empty_tree, resolve_ref, run_git,
    run_git_with_stdin, run_remote_batch_with, run_remote_git_with_stdin_with,
    run_remote_read_with, stdin_git_command, validate_file, validate_posix_file, validate_ref,
    validate_scope_combination, validate_untracked_combination, BatchFragment, ChangedFile,
    CommitInfo, CommitPage, ReadTarget, RemoteRead, RemoteTarget, MAX_OUTPUT,
};
use crate::retrospection;
use crate::CommandError;
use cap_fs_ext::OpenOptionsSyncExt;
use cap_std::{
    ambient_authority,
    fs::{Dir, OpenOptions},
};
use serde::Serialize;
use sqlx::SqlitePool;
use std::{io::Read, path::Path};

#[derive(Debug, Serialize, Clone, PartialEq)]
pub struct RefInventory {
    heads: Vec<String>,
    remotes: Vec<String>,
    tags: Vec<String>,
    pub remote_names: Vec<String>,
    default_base: Option<String>,
}

#[derive(Debug, Serialize, Clone, PartialEq)]
pub struct ReviewIndex {
    pub(crate) files: Vec<ChangedFile>,
    additions: i64,
    deletions: i64,
    base_sha: String,
    target_sha: String,
}

#[derive(Debug, Serialize, Clone, PartialEq)]
pub struct FilePatch {
    pub(crate) binary: bool,
    pub(crate) text: String,
}

// Same shape as FilePatch: the renderable content of the reviewed file on the
// patch's new side, for context expansion and the full-file view.
#[derive(Debug, Serialize, Clone, PartialEq)]
pub struct FileContent {
    pub(crate) binary: bool,
    pub(crate) text: String,
}

#[derive(Debug, Serialize, Clone, PartialEq)]
pub struct CommitDetail {
    pub sha: String,
    pub author: String,
    pub date: String,
    pub subject: String,
    pub body: String,
    pub parents: Vec<String>,
}

fn review_index_args(format: &str, range: &str, reversed: bool) -> Vec<String> {
    let mut args = vec!["diff".into()];
    if reversed {
        args.push("-R".into());
    }
    args.extend([
        "--no-ext-diff".into(),
        "--no-textconv".into(),
        "--no-color".into(),
        format.into(),
        "-z".into(),
        range.into(),
        "--".into(),
    ]);
    args
}

async fn capture_untracked_file(root: &Path, file: &str) -> Result<Vec<u8>, CommandError> {
    capture_untracked_file_before_open(root, file, || {}).await
}

async fn capture_untracked_file_before_open<F>(
    root: &Path,
    file: &str,
    before_open: F,
) -> Result<Vec<u8>, CommandError>
where
    F: FnOnce(),
{
    // The pathspec is literal, so a name containing glob metacharacters
    // still matches itself; bounding the check to the selected path avoids
    // a full worktree walk on every untracked patch read.
    let pathspec = format!(":(literal){file}");
    let (exit_code, stdout, stderr) = run_git(
        root,
        &[
            "ls-files",
            "--others",
            "--exclude-standard",
            "-z",
            "--",
            &pathspec,
        ],
    )
    .await?;
    if exit_code != 0 {
        return Err(git_execution_error(&stderr));
    }
    if !parse_untracked_paths(&stdout)?
        .iter()
        .any(|untracked| untracked == file)
    {
        return Err(CommandError::new(
            "invalid_path",
            "The selected file is not an untracked review file.",
        ));
    }
    before_open();
    open_untracked_file(root, file)
}

enum BoundedRead {
    File(Vec<u8>),
    Missing,
}

// Reads a file under `root` through cap-std so a relative path cannot escape
// the root, refuses anything that is not a regular file, and bounds the read
// at MAX_OUTPUT like every other review output.
fn open_bounded_file(root: &Path, file: &str) -> Result<BoundedRead, CommandError> {
    let root = Dir::open_ambient_dir(root, ambient_authority()).map_err(|_| {
        CommandError::new("invalid_path", "The selected folder could not be opened.")
    })?;
    let mut options = OpenOptions::new();
    options.read(true).nonblock(true);
    let mut opened = match root.open_with(file, &options) {
        Ok(opened) => opened,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(BoundedRead::Missing),
        Err(_) => {
            return Err(CommandError::new(
                "invalid_path",
                "The selected file could not be opened.",
            ))
        }
    };
    if !opened
        .metadata()
        .map_err(|_| CommandError::new("invalid_path", "The selected file could not be read."))?
        .file_type()
        .is_file()
    {
        return Err(CommandError::new(
            "invalid_path",
            "The selected path is not a regular file.",
        ));
    }
    let mut output = Vec::new();
    (&mut opened)
        .take((MAX_OUTPUT + 1) as u64)
        .read_to_end(&mut output)
        .map_err(|_| CommandError::new("invalid_path", "The selected file could not be read."))?;
    if output.len() > MAX_OUTPUT {
        return Err(CommandError::new(
            "git_output_too_large",
            "Git output was too large.",
        ));
    }
    Ok(BoundedRead::File(output))
}

fn open_untracked_file(root: &Path, file: &str) -> Result<Vec<u8>, CommandError> {
    match open_bounded_file(root, file)? {
        BoundedRead::File(output) => Ok(output),
        BoundedRead::Missing => Err(CommandError::new(
            "invalid_path",
            "The selected file could not be opened.",
        )),
    }
}

fn remote_name_of<'a>(reference: &'a str, remote_names: &[String]) -> Option<&'a str> {
    let rest = reference.strip_prefix("refs/remotes/")?;
    if !remote_names.is_empty() {
        if let Some(matched) = remote_names
            .iter()
            .filter(|name| rest.starts_with(name.as_str()) && rest[name.len()..].starts_with('/'))
            .max_by_key(|name| name.len())
        {
            return Some(&rest[..matched.len()]);
        }
    }
    rest.split_once('/').map(|(remote, _)| remote)
}

// The remote-tracking ref a remote branch's review defaults against: the
// project base when it is a branch of the same remote, or the remote-tracking
// twin of a stored local base, else the remote's own HEAD when the clone
// recorded it, else its main/master/develop.
// The local primary checkout is often weeks stale on machines that review
// remote branches without checking them out, so the remote's own state is
// the fork point that shows only the branch's changes.
fn remote_default_ref<'a>(
    remotes: &'a [String],
    remote_names: &[String],
    target_ref: &str,
    project_base: Option<&'a str>,
    stored: Option<&'a str>,
) -> Option<&'a str> {
    let remote = remote_name_of(target_ref, remote_names)?;
    let same_remote = project_base.filter(|base| {
        remote_name_of(base, remote_names).is_some_and(|base_remote| base_remote == remote)
    });
    if same_remote.is_some() {
        return same_remote;
    }
    // A stored local base is the project base only while it still exists, so
    // that equality is what keeps a deleted pick from reaching the review.
    let twin = stored
        .filter(|base| Some(*base) == project_base)
        .and_then(|base| base.strip_prefix("refs/heads/"))
        .and_then(|name| {
            remotes
                .iter()
                .find(|reference| **reference == format!("refs/remotes/{remote}/{name}"))
        })
        .map(String::as_str);
    if twin.is_some() {
        return twin;
    }
    let candidates = [
        format!("refs/remotes/{remote}/HEAD"),
        format!("refs/remotes/{remote}/main"),
        format!("refs/remotes/{remote}/master"),
        format!("refs/remotes/{remote}/develop"),
    ];
    candidates.iter().find_map(|candidate| {
        remotes
            .iter()
            .find(|reference| **reference == *candidate)
            .map(|reference| reference.as_str())
    })
}

pub(crate) fn parse_origin_head(stdout: &[u8]) -> Option<String> {
    let reference = String::from_utf8_lossy(stdout).trim().to_string();
    (!reference.is_empty()).then_some(reference)
}

pub(crate) fn select_preferred_base(
    heads: &[String],
    remotes: &[String],
    stored: Option<&str>,
    origin_head: Option<String>,
) -> Option<String> {
    let exists = |name: &str| heads.iter().chain(remotes).any(|reference| reference == name);
    match stored {
        Some(stored) if exists(stored) => Some(stored.to_string()),
        _ => origin_head,
    }
}

// Without a stored project base, a local project follows the branch the
// origin remote names as its default (refs/remotes/origin/HEAD).
pub(crate) async fn origin_head(path: &std::path::Path) -> Option<String> {
    // for-each-ref exits 0 with no output where the symref is absent, so a
    // project without origin/HEAD is not logged as a failed command.
    match run_git(path, &["for-each-ref", "refs/remotes/origin/HEAD", "--format=%(symref)"]).await {
        Ok((0, stdout, _)) => parse_origin_head(&stdout),
        _ => None,
    }
}

// A stored base is followed while it still exists; one that was deleted
// counts as none, so it falls back to origin's default like a project that
// never stored one. Resolved after the listing so existence is known.
pub(crate) async fn preferred_base(
    path: &std::path::Path,
    heads: &[String],
    remotes: &[String],
    stored: Option<&str>,
) -> Option<String> {
    let exists = |name: &str| heads.iter().chain(remotes).any(|reference| reference == name);
    match stored {
        Some(stored) if exists(stored) => Some(stored.to_string()),
        _ => origin_head(path).await,
    }
}

pub(crate) async fn refs_inventory(
    pool: &SqlitePool,
    path: String,
    worktree_branch: Option<String>,
    target_ref: Option<String>,
) -> Result<RefInventory, CommandError> {
    if let Some(worktree_branch) = &worktree_branch {
        validate_ref(worktree_branch, "worktree_branch")?;
    }
    if let Some(target_ref) = &target_ref {
        validate_ref(target_ref, "target_ref")?;
    }
    let stored = repo_default_base_in_pool(pool, &path).await;
    match read_target(pool, &path).await? {
        ReadTarget::Local(path) => refs_inventory_local(path, worktree_branch, target_ref, stored).await,
        ReadTarget::Remote(target) => refs_inventory_remote(&target, worktree_branch, target_ref, stored).await,
    }
}

fn split_ref_classes(stdout: &[u8]) -> Result<(Vec<String>, Vec<String>, Vec<String>), CommandError> {
    let text = std::str::from_utf8(stdout)
        .map_err(|_| CommandError::new("git_output_malformed", "Git returned invalid ref data."))?;
    let mut heads = Vec::new();
    let mut remotes = Vec::new();
    let mut tags = Vec::new();
    for reference in text.lines() {
        if reference.starts_with("refs/heads/") {
            heads.push(reference.to_string());
        } else if reference.starts_with("refs/remotes/") {
            remotes.push(reference.to_string());
        } else if reference.starts_with("refs/tags/") {
            tags.push(reference.to_string());
        }
    }
    Ok((heads, remotes, tags))
}

fn parse_remote_names(stdout: &[u8]) -> Vec<String> {
    std::str::from_utf8(stdout)
        .ok()
        .map(|text| {
            text.lines()
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

async fn refs_inventory_local(
    path: std::path::PathBuf,
    worktree_branch: Option<String>,
    target_ref: Option<String>,
    stored: Option<String>,
) -> Result<RefInventory, CommandError> {
    let (exit_code, stdout, stderr) = run_git(
        &path,
        &[
            "for-each-ref",
            "refs/heads",
            "refs/remotes",
            "refs/tags",
            "--format=%(refname)",
        ],
    )
    .await?;
    if exit_code != 0 {
        return Err(git_execution_error(&stderr));
    }
    let (heads, remotes, tags) = split_ref_classes(&stdout)?;
    let remote_names = if remotes.is_empty() {
        Vec::new()
    } else {
        match run_git(&path, &["remote"]).await {
            Ok((0, stdout, _)) => parse_remote_names(&stdout),
            _ => Vec::new(),
        }
    };
    let preferred = preferred_base(&path, &heads, &remotes, stored.as_deref()).await;
    let primary = primary_branch_preferring(&heads, &remotes, preferred.as_deref());
    let remote_base = target_ref.as_deref().and_then(|reference| {
        remote_default_ref(&remotes, &remote_names, reference, primary, stored.as_deref())
    });
    let default_base = if worktree_branch.as_deref() == Some("detached") {
        None
    } else if let Some(worktree_branch) = worktree_branch {
        if let Some(primary) = primary {
            let verify_args = vec![
                "rev-parse".into(),
                "--verify".into(),
                "--quiet".into(),
                worktree_branch.clone(),
            ];
            let verify_args = git_args(&verify_args);
            if run_git(&path, &verify_args).await?.0 != 0 {
                None
            } else {
                let args = vec!["merge-base".into(), worktree_branch, primary.into()];
                let args = git_args(&args);
                match run_git(&path, &args).await? {
                    (0, stdout, _) => std::str::from_utf8(&stdout)
                        .ok()
                        .map(|value| value.trim().to_string()),
                    _ => None,
                }
            }
        } else {
            None
        }
    } else if let (Some(target_ref), Some(base_ref)) = (&target_ref, remote_base) {
        // A remote branch reviews from its fork point: the merge-base
        // against its base ref on the remote's own state, so the local
        // primary's staleness cannot inflate the change list. Unrelated histories
        // fall back to the plain primary-branch base.
        let args = vec!["merge-base".into(), target_ref.clone(), base_ref.into()];
        let args = git_args(&args);
        match run_git(&path, &args).await? {
            (0, stdout, _) => match std::str::from_utf8(&stdout).ok().map(str::trim) {
                Some(sha) if !sha.is_empty() => Some(sha.to_string()),
                _ => primary.map(str::to_string),
            },
            _ => primary.map(str::to_string),
        }
    } else {
        primary.map(str::to_string)
    };
    Ok(RefInventory {
        heads,
        remotes,
        tags,
        remote_names,
        default_base,
    })
}

// The remote inventory batches the conditional default-base probes into one
// second invocation: the rev-parse and merge-base fragments are independent
// of each other, and the caller reads them the way the local probes ran.
async fn refs_inventory_remote(
    target: &RemoteTarget,
    worktree_branch: Option<String>,
    target_ref: Option<String>,
    stored: Option<String>,
) -> Result<RefInventory, CommandError> {
    refs_inventory_remote_with(
        &crate::git::process_spawner(),
        target,
        worktree_branch,
        target_ref,
        stored,
    )
    .await
}

async fn refs_inventory_remote_with(
    spawner: &crate::git::Spawner,
    target: &RemoteTarget,
    worktree_branch: Option<String>,
    target_ref: Option<String>,
    stored: Option<String>,
) -> Result<RefInventory, CommandError> {
    let first = run_remote_batch_with(
        spawner,
        target,
        &[
            batch_fragment(vec![
                "for-each-ref".into(),
                "refs/heads".into(),
                "refs/remotes".into(),
                "refs/tags".into(),
                "--format=%(refname)".into(),
            ]),
            batch_fragment(vec!["remote".into()]),
            batch_fragment(vec![
                "for-each-ref".into(),
                "refs/remotes/origin/HEAD".into(),
                "--format=%(symref)".into(),
            ]),
        ],
    )
    .await?;
    let (heads, remotes, tags) = split_ref_classes(&first.ok(0)?.stdout)?;
    let remote_names = first
        .ok(1)
        .map(|fragment| parse_remote_names(&fragment.stdout))
        .unwrap_or_default();
    let origin_head = first
        .ok(2)
        .ok()
        .and_then(|fragment| parse_origin_head(&fragment.stdout));
    let preferred = select_preferred_base(&heads, &remotes, stored.as_deref(), origin_head);
    let primary = primary_branch_preferring(&heads, &remotes, preferred.as_deref());
    let remote_base = target_ref.as_deref().and_then(|reference| {
        remote_default_ref(&remotes, &remote_names, reference, primary, stored.as_deref())
    });
    let default_base = if worktree_branch.as_deref() == Some("detached") {
        None
    } else if let (Some(worktree_branch), Some(primary)) = (&worktree_branch, primary) {
        let second = run_remote_batch_with(
            spawner,
            target,
            &[
                batch_fragment(vec![
                    "rev-parse".into(),
                    "--verify".into(),
                    "--quiet".into(),
                    worktree_branch.clone(),
                ]),
                batch_fragment(vec![
                    "merge-base".into(),
                    worktree_branch.clone(),
                    primary.to_string(),
                ]),
            ],
        )
        .await?;
        if second.ok(0).is_err() {
            None
        } else {
            match second.ok(1) {
                Ok(fragment) => match String::from_utf8_lossy(&fragment.stdout).trim() {
                    "" => None,
                    sha => Some(sha.to_string()),
                },
                Err(_) => None,
            }
        }
    } else if let (Some(target_ref), Some(base_ref)) = (&target_ref, remote_base) {
        // A remote branch reviews from its fork point: the merge-base
        // against its base ref on the remote's own state, so the primary's
        // staleness cannot inflate the change list. Unrelated histories fall back to
        // the plain primary-branch base.
        let second = run_remote_batch_with(
            spawner,
            target,
            &[batch_fragment(vec![
                "merge-base".into(),
                target_ref.clone(),
                base_ref.into(),
            ])],
        )
        .await?;
        match second.ok(0) {
            Ok(fragment) => match String::from_utf8_lossy(&fragment.stdout).trim() {
                "" => primary.map(str::to_string),
                sha => Some(sha.to_string()),
            },
            Err(_) => primary.map(str::to_string),
        }
    } else {
        primary.map(str::to_string)
    };
    Ok(RefInventory {
        heads,
        remotes,
        tags,
        remote_names,
        default_base,
    })
}

fn ancestry_rev_list_args(commits: &[CommitInfo], against_sha: &str) -> Vec<String> {
    let mut owned_args: Vec<String> = Vec::with_capacity(commits.len() + 4);
    owned_args.push("rev-list".into());
    owned_args.push("--no-walk".into());
    owned_args.extend(commits.iter().map(|commit| commit.sha.clone()));
    owned_args.push("--not".into());
    // Peeling to `^{commit}` ensures a non-commit OID fails fast instead of
    // disabling `--no-walk` and walking the full repository history.
    owned_args.push(format!("{against_sha}^{{commit}}"));
    owned_args
}

// One bounded probe per page: `rev-list --no-walk <page SHAs> --not <against>^{commit}`
// lists page commits that are NOT ancestors of `against`; everything absent
// from the output is an ancestor. A probe failure is an error, never a silent
// `false` flag, because the frontend default-base heuristic depends on it.
async fn mark_default_base_ancestors(
    path: &Path,
    commits: &mut [CommitInfo],
    against_sha: &str,
) -> Result<(), CommandError> {
    if commits.is_empty() {
        return Ok(());
    }
    let owned_args = ancestry_rev_list_args(commits, against_sha);
    let args = git_args(&owned_args);
    let (exit_code, stdout, stderr) = run_git(path, &args).await?;
    if exit_code != 0 {
        return Err(git_execution_error(&stderr));
    }
    let excluded = std::str::from_utf8(&stdout).map_err(|_| {
        CommandError::new(
            "git_output_malformed",
            "Git returned invalid ancestry data.",
        )
    })?;
    let non_ancestors: Vec<&str> = excluded.split_whitespace().collect();
    for commit in commits.iter_mut() {
        commit.default_base_ancestor = !non_ancestors.contains(&commit.sha.as_str());
    }
    Ok(())
}

// Exactly 40 (SHA-1) or 64 (SHA-256) ASCII hex characters: a literal commit
// SHA, whose content is immutable, versus a symbolic ref that must resolve
// fresh every time.
fn literal_sha(reference: &str) -> bool {
    matches!(reference.len(), 40 | 64)
        && reference.bytes().all(|byte| byte.is_ascii_hexdigit())
}

// Strip worktree-local `HEAD` markers before storing or returning a commit
// page so cached pages stay identical across worktrees sharing a commit.
fn normalize_commit_decorations(commits: &mut [CommitInfo]) {
    for commit in commits.iter_mut() {
        let mut normalized = Vec::with_capacity(commit.refs.len());
        for entry in commit.refs.drain(..) {
            if entry == "HEAD" {
                continue;
            }
            let stripped = entry
                .strip_prefix("HEAD -> ")
                .map(str::to_string)
                .unwrap_or(entry);
            if !normalized.contains(&stripped) {
                normalized.push(stripped);
            }
        }
        commit.refs = normalized;
    }
}

// Parse `git rev-parse 'HEAD^{commit}' --symbolic-full-name HEAD`: line 1 is
// the commit SHA; line 2 is `refs/heads/<branch>` on a branch or `HEAD` when
// detached.
fn parse_head_with_branch(stdout: &[u8]) -> Result<(String, String), CommandError> {
    let text = std::str::from_utf8(stdout).map_err(|_| {
        CommandError::new("git_output_malformed", "Git returned invalid ref data.")
    })?;
    let mut lines = text.lines();
    let sha = lines.next().map(str::trim).unwrap_or("");
    if sha.is_empty() {
        return Err(CommandError::new(
            "unresolvable_ref",
            "The ref 'HEAD' does not resolve to a commit.",
        ));
    }
    let branch = lines
        .next()
        .map(str::trim)
        .and_then(|line| line.strip_prefix("refs/heads/"))
        .unwrap_or("")
        .to_string();
    Ok((sha.to_string(), branch))
}

async fn resolve_head_with_branch(path: &Path) -> Result<(String, String), CommandError> {
    let owned_args = vec![
        "rev-parse".into(),
        "HEAD^{commit}".into(),
        "--symbolic-full-name".into(),
        "HEAD".into(),
    ];
    let args = git_args(&owned_args);
    let (exit_code, stdout, _) = run_git(path, &args).await?;
    if exit_code != 0 {
        return Err(CommandError::new(
            "unresolvable_ref",
            "The ref 'HEAD' does not resolve to a commit.",
        ));
    }
    parse_head_with_branch(&stdout)
}

// One commit's identity: full SHA, author, commit time, title, body, and
// parents. The rev may be an abbreviated hash, so resolution runs before the
// read; an unresolvable rev is the caller's "no such commit" signal, not an
// execution failure.
pub(crate) async fn commit_detail(
    pool: &SqlitePool,
    path: String,
    rev: String,
) -> Result<CommitDetail, CommandError> {
    validate_ref(&rev, "rev")?;
    match read_target(pool, &path).await? {
        ReadTarget::Local(path) => commit_detail_local(&path, &rev).await,
        ReadTarget::Remote(target) => commit_detail_remote(&target, &rev).await,
    }
}

async fn commit_detail_local(path: &Path, rev: &str) -> Result<CommitDetail, CommandError> {
    let sha = resolve_ref(path, rev).await?;
    let owned_args = vec![
        "log".into(),
        "-1".into(),
        // Every field separates on NUL: git forbids NUL in identities and
        // subject lines, so a separator byte cannot appear inside an early
        // field and shift the record, and splitn keeps any remainder in the
        // body. The date rides as git's own default rendering (the C locale
        // keeps the abbreviations stable).
        "--format=%H%x00%an%x00%cd%x00%P%x00%s%x00%b".into(),
        sha.clone(),
        "--".into(),
    ];
    let args = git_args(&owned_args);
    let (exit_code, stdout, stderr) = run_git(path, &args).await?;
    if exit_code != 0 {
        return Err(git_execution_error(&stderr));
    }
    parse_commit_detail(&stdout, &sha)
}

// The remote twin rides one batched invocation: the log fragment addresses
// the raw rev expression, which names the same commit the resolved SHA
// names, so resolution and read land together.
async fn commit_detail_remote(
    target: &RemoteTarget,
    rev: &str,
) -> Result<CommitDetail, CommandError> {
    commit_detail_remote_with(&crate::git::process_spawner(), target, rev).await
}

async fn commit_detail_remote_with(
    spawner: &crate::git::Spawner,
    target: &RemoteTarget,
    rev: &str,
) -> Result<CommitDetail, CommandError> {
    let batch = run_remote_batch_with(
        spawner,
        target,
        &[
            batch_fragment(vec![
                "rev-parse".into(),
                "--verify".into(),
                "--quiet".into(),
                format!("{rev}^{{commit}}"),
            ]),
            batch_fragment(vec![
                "log".into(),
                "-1".into(),
                "--format=%H%x00%an%x00%cd%x00%P%x00%s%x00%b".into(),
                rev.to_string(),
                "--".into(),
            ]),
        ],
    )
    .await?;
    let resolved = match batch.ok(0) {
        Ok(fragment) if !fragment.stdout.is_empty() => fragment,
        // The caller's "no such commit" signal, exactly as the local
        // resolution reports it.
        _ => {
            return Err(CommandError::new(
                "unresolvable_ref",
                format!("The ref '{rev}' does not resolve to a commit."),
            ))
        }
    };
    let sha = String::from_utf8_lossy(&resolved.stdout).trim().to_string();
    let fragment = batch.ok(1)?;
    parse_commit_detail(&fragment.stdout, &sha)
}

fn parse_commit_detail(output: &[u8], sha: &str) -> Result<CommitDetail, CommandError> {
    let malformed = || {
        CommandError::new(
            "git_output_malformed",
            "Git returned malformed commit data.",
        )
    };
    let text = String::from_utf8_lossy(output);
    let record = text.trim_end_matches('\n');
    let fields: Vec<&str> = record.splitn(6, '\0').collect();
    if fields.len() < 6 {
        return Err(malformed());
    }
    let parents: Vec<String> = fields[3].split_whitespace().map(str::to_string).collect();
    // Parents are always full hex SHAs in %P; anything else means the record
    // is not shaped like a log entry.
    if parents
        .iter()
        .any(|parent| !parent.bytes().all(|byte| byte.is_ascii_hexdigit()))
    {
        return Err(malformed());
    }
    Ok(CommitDetail {
        sha: sha.to_string(),
        author: fields[1].to_string(),
        date: fields[2].to_string(),
        subject: fields[4].to_string(),
        parents,
        body: fields[5].trim_end().to_string(),
    })
}

pub(crate) async fn commit_page(
    pool: &SqlitePool,
    repo_path: &str,
    path: String,
    start_ref: Option<String>,
    against: Option<String>,
    skip: Option<u32>,
    limit: Option<u16>,
) -> Result<CommitPage, CommandError> {
    if let Some(start_ref) = &start_ref {
        validate_ref(start_ref, "start_ref")?;
    }
    if let Some(against) = &against {
        validate_ref(against, "against")?;
    }
    match read_worktree_target(pool, repo_path, &path).await? {
        ReadTarget::Local(path) => {
            commit_page_local(pool, repo_path, path, start_ref, against, skip, limit).await
        }
        ReadTarget::Remote(target) => {
            commit_page_remote(pool, repo_path, &target, start_ref, against, skip, limit).await
        }
    }
}

// Open-time retrospection shared by the local and remote history pages:
// record a surface only for opens that resolved a real one. A HEAD-based
// open is the worktree surface, labeled from the worktree's resolved branch
// (empty when detached, keeping any recorded label); an explicit
// `refs/heads/` open is the branch surface; tags, raw SHAs, and rev
// expressions record nothing, so reopening a gone surface by SHA leaves
// `last_seen` at "last open while alive".
async fn record_page_surface(
    pool: &SqlitePool,
    repo_path: &str,
    branch_start: Option<String>,
    explicit_start: bool,
    worktree_key: &str,
    worktree_branch: Option<&str>,
    start_sha: &str,
) {
    if let Some(branch_ref) = branch_start {
        let label = branch_ref.strip_prefix("refs/heads/").unwrap_or(&branch_ref);
        retrospection::record_surface_open(
            pool,
            repo_path,
            "branch",
            &branch_ref,
            label,
            &branch_ref,
            start_sha,
        )
        .await;
    } else if !explicit_start {
        let label = worktree_branch.unwrap_or("");
        retrospection::record_surface_open(
            pool,
            repo_path,
            "worktree",
            worktree_key,
            label,
            worktree_key,
            start_sha,
        )
        .await;
    }
}

async fn commit_page_local(
    pool: &SqlitePool,
    repo_path: &str,
    path: std::path::PathBuf,
    start_ref: Option<String>,
    against: Option<String>,
    skip: Option<u32>,
    limit: Option<u16>,
) -> Result<CommitPage, CommandError> {
    let explicit_start = start_ref.is_some();
    let start_ref = effective_head_ref(start_ref);
    // Only explicit `refs/heads/` start refs name a surface worth recording;
    // tags, raw SHAs, and rev expressions are not surfaces.
    let branch_start = if explicit_start && start_ref.starts_with("refs/heads/") {
        Some(start_ref.clone())
    } else {
        None
    };
    let skip = skip.unwrap_or(0);
    let limit = usize::from(limit.unwrap_or(100).min(100));

    // Symbolic start refs resolve first: the fresh resolution is the cache
    // key and its freshness proof. Literal start SHAs are content-addressed,
    // so the cache is consulted before resolving and a hit spawns nothing;
    // only a miss pays for a resolution (a gc-pruned SHA fails there).
    // Symbolic `against` resolves before every cache use; literal-SHA `against`
    // checks warm cache as-is (0 spawns when both page and marks hit, preserving
    // cached GC-pruned pages) and resolves via `rev-parse` on any page or marks
    // miss so non-commits fail with `unresolvable_ref` and SHA-256 prefixes
    // canonicalize.
    let start_sha: String;
    let mut against_sha: Option<String>;
    let mut against_verified = true;
    let worktree_branch: Option<String>;
    let cached: Option<cache::CachedLogPage>;
    if literal_sha(&start_ref) {
        let start_key = start_ref.to_ascii_lowercase();
        against_sha = match &against {
            Some(against) if literal_sha(against) => {
                against_verified = false;
                Some(against.to_ascii_lowercase())
            }
            Some(against) => Some(resolve_ref(&path, against).await?),
            None => None,
        };
        worktree_branch = None;
        match cache::lookup_log_page(
            pool,
            repo_path,
            &start_key,
            against_sha.as_deref().unwrap_or(""),
            skip,
            limit,
        )
        .await
        {
            Some(page) if page.has_refs => {
                start_sha = start_key;
                cached = Some(page);
            }
            // Pre-0012 rows lack repo-scoped `commit_refs`: refresh via Git
            // when the commit is still live, or fall back to the legacy page
            // if GC already pruned it.
            legacy => match resolve_ref(&path, &start_ref).await {
                Ok(sha) => {
                    start_sha = sha;
                    cached = None;
                }
                Err(error) if error.code == "unresolvable_ref" => {
                    if let Some(legacy_page) = legacy {
                        start_sha = start_key;
                        cached = Some(legacy_page);
                    } else {
                        // The literal SHA is the recorded head of an opened
                        // surface: when Git can no longer resolve it (reflog
                        // expiry then gc), the content is gone rather than the
                        // ref being wrong.
                        return Err(CommandError::new(
                            "content_unavailable",
                            "This surface's content is no longer available in the repository.",
                        ));
                    }
                }
                Err(error) => return Err(error),
            },
        }
    } else {
        if !explicit_start {
            let (sha, branch) = resolve_head_with_branch(&path).await?;
            start_sha = sha;
            worktree_branch = Some(branch);
        } else {
            start_sha = resolve_ref(&path, &start_ref).await?;
            worktree_branch = None;
        }
        against_sha = match &against {
            Some(against) if literal_sha(against) => {
                against_verified = false;
                Some(against.to_ascii_lowercase())
            }
            Some(against) => Some(resolve_ref(&path, against).await?),
            None => None,
        };
        cached = cache::lookup_log_page(
            pool,
            repo_path,
            &start_sha,
            against_sha.as_deref().unwrap_or(""),
            skip,
            limit,
        )
        .await
        .filter(|page| page.has_refs);
    }

    let page = if let Some(cache::CachedLogPage {
        mut commits,
        has_more,
        has_refs,
    }) = cached
    {
        if let Some(against_sha) = &against_sha {
            let shas: Vec<String> = commits.iter().map(|commit| commit.sha.clone()).collect();
            let non_ancestors = match cache::lookup_marks(pool, &shas, against_sha).await {
                Some(non_ancestors) => non_ancestors,
                None => {
                    let resolved_against = if against_verified {
                        against_sha.clone()
                    } else {
                        resolve_ref(&path, against.as_deref().unwrap_or(against_sha)).await?
                    };
                    let canonicalized = resolved_against != *against_sha;
                    let cached_canonical = if canonicalized {
                        cache::lookup_marks(pool, &shas, &resolved_against).await
                    } else {
                        None
                    };
                    let non_ancestors = match cached_canonical {
                        Some(non_ancestors) => non_ancestors,
                        None => {
                            mark_default_base_ancestors(&path, &mut commits, &resolved_against)
                                .await?;
                            let non_ancestors: Vec<bool> = commits
                                .iter()
                                .map(|commit| !commit.default_base_ancestor)
                                .collect();
                            cache::store_marks(pool, &shas, &resolved_against, &non_ancestors)
                                .await;
                            non_ancestors
                        }
                    };
                    if canonicalized && has_refs {
                        cache::store_log_page(
                            pool,
                            repo_path,
                            &start_sha,
                            &resolved_against,
                            skip,
                            limit,
                            &commits,
                            has_more,
                        )
                        .await;
                    }
                    non_ancestors
                }
            };
            for (commit, non_ancestor) in commits.iter_mut().zip(non_ancestors) {
                commit.default_base_ancestor = !non_ancestor;
            }
        }
        CommitPage { commits, has_more }
    } else {
        if !against_verified {
            if let Some(raw_against) = against.as_deref() {
                against_sha = Some(resolve_ref(&path, raw_against).await?);
            }
        }
        let owned_args = vec![
            "log".into(),
            format!("--skip={skip}"),
            format!("--max-count={}", limit + 1),
            "--decorate=full".into(),
            "--format=%H%x00%s%x00%an%x00%aI%x00%D%x00%P".into(),
            start_sha.clone(),
            "--".into(),
        ];
        let args = git_args(&owned_args);
        let (exit_code, stdout, stderr) = run_git(&path, &args).await?;
        if exit_code != 0 {
            return Err(git_execution_error(&stderr));
        }
        let mut commits = parse_commits(&stdout)?;
        let has_more = commits.len() > limit;
        commits.truncate(limit);
        normalize_commit_decorations(&mut commits);
        if let Some(against_sha) = &against_sha {
            mark_default_base_ancestors(&path, &mut commits, against_sha).await?;
        }
        // The cache is an optimization: a failed write (a full disk, for one)
        // never fails the open.
        let page_shas: Vec<String> = commits.iter().map(|commit| commit.sha.clone()).collect();
        cache::store_log_page(
            pool,
            repo_path,
            &start_sha,
            against_sha.as_deref().unwrap_or(""),
            skip,
            limit,
            &commits,
            has_more,
        )
        .await;
        if let Some(against_sha) = &against_sha {
            let non_ancestors: Vec<bool> = commits
                .iter()
                .map(|commit| !commit.default_base_ancestor)
                .collect();
            cache::store_marks(pool, &page_shas, against_sha, &non_ancestors).await;
        }
        CommitPage { commits, has_more }
    };
    let worktree_key = path.to_str().unwrap_or_default().to_string();
    record_page_surface(
        pool,
        repo_path,
        branch_start,
        explicit_start,
        &worktree_key,
        worktree_branch.as_deref(),
        &start_sha,
    )
    .await;
    Ok(page)
}

// Remote history mirrors the local cache contract: literal SHAs check SQLite
// before spawning SSH (0 round trips on hit, serving GC-pruned cached pages);
// symbolic opens resolve in Batch 1 and skip remote `git log` on cache hit.
async fn commit_page_remote(
    pool: &SqlitePool,
    repo_path: &str,
    target: &RemoteTarget,
    start_ref: Option<String>,
    against: Option<String>,
    skip: Option<u32>,
    limit: Option<u16>,
) -> Result<CommitPage, CommandError> {
    commit_page_remote_with(
        &crate::git::process_spawner(),
        pool,
        repo_path,
        target,
        start_ref,
        against,
        skip,
        limit,
    )
    .await
}

async fn commit_page_remote_with(
    spawner: &crate::git::Spawner,
    pool: &SqlitePool,
    repo_path: &str,
    target: &RemoteTarget,
    start_ref: Option<String>,
    against: Option<String>,
    skip: Option<u32>,
    limit: Option<u16>,
) -> Result<CommitPage, CommandError> {
    let explicit_start = start_ref.is_some();
    let start_ref = effective_head_ref(start_ref);
    let branch_start = if explicit_start && start_ref.starts_with("refs/heads/") {
        Some(start_ref.clone())
    } else {
        None
    };
    let skip = skip.unwrap_or(0);
    let limit = usize::from(limit.unwrap_or(100).min(100));
    let log_args = |rev: &str| {
        vec![
            "log".into(),
            format!("--skip={skip}"),
            format!("--max-count={}", limit + 1),
            "--decorate=full".into(),
            "--format=%H%x00%s%x00%an%x00%aI%x00%D%x00%P".into(),
            rev.to_string(),
            "--".into(),
        ]
    };

    let (start_sha, mut against_sha, against_verified, worktree_branch, cached, fetched_log) =
        if literal_sha(&start_ref) {
            let start_key = start_ref.to_ascii_lowercase();
            let mut against_verified = true;
            let mut against_sha = match &against {
                Some(against) if literal_sha(against) => {
                    against_verified = false;
                    Some(against.to_ascii_lowercase())
                }
                Some(against) => {
                    let batch = run_remote_batch_with(
                        spawner,
                        target,
                        &[batch_fragment(vec![
                            "rev-parse".into(),
                            "--verify".into(),
                            "--quiet".into(),
                            format!("{against}^{{commit}}"),
                        ])],
                    )
                    .await?;
                    Some(fragment_sha(&batch, 0, against)?)
                }
                None => None,
            };
            match cache::lookup_log_page(
                pool,
                repo_path,
                &start_key,
                against_sha.as_deref().unwrap_or(""),
                skip,
                limit,
            )
            .await
            {
                Some(page) if page.has_refs => (
                    start_key,
                    against_sha,
                    against_verified,
                    None,
                    Some(page),
                    None,
                ),
                legacy => {
                    let mut miss_fragments = vec![
                        batch_fragment(vec![
                            "rev-parse".into(),
                            "--verify".into(),
                            "--quiet".into(),
                            format!("{start_ref}^{{commit}}"),
                        ]),
                        batch_fragment(log_args(&start_ref)),
                    ];
                    let against_slot = if !against_verified {
                        against.as_deref().map(|raw_against| {
                            let slot = miss_fragments.len();
                            miss_fragments.push(batch_fragment(vec![
                                "rev-parse".into(),
                                "--verify".into(),
                                "--quiet".into(),
                                format!("{raw_against}^{{commit}}"),
                            ]));
                            slot
                        })
                    } else {
                        None
                    };
                    let batch = run_remote_batch_with(spawner, target, &miss_fragments).await?;
                    // Evaluate `rev-parse` first so a GC-pruned literal SHA either
                    // falls back to a pre-0012 cached page or reports
                    // `content_unavailable` instead of the `log` fragment's error.
                    match fragment_sha(&batch, 0, &start_ref) {
                        Ok(start_sha) => {
                            if let Some(slot) = against_slot {
                                against_sha = Some(fragment_sha(
                                    &batch,
                                    slot,
                                    against.as_deref().unwrap_or(""),
                                )?);
                            }
                            let log_stdout = batch.ok(1)?.stdout.clone();
                            (start_sha, against_sha, true, None, None, Some(log_stdout))
                        }
                        Err(error) if error.code == "unresolvable_ref" => {
                            if let Some(legacy_page) = legacy {
                                (
                                    start_key,
                                    against_sha,
                                    against_verified,
                                    None,
                                    Some(legacy_page),
                                    None,
                                )
                            } else {
                                return Err(CommandError::new(
                                    "content_unavailable",
                                    "This surface's content is no longer available in the repository.",
                                ));
                            }
                        }
                        Err(error) => return Err(error),
                    }
                }
            }
        } else {
            let mut fragments: Vec<BatchFragment> = Vec::new();
            if !explicit_start {
                fragments.push(batch_fragment(vec![
                    "rev-parse".into(),
                    "HEAD^{commit}".into(),
                    "--symbolic-full-name".into(),
                    "HEAD".into(),
                ]));
            } else {
                fragments.push(batch_fragment(vec![
                    "rev-parse".into(),
                    "--verify".into(),
                    "--quiet".into(),
                    format!("{start_ref}^{{commit}}"),
                ]));
            }
            let mut against_sha = None;
            let mut against_verified = true;
            let against_slot = match &against {
                Some(against) if literal_sha(against) => {
                    against_sha = Some(against.to_ascii_lowercase());
                    against_verified = false;
                    None
                }
                Some(against) => {
                    let slot = fragments.len();
                    fragments.push(batch_fragment(vec![
                        "rev-parse".into(),
                        "--verify".into(),
                        "--quiet".into(),
                        format!("{against}^{{commit}}"),
                    ]));
                    Some(slot)
                }
                None => None,
            };
            let batch = run_remote_batch_with(spawner, target, &fragments).await?;
            let (start_sha, worktree_branch) = if !explicit_start {
                let fragment = batch.ok(0).map_err(|_| {
                    CommandError::new(
                        "unresolvable_ref",
                        "The ref 'HEAD' does not resolve to a commit.",
                    )
                })?;
                let (sha, branch) = parse_head_with_branch(&fragment.stdout)?;
                (sha, Some(branch))
            } else {
                (fragment_sha(&batch, 0, &start_ref)?, None)
            };
            if let Some(slot) = against_slot {
                against_sha = Some(fragment_sha(
                    &batch,
                    slot,
                    against.as_deref().unwrap_or(""),
                )?);
            }
            let cached = cache::lookup_log_page(
                pool,
                repo_path,
                &start_sha,
                against_sha.as_deref().unwrap_or(""),
                skip,
                limit,
            )
            .await
            .filter(|page| page.has_refs);
            (
                start_sha,
                against_sha,
                against_verified,
                worktree_branch,
                cached,
                None,
            )
        };

    let page = if let Some(cache::CachedLogPage {
        mut commits,
        has_more,
        has_refs,
    }) = cached
    {
        if let Some(against_sha) = &against_sha {
            let shas: Vec<String> = commits.iter().map(|commit| commit.sha.clone()).collect();
            let non_ancestors = match cache::lookup_marks(pool, &shas, against_sha).await {
                Some(non_ancestors) => non_ancestors,
                None => {
                    let resolved_against = if against_verified {
                        mark_default_base_ancestors_remote_with(
                            spawner,
                            target,
                            &mut commits,
                            against_sha,
                        )
                        .await?;
                        against_sha.clone()
                    } else {
                        resolve_and_mark_default_base_ancestors_remote_with(
                            spawner,
                            target,
                            &mut commits,
                            against.as_deref().unwrap_or(against_sha),
                        )
                        .await?
                    };
                    let non_ancestors: Vec<bool> = commits
                        .iter()
                        .map(|commit| !commit.default_base_ancestor)
                        .collect();
                    cache::store_marks(pool, &shas, &resolved_against, &non_ancestors).await;
                    if resolved_against != *against_sha && has_refs {
                        cache::store_log_page(
                            pool,
                            repo_path,
                            &start_sha,
                            &resolved_against,
                            skip,
                            limit,
                            &commits,
                            has_more,
                        )
                        .await;
                    }
                    non_ancestors
                }
            };
            for (commit, non_ancestor) in commits.iter_mut().zip(non_ancestors) {
                commit.default_base_ancestor = !non_ancestor;
            }
        }
        CommitPage { commits, has_more }
    } else {
        let stdout = match fetched_log {
            Some(stdout) => stdout,
            None => {
                if !against_verified {
                    if let Some(raw_against) = against.as_deref() {
                        let log_batch = run_remote_batch_with(
                            spawner,
                            target,
                            &[
                                batch_fragment(vec![
                                    "rev-parse".into(),
                                    "--verify".into(),
                                    "--quiet".into(),
                                    format!("{raw_against}^{{commit}}"),
                                ]),
                                batch_fragment(log_args(&start_sha)),
                            ],
                        )
                        .await?;
                        against_sha = Some(fragment_sha(&log_batch, 0, raw_against)?);
                        log_batch.ok(1)?.stdout.clone()
                    } else {
                        let log_batch = run_remote_batch_with(
                            spawner,
                            target,
                            &[batch_fragment(log_args(&start_sha))],
                        )
                        .await?;
                        log_batch.ok(0)?.stdout.clone()
                    }
                } else {
                    let log_batch = run_remote_batch_with(
                        spawner,
                        target,
                        &[batch_fragment(log_args(&start_sha))],
                    )
                    .await?;
                    log_batch.ok(0)?.stdout.clone()
                }
            }
        };
        let mut commits = parse_commits(&stdout)?;
        let has_more = commits.len() > limit;
        commits.truncate(limit);
        normalize_commit_decorations(&mut commits);
        if let Some(against_sha) = &against_sha {
            mark_default_base_ancestors_remote_with(spawner, target, &mut commits, against_sha)
                .await?;
        }
        let page_shas: Vec<String> = commits.iter().map(|commit| commit.sha.clone()).collect();
        cache::store_log_page(
            pool,
            repo_path,
            &start_sha,
            against_sha.as_deref().unwrap_or(""),
            skip,
            limit,
            &commits,
            has_more,
        )
        .await;
        if let Some(against_sha) = &against_sha {
            let non_ancestors: Vec<bool> = commits
                .iter()
                .map(|commit| !commit.default_base_ancestor)
                .collect();
            cache::store_marks(pool, &page_shas, against_sha, &non_ancestors).await;
        }
        CommitPage { commits, has_more }
    };
    record_page_surface(
        pool,
        repo_path,
        branch_start,
        explicit_start,
        // The remote worktree key is the caller's host-side path, compared
        // raw because local canonicalization cannot resolve it.
        &target.path,
        worktree_branch.as_deref(),
        &start_sha,
    )
    .await;
    Ok(page)
}

fn apply_ancestry_marks(commits: &mut [CommitInfo], stdout: &[u8]) {
    let excluded = String::from_utf8_lossy(stdout);
    let non_ancestors: Vec<&str> = excluded.split_whitespace().collect();
    for commit in commits.iter_mut() {
        commit.default_base_ancestor = !non_ancestors.contains(&commit.sha.as_str());
    }
}

async fn mark_default_base_ancestors_remote_with(
    spawner: &crate::git::Spawner,
    target: &RemoteTarget,
    commits: &mut [CommitInfo],
    against_sha: &str,
) -> Result<(), CommandError> {
    if commits.is_empty() {
        return Ok(());
    }
    let owned_args = ancestry_rev_list_args(commits, against_sha);
    let batch = run_remote_batch_with(spawner, target, &[batch_fragment(owned_args)]).await?;
    let fragment = batch.ok(0)?;
    apply_ancestry_marks(commits, &fragment.stdout);
    Ok(())
}

// Batches literal `against` verification and canonicalization alongside
// `rev-list --no-walk ... --not <against>^{commit}` on a marks miss so
// non-commits fail fast without an extra SSH round trip or history walk.
async fn resolve_and_mark_default_base_ancestors_remote_with(
    spawner: &crate::git::Spawner,
    target: &RemoteTarget,
    commits: &mut [CommitInfo],
    raw_against: &str,
) -> Result<String, CommandError> {
    let resolve = batch_fragment(vec![
        "rev-parse".into(),
        "--verify".into(),
        "--quiet".into(),
        format!("{raw_against}^{{commit}}"),
    ]);
    if commits.is_empty() {
        let batch = run_remote_batch_with(spawner, target, &[resolve]).await?;
        return fragment_sha(&batch, 0, raw_against);
    }
    let rev_list = batch_fragment(ancestry_rev_list_args(commits, raw_against));
    let batch = run_remote_batch_with(spawner, target, &[resolve, rev_list]).await?;
    let canonical = fragment_sha(&batch, 0, raw_against)?;
    let fragment = batch.ok(1)?;
    apply_ancestry_marks(commits, &fragment.stdout);
    Ok(canonical)
}

pub(crate) async fn review_changes(
    pool: &SqlitePool,
    repo_path: &str,
    path: String,
    base: String,
    head_ref: Option<String>,
    committed_only: bool,
    reversed: bool,
) -> Result<ReviewIndex, CommandError> {
    validate_ref(&base, "base")?;
    let explicit_head = head_ref.is_some();
    let head_ref = effective_head_ref(head_ref);
    validate_ref(&head_ref, "head_ref")?;
    validate_scope_combination(&base, &head_ref, committed_only)?;
    match read_worktree_target(pool, repo_path, &path).await? {
        ReadTarget::Local(path) => {
            review_changes_local(
                pool,
                repo_path,
                path,
                base,
                head_ref,
                explicit_head,
                committed_only,
                reversed,
            )
            .await
        }
        ReadTarget::Remote(target) => {
            review_changes_remote(
                pool,
                repo_path,
                &target,
                base,
                head_ref,
                explicit_head,
                committed_only,
                reversed,
            )
            .await
        }
    }
}

// The worktree target records with an empty label (the branch name is not in
// hand without an extra spawn; the CASE keeps the nicer label commit_page
// recorded), a branch target records the full ref, commit targets record
// nothing. Shared by the local and remote review loads.
async fn record_review_surface(
    pool: &SqlitePool,
    repo_path: &str,
    explicit_head: bool,
    head_ref: &str,
    worktree_key: &str,
    target_sha: &str,
) {
    if !explicit_head {
        retrospection::record_surface_open(
            pool,
            repo_path,
            "worktree",
            worktree_key,
            "",
            worktree_key,
            target_sha,
        )
        .await;
    } else if head_ref.starts_with("refs/heads/") {
        let label = head_ref.strip_prefix("refs/heads/").unwrap_or(head_ref);
        retrospection::record_surface_open(
            pool,
            repo_path,
            "branch",
            head_ref,
            label,
            head_ref,
            target_sha,
        )
        .await;
    }
}

async fn review_changes_local(
    pool: &SqlitePool,
    repo_path: &str,
    path: std::path::PathBuf,
    base: String,
    head_ref: String,
    explicit_head: bool,
    committed_only: bool,
    reversed: bool,
) -> Result<ReviewIndex, CommandError> {
    // "empty-tree" is a reserved base value for parentless commits: it resolves
    // to the repository's empty tree object (no ^{commit} resolution) and the
    // committed-only range becomes two-dot, because three-dot computes a
    // merge-base and cannot accept a tree.
    let empty_tree_base = base == "empty-tree";
    let base_sha = if empty_tree_base {
        resolve_empty_tree(&path).await?
    } else {
        resolve_ref(&path, &base).await?
    };
    let target_sha = resolve_ref(&path, &head_ref).await?;
    let worktree_key = path.to_str().unwrap_or_default().to_string();
    record_review_surface(
        pool,
        repo_path,
        explicit_head,
        &head_ref,
        &worktree_key,
        &target_sha,
    )
    .await;
    // Filters configured in any scope are neutralized for inventory commands so
    // that enumeration never executes them; reviews are refused only when a
    // changed file's attributes actually map to a configured filter.
    let filters = if committed_only {
        Vec::new()
    } else {
        configured_filter_names(&path).await?
    };
    let range = if committed_only {
        if empty_tree_base {
            format!("{base_sha}..{head_ref}")
        } else {
            format!("{base}...{head_ref}")
        }
    } else {
        base.clone()
    };
    let filter_overrides = filter_override_args(&filters)?;
    let mut name_owned = filter_overrides.clone();
    name_owned.extend(review_index_args("--name-status", &range, reversed));
    let name_args = git_args(&name_owned);
    let (exit_code, stdout, stderr) = run_git(&path, &name_args).await?;
    if exit_code != 0 {
        return Err(match partial_clone_failure(&path, &name_args).await {
            Some(failure) => failure,
            None => git_execution_error(&stderr),
        });
    }
    let mut files = parse_name_status(&stdout)?;
    if !filters.is_empty() {
        let paths: Vec<String> = files.iter().map(|file| file.path.clone()).collect();
        reject_applicable_filters(&path, &paths, &filters).await?;
    }

    // All-files totals are the repo's entire line count (every file is
    // added), so the whole-range numstat scan is skipped and the header
    // shows the file count instead.
    let (additions, deletions) = if empty_tree_base {
        (0, 0)
    } else {
        let mut num_owned = filter_overrides;
        num_owned.extend(review_index_args("--numstat", &range, reversed));
        let num_args = git_args(&num_owned);
        let (exit_code, stdout, stderr) = run_git(&path, &num_args).await?;
        if exit_code != 0 {
            return Err(match partial_clone_failure(&path, &num_args).await {
                Some(failure) => failure,
                None => git_execution_error(&stderr),
            });
        }
        let (additions, deletions, _) = parse_numstat(&stdout)?;
        (additions, deletions)
    };

    if !committed_only && !reversed {
        let (exit_code, stdout, stderr) =
            run_git(&path, &["ls-files", "--others", "--exclude-standard", "-z"]).await?;
        if exit_code != 0 {
            return Err(git_execution_error(&stderr));
        }
        for file in parse_untracked_paths(&stdout)? {
            files.push(ChangedFile {
                path: file.into(),
                status: "A".into(),
                untracked: true,
            });
        }
    }
    Ok(ReviewIndex {
        files,
        additions,
        deletions,
        base_sha,
        target_sha,
    })
}

// The remote review index batches into at most three invocations: the
// resolutions plus the working-tree extras (filter config, untracked
// listing) in one; the two diffs, whose ranges and filter overrides depend
// on those results, in a second; and the filter applicability probe, which
// needs the changed-file list, in a third only when filters are configured.
// Committed reviews with plain refs ride a single invocation.
async fn review_changes_remote(
    pool: &SqlitePool,
    repo_path: &str,
    target: &RemoteTarget,
    base: String,
    head_ref: String,
    explicit_head: bool,
    committed_only: bool,
    reversed: bool,
) -> Result<ReviewIndex, CommandError> {
    review_changes_remote_with(
        &crate::git::process_spawner(),
        pool,
        repo_path,
        target,
        base,
        head_ref,
        explicit_head,
        committed_only,
        reversed,
    )
    .await
}

async fn review_changes_remote_with(
    spawner: &crate::git::Spawner,
    pool: &SqlitePool,
    repo_path: &str,
    target: &RemoteTarget,
    base: String,
    head_ref: String,
    explicit_head: bool,
    committed_only: bool,
    reversed: bool,
) -> Result<ReviewIndex, CommandError> {
    let empty_tree_base = base == "empty-tree";
    let mut first: Vec<BatchFragment> = Vec::new();
    let base_slot = Some(first.len());
    if empty_tree_base {
        first.push(batch_fragment(vec![
            "hash-object".into(),
            "-t".into(),
            "tree".into(),
            "--stdin".into(),
        ]));
    } else {
        first.push(batch_fragment(vec![
            "rev-parse".into(),
            "--verify".into(),
            "--quiet".into(),
            format!("{base}^{{commit}}"),
        ]));
    }
    let head_slot = first.len();
    first.push(batch_fragment(vec![
        "rev-parse".into(),
        "--verify".into(),
        "--quiet".into(),
        format!("{head_ref}^{{commit}}"),
    ]));
    let filters_slot = if committed_only {
        None
    } else {
        let slot = first.len();
        first.push(batch_fragment(vec![
            "config".into(),
            "--null".into(),
            "--get-regexp".into(),
            r"^filter\..*\.(clean|process)$".into(),
        ]));
        Some(slot)
    };
    let untracked_slot = if committed_only || reversed {
        None
    } else {
        let slot = first.len();
        first.push(batch_fragment(vec![
            "ls-files".into(),
            "--others".into(),
            "--exclude-standard".into(),
            "-z".into(),
        ]));
        Some(slot)
    };
    // A committed review over plain refs has no data dependencies: its two
    // diff fragments ride the same invocation as the resolutions. The
    // empty-tree range needs its tree hash first, and the working-changes
    // diffs need the configured filter overrides, so those split in two.
    let committed_one_shot = committed_only && !empty_tree_base;
    let mut diff_name_owned = Vec::new();
    let mut diff_num_owned = Vec::new();
    let one_shot_name_slot;
    let one_shot_num_slot;
    if committed_one_shot {
        diff_name_owned.extend(review_index_args("--name-status", &format!("{base}...{head_ref}"), reversed));
        diff_num_owned.extend(review_index_args("--numstat", &format!("{base}...{head_ref}"), reversed));
        one_shot_name_slot = first.len();
        first.push(batch_fragment(diff_name_owned.clone()));
        one_shot_num_slot = first.len();
        first.push(batch_fragment(diff_num_owned.clone()));
    } else {
        one_shot_name_slot = 0;
        one_shot_num_slot = 0;
    }
    let first_batch = run_remote_batch_with(spawner, target, &first).await?;
    let base_sha = if empty_tree_base {
        let fragment = first_batch.ok(base_slot.unwrap())?;
        let sha = String::from_utf8_lossy(&fragment.stdout).trim().to_string();
        if sha.is_empty() {
            return Err(CommandError::new(
                "git_output_malformed",
                "Git returned no empty-tree hash.",
            ));
        }
        sha
    } else {
        fragment_sha(&first_batch, base_slot.unwrap(), &base)?
    };
    let target_sha = fragment_sha(&first_batch, head_slot, &head_ref)?;
    // Read before the batch value moves into the one-shot path below.
    let untracked_paths = match untracked_slot {
        Some(slot) => parse_untracked_paths(&first_batch.ok(slot)?.stdout)?,
        None => Vec::new(),
    };
    record_review_surface(
        pool,
        repo_path,
        explicit_head,
        &head_ref,
        &target.path,
        &target_sha,
    )
    .await;
    // Exit 1 means no configured filters, mirroring the local read.
    let filters: Vec<String> = match filters_slot {
        Some(slot) => match first_batch.code(slot) {
            1 => Vec::new(),
            0 => parse_configured_filter_names(&first_batch.fragments[slot].stdout)?,
            _ => return Err(git_execution_error(&first_batch.stderr)),
        },
        None => Vec::new(),
    };

    let range = if committed_only {
        if empty_tree_base {
            format!("{base_sha}..{head_ref}")
        } else {
            format!("{base}...{head_ref}")
        }
    } else {
        base.clone()
    };
    let filter_overrides = filter_override_args(&filters)?;
    diff_name_owned = filter_overrides.clone();
    diff_name_owned.extend(review_index_args("--name-status", &range, reversed));
    if !empty_tree_base {
        diff_num_owned = filter_overrides;
        diff_num_owned.extend(review_index_args("--numstat", &range, reversed));
    }
      let (second_batch, name_slot, num_slot) = if committed_one_shot {
        (first_batch, one_shot_name_slot, Some(one_shot_num_slot))
      } else if empty_tree_base {
        let second =
          run_remote_batch_with(spawner, target, &[batch_fragment(diff_name_owned)]).await?;
        (second, 0, None)
      } else {
        let second = run_remote_batch_with(
          spawner,
          target,
          &[batch_fragment(diff_name_owned), batch_fragment(diff_num_owned)],
        )
        .await?;
        (second, 0, Some(1))
      };
    let name_fragment = second_batch.ok(name_slot)?;
    let mut files = parse_name_status(&name_fragment.stdout)?;
    if !filters.is_empty() {
        let paths: Vec<String> = files.iter().map(|file| file.path.clone()).collect();
        if !paths.is_empty() {
            let mut payload = Vec::new();
            for path in &paths {
                payload.extend_from_slice(path.as_bytes());
                payload.push(0);
            }
            let (exit_code, stdout, stderr) = run_remote_git_with_stdin_with(
                spawner,
                target,
                &[
                    "check-attr".into(),
                    "-z".into(),
                    "--stdin".into(),
                    "filter".into(),
                ],
                payload,
            )
            .await?;
            if exit_code != 0 {
                return Err(git_execution_error(&stderr));
            }
            ensure_no_applicable_filters(&stdout, paths.len(), &filters)?;
        }
    }
    let (additions, deletions) = match num_slot {
        Some(slot) => {
            let num_fragment = second_batch.ok(slot)?;
            let (additions, deletions, _) = parse_numstat(&num_fragment.stdout)?;
            (additions, deletions)
        }
        // All-files totals are the repo's entire line count; skipped, the
        // header shows the file count instead.
        None => (0, 0),
    };

    if !untracked_paths.is_empty() {
        for file in untracked_paths {
            files.push(ChangedFile {
                path: file,
                status: "A".into(),
                untracked: true,
            });
        }
    }
    Ok(ReviewIndex {
        files,
        additions,
        deletions,
        base_sha,
        target_sha,
    })
}

pub(crate) async fn review_patch(
    pool: &SqlitePool,
    path: String,
    repo_path: Option<String>,
    base: String,
    head_ref: Option<String>,
    committed_only: bool,
    reversed: bool,
    file: String,
    untracked: bool,
) -> Result<FilePatch, CommandError> {
    validate_ref(&base, "base")?;
    let head_ref = effective_head_ref(head_ref);
    validate_ref(&head_ref, "head_ref")?;
    validate_scope_combination(&base, &head_ref, committed_only)?;
    validate_untracked_combination(untracked, committed_only, reversed)?;
    let empty_tree_base = base == "empty-tree";
    // The review identity's repo key classifies the target when the caller
    // supplies it; otherwise the path itself is the store key.
    match read_worktree_target(pool, repo_path.as_deref().unwrap_or(&path), &path).await? {
        ReadTarget::Local(path) => {
            validate_file(&file)?;
            review_patch_local(
                path,
                base,
                head_ref,
                committed_only,
                reversed,
                file,
                untracked,
                empty_tree_base,
            )
            .await
        }
        ReadTarget::Remote(target) => {
            validate_posix_file(&file)?;
            if untracked {
                return review_patch_untracked_remote(&target, &file).await;
            }
            review_patch_remote(
                &target,
                base,
                head_ref,
                committed_only,
                reversed,
                file,
                empty_tree_base,
            )
            .await
        }
    }
}

// The remote untracked patch: the same no-index mechanism as the local
// capture, executed on the host where the file lives. One invocation carries
// the literal untracked check and the two diffs; exit 1 is no-index's
// "differences found" code, accepted exactly as locally.
async fn review_patch_untracked_remote(
    target: &RemoteTarget,
    file: &str,
) -> Result<FilePatch, CommandError> {
    review_patch_untracked_remote_with(&crate::git::process_spawner(), target, file).await
}

async fn review_patch_untracked_remote_with(
    spawner: &crate::git::Spawner,
    target: &RemoteTarget,
    file: &str,
) -> Result<FilePatch, CommandError> {
    let mut check_fragments = vec![batch_fragment(vec![
        "ls-files".into(),
        "--others".into(),
        "--exclude-standard".into(),
        "-z".into(),
        "--".into(),
        format!(":(literal){file}"),
    ])];
    let needs_toplevel = !target.path.starts_with('/');
    if needs_toplevel {
        check_fragments.push(batch_fragment(vec![
            "rev-parse".into(),
            "--show-toplevel".into(),
        ]));
    }
    // Verify untracked status in a separate batch before invoking host-side
    // `git diff --no-index`, so non-untracked paths never reach `--no-index`.
    let check_batch = run_remote_batch_with(spawner, target, &check_fragments).await?;
    let listed = parse_untracked_paths(&check_batch.ok(0)?.stdout)?;
    if !listed.iter().any(|untracked| untracked == file) {
        return Err(CommandError::new(
            "invalid_path",
            "The selected file is not an untracked review file.",
        ));
    }
    let worktree_root = if needs_toplevel {
        parse_remote_toplevel(&check_batch.ok(1)?.stdout)?
    } else {
        target.path.clone()
    };
    let numstat = no_index_diff_fragment(&worktree_root, file, true);
    let patch = no_index_diff_fragment(&worktree_root, file, false);
    let diff_batch = run_remote_batch_with(spawner, target, &[numstat, patch]).await?;
    // `git diff --no-index -- /dev/null <file>` exits 1 with non-empty output
    // for every existing file (even 0-byte files), whereas a vanished file
    // exits 1 with empty stdout and a stderr diagnostic (`Could not access`).
    if !acceptable_diff_exit(diff_batch.code(0), true)
        || (diff_batch.code(0) == 1 && diff_batch.fragments[0].stdout.is_empty())
    {
        return Err(git_execution_error(&diff_batch.stderr));
    }
    let (_, _, binary) = parse_numstat(&diff_batch.fragments[0].stdout)?;
    if binary {
        return Ok(FilePatch {
            binary: true,
            text: String::new(),
        });
    }
    if !acceptable_diff_exit(diff_batch.code(1), true)
        || (diff_batch.code(1) == 1 && diff_batch.fragments[1].stdout.is_empty())
    {
        return Err(git_execution_error(&diff_batch.stderr));
    }
    let text = String::from_utf8_lossy(&diff_batch.fragments[1].stdout).into_owned();
    Ok(FilePatch { binary: false, text })
}

async fn review_patch_local(
    path: std::path::PathBuf,
    base: String,
    head_ref: String,
    committed_only: bool,
    reversed: bool,
    file: String,
    untracked: bool,
    empty_tree_base: bool,
) -> Result<FilePatch, CommandError> {
    // Literal SHA endpoints are content-addressed: the diff validates them
    // by executing, so they spawn no resolution. Symbolic endpoints keep
    // resolving fresh, because a missing ref must still fail as
    // unresolvable_ref. The resolved base is only needed for the
    // empty-tree range.
    let base_sha = if empty_tree_base {
        resolve_empty_tree(&path).await?
    } else if literal_sha(&base) {
        String::new()
    } else {
        resolve_ref(&path, &base).await?
    };
    if !literal_sha(&head_ref) {
        resolve_ref(&path, &head_ref).await?;
    }
    let filter_overrides = if !committed_only && !untracked {
        let filters = configured_filter_names(&path).await?;
        let overrides = filter_override_args(&filters)?;
        reject_applicable_filters(&path, std::slice::from_ref(&file), &filters).await?;
        overrides
    } else {
        Vec::new()
    };
    let range = if committed_only {
        if empty_tree_base {
            format!("{base_sha}..{head_ref}")
        } else {
            format!("{base}...{head_ref}")
        }
    } else {
        base
    };
    let untracked_input = if untracked {
        Some(capture_untracked_file(&path, &file).await?)
    } else {
        None
    };
    let mut num_args = filter_overrides.clone();
    num_args.extend([
        "diff".into(),
        "--no-ext-diff".into(),
        "--no-textconv".into(),
        "--numstat".into(),
        "-z".into(),
    ]);
    if reversed {
        num_args.push("-R".into());
    }
    let (exit_code, stdout, stderr) = if let Some(input) = &untracked_input {
        let args = vec![
            "diff".into(),
            "--no-index".into(),
            "--no-ext-diff".into(),
            "--no-textconv".into(),
            "--numstat".into(),
            "-z".into(),
            "--".into(),
            "/dev/null".into(),
            "-".into(),
        ];
        let args = git_args(&args);
        run_git_with_stdin(stdin_git_command(&args), input.clone()).await?
    } else {
        num_args.extend([range.clone(), "--".into(), format!(":(literal){file}")]);
        let args = git_args(&num_args);
        run_git(&path, &args).await?
    };
    if !acceptable_diff_exit(exit_code, untracked) {
        if !untracked {
            if let Some(failure) = partial_clone_failure(&path, &git_args(&num_args)).await {
                return Err(failure);
            }
        }
        return Err(git_execution_error(&stderr));
    }
    let (_, _, binary) = parse_numstat(&stdout)?;
    if binary {
        return Ok(FilePatch {
            binary: true,
            text: String::new(),
        });
    }
    let mut patch_args = filter_overrides;
    patch_args.extend([
        "diff".into(),
        "--no-ext-diff".into(),
        "--no-textconv".into(),
        "--no-color".into(),
        "-U3".into(),
    ]);
    if reversed {
        patch_args.push("-R".into());
    }
    let (exit_code, stdout, stderr) = if let Some(input) = &untracked_input {
        let args = vec![
            "diff".into(),
            "--no-index".into(),
            "--no-ext-diff".into(),
            "--no-textconv".into(),
            "--no-color".into(),
            "-U3".into(),
            "--".into(),
            "/dev/null".into(),
            "-".into(),
        ];
        let args = git_args(&args);
        run_git_with_stdin(stdin_git_command(&args), input.clone()).await?
    } else {
        patch_args.extend([range, "--".into(), format!(":(literal){file}")]);
        let args = git_args(&patch_args);
        run_git(&path, &args).await?
    };
    if !acceptable_diff_exit(exit_code, untracked) {
        if !untracked {
            if let Some(failure) = partial_clone_failure(&path, &git_args(&patch_args)).await {
                return Err(failure);
            }
        }
        return Err(git_execution_error(&stderr));
    }
    let text = String::from_utf8_lossy(&stdout).into_owned();
    Ok(FilePatch {
        binary: false,
        text,
    })
}

// The remote patch read composes the filter check (working scopes) with the
// two diffs. Committed reviews with literal SHA endpoints and no filter
// check ride one invocation; empty-tree bases need their tree hash first.
async fn review_patch_remote(
    target: &RemoteTarget,
    base: String,
    head_ref: String,
    committed_only: bool,
    reversed: bool,
    file: String,
    empty_tree_base: bool,
) -> Result<FilePatch, CommandError> {
    review_patch_remote_with(
        &crate::git::process_spawner(),
        target,
        base,
        head_ref,
        committed_only,
        reversed,
        file,
        empty_tree_base,
    )
    .await
}

async fn review_patch_remote_with(
    spawner: &crate::git::Spawner,
    target: &RemoteTarget,
    base: String,
    head_ref: String,
    committed_only: bool,
    reversed: bool,
    file: String,
    empty_tree_base: bool,
) -> Result<FilePatch, CommandError> {
    let mut first: Vec<BatchFragment> = Vec::new();
    let base_slot = if empty_tree_base {
        let slot = first.len();
        first.push(batch_fragment(vec![
            "hash-object".into(),
            "-t".into(),
            "tree".into(),
            "--stdin".into(),
        ]));
        Some(slot)
    } else if literal_sha(&base) {
        None
    } else {
        let slot = first.len();
        first.push(batch_fragment(vec![
            "rev-parse".into(),
            "--verify".into(),
            "--quiet".into(),
            format!("{base}^{{commit}}"),
        ]));
        Some(slot)
    };
    let head_slot = if literal_sha(&head_ref) {
        None
    } else {
        let slot = first.len();
        first.push(batch_fragment(vec![
            "rev-parse".into(),
            "--verify".into(),
            "--quiet".into(),
            format!("{head_ref}^{{commit}}"),
        ]));
        Some(slot)
    };
    let filters_slot = if committed_only {
        None
    } else {
        let slot = first.len();
        first.push(batch_fragment(vec![
            "config".into(),
            "--null".into(),
            "--get-regexp".into(),
            r"^filter\..*\.(clean|process)$".into(),
        ]));
        Some(slot)
    };
    let (filter_overrides, base_sha) = if first.is_empty() {
        (Vec::new(), String::new())
    } else {
        let first_batch = run_remote_batch_with(spawner, target, &first).await?;
        // A missing endpoint must still fail as unresolvable_ref, base first
        // exactly like the local resolution order.
        if let (Some(slot), false) = (base_slot, empty_tree_base) {
            fragment_sha(&first_batch, slot, &base)?;
        }
        if let Some(slot) = head_slot {
            fragment_sha(&first_batch, slot, &head_ref)?;
        }
        let filter_overrides = if !committed_only {
            // Exit 1 means no configured filters, mirroring the local read.
            let filters: Vec<String> = match filters_slot {
                Some(slot) => match first_batch.code(slot) {
                    1 => Vec::new(),
                    0 => parse_configured_filter_names(&first_batch.fragments[slot].stdout)?,
                    _ => return Err(git_execution_error(&first_batch.stderr)),
                },
                None => Vec::new(),
            };
            let overrides = filter_override_args(&filters)?;
            if !filters.is_empty() {
                let mut payload = Vec::with_capacity(file.len() + 1);
                payload.extend_from_slice(file.as_bytes());
                payload.push(0);
                let (exit_code, stdout, stderr) = run_remote_git_with_stdin_with(
                    spawner,
                    target,
                    &[
                        "check-attr".into(),
                        "-z".into(),
                        "--stdin".into(),
                        "filter".into(),
                    ],
                    payload,
                )
                .await?;
                if exit_code != 0 {
                    return Err(git_execution_error(&stderr));
                }
                ensure_no_applicable_filters(&stdout, 1, &filters)?;
            }
            overrides
        } else {
            Vec::new()
        };
        let base_sha = if empty_tree_base {
            let fragment = first_batch.ok(base_slot.unwrap())?;
            let sha = String::from_utf8_lossy(&fragment.stdout).trim().to_string();
            if sha.is_empty() {
                return Err(CommandError::new(
                    "git_output_malformed",
                    "Git returned no empty-tree hash.",
                ));
            }
            sha
        } else {
            String::new()
        };
        (filter_overrides, base_sha)
    };
    let range = if committed_only {
        if empty_tree_base {
            format!("{base_sha}..{head_ref}")
        } else {
            format!("{base}...{head_ref}")
        }
    } else {
        base
    };
    let mut num_args = filter_overrides.clone();
    num_args.extend([
        "diff".into(),
        "--no-ext-diff".into(),
        "--no-textconv".into(),
        "--numstat".into(),
        "-z".into(),
    ]);
    if reversed {
        num_args.push("-R".into());
    }
    num_args.extend([range.clone(), "--".into(), format!(":(literal){file}")]);
    let mut patch_args = filter_overrides;
    patch_args.extend([
        "diff".into(),
        "--no-ext-diff".into(),
        "--no-textconv".into(),
        "--no-color".into(),
        "-U3".into(),
    ]);
    if reversed {
        patch_args.push("-R".into());
    }
    patch_args.extend([range, "--".into(), format!(":(literal){file}")]);
    let second = run_remote_batch_with(
        spawner,
        target,
        &[batch_fragment(num_args), batch_fragment(patch_args)],
    )
    .await?;
    let num_fragment = second.ok(0)?;
    let (_, _, binary) = parse_numstat(&num_fragment.stdout)?;
    if binary {
        return Ok(FilePatch {
            binary: true,
            text: String::new(),
        });
    }
    let patch_fragment = second.ok(1)?;
    let text = String::from_utf8_lossy(&patch_fragment.stdout).into_owned();
    Ok(FilePatch {
        binary: false,
        text,
    })
}

// Git's binary heuristic: a NUL in the leading bytes marks binary content.
fn content_is_binary(bytes: &[u8]) -> bool {
    bytes.iter().take(8000).any(|&byte| byte == 0)
}

// The blob at `<rev>:<file>`, or empty when the file does not exist at that
// revision (a file deleted on this side has no content to show). Resolving
// through ls-tree keeps absence a plain empty result instead of a parsed
// error diagnostic, and the blob SHA means cat-file never sees a combined
// `rev:path` name.
async fn read_committed_file(
    root: &Path,
    rev: &str,
    file: &str,
) -> Result<Vec<u8>, CommandError> {
    let (exit_code, stdout, stderr) = run_git(root, &["ls-tree", "-z", rev, "--", file]).await?;
    if exit_code != 0 {
        if let Some(failure) = partial_clone_tree_failure(root, rev, file).await {
            return Err(failure);
        }
        return Err(git_execution_error(&stderr));
    }
    let entry = stdout.split(|&byte| byte == 0).next().unwrap_or(&[]);
    let meta = match entry.iter().position(|&byte| byte == b'\t') {
        Some(position) => &entry[..position],
        None => &[],
    };
    let fields = std::str::from_utf8(meta)
        .map_err(|_| CommandError::new("git_output_malformed", "Git returned invalid tree data."))?
        .split_whitespace()
        .collect::<Vec<_>>();
    let sha = match fields.as_slice() {
        [_, "blob", sha] => *sha,
        _ => return Ok(Vec::new()),
    };
    let (exit_code, stdout, stderr) = run_git(root, &["cat-file", "blob", sha]).await?;
    if exit_code != 0 {
        if let Some(failure) = partial_clone_blob_failure(root, sha).await {
            return Err(failure);
        }
        return Err(git_execution_error(&stderr));
    }
    Ok(stdout)
}

// The merge base of two revs, or None when they share no history. Three-dot
// committed ranges diff from this point, and with no merge base Git diffs
// against the empty tree.
async fn merge_base_or_none(
    root: &Path,
    left: &str,
    right: &str,
) -> Result<Option<String>, CommandError> {
    let (exit_code, stdout, _) = run_git(root, &["merge-base", left, right]).await?;
    if exit_code != 0 {
        return Ok(None);
    }
    let sha = std::str::from_utf8(&stdout)
        .map_err(|_| CommandError::new("git_output_malformed", "Git returned invalid ref data."))?
        .trim()
        .to_string();
    Ok(if sha.is_empty() { None } else { Some(sha) })
}

// The remote twin of the local merge-base probe, through the injected
// spawner: None when the revs share no history.
async fn merge_base_or_none_remote_with(
    spawner: &crate::git::Spawner,
    target: &RemoteTarget,
    left: &str,
    right: &str,
) -> Result<Option<String>, CommandError> {
    let batch = run_remote_batch_with(
        spawner,
        target,
        &[batch_fragment(vec![
            "merge-base".into(),
            left.to_string(),
            right.to_string(),
        ])],
    )
    .await?;
    if batch.code(0) != 0 {
        return Ok(None);
    }
    let sha = String::from_utf8_lossy(&batch.fragments[0].stdout).trim().to_string();
    Ok(if sha.is_empty() { None } else { Some(sha) })
}

// The remote twin of the ls-tree-then-cat-file read: the blob SHA comes
// from ls-tree's output so no assembled `rev:path` name reaches Git.
async fn read_committed_file_remote_with(
    spawner: &crate::git::Spawner,
    target: &RemoteTarget,
    rev: &str,
    file: &str,
) -> Result<Vec<u8>, CommandError> {
    let listed = run_remote_batch_with(
        spawner,
        target,
        &[batch_fragment(vec![
            "ls-tree".into(),
            "-z".into(),
            rev.to_string(),
            "--".into(),
            file.to_string(),
        ])],
    )
    .await?;
    let fragment = listed.ok(0)?;
    let entry = fragment.stdout.split(|&byte| byte == 0).next().unwrap_or(&[]);
    let meta = match entry.iter().position(|&byte| byte == b'\t') {
        Some(position) => &entry[..position],
        None => &[],
    };
    let fields = std::str::from_utf8(meta)
        .map_err(|_| CommandError::new("git_output_malformed", "Git returned invalid tree data."))?
        .split_whitespace()
        .collect::<Vec<_>>();
    let sha = match fields.as_slice() {
        [_, "blob", sha] => *sha,
        _ => return Ok(Vec::new()),
    };
    let loaded = run_remote_batch_with(
        spawner,
        target,
        &[batch_fragment(vec![
            "cat-file".into(),
            "blob".into(),
            sha.to_string(),
        ])],
    )
    .await?;
    Ok(loaded.ok(0)?.stdout.clone())
}

// The file content the displayed patch's new side points at: the checked-out
// worktree file for working-changes scopes, otherwise the blob at the target
// (or, reversed, at the base, resolved through the merge base for three-dot
// committed ranges). Empty content means "no file on this side", not an
// error.
pub(crate) async fn review_file_content(
    pool: &SqlitePool,
    path: String,
    repo_path: Option<String>,
    base: String,
    head_ref: Option<String>,
    committed_only: bool,
    reversed: bool,
    file: String,
    untracked: bool,
) -> Result<FileContent, CommandError> {
    let bytes = resolve_review_file_bytes(
        pool,
        path,
        repo_path,
        base,
        head_ref,
        committed_only,
        reversed,
        file,
        untracked,
    )
    .await?;
    if content_is_binary(&bytes) {
        return Ok(FileContent {
            binary: true,
            text: String::new(),
        });
    }
    let text = String::from_utf8_lossy(&bytes).into_owned();
    Ok(FileContent {
        binary: false,
        text,
    })
}

// The same new-side resolution as review_file_content, but returning the raw
// bytes: renderable assets (images) need them without the binary check or
// UTF-8 decode. Empty bytes mean "no file on this side", not an error.
pub(crate) async fn review_file_bytes(
    pool: &SqlitePool,
    path: String,
    repo_path: Option<String>,
    base: String,
    head_ref: Option<String>,
    committed_only: bool,
    reversed: bool,
    file: String,
    untracked: bool,
) -> Result<Vec<u8>, CommandError> {
    resolve_review_file_bytes(
        pool,
        path,
        repo_path,
        base,
        head_ref,
        committed_only,
        reversed,
        file,
        untracked,
    )
    .await
}

async fn resolve_review_file_bytes(
    pool: &SqlitePool,
    path: String,
    repo_path: Option<String>,
    base: String,
    head_ref: Option<String>,
    committed_only: bool,
    reversed: bool,
    file: String,
    untracked: bool,
) -> Result<Vec<u8>, CommandError> {
    validate_ref(&base, "base")?;
    let head_ref = effective_head_ref(head_ref);
    validate_ref(&head_ref, "head_ref")?;
    validate_scope_combination(&base, &head_ref, committed_only)?;
    validate_untracked_combination(untracked, committed_only, reversed)?;
    match read_worktree_target(pool, repo_path.as_deref().unwrap_or(&path), &path).await? {
        ReadTarget::Local(path) => {
            validate_file(&file)?;
            resolve_review_file_bytes_local(path, base, head_ref, committed_only, reversed, file, untracked)
                .await
        }
        ReadTarget::Remote(target) => {
            validate_posix_file(&file)?;
            resolve_review_file_bytes_remote(
                &target, base, head_ref, committed_only, reversed, file, untracked,
            )
            .await
        }
    }
}

fn ls_files_lists_path(stdout: &[u8], file: &str) -> bool {
    stdout
        .split(|byte| *byte == 0)
        .any(|entry| entry == file.as_bytes())
}

async fn resolve_review_file_bytes_local(
    path: std::path::PathBuf,
    base: String,
    head_ref: String,
    committed_only: bool,
    reversed: bool,
    file: String,
    untracked: bool,
) -> Result<Vec<u8>, CommandError> {
    if untracked {
        return capture_untracked_file(&path, &file).await;
    }
    if reversed {
        if base == "empty-tree" {
            return Ok(Vec::new());
        }
        if committed_only {
            return match merge_base_or_none(&path, &base, &head_ref).await? {
                Some(merge_base) => Ok(read_committed_file(&path, &merge_base, &file).await?),
                None => Ok(Vec::new()),
            };
        }
        return Ok(read_committed_file(&path, &base, &file).await?);
    }
    if !committed_only {
        // The only review read that touches the filesystem without Git doing
        // the walking: pin the root to a real worktree and confirm the path
        // is tracked in the index before opening disk, so staged deletions
        // render empty while gitignored files are never probed or read.
        ensure_work_tree(&path).await?;
        let pathspec = format!(":(literal){file}");
        let (exit_code, stdout, stderr) =
            run_git(&path, &["ls-files", "-z", "--", &pathspec]).await?;
        if exit_code != 0 {
            return Err(git_execution_error(&stderr));
        }
        if !ls_files_lists_path(&stdout, &file) {
            return Ok(Vec::new());
        }
        let dir = Dir::open_ambient_dir(&path, ambient_authority()).map_err(|_| {
            CommandError::new("invalid_path", "The worktree folder could not be opened.")
        })?;
        // Walk every component from the worktree root so neither intermediate
        // directory symlinks (including in-worktree aliases) nor a final
        // symlink can bypass the tracked-index gate.
        let mut prefix = std::path::PathBuf::new();
        for component in Path::new(&file).components() {
            let std::path::Component::Normal(part) = component else {
                return Err(CommandError::new(
                    "invalid_path",
                    "The selected file could not be opened.",
                ));
            };
            prefix.push(part);
            match dir.symlink_metadata(&prefix) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() {
                        return Err(CommandError::new(
                            "invalid_path",
                            "The selected file could not be opened.",
                        ));
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(Vec::new());
                }
                Err(_) => {
                    return Err(CommandError::new(
                        "invalid_path",
                        "The selected file could not be opened.",
                    ));
                }
            }
        }
        let canonical_root = path.canonicalize().map_err(|_| {
            CommandError::new("invalid_path", "The worktree folder could not be resolved.")
        })?;
        let resolved = match canonical_root.join(&prefix).canonicalize() {
            Ok(resolved) => resolved,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Vec::new());
            }
            Err(_) => {
                return Err(CommandError::new(
                    "invalid_path",
                    "The selected file could not be opened.",
                ));
            }
        };
        let Ok(relative) = resolved.strip_prefix(&canonical_root) else {
            return Err(CommandError::new(
                "invalid_path",
                "The selected file could not be opened.",
            ));
        };
        if has_git_dir_segment(relative) {
            return Err(CommandError::new(
                "invalid_path",
                "The selected file could not be opened.",
            ));
        }
        return match open_bounded_file(&path, &file)? {
            BoundedRead::File(bytes) => Ok(bytes),
            BoundedRead::Missing => Ok(Vec::new()),
        };
    }
    Ok(read_committed_file(&path, &head_ref, &file).await?)
}

// The remote new side: committed and reversed scopes read pure Git
// (merge-base plus ls-tree and cat-file); working-changes and untracked
// content ride the bounded read command with the worktree pinned first,
// mirroring the local cap-std reads. Raw bytes return untouched, so the
// byte path serves images; the NUL binary check stays caller-side on the
// text path exactly as locally.
async fn resolve_review_file_bytes_remote(
    target: &RemoteTarget,
    base: String,
    head_ref: String,
    committed_only: bool,
    reversed: bool,
    file: String,
    untracked: bool,
) -> Result<Vec<u8>, CommandError> {
    resolve_review_file_bytes_remote_with(
        &crate::git::process_spawner(),
        target,
        base,
        head_ref,
        committed_only,
        reversed,
        file,
        untracked,
    )
    .await
}

async fn resolve_review_file_bytes_remote_with(
    spawner: &crate::git::Spawner,
    target: &RemoteTarget,
    base: String,
    head_ref: String,
    committed_only: bool,
    reversed: bool,
    file: String,
    untracked: bool,
) -> Result<Vec<u8>, CommandError> {
    if untracked {
        let listed = run_remote_batch_with(
            spawner,
            target,
            &[batch_fragment(vec![
                "ls-files".into(),
                "--others".into(),
                "--exclude-standard".into(),
                "-z".into(),
                "--".into(),
                format!(":(literal){file}"),
            ])],
        )
        .await?;
        let paths = parse_untracked_paths(&listed.ok(0)?.stdout)?;
        if !paths.iter().any(|path| path == &file) {
            return Err(CommandError::new(
                "invalid_path",
                "The selected file is not an untracked review file.",
            ));
        }
        return match run_remote_read_with(spawner, target, &file).await? {
            // A file that vanished between the inventory check and the read
            // fails like the local capture does.
            RemoteRead::Missing => Err(CommandError::new(
                "invalid_path",
                "The selected file could not be opened.",
            )),
            RemoteRead::File(bytes) => Ok(bytes),
        };
    }
    if !committed_only && !reversed {
        // Batch the worktree probe and tracked-index check into one SSH
        // invocation before reading from disk on the host.
        let batch = run_remote_batch_with(
            spawner,
            target,
            &[
                batch_fragment(vec![
                    "rev-parse".into(),
                    "--is-inside-work-tree".into(),
                ]),
                batch_fragment(vec![
                    "ls-files".into(),
                    "-z".into(),
                    "--".into(),
                    format!(":(literal){file}"),
                ]),
            ],
        )
        .await?;
        classify_work_tree_probe(batch.code(0), &batch.fragments[0].stdout, &batch.stderr)?;
        let listed = batch.ok(1)?;
        if !ls_files_lists_path(&listed.stdout, &file) {
            return Ok(Vec::new());
        }
        return match run_remote_read_with(spawner, target, &file).await? {
            // Absence is empty content ("no file on this side"), never an
            // error.
            RemoteRead::Missing => Ok(Vec::new()),
            RemoteRead::File(bytes) => Ok(bytes),
        };
    }
    if reversed {
        if base == "empty-tree" {
            return Ok(Vec::new());
        }
        if committed_only {
            return match merge_base_or_none_remote_with(spawner, target, &base, &head_ref).await? {
                Some(merge_base) => {
                    read_committed_file_remote_with(spawner, target, &merge_base, &file).await
                }
                None => Ok(Vec::new()),
            };
        }
        return read_committed_file_remote_with(spawner, target, &base, &file).await;
    }
    read_committed_file_remote_with(spawner, target, &head_ref, &file).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::read_bounded;
    use crate::git::batch_fake_spawner;
    use crate::git::batch_fake_spawner_with_per_invocation_stderr;
    use crate::git::batch_fake_spawner_with_stderr;
    use crate::git::hybrid_fake_spawner;
    use crate::git::spawn_counted;
    use crate::testutil::{seed_repo, test_git, test_path, test_pool, test_repo, test_rev_parse};
    #[cfg(unix)]
    use std::path::PathBuf;
    use std::process::Command as StdCommand;
    use tokio::time::Duration;

    #[test]
    fn review_index_arguments_disable_repository_diff_helpers() {
        assert_eq!(
            review_index_args("--name-status", "base", false),
            [
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--no-color",
                "--name-status",
                "-z",
                "base",
                "--"
            ]
        );
        assert_eq!(
            review_index_args("--numstat", "base...HEAD", true),
            [
                "diff",
                "-R",
                "--no-ext-diff",
                "--no-textconv",
                "--no-color",
                "--numstat",
                "-z",
                "base...HEAD",
                "--"
            ]
        );
    }
    #[tokio::test]
    async fn branch_tag_collision_uses_full_refs_for_review_data() {
        let repo = test_repo("branch-tag-collision");
        let pool = test_pool().await;
        let repo_path = repo.to_str().unwrap().to_string();
        test_git(&repo, &["branch", "-M", "main"]);
        test_git(&repo, &["tag", "main", "HEAD"]);
        test_git(
            &repo,
            &["update-ref", "refs/remotes/origin/feature", "HEAD"],
        );
        test_git(&repo, &["update-ref", "refs/notes/review", "HEAD"]);
        std::fs::write(repo.join("main-only.txt"), "main\n").unwrap();
        test_git(&repo, &["add", "main-only.txt"]);
        test_git(&repo, &["commit", "--quiet", "-m", "main change"]);
        test_git(&repo, &["checkout", "--quiet", "-b", "feature"]);
        std::fs::write(repo.join("feature-only.txt"), "feature\n").unwrap();
        test_git(&repo, &["add", "feature-only.txt"]);
        test_git(&repo, &["commit", "--quiet", "-m", "feature change"]);

        let inventory = refs_inventory(
            &pool,
            repo.to_str().unwrap().into(),
            Some("refs/heads/feature".into()),
            None,
        )
        .await
        .unwrap();
        assert!(inventory.heads.contains(&"refs/heads/main".into()));
        assert!(inventory.heads.contains(&"refs/heads/feature".into()));
        assert!(inventory.tags.contains(&"refs/tags/main".into()));
        assert!(inventory
            .remotes
            .contains(&"refs/remotes/origin/feature".into()));
        assert!(!inventory
            .heads
            .iter()
            .any(|reference| reference == "refs/notes/review"));

        let ref_context = refs_inventory(&pool, repo.to_str().unwrap().into(), None, None)
            .await
            .unwrap();
        assert_eq!(ref_context.default_base.as_deref(), Some("refs/heads/main"));

        let main_head = StdCommand::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["rev-parse", "refs/heads/main"])
            .output()
            .unwrap();
        assert!(main_head.status.success());
        assert_eq!(
            inventory.default_base.as_deref(),
            Some(String::from_utf8_lossy(&main_head.stdout).trim())
        );

        let review = review_changes(
            &pool,
            &repo_path,
            repo.to_str().unwrap().into(),
            "refs/heads/main".into(),
            Some("refs/heads/feature".into()),
            true,
            false,
        )
        .await
        .unwrap();
        assert_eq!(review.files.len(), 1);
        assert_eq!(review.files[0].path, "feature-only.txt");
        assert_eq!(
            review.base_sha,
            main_head
                .stdout
                .iter()
                .map(|byte| *byte as char)
                .collect::<String>()
                .trim()
        );
        assert_eq!(
            review.target_sha,
            String::from_utf8_lossy(&{
                let output = StdCommand::new("git")
                    .arg("-C")
                    .arg(&repo)
                    .args(["rev-parse", "HEAD"])
                    .output()
                    .unwrap();
                output.stdout
            })
            .trim()
        );
        let patch = review_patch(
            &pool,
            repo.to_str().unwrap().into(),
            None,
            "refs/heads/main".into(),
            Some("refs/heads/feature".into()),
            true,
            false,
            "feature-only.txt".into(),
            false,
        )
        .await
        .unwrap();
        assert!(patch.text.contains("+feature"));
        assert!(!patch.text.contains("main-only"));

        std::fs::remove_dir_all(repo).unwrap();
    }
    #[tokio::test]
    async fn tracked_review_does_not_refresh_index() {
        let repo = test_repo("index-refresh");
        let pool = test_pool().await;
        let index = repo.join(".git/index");
        let before = std::fs::read(&index).unwrap();
        let tracked = std::fs::OpenOptions::new()
            .write(true)
            .open(repo.join("tracked.txt"))
            .unwrap();
        tracked
            .set_times(
                std::fs::FileTimes::new()
                    .set_modified(std::time::SystemTime::now() - Duration::from_secs(60)),
            )
            .unwrap();
        drop(tracked);

        review_changes(
            &pool,
            &repo.to_str().unwrap().to_string(),
            repo.to_str().unwrap().into(),
            "HEAD".into(),
            None,
            false,
            false,
        )
        .await
        .unwrap();

        assert_eq!(std::fs::read(&index).unwrap(), before);
        std::fs::remove_dir_all(repo).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn tracked_review_does_not_lazy_fetch_missing_objects() {
        use std::os::unix::fs::PermissionsExt;

        const CHILD_ENV: &str = "WORKTREEVIEW_NO_LAZY_FETCH_CHILD";
        const REPO_ENV: &str = "WORKTREEVIEW_NO_LAZY_FETCH_REPO";
        const BASE_ENV: &str = "WORKTREEVIEW_NO_LAZY_FETCH_BASE";
        const MARKER_ENV: &str = "WORKTREEVIEW_NO_LAZY_FETCH_MARKER";

        if std::env::var_os(CHILD_ENV).is_some() {
            let repo = PathBuf::from(std::env::var_os(REPO_ENV).unwrap());
            let base = std::env::var(BASE_ENV).unwrap();
            let marker = PathBuf::from(std::env::var_os(MARKER_ENV).unwrap());
            let pool = test_pool().await;
            let error = review_patch(
                &pool,
                repo.to_str().unwrap().into(),
                None,
                base,
                None,
                true,
                false,
                "tracked.txt".into(),
                false,
            )
            .await
            .unwrap_err();
            assert_eq!(error.code, "git_execution");
            assert!(!marker.exists());
            return;
        }

        let source = test_repo("lazy-fetch-source");
        let base = StdCommand::new("git")
            .arg("-C")
            .arg(&source)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap();
        assert!(base.status.success());
        let base = String::from_utf8(base.stdout).unwrap().trim().to_string();
        std::fs::write(source.join("tracked.txt"), "changed\n").unwrap();
        test_git(&source, &["add", "tracked.txt"]);
        test_git(&source, &["commit", "--quiet", "-m", "changed"]);

        let origin = test_path("lazy-fetch-origin.git");
        let output = StdCommand::new("git")
            .args(["clone", "--quiet", "--bare", "--no-hardlinks"])
            .arg(&source)
            .arg(&origin)
            .output()
            .unwrap();
        assert!(output.status.success());
        let repo = test_path("lazy-fetch-clone");
        let output = StdCommand::new("git")
            .args(["clone", "--quiet", "--no-hardlinks"])
            .arg(&origin)
            .arg(&repo)
            .output()
            .unwrap();
        assert!(output.status.success());
        test_git(&repo, &["config", "remote.origin.promisor", "true"]);
        test_git(
            &repo,
            &["config", "remote.origin.partialclonefilter", "blob:none"],
        );

        let blob = StdCommand::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["rev-parse", &format!("{base}:tracked.txt")])
            .output()
            .unwrap();
        assert!(blob.status.success());
        let blob = String::from_utf8(blob.stdout).unwrap().trim().to_string();
        let object = repo.join(".git/objects").join(&blob[..2]).join(&blob[2..]);
        assert!(object.exists());
        std::fs::remove_file(object).unwrap();

        let marker = repo.join("lazy-fetch-ran");
        let helper = repo.join("upload-pack.sh");
        std::fs::write(
            &helper,
            format!("#!/bin/sh\n: > '{}'\nexit 1\n", marker.display()),
        )
        .unwrap();
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o755)).unwrap();
        test_git(
            &repo,
            &[
                "config",
                "remote.origin.uploadpack",
                helper.to_str().unwrap(),
            ],
        );

        let probe = StdCommand::new("git")
            .args([
                "-c",
                "core.fsmonitor=false",
                "-c",
                "diff.autoRefreshIndex=false",
                "-C",
            ])
            .arg(&repo)
            .args([
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--numstat",
                "-z",
                &format!("{base}...HEAD"),
                "--",
                "tracked.txt",
            ])
            .env_remove("GIT_NO_LAZY_FETCH")
            .output()
            .unwrap();
        assert!(!probe.status.success());
        assert!(marker.exists());
        std::fs::remove_file(&marker).unwrap();

        let output = StdCommand::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "review::tests::tracked_review_does_not_lazy_fetch_missing_objects",
                "--nocapture",
            ])
            .env(CHILD_ENV, "1")
            .env(REPO_ENV, &repo)
            .env(BASE_ENV, &base)
            .env(MARKER_ENV, &marker)
            .env_remove("GIT_NO_LAZY_FETCH")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "no-lazy-fetch child failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );

        std::fs::remove_dir_all(source).unwrap();
        std::fs::remove_dir_all(origin).unwrap();
        std::fs::remove_dir_all(repo).unwrap();
    }
    #[tokio::test]
    async fn literal_sha_patch_endpoints_spawn_no_resolutions() {
        let repo = test_repo("patch-literal-endpoints");
        let pool = test_pool().await;
        std::fs::write(repo.join("tracked.txt"), "base\n").unwrap();
        test_git(&repo, &["add", "tracked.txt"]);
        test_git(&repo, &["commit", "--quiet", "-m", "base"]);
        let base_sha = test_rev_parse(&repo, "HEAD");
        std::fs::write(repo.join("tracked.txt"), "changed\n").unwrap();
        test_git(&repo, &["add", "tracked.txt"]);
        test_git(&repo, &["commit", "--quiet", "-m", "changed"]);
        let head_sha = test_rev_parse(&repo, "HEAD");

        let patch = review_patch(
            &pool,
            repo.to_str().unwrap().into(),
            None,
            base_sha.clone(),
            Some(head_sha.clone()),
            true,
            false,
            "tracked.txt".into(),
            false,
        )
        .await
        .unwrap();
        assert!(patch.text.contains("+changed"));

        // Content-addressed endpoints are validated by the diff itself:
        // only the numstat probe and the patch spawn remain.
        let (spawns, again) = spawn_counted(review_patch(
            &pool,
            repo.to_str().unwrap().into(),
            None,
            base_sha.clone(),
            Some(head_sha.clone()),
            true,
            false,
            "tracked.txt".into(),
            false,
        ))
        .await;
        assert_eq!(spawns, 2);
        assert!(again.unwrap().text.contains("+changed"));

        // A missing literal SHA fails at the diff as a Git execution error
        // rather than the symbolic-ref unresolvable_ref contract.
        let missing = review_patch(
            &pool,
            repo.to_str().unwrap().into(),
            None,
            "a".repeat(40),
            Some(head_sha),
            true,
            false,
            "tracked.txt".into(),
            false,
        )
        .await
        .unwrap_err();
        assert_eq!(missing.code, "git_execution");

        std::fs::remove_dir_all(repo).unwrap();
    }

    #[tokio::test]
    async fn untracked_patch_checks_the_selected_path_literally() {
        let pool = test_pool().await;
        let repo = test_repo("untracked-literal-pathspec");
        std::fs::write(repo.join("foo[1].txt"), "bracket\n").unwrap();

        // A glob pathspec would not match this literal name; the literal
        // pathspec must, or bracketed names would render as invalid_path.
        let bracketed = review_patch(
            &pool,
            repo.to_str().unwrap().into(),
            None,
            "HEAD".into(),
            None,
            false,
            false,
            "foo[1].txt".into(),
            true,
        )
        .await
        .unwrap();
        assert!(bracketed.text.contains("bracket"));

        // A near-miss name that the path could glob-expand to stays invalid.
        let near_miss = review_patch(
            &pool,
            repo.to_str().unwrap().into(),
            None,
            "HEAD".into(),
            None,
            false,
            false,
            "foo1.txt".into(),
            true,
        )
        .await
        .unwrap_err();
        assert_eq!(near_miss.code, "invalid_path");

        std::fs::remove_dir_all(repo).unwrap();
    }

    #[tokio::test]
    async fn untracked_patch_requires_current_git_inventory() {
        let pool = test_pool().await;
        let repo = test_repo("untracked-inventory");
        std::fs::write(repo.join(".gitignore"), "ignored.txt\n").unwrap();
        std::fs::write(repo.join("ignored.txt"), "ignored\n").unwrap();
        std::fs::write(repo.join("new.txt"), "new\n").unwrap();
        std::fs::write(repo.join("binary.bin"), [b'a', 0, b'b']).unwrap();

        let patch = review_patch(
            &pool,
            repo.to_str().unwrap().into(),
            None,
            "HEAD".into(),
            None,
            false,
            false,
            "new.txt".into(),
            true,
        )
        .await
        .unwrap();
        assert!(patch.text.contains("new"));

        let binary = review_patch(
            &pool,
            repo.to_str().unwrap().into(),
            None,
            "HEAD".into(),
            None,
            false,
            false,
            "binary.bin".into(),
            true,
        )
        .await
        .unwrap();
        assert!(binary.binary);
        assert!(binary.text.is_empty());

        let ignored = review_patch(
            &pool,
            repo.to_str().unwrap().into(),
            None,
            "HEAD".into(),
            None,
            false,
            false,
            "ignored.txt".into(),
            true,
        )
        .await
        .unwrap_err();
        assert_eq!(ignored.code, "invalid_path");

        let arbitrary = test_path("arbitrary-root");
        std::fs::create_dir(&arbitrary).unwrap();
        std::fs::write(arbitrary.join("new.txt"), "new\n").unwrap();
        let error = review_patch(
            &pool,
            arbitrary.to_str().unwrap().into(),
            None,
            "HEAD".into(),
            None,
            false,
            false,
            "new.txt".into(),
            true,
        )
        .await
        .unwrap_err();
        assert_eq!(error.code, "unresolvable_ref");

        std::fs::remove_dir_all(repo).unwrap();
        std::fs::remove_dir_all(arbitrary).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn opened_untracked_files_remain_inside_the_root() {
        use std::os::unix::fs::symlink;

        let root = test_path("symlink-root");
        let outside = test_path("symlink-outside");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("file.txt"), "outside\n").unwrap();
        symlink(&outside, root.join("escape")).unwrap();
        symlink(outside.join("file.txt"), root.join("final-link")).unwrap();
        std::fs::create_dir(root.join("inside-dir")).unwrap();
        std::fs::write(root.join("inside-dir/file.txt"), "contained\n").unwrap();
        symlink("inside-dir", root.join("inside-link")).unwrap();
        let root = root.canonicalize().unwrap();

        assert!(open_untracked_file(&root, "escape/file.txt").is_err());
        assert!(open_untracked_file(&root, "final-link").is_err());
        std::fs::write(root.join("inside.txt"), "inside\n").unwrap();
        assert_eq!(
            open_untracked_file(&root, "inside.txt").unwrap(),
            b"inside\n"
        );
        assert_eq!(
            open_untracked_file(&root, "inside-link/file.txt").unwrap(),
            b"contained\n"
        );

        std::fs::remove_dir_all(root).unwrap();
        std::fs::remove_dir_all(outside).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn inventory_to_open_replacements_remain_contained() {
        use std::os::unix::fs::symlink;

        let repo = test_repo("replacement-containment");
        let outside = test_path("replacement-outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("file.txt"), "outside\n").unwrap();

        let descendant = repo.join("nested");
        std::fs::create_dir(&descendant).unwrap();
        std::fs::write(descendant.join("file.txt"), "inside\n").unwrap();
        let error = capture_untracked_file_before_open(&repo, "nested/file.txt", || {
            std::fs::remove_dir_all(&descendant).unwrap();
            symlink(&outside, &descendant).unwrap();
        })
        .await
        .unwrap_err();
        assert_eq!(error.code, "invalid_path");

        std::fs::write(repo.join("final.txt"), "inside\n").unwrap();
        let final_path = repo.join("final.txt");
        let outside_file = outside.join("file.txt");
        let error = capture_untracked_file_before_open(&repo, "final.txt", || {
            std::fs::remove_file(&final_path).unwrap();
            symlink(&outside_file, &final_path).unwrap();
        })
        .await
        .unwrap_err();
        assert_eq!(error.code, "invalid_path");

        std::fs::remove_dir_all(repo).unwrap();
        std::fs::remove_dir_all(outside).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn inventory_to_open_fifo_replacement_fails_promptly() {
        const CHILD_ENV: &str = "WORKTREEVIEW_FIFO_REPLACEMENT_CHILD";
        const REPO_ENV: &str = "WORKTREEVIEW_FIFO_REPLACEMENT_REPO";

        if std::env::var_os(CHILD_ENV).is_some() {
            let repo = PathBuf::from(std::env::var_os(REPO_ENV).unwrap());
            let fifo = repo.join("fifo.txt");
            let error = capture_untracked_file_before_open(&repo, "fifo.txt", || {
                std::fs::remove_file(&fifo).unwrap();
                let status = StdCommand::new("mkfifo").arg(&fifo).status().unwrap();
                assert!(status.success());
            })
            .await
            .unwrap_err();
            assert_eq!(error.code, "invalid_path");
            return;
        }

        let repo = test_repo("fifo-replacement");
        std::fs::write(repo.join("fifo.txt"), "regular\n").unwrap();
        let mut child = StdCommand::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "review::tests::inventory_to_open_fifo_replacement_fails_promptly",
                "--nocapture",
            ])
            .env(CHILD_ENV, "1")
            .env(REPO_ENV, &repo)
            .spawn()
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if std::time::Instant::now() >= deadline {
                child.kill().unwrap();
                let _ = child.wait();
                panic!("opening a FIFO replacement blocked");
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        assert!(status.success());

        std::fs::remove_dir_all(repo).unwrap();
    }

    #[tokio::test]
    async fn inventory_to_open_special_and_missing_files_fail_closed() {
        let repo = test_repo("special-and-missing");
        let special = repo.join("special.txt");
        std::fs::write(&special, "regular\n").unwrap();
        let error = capture_untracked_file_before_open(&repo, "special.txt", || {
            std::fs::remove_file(&special).unwrap();
            std::fs::create_dir(&special).unwrap();
        })
        .await
        .unwrap_err();
        assert_eq!(error.code, "invalid_path");

        let missing = repo.join("missing.txt");
        std::fs::write(&missing, "regular\n").unwrap();
        let error = capture_untracked_file_before_open(&repo, "missing.txt", || {
            std::fs::remove_file(&missing).unwrap();
        })
        .await
        .unwrap_err();
        assert_eq!(error.code, "invalid_path");

        std::fs::remove_dir_all(repo).unwrap();
    }

    #[tokio::test]
    async fn bounded_output_accepts_ceiling_and_rejects_overflow() {
        use std::io::Cursor;
        assert_eq!(
            read_bounded(Cursor::new(vec![0; MAX_OUTPUT]))
                .await
                .unwrap()
                .len(),
            MAX_OUTPUT
        );
        assert_eq!(
            read_bounded(Cursor::new(vec![0; MAX_OUTPUT + 1]))
                .await
                .unwrap_err()
                .code,
            "git_output_too_large"
        );

        let root = test_path("bounded-input");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("exact"), vec![0; MAX_OUTPUT]).unwrap();
        std::fs::write(root.join("overflow"), vec![0; MAX_OUTPUT + 1]).unwrap();
        assert_eq!(
            open_untracked_file(&root, "exact").unwrap().len(),
            MAX_OUTPUT
        );
        assert_eq!(
            open_untracked_file(&root, "overflow").unwrap_err().code,
            "git_output_too_large"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn list_commits_pages_bounded_histories() {
        let repo = test_repo("commit-paging");
        let pool = test_pool().await;
        let repo_path = repo.to_str().unwrap().to_string();
        for index in 0..104 {
            std::fs::write(repo.join("tracked.txt"), format!("change {index}\n")).unwrap();
            test_git(&repo, &["add", "tracked.txt"]);
            let message = format!("commit {index}");
            test_git(&repo, &["commit", "--quiet", "-m", &message]);
        }
        let head_sha = test_rev_parse(&repo, "HEAD");

        let first = commit_page(&pool, &repo_path, repo_path.clone(), None, None, None, None)
            .await
            .unwrap();
        assert_eq!(first.commits.len(), 100);
        assert!(first.has_more);
        assert_eq!(first.commits[0].sha, head_sha);

        let second = commit_page(
            &pool,
            &repo_path,
            repo_path.clone(),
            None,
            None,
            Some(100),
            None,
        )
        .await
        .unwrap();
        assert_eq!(second.commits.len(), 5);
        assert!(!second.has_more);
        assert!(!second
            .commits
            .iter()
            .any(|commit| first.commits.iter().any(|page| page.sha == commit.sha)));

        let capped = commit_page(
            &pool,
            &repo_path,
            repo_path.clone(),
            None,
            None,
            None,
            Some(1000),
        )
        .await
        .unwrap();
        assert_eq!(capped.commits.len(), 100);
        assert!(capped.has_more);

        let window = commit_page(
            &pool,
            &repo_path,
            repo_path.clone(),
            None,
            None,
            Some(2),
            Some(3),
        )
        .await
        .unwrap();
        assert_eq!(window.commits.len(), 3);
        assert_eq!(window.commits[0].sha, first.commits[2].sha);
        assert!(window.has_more);

        let exhausted = commit_page(
            &pool,
            &repo_path,
            repo_path.clone(),
            None,
            None,
            Some(200),
            None,
        )
        .await
        .unwrap();
        assert!(exhausted.commits.is_empty());
        assert!(!exhausted.has_more);

        let unresolvable = commit_page(
            &pool,
            &repo_path,
            repo_path.clone(),
            Some("refs/heads/missing".into()),
            None,
            None,
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(unresolvable.code, "unresolvable_ref");

        std::fs::remove_dir_all(repo).unwrap();
    }

    #[tokio::test]
    async fn list_commits_marks_default_base_ancestry() {
        let repo = test_repo("commit-ancestry");
        let pool = test_pool().await;
        let repo_path = repo.to_str().unwrap().to_string();
        test_git(&repo, &["branch", "-M", "main"]);
        let initial_sha = test_rev_parse(&repo, "HEAD");
        std::fs::write(repo.join("main-only.txt"), "main\n").unwrap();
        test_git(&repo, &["add", "main-only.txt"]);
        test_git(&repo, &["commit", "--quiet", "-m", "main change"]);
        test_git(&repo, &["checkout", "--quiet", "-b", "feature"]);
        std::fs::write(repo.join("feature-only.txt"), "feature\n").unwrap();
        test_git(&repo, &["add", "feature-only.txt"]);
        test_git(&repo, &["commit", "--quiet", "-m", "feature change"]);
        let main_sha = test_rev_parse(&repo, "refs/heads/main");
        let feature_sha = test_rev_parse(&repo, "refs/heads/feature");

        let page = commit_page(
            &pool,
            &repo_path,
            repo_path.clone(),
            Some("refs/heads/feature".into()),
            Some("refs/heads/main".into()),
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(page.commits.len(), 3);
        let marked = |sha: &str| {
            page.commits
                .iter()
                .find(|commit| commit.sha == sha)
                .unwrap()
                .default_base_ancestor
        };
        assert!(!marked(&feature_sha));
        assert!(marked(&main_sha));
        assert!(marked(&initial_sha));

        let unmarked = commit_page(
            &pool,
            &repo_path,
            repo_path.clone(),
            Some("refs/heads/feature".into()),
            None,
            None,
            None,
        )
        .await
        .unwrap();
        assert!(unmarked
            .commits
            .iter()
            .all(|commit| !commit.default_base_ancestor));

        let unresolvable_against = commit_page(
            &pool,
            &repo_path,
            repo_path.clone(),
            None,
            Some("refs/heads/missing".into()),
            None,
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(unresolvable_against.code, "unresolvable_ref");

        std::fs::remove_dir_all(repo).unwrap();
    }

    #[tokio::test]
    async fn empty_tree_base_reviews_root_commits() {
        let repo = test_repo("empty-tree-base");
        let pool = test_pool().await;
        let root_sha = test_rev_parse(&repo, "HEAD");

        let index = review_changes(
            &pool,
            &repo.to_str().unwrap().to_string(),
            repo.to_str().unwrap().into(),
            "empty-tree".into(),
            Some(root_sha.clone()),
            true,
            false,
        )
        .await
        .unwrap();
        assert_eq!(index.files.len(), 1);
        assert_eq!(index.files[0].path, "tracked.txt");
        assert_eq!(index.files[0].status, "A");
        // All-files totals are skipped: everything is added, so the numstat
        // pass would only report the repo's entire line count.
        assert_eq!(index.additions, 0);
        assert_eq!(index.deletions, 0);
        assert_eq!(
            index.base_sha,
            "4b825dc642cb6eb9a060e54bf8d69288fbee4904"
        );
        assert_eq!(index.target_sha, root_sha);

        let patch = review_patch(
            &pool,
            repo.to_str().unwrap().into(),
            None,
            "empty-tree".into(),
            Some(root_sha),
            true,
            false,
            "tracked.txt".into(),
            false,
        )
        .await
        .unwrap();
        assert!(!patch.binary);
        assert!(patch.text.contains("+original"));

        std::fs::remove_dir_all(repo).unwrap();
    }

    #[tokio::test]
    async fn merge_first_parent_base_reviews_merge_own_changes() {
        let repo = test_repo("merge-first-parent");
        let pool = test_pool().await;
        let repo_path = repo.to_str().unwrap().to_string();
        test_git(&repo, &["branch", "-M", "main"]);
        std::fs::write(repo.join("main.txt"), "main\n").unwrap();
        test_git(&repo, &["add", "main.txt"]);
        test_git(&repo, &["commit", "--quiet", "-m", "main commit"]);
        test_git(&repo, &["checkout", "--quiet", "-b", "feature"]);
        std::fs::write(repo.join("feature.txt"), "feature\n").unwrap();
        test_git(&repo, &["add", "feature.txt"]);
        test_git(&repo, &["commit", "--quiet", "-m", "feature commit"]);
        test_git(&repo, &["checkout", "--quiet", "main"]);
        test_git(
            &repo,
            &[
                "merge",
                "--no-ff",
                "--quiet",
                "-m",
                "merge feature",
                "feature",
            ],
        );
        let merge_sha = test_rev_parse(&repo, "HEAD");
        let first_parent = test_rev_parse(&repo, &format!("{merge_sha}^"));
        let second_parent = test_rev_parse(&repo, &format!("{merge_sha}^2"));
        assert_ne!(first_parent, second_parent);

        let index = review_changes(
            &pool,
            &repo_path,
            repo.to_str().unwrap().into(),
            first_parent.clone(),
            Some(merge_sha.clone()),
            true,
            false,
        )
        .await
        .unwrap();
        assert_eq!(index.files.len(), 1);
        assert_eq!(index.files[0].path, "feature.txt");
        assert_eq!(index.files[0].status, "A");
        assert_eq!(index.target_sha, merge_sha);

        let page = commit_page(
            &pool,
            &repo_path,
            repo_path.clone(),
            Some(merge_sha),
            None,
            None,
            Some(1),
        )
        .await
        .unwrap();
        assert_eq!(page.commits[0].parents, [first_parent, second_parent]);

        std::fs::remove_dir_all(repo).unwrap();
    }

    #[tokio::test]
    async fn cached_history_pages_skip_git_log_spawns() {
        let repo = test_repo("cache-hit");
        let pool = test_pool().await;
        let repo_path = repo.to_str().unwrap().to_string();
        seed_repo(&pool, &repo_path).await;
        test_git(&repo, &["branch", "-M", "main"]);
        for index in 0..3 {
            std::fs::write(repo.join("tracked.txt"), format!("change {index}\n")).unwrap();
            test_git(&repo, &["add", "tracked.txt"]);
            let message = format!("commit {index}");
            test_git(&repo, &["commit", "--quiet", "-m", &message]);
        }

        let first = commit_page(&pool, &repo_path, repo_path.clone(), None, None, None, None)
            .await
            .unwrap();
        // A symbolic ref cannot skip its resolution (it is the freshness
        // proof); the hit must skip the `git log` fetch and nothing else.
        let (spawns, second) = spawn_counted(commit_page(
            &pool,
            &repo_path,
            repo_path.clone(),
            None,
            None,
            None,
            None,
        ))
        .await;
        assert_eq!(spawns, 1);
        assert_eq!(first, second.unwrap());

        std::fs::remove_dir_all(repo).unwrap();
    }

    #[tokio::test]
    async fn literal_sha_hits_spawn_nothing() {
        let repo = test_repo("cache-literal");
        let pool = test_pool().await;
        let repo_path = repo.to_str().unwrap().to_string();
        seed_repo(&pool, &repo_path).await;
        std::fs::write(repo.join("tracked.txt"), "change\n").unwrap();
        test_git(&repo, &["add", "tracked.txt"]);
        test_git(&repo, &["commit", "--quiet", "-m", "second"]);
        let head_sha = test_rev_parse(&repo, "HEAD");

        let first = commit_page(
            &pool,
            &repo_path,
            repo_path.clone(),
            Some(head_sha.clone()),
            None,
            None,
            None,
        )
        .await
        .unwrap();
        // Content behind a SHA is immutable, so a literal-SHA hit resolves
        // nothing and spawns no git children at all.
        let (spawns, second) = spawn_counted(commit_page(
            &pool,
            &repo_path,
            repo_path.clone(),
            Some(head_sha.clone()),
            None,
            None,
            None,
        ))
        .await;
        assert_eq!(spawns, 0);
        assert_eq!(first, second.unwrap());

        std::fs::remove_dir_all(repo).unwrap();
    }

    #[tokio::test]
    async fn head_movement_refetches_history() {
        let repo = test_repo("cache-head-movement");
        let pool = test_pool().await;
        let repo_path = repo.to_str().unwrap().to_string();
        seed_repo(&pool, &repo_path).await;
        test_git(&repo, &["branch", "-M", "main"]);

        let first = commit_page(&pool, &repo_path, repo_path.clone(), None, None, None, None)
            .await
            .unwrap();
        let (warmup, _) = spawn_counted(commit_page(
            &pool,
            &repo_path,
            repo_path.clone(),
            None,
            None,
            None,
            None,
        ))
        .await;
        assert_eq!(warmup, 1);

        std::fs::write(repo.join("tracked.txt"), "newer\n").unwrap();
        test_git(&repo, &["add", "tracked.txt"]);
        test_git(&repo, &["commit", "--quiet", "-m", "newer commit"]);
        let new_head = test_rev_parse(&repo, "HEAD");

        // The moved HEAD resolves to a new key, so the open fetches again.
        let (spawns, moved) = spawn_counted(commit_page(
            &pool,
            &repo_path,
            repo_path.clone(),
            None,
            None,
            None,
            None,
        ))
        .await;
        assert_eq!(spawns, 2);
        let moved = moved.unwrap();
        assert_eq!(moved.commits[0].sha, new_head);
        assert_ne!(moved.commits[0].sha, first.commits[0].sha);

        std::fs::remove_dir_all(repo).unwrap();
    }

    #[tokio::test]
    async fn ancestry_marks_are_reused_between_identical_opens() {
        let repo = test_repo("cache-ancestry");
        let pool = test_pool().await;
        let repo_path = repo.to_str().unwrap().to_string();
        seed_repo(&pool, &repo_path).await;
        test_git(&repo, &["branch", "-M", "main"]);
        let initial_sha = test_rev_parse(&repo, "HEAD");
        std::fs::write(repo.join("main-only.txt"), "main\n").unwrap();
        test_git(&repo, &["add", "main-only.txt"]);
        test_git(&repo, &["commit", "--quiet", "-m", "main change"]);
        test_git(&repo, &["checkout", "--quiet", "-b", "feature"]);
        std::fs::write(repo.join("feature-only.txt"), "feature\n").unwrap();
        test_git(&repo, &["add", "feature-only.txt"]);
        test_git(&repo, &["commit", "--quiet", "-m", "feature change"]);
        let main_sha = test_rev_parse(&repo, "refs/heads/main");
        let feature_sha = test_rev_parse(&repo, "refs/heads/feature");
        let marked = |page: &CommitPage, sha: &str| {
            page.commits
                .iter()
                .find(|commit| commit.sha == sha)
                .unwrap()
                .default_base_ancestor
        };

        let first = commit_page(
            &pool,
            &repo_path,
            repo_path.clone(),
            Some("refs/heads/feature".into()),
            Some("refs/heads/main".into()),
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(first.commits.len(), 3);
        assert!(!marked(&first, &feature_sha));
        assert!(marked(&first, &main_sha));
        assert!(marked(&first, &initial_sha));

        // The second identical open resolves both refs but reuses the cached
        // marks: no `git log`, no `rev-list` probe.
        let (spawns, second) = spawn_counted(commit_page(
            &pool,
            &repo_path,
            repo_path.clone(),
            Some("refs/heads/feature".into()),
            Some("refs/heads/main".into()),
            None,
            None,
        ))
        .await;
        assert_eq!(spawns, 2);
        assert_eq!(first, second.unwrap());

        std::fs::remove_dir_all(repo).unwrap();
    }

    #[tokio::test]
    async fn cache_keys_share_across_working_directories() {
        let repo = test_repo("cache-cwd");
        let pool = test_pool().await;
        let repo_path = repo.to_str().unwrap().to_string();
        seed_repo(&pool, &repo_path).await;
        std::fs::create_dir(repo.join("nested")).unwrap();
        std::fs::write(repo.join("nested/file.txt"), "nested\n").unwrap();
        test_git(&repo, &["add", "nested/file.txt"]);
        test_git(&repo, &["commit", "--quiet", "-m", "nested file"]);
        let subdir = repo.join("nested").to_str().unwrap().to_string();

        let root_page = commit_page(&pool, &repo_path, repo_path.clone(), None, None, None, None)
            .await
            .unwrap();
        // Same repo key under a different git working directory: the page
        // hits, proving the cache is repo-scoped, not cwd-scoped.
        let (spawns, subdir_page) = spawn_counted(commit_page(
            &pool, &repo_path, subdir, None, None, None, None,
        ))
        .await;
        assert_eq!(spawns, 1);
        assert_eq!(root_page, subdir_page.unwrap());

        std::fs::remove_dir_all(repo).unwrap();
    }

    #[tokio::test]
    async fn pruned_surface_degrades_to_content_unavailable() {
        let repo = test_repo("retrospect-gc");
        let pool = test_pool().await;
        let repo_path = repo.to_str().unwrap().to_string();
        seed_repo(&pool, &repo_path).await;
        test_git(&repo, &["branch", "-M", "main"]);
        test_git(&repo, &["checkout", "--quiet", "-b", "feature"]);
        for index in 0..4 {
            std::fs::write(repo.join("tracked.txt"), format!("change {index}\n")).unwrap();
            test_git(&repo, &["add", "tracked.txt"]);
            let message = format!("feature commit {index}");
            test_git(&repo, &["commit", "--quiet", "-m", &message]);
        }
        let feature_sha = test_rev_parse(&repo, "refs/heads/feature");

        // Opening page 1 caches it under the recorded head.
        let first = commit_page(
            &pool,
            &repo_path,
            repo_path.clone(),
            Some("refs/heads/feature".into()),
            None,
            None,
            Some(2),
        )
        .await
        .unwrap();
        assert_eq!(first.commits.len(), 2);

        test_git(&repo, &["checkout", "--quiet", "main"]);
        test_git(&repo, &["branch", "-D", "feature"]);

        // Reflog expiry plus prune make the recorded head unresolvable, the
        // proposal's accepted-debt degradation point.
        test_git(&repo, &["reflog", "expire", "--expire=now", "--all"]);
        test_git(&repo, &["gc", "--prune=now"]);

        // The cached page still renders with no git at all.
        let (spawns, cached) = spawn_counted(commit_page(
            &pool,
            &repo_path,
            repo_path.clone(),
            Some(feature_sha.clone()),
            None,
            None,
            Some(2),
        ))
        .await;
        assert_eq!(spawns, 0);
        assert_eq!(cached.unwrap(), first);

        // A deeper uncached page by the same SHA degrades to
        // content_unavailable instead of unresolvable_ref.
        let degraded = commit_page(
            &pool,
            &repo_path,
            repo_path.clone(),
            Some(feature_sha),
            None,
            Some(2),
            Some(2),
        )
        .await
        .unwrap_err();
        assert_eq!(degraded.code, "content_unavailable");

        // A symbolic start ref that fails keeps unresolvable_ref: a missing
        // ref is not "content gone".
        let symbolic = commit_page(
            &pool,
            &repo_path,
            repo_path.clone(),
            Some("refs/heads/feature".into()),
            None,
            None,
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(symbolic.code, "unresolvable_ref");

        std::fs::remove_dir_all(repo).unwrap();
    }

    #[tokio::test]
    async fn review_file_content_follows_the_patch_new_side() {
        let repo = test_repo("file-content-sides");
        let pool = test_pool().await;
        let base_sha = test_rev_parse(&repo, "HEAD");
        std::fs::write(repo.join("tracked.txt"), "committed change\n").unwrap();
        test_git(&repo, &["add", "tracked.txt"]);
        test_git(&repo, &["commit", "--quiet", "-m", "advance"]);
        let head_sha = test_rev_parse(&repo, "HEAD");

        // Committed scope reads the blob at the head endpoint.
        let committed = review_file_content(
            &pool,
repo.to_str().unwrap().into(),
            None,
            base_sha.clone(),
            Some(head_sha.clone()),
            true,
            false,
            "tracked.txt".into(),
            false,
        )
        .await
        .unwrap();
        assert_eq!(committed.text, "committed change\n");

        // Reversed commits read the blob at the base endpoint.
        let reversed = review_file_content(
            &pool,
repo.to_str().unwrap().into(),
            None,
            base_sha.clone(),
            Some(head_sha.clone()),
            true,
            true,
            "tracked.txt".into(),
            false,
        )
        .await
        .unwrap();
        assert_eq!(reversed.text, "original\n");

        // Working-changes scope reads the checked-out file, uncommitted
        // edits included; a file deleted on this side reads as empty
        // content, not an error.
        std::fs::write(repo.join("tracked.txt"), "working edit\n").unwrap();
        let working = review_file_content(
            &pool,
repo.to_str().unwrap().into(),
            None,
            base_sha.clone(),
            None,
            false,
            false,
            "tracked.txt".into(),
            false,
        )
        .await
        .unwrap();
        assert_eq!(working.text, "working edit\n");
        std::fs::remove_file(repo.join("tracked.txt")).unwrap();
        let deleted = review_file_content(
            &pool,
repo.to_str().unwrap().into(),
            None,
            base_sha.clone(),
            None,
            false,
            false,
            "tracked.txt".into(),
            false,
        )
        .await
        .unwrap();
        assert!(deleted.text.is_empty());
        assert!(!deleted.binary);

        // Untracked files read through the same verified capture as patches.
        std::fs::write(repo.join("fresh.txt"), "untracked\n").unwrap();
        let untracked = review_file_content(
            &pool,
repo.to_str().unwrap().into(),
            None,
            base_sha.clone(),
            None,
            false,
            false,
            "fresh.txt".into(),
            true,
        )
        .await
        .unwrap();
        assert_eq!(untracked.text, "untracked\n");

        // Binary content keeps the binary flag instead of lossy text.
        std::fs::write(repo.join("blob.bin"), [b'a', 0, b'b']).unwrap();
        let binary = review_file_content(
            &pool,
repo.to_str().unwrap().into(),
            None,
            base_sha.clone(),
            None,
            false,
            false,
            "blob.bin".into(),
            true,
        )
        .await
        .unwrap();
        assert!(binary.binary);

        // Raw byte reads skip the binary check: renderable assets need the
        // exact bytes, not a lossy flag.
        let bytes = review_file_bytes(
            &pool,
repo.to_str().unwrap().into(),
            None,
            base_sha.clone(),
            None,
            false,
            false,
            "blob.bin".into(),
            true,
        )
        .await
        .unwrap();
        assert_eq!(bytes, [b'a', 0, b'b']);

        std::fs::remove_dir_all(repo).unwrap();
    }

    #[tokio::test]
    async fn review_file_content_bounds_and_refuses_like_patches() {
        let pool = test_pool().await;
        let repo = test_repo("file-content-bounds");
        let base_sha = test_rev_parse(&repo, "HEAD");

        // A file beyond the output bound is refused, not truncated.
        std::fs::write(repo.join("huge.txt"), vec![b'x'; MAX_OUTPUT + 1]).unwrap();
        test_git(&repo, &["add", "huge.txt"]);
        let oversized = review_file_content(
            &pool,
repo.to_str().unwrap().into(),
            None,
            base_sha.clone(),
            None,
            false,
            false,
            "huge.txt".into(),
            false,
        )
        .await
        .unwrap_err();
        assert_eq!(oversized.code, "git_output_too_large");

        // A path outside the worktree or with traversal is refused.
        let escape = review_file_content(
            &pool,
repo.to_str().unwrap().into(),
            None,
            base_sha.clone(),
            None,
            false,
            false,
            "../outside.txt".into(),
            false,
        )
        .await
        .unwrap_err();
        assert_eq!(escape.code, "invalid_path");

        // A file absent at the resolved revision reads as empty content.
        let absent = review_file_content(
            &pool,
repo.to_str().unwrap().into(),
            None,
            base_sha.clone(),
            Some(base_sha.clone()),
            true,
            false,
            "missing.txt".into(),
            false,
        )
        .await
        .unwrap();
        assert!(absent.text.is_empty());

        std::fs::remove_dir_all(repo).unwrap();
    }

    #[tokio::test]
    async fn review_file_content_resolves_the_merge_base_for_reversed_commits() {
        let repo = test_repo("file-content-merge-base");
        let pool = test_pool().await;
        // Feature forks the initial commit; the base branch then advances
        // past the fork, so the displayed reversed patch's new side is the
        // merge base, not the base branch tip.
        test_git(&repo, &["checkout", "--quiet", "-b", "feature"]);
        std::fs::write(repo.join("tracked.txt"), "feature change\n").unwrap();
        test_git(&repo, &["add", "tracked.txt"]);
        test_git(&repo, &["commit", "--quiet", "-m", "feature"]);
        let feature_sha = test_rev_parse(&repo, "HEAD");
        test_git(&repo, &["checkout", "--quiet", "-"]);
        std::fs::write(repo.join("tracked.txt"), "base advance\n").unwrap();
        test_git(&repo, &["add", "tracked.txt"]);
        test_git(&repo, &["commit", "--quiet", "-m", "advance"]);
        let base_tip = test_rev_parse(&repo, "HEAD");

        let reversed = review_file_content(
            &pool,
repo.to_str().unwrap().into(),
            None,
            base_tip,
            Some(feature_sha),
            true,
            true,
            "tracked.txt".into(),
            false,
        )
        .await
        .unwrap();
        assert_eq!(reversed.text, "original\n");

        std::fs::remove_dir_all(repo).unwrap();
    }

    #[tokio::test]
    async fn review_file_content_refuses_directories_outside_repositories() {
        // The working-changes branch reads the filesystem directly, so a
        // renderer-supplied plain folder must be refused like any other
        // non-repository path.
        let plain = test_path("file-content-not-repo");
        std::fs::create_dir(&plain).unwrap();
        std::fs::write(plain.join("secret.txt"), "nope\n").unwrap();
        let pool = test_pool().await;
        let refused = review_file_content(
            &pool,
            plain.to_str().unwrap().into(),
            None,
            "HEAD".into(),
            None,
            false,
            false,
            "secret.txt".into(),
            false,
        )
        .await
        .unwrap_err();
        assert_eq!(refused.code, "not_git_repository");

        std::fs::remove_dir_all(plain).unwrap();
    }

    #[tokio::test]
    async fn commit_detail_resolves_hashes_and_reads_bodies() {
        let pool = test_pool().await;
        let repo = test_repo("commit-detail");
        let root_sha = test_rev_parse(&repo, "HEAD");
        std::fs::write(repo.join("tracked.txt"), "changed\n").unwrap();
        test_git(&repo, &["add", "tracked.txt"]);
        test_git(
            &repo,
            &[
                "commit",
                "--quiet",
                "-m",
                "titled commit\n\nfirst paragraph\n\nsecond paragraph\n",
            ],
        );
        let head_sha = test_rev_parse(&repo, "HEAD");

        let abbreviated = commit_detail(&pool, repo.to_str().unwrap().into(), head_sha[..7].into())
            .await
            .unwrap();
        assert_eq!(abbreviated.sha, head_sha);
        assert_eq!(abbreviated.subject, "titled commit");
        assert_eq!(abbreviated.body, "first paragraph\n\nsecond paragraph");
        assert_eq!(abbreviated.parents, [root_sha.clone()]);
        assert!(!abbreviated.author.is_empty());
        assert_eq!(abbreviated.date.split_whitespace().count(), 6);

        let root = commit_detail(&pool, repo.to_str().unwrap().into(), root_sha.clone())
            .await
            .unwrap();
        assert_eq!(root.subject, "initial");
        assert_eq!(root.body, "");
        assert!(root.parents.is_empty());

        // A separator byte inside the subject must not shift the parents out
        // of their field: the head reassembles the subject verbatim.
        std::fs::write(repo.join("tracked.txt"), "again\n").unwrap();
        test_git(&repo, &["add", "tracked.txt"]);
        test_git(&repo, &["commit", "--quiet", "-m", "tricky\u{1f}subject"]);
        let tricky_sha = test_rev_parse(&repo, "HEAD");
        let tricky = commit_detail(&pool, repo.to_str().unwrap().into(), tricky_sha)
            .await
            .unwrap();
        assert_eq!(tricky.subject, "tricky\u{1f}subject");
        assert_eq!(tricky.parents, [head_sha]);

        let missing = commit_detail(&pool, repo.to_str().unwrap().into(), "deadbeef".into())
            .await
            .unwrap_err();
        assert_eq!(missing.code, "unresolvable_ref");

        let flagged = commit_detail(&pool, repo.to_str().unwrap().into(), "--exec=x".into())
            .await
            .unwrap_err();
        assert_eq!(flagged.code, "invalid_path");

        std::fs::remove_dir_all(repo).unwrap();
    }

    #[test]
    fn remote_default_ref_prefers_the_target_remote_own_state() {
        let remotes = vec![
            "refs/remotes/origin/HEAD".to_string(),
            "refs/remotes/origin/main".to_string(),
            "refs/remotes/origin/develop".to_string(),
            "refs/remotes/azure/develop".to_string(),
        ];
        let names: Vec<String> = Vec::new();
        assert_eq!(
            remote_default_ref(&remotes, &names, "refs/remotes/origin/feature", None, None),
            Some("refs/remotes/origin/HEAD")
        );
        assert_eq!(
            remote_default_ref(&remotes, &names, "refs/remotes/azure/feature", None, None),
            Some("refs/remotes/azure/develop")
        );
        // No candidate on the target's remote and no cross-remote pickup.
        assert_eq!(remote_default_ref(&remotes, &names, "refs/remotes/upstream/main", None, None), None);
        assert_eq!(remote_default_ref(&remotes, &names, "refs/heads/main", None, None), None);
        assert_eq!(remote_default_ref(&remotes, &names, "HEAD", None, None), None);
        // A project base on the target's remote wins; one elsewhere does not.
        let base = Some("refs/remotes/origin/develop");
        assert_eq!(remote_default_ref(&remotes, &names, "refs/remotes/origin/feature", base, base), base);
        assert_eq!(
            remote_default_ref(&remotes, &names, "refs/remotes/azure/feature", base, base),
            Some("refs/remotes/azure/develop")
        );
        // A stored local base reaches a remote branch through its
        // remote-tracking twin, ahead of the remote's own default.
        let local = Some("refs/heads/develop");
        assert_eq!(
            remote_default_ref(&remotes, &names, "refs/remotes/origin/feature", local, local),
            Some("refs/remotes/origin/develop")
        );
        // No twin on that remote: the remote's own default stands.
        let untwinned = Some("refs/heads/release");
        assert_eq!(
            remote_default_ref(&remotes, &names, "refs/remotes/origin/feature", untwinned, untwinned),
            Some("refs/remotes/origin/HEAD")
        );
        // A deleted pick is no longer the project base, so it does not reach
        // the review through a twin that still exists.
        assert_eq!(
            remote_default_ref(
                &remotes,
                &names,
                "refs/remotes/origin/feature",
                Some("refs/heads/main"),
                local
            ),
            Some("refs/remotes/origin/HEAD")
        );
        // The built-in local primary is not a stored pick.
        assert_eq!(
            remote_default_ref(&remotes, &names, "refs/remotes/origin/feature", Some("refs/heads/main"), None),
            Some("refs/remotes/origin/HEAD")
        );
    }

    #[test]
    fn remote_default_ref_resolves_slashed_remote_names() {
        let remotes = vec![
            "refs/remotes/team/main".to_string(),
            "refs/remotes/team/origin/main".to_string(),
            "refs/remotes/team/origin/develop".to_string(),
            "refs/remotes/team/origin/feature".to_string(),
        ];
        let remote_names = vec!["team".to_string(), "team/origin".to_string()];
        // Longest configured remote name wins, so team/origin/feature uses
        // team/origin/main rather than team/main.
        assert_eq!(
            remote_default_ref(
                &remotes,
                &remote_names,
                "refs/remotes/team/origin/feature",
                None,
                None,
            ),
            Some("refs/remotes/team/origin/main")
        );
        // Same-remote project base matching uses the full slashed remote name.
        assert_eq!(
            remote_default_ref(
                &remotes,
                &remote_names,
                "refs/remotes/team/origin/feature",
                Some("refs/remotes/team/origin/develop"),
                Some("refs/remotes/team/origin/develop"),
            ),
            Some("refs/remotes/team/origin/develop")
        );
        assert_eq!(
            remote_default_ref(
                &remotes,
                &remote_names,
                "refs/remotes/team/origin/feature",
                Some("refs/remotes/team/main"),
                Some("refs/remotes/team/main"),
            ),
            Some("refs/remotes/team/origin/main")
        );
    }

    #[tokio::test]
    async fn remote_ref_target_honors_a_stored_local_base_through_its_twin() {
        let repo = test_repo("remote-local-base");
        let pool = test_pool().await;
        test_git(&repo, &["branch", "-M", "main"]);
        test_git(&repo, &["checkout", "--quiet", "-b", "develop"]);
        std::fs::write(repo.join("develop.txt"), "develop\n").unwrap();
        test_git(&repo, &["add", "develop.txt"]);
        test_git(&repo, &["commit", "--quiet", "-m", "develop work"]);
        test_git(&repo, &["checkout", "--quiet", "-b", "feature"]);
        std::fs::write(repo.join("feature.txt"), "feature\n").unwrap();
        test_git(&repo, &["add", "feature.txt"]);
        test_git(&repo, &["commit", "--quiet", "-m", "feature work"]);
        test_git(&repo, &["checkout", "--quiet", "main"]);
        for branch in ["main", "develop", "feature"] {
            let target = format!("refs/remotes/origin/{branch}");
            test_git(&repo, &["update-ref", &target, &format!("refs/heads/{branch}")]);
        }
        test_git(
            &repo,
            &["symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/main"],
        );
        let default_sha = test_rev_parse(&repo, "refs/remotes/origin/main");
        let twin_sha = test_rev_parse(&repo, "refs/remotes/origin/develop");

        let path = repo.to_str().unwrap().to_string();
        sqlx::query("INSERT INTO repos (path, name, last_opened_at, created_at) VALUES (?, 'demo', 1, 1)")
            .bind(&path)
            .execute(&pool)
            .await
            .unwrap();
        crate::store::set_repo_default_base_in_pool(&pool, &path, Some("develop"))
            .await
            .unwrap();
        // The remote branch forks from the twin, not from the remote's default.
        let inventory = refs_inventory(&pool, path.clone(), None, Some("refs/remotes/origin/feature".into()))
            .await
            .unwrap();
        assert_eq!(inventory.default_base, Some(twin_sha));
        // Local targets keep the stored local base itself.
        let inventory = refs_inventory(&pool, path.clone(), None, Some("refs/heads/feature".into()))
            .await
            .unwrap();
        assert_eq!(inventory.default_base, Some("refs/heads/develop".into()));

        // A deleted pick returns the remote branch to the remote's default.
        test_git(&repo, &["branch", "--quiet", "-D", "develop"]);
        let inventory = refs_inventory(&pool, path, None, Some("refs/remotes/origin/feature".into()))
            .await
            .unwrap();
        assert_eq!(inventory.default_base, Some(default_sha));
        std::fs::remove_dir_all(repo).unwrap();
    }

    #[tokio::test]
    async fn deleted_stored_base_returns_to_origin_head() {
        let repo = test_repo("deleted-stored-base");
        let pool = test_pool().await;
        test_git(&repo, &["branch", "-M", "main"]);
        test_git(&repo, &["checkout", "--quiet", "-b", "release"]);
        std::fs::write(repo.join("release.txt"), "release\n").unwrap();
        test_git(&repo, &["add", "release.txt"]);
        test_git(&repo, &["commit", "--quiet", "-m", "release work"]);
        test_git(&repo, &["checkout", "--quiet", "main"]);
        test_git(&repo, &["update-ref", "refs/remotes/origin/release", "refs/heads/release"]);
        test_git(
            &repo,
            &["symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/release"],
        );

        let path = repo.to_str().unwrap().to_string();
        sqlx::query("INSERT INTO repos (path, name, last_opened_at, created_at) VALUES (?, 'demo', 1, 1)")
            .bind(&path)
            .execute(&pool)
            .await
            .unwrap();
        crate::store::set_repo_default_base_in_pool(&pool, &path, Some("release"))
            .await
            .unwrap();
        let inventory = refs_inventory(&pool, path.clone(), None, None)
            .await
            .unwrap();
        assert_eq!(inventory.default_base, Some("refs/heads/release".into()));

        test_git(&repo, &["branch", "--quiet", "-D", "release"]);
        let inventory = refs_inventory(&pool, path, None, None).await.unwrap();
        // The deleted base returns to origin's default, not past it to the
        // local primary.
        assert_eq!(inventory.default_base, Some("refs/remotes/origin/release".into()));
        std::fs::remove_dir_all(repo).unwrap();
    }

    #[tokio::test]
    async fn remote_ref_target_defaults_to_its_fork_point() {
        let repo = test_repo("remote-fork-base");
        let pool = test_pool().await;
        test_git(&repo, &["branch", "-M", "main"]);
        let fork_sha = test_rev_parse(&repo, "HEAD");

        test_git(&repo, &["checkout", "--quiet", "-b", "feature"]);
        std::fs::write(repo.join("feature.txt"), "feature\n").unwrap();
        test_git(&repo, &["add", "feature.txt"]);
        test_git(&repo, &["commit", "--quiet", "-m", "feature work"]);
        let feature_sha = test_rev_parse(&repo, "HEAD");

        // The local primary moves past the fork point while the remote
        // tracking state stays at it: the review base must be the fork
        // point, not the stale local branch tip.
        test_git(&repo, &["checkout", "--quiet", "main"]);
        std::fs::write(repo.join("tracked.txt"), "changed\n").unwrap();
        test_git(&repo, &["commit", "--quiet", "-am", "main moves"]);

        test_git(
            &repo,
            &["update-ref", "refs/remotes/origin/main", &fork_sha],
        );
        test_git(
            &repo,
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/main",
            ],
        );
        test_git(
            &repo,
            &["update-ref", "refs/remotes/origin/feature", &feature_sha],
        );

        let inventory = refs_inventory(&pool, repo.to_str().unwrap().into(), None, None)
            .await
            .unwrap();
        // origin/HEAD names origin/main, which a local project follows.
        assert_eq!(inventory.default_base, Some("refs/remotes/origin/main".into()));

        let inventory = refs_inventory(
            &pool,
repo.to_str().unwrap().into(),
            None,
            Some("refs/remotes/origin/feature".into()),
        )
        .await
        .unwrap();
        assert_eq!(inventory.default_base, Some(fork_sha.clone()));

        // Reviewing the remote default itself forks from its own tip.
        let inventory = refs_inventory(
            &pool,
repo.to_str().unwrap().into(),
            None,
            Some("refs/remotes/origin/main".into()),
        )
        .await
        .unwrap();
        assert_eq!(inventory.default_base, Some(fork_sha));

        // Local targets keep the project base, here origin's default branch.
        let inventory = refs_inventory(
            &pool,
repo.to_str().unwrap().into(),
            None,
            Some("refs/heads/feature".into()),
        )
        .await
        .unwrap();
        assert_eq!(inventory.default_base, Some("refs/remotes/origin/main".into()));

        std::fs::remove_dir_all(repo).unwrap();
    }

    // A committed review over plain refs composes its resolutions and both
    // diffs into one ssh invocation, with every variable slot shell-quoted.
    #[tokio::test]
    async fn remote_committed_review_rides_one_invocation() {
        let base_sha = "a".repeat(40);
        let head_sha = "b".repeat(40);
        let range = format!("'{base_sha}...{head_sha}'");
        let (spawner, scripts) = batch_fake_spawner(vec![vec![
            (0, format!("{base_sha}\n").into_bytes()),
            (0, format!("{head_sha}\n").into_bytes()),
            (0, b"M\0src/app.rs\0".to_vec()),
            (0, b"3\t1\tsrc/app.rs\0".to_vec()),
        ]]);
        let target =
            crate::git::RemoteTarget::from_parts(Some("dev"), "host.example", None, "/srv/re po")
                .unwrap();
        let pool = test_pool().await;
        let index = review_changes_remote_with(
            &spawner,
            &pool,
            "dev@host.example:/srv/repo",
            &target,
            base_sha.clone(),
            head_sha.clone(),
            false,
            true,
            false,
        )
        .await
        .unwrap();
        // One ssh invocation for the whole committed review load.
        assert_eq!(scripts.lock().unwrap().len(), 1);
        let script = scripts.lock().unwrap()[0].clone();
        assert_eq!(script.matches("-begin").count(), 4);
        assert!(script.contains("'/srv/re po'"));
        assert!(script.contains(&range));
        assert_eq!(index.base_sha, base_sha);
        assert_eq!(index.target_sha, head_sha);
        assert_eq!(index.files.len(), 1);
        assert_eq!(index.files[0].path, "src/app.rs");
        assert_eq!(index.additions, 3);
        assert_eq!(index.deletions, 1);
    }

    // The empty-tree committed review splits in two: the first invocation
    // resolves the empty tree and the head, the second carries only the
    // name-status diff over the resolved base..head range. No numstat rides
    // along; the all-files header shows the file count instead.
    #[tokio::test]
    async fn remote_empty_tree_review_splits_its_diff_batch() {
        let empty_tree_sha = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
        let head_sha = "b".repeat(40);
        let range = format!("'{empty_tree_sha}..{head_sha}'");
        let (spawner, scripts) = batch_fake_spawner(vec![
            vec![
                (0, format!("{empty_tree_sha}\n").into_bytes()),
                (0, format!("{head_sha}\n").into_bytes()),
            ],
            vec![(0, b"M\0src/app.rs\0".to_vec())],
        ]);
        let target = remote_target("/srv/re po");
        let pool = test_pool().await;
        let index = review_changes_remote_with(
            &spawner,
            &pool,
            "dev@host.example:/srv/re po",
            &target,
            "empty-tree".into(),
            head_sha.clone(),
            false,
            true,
            false,
        )
        .await
        .unwrap();
        assert_eq!(scripts.lock().unwrap().len(), 2);
        let first = scripts.lock().unwrap()[0].clone();
        assert_eq!(first.matches("-begin").count(), 2);
        assert!(first.contains("hash-object"));
        let second = scripts.lock().unwrap()[1].clone();
        assert_eq!(second.matches("-begin").count(), 1);
        assert!(second.contains("--name-status"));
        assert!(!second.contains("--numstat"));
        assert!(second.contains(&range));
        assert_eq!(index.base_sha, empty_tree_sha);
        assert_eq!(index.target_sha, head_sha);
        assert_eq!(index.files.len(), 1);
        assert_eq!(index.files[0].path, "src/app.rs");
        assert_eq!(index.additions, 0);
        assert_eq!(index.deletions, 0);
    }

    fn remote_target(path: &str) -> RemoteTarget {
        RemoteTarget::from_parts(Some("dev"), "host.example", None, path).unwrap()
    }

    // The remote untracked patch verifies untracked status in batch 1 and
    // only runs the two host-side no-index diffs in batch 2 after the
    // inventory confirms the file.
    #[tokio::test]
    async fn remote_untracked_patch_diffs_on_the_host() {
        let (spawner, scripts) = batch_fake_spawner(vec![
            vec![(0, b"new.txt\0".to_vec())],
            vec![
                (1, b"2\t0\t/srv/re po/new.txt\0".to_vec()),
                (
                    1,
                    b"diff --git a/dev/null b/new.txt\nnew file mode 100644\n@@ -0,0 +1,2 @@\n"
                        .to_vec(),
                ),
            ],
        ]);
        let target = remote_target("/srv/re po");
        let patch = review_patch_untracked_remote_with(&spawner, &target, "new.txt")
            .await
            .unwrap();
        assert_eq!(scripts.lock().unwrap().len(), 2);
        let first = scripts.lock().unwrap()[0].clone();
        assert_eq!(first.matches("-begin").count(), 1);
        assert!(first.contains("':(literal)new.txt'"));
        assert!(!first.contains("--no-index"));
        let second = scripts.lock().unwrap()[1].clone();
        assert_eq!(second.matches("-begin").count(), 2);
        assert!(second.contains("-C '/tmp'"));
        assert!(second.contains("'/dev/null'"));
        assert!(second.contains("'/srv/re po/new.txt'"));
        assert!(second.contains("--no-index"));
        assert!(second.contains("--no-ext-diff"));
        assert!(second.contains("--no-textconv"));
        assert!(second.contains("GIT_ATTR_NOSYSTEM=1"));
        assert!(second.contains("LC_ALL=C LANG=C"));
        assert!(!patch.binary);
        assert!(patch.text.contains("new file mode"));
    }

    #[tokio::test]
    async fn remote_untracked_patch_reports_binary_without_patch_text() {
        let (spawner, scripts) = batch_fake_spawner(vec![
            vec![(0, b"image.bin\0".to_vec())],
            vec![
                (1, b"-\t-\t/srv/repo/image.bin\0".to_vec()),
                (1, Vec::new()),
            ],
        ]);
        let target = remote_target("/srv/repo");
        let patch = review_patch_untracked_remote_with(&spawner, &target, "image.bin")
            .await
            .unwrap();
        assert_eq!(scripts.lock().unwrap().len(), 2);
        assert!(patch.binary);
        assert!(patch.text.is_empty());
    }

    #[tokio::test]
    async fn remote_untracked_patch_requires_the_untracked_inventory() {
        let (spawner, scripts) = batch_fake_spawner(vec![vec![(0, b"other.txt\0".to_vec())]]);
        let target = remote_target("/srv/repo");
        let error = review_patch_untracked_remote_with(&spawner, &target, "missing.txt")
            .await
            .unwrap_err();
        assert_eq!(error.code, "invalid_path");
        assert_eq!(scripts.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn remote_untracked_patch_refuses_without_spawning_diff() {
        let (spawner, scripts) = batch_fake_spawner(vec![vec![(0, b"other.txt\0".to_vec())]]);
        let target = remote_target("/srv/repo");
        let error = review_patch_untracked_remote_with(&spawner, &target, "missing.txt")
            .await
            .unwrap_err();
        assert_eq!(error.code, "invalid_path");
        let recorded = scripts.lock().unwrap();
        assert_eq!(recorded.len(), 1);
        assert!(!recorded[0].contains("--no-index"));
    }

    #[tokio::test]
    async fn remote_untracked_patch_errors_when_no_index_exits_one_with_empty_stdout() {
        let target = remote_target("/srv/repo");
        let stderr = b"error: Could not access '/srv/repo/vanished.txt'\n".to_vec();

        // Case 1: numstat exits 1 with 0-byte stdout (vanished file).
        let (spawner, _) = batch_fake_spawner_with_per_invocation_stderr(vec![
            (vec![(0, b"vanished.txt\0".to_vec())], Vec::new()),
            (vec![(1, Vec::new()), (1, Vec::new())], stderr.clone()),
        ]);
        let err = review_patch_untracked_remote_with(&spawner, &target, "vanished.txt")
            .await
            .unwrap_err();
        assert_eq!(err.code, "git_execution");
        assert!(err.message.contains("Could not access"), "{}", err.message);

        // Case 2: numstat succeeds as non-binary, patch exits 1 with 0-byte stdout.
        let (spawner, _) = batch_fake_spawner_with_per_invocation_stderr(vec![
            (vec![(0, b"vanished.txt\0".to_vec())], Vec::new()),
            (
                vec![
                    (1, b"1\t0\t/srv/repo/vanished.txt\0".to_vec()),
                    (1, Vec::new()),
                ],
                stderr,
            ),
        ]);
        let err = review_patch_untracked_remote_with(&spawner, &target, "vanished.txt")
            .await
            .unwrap_err();
        assert_eq!(err.code, "git_execution");
        assert!(err.message.contains("Could not access"), "{}", err.message);
    }

    #[tokio::test]
    async fn local_working_content_reads_tracked_deep_path_beyond_260_chars() {
        let pool = test_pool().await;
        let repo = test_repo("working-long-path");
        test_git(&repo, &["config", "core.longpaths", "true"]);
        let canonical_repo = repo.canonicalize().unwrap();
        let deep_segments = [
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc",
            "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd",
        ];
        let rel = format!("{}/leaf.txt", deep_segments.join("/"));
        let mut disk_dir = canonical_repo.clone();
        for seg in deep_segments {
            disk_dir.push(seg);
        }
        std::fs::create_dir_all(&disk_dir).unwrap();
        let disk_file = disk_dir.join("leaf.txt");
        std::fs::write(&disk_file, "deep working content\n").unwrap();
        assert!(
            crate::plain_path(&disk_file).to_string_lossy().chars().count() > 260,
            "test fixture must exceed 260 chars"
        );
        test_git(&repo, &["add", &rel]);
        test_git(&repo, &["commit", "--quiet", "-m", "add deep file"]);
        let base_sha = test_rev_parse(&repo, "HEAD");
        std::fs::write(&disk_file, "deep updated content\n").unwrap();

        let content = review_file_content(
            &pool,
            repo.to_str().unwrap().into(),
            None,
            base_sha,
            None,
            false,
            false,
            rel,
            false,
        )
        .await
        .unwrap();
        assert_eq!(content.text, "deep updated content\n");

        let _ = std::fs::remove_dir_all(&canonical_repo);
    }

    #[tokio::test]
    async fn local_working_content_enforces_tracked_only_and_allows_staged_deletions() {
        let pool = test_pool().await;
        let repo = test_repo("working-tracked-gate");
        std::fs::write(repo.join(".gitignore"), ".env\n").unwrap();
        std::fs::write(repo.join("deleted.txt"), "will be deleted\n").unwrap();
        test_git(&repo, &["add", ".gitignore", "deleted.txt"]);
        test_git(&repo, &["commit", "-m", "add gitignore and deleted"]);
        let base_sha = test_rev_parse(&repo, "HEAD");

        std::fs::write(repo.join(".env"), "SECRET=topsecret\n").unwrap();
        std::fs::write(repo.join("tracked.txt"), "modified tracked\n").unwrap();
        test_git(&repo, &["rm", "deleted.txt"]);

        let git_config = review_file_content(
            &pool,
            repo.to_str().unwrap().into(),
            None,
            base_sha.clone(),
            None,
            false,
            false,
            ".git/config".into(),
            false,
        )
        .await
        .unwrap_err();
        assert_eq!(git_config.code, "invalid_path");

        let ignored = review_file_content(
            &pool,
            repo.to_str().unwrap().into(),
            None,
            base_sha.clone(),
            None,
            false,
            false,
            ".env".into(),
            false,
        )
        .await
        .unwrap();
        assert!(!ignored.binary);
        assert!(ignored.text.is_empty());

        let deleted = review_file_content(
            &pool,
            repo.to_str().unwrap().into(),
            None,
            base_sha.clone(),
            None,
            false,
            false,
            "deleted.txt".into(),
            false,
        )
        .await
        .unwrap();
        assert!(!deleted.binary);
        assert!(deleted.text.is_empty());

        let modified = review_file_content(
            &pool,
            repo.to_str().unwrap().into(),
            None,
            base_sha,
            None,
            false,
            false,
            "tracked.txt".into(),
            false,
        )
        .await
        .unwrap();
        assert!(!modified.binary);
        assert_eq!(modified.text, "modified tracked\n");

        std::fs::remove_dir_all(repo).unwrap();
    }

    #[tokio::test]
    async fn remote_working_content_skips_read_when_not_tracked_in_index() {
        let (spawner, scripts) = hybrid_fake_spawner(
            vec![vec![(0, b"true\n".to_vec()), (0, Vec::new())]],
            vec![],
        );
        let target = remote_target("/srv/re po");
        let read = resolve_review_file_bytes_remote_with(
            &spawner,
            &target,
            "HEAD".into(),
            "HEAD".into(),
            false,
            false,
            ".env".into(),
            false,
        )
        .await
        .unwrap();
        assert!(read.is_empty());
        assert_eq!(scripts.lock().unwrap().len(), 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_working_content_refuses_tracked_symlinks_and_git_parent_symlinks() {
        use std::os::unix::fs::symlink;

        let pool = test_pool().await;
        let repo = test_repo("working-tracked-symlinks");
        std::fs::write(repo.join(".gitignore"), ".env\nignored/\n").unwrap();
        std::fs::write(repo.join(".env"), "SECRET=topsecret\n").unwrap();
        std::fs::create_dir_all(repo.join("ignored")).unwrap();
        std::fs::write(repo.join("ignored/b.txt"), "IGNORED SECRET\n").unwrap();
        std::fs::create_dir_all(repo.join("sub")).unwrap();
        std::fs::write(repo.join("sub/config"), "ordinary\n").unwrap();
        std::fs::create_dir_all(repo.join("alias")).unwrap();
        std::fs::write(repo.join("alias/b.txt"), "tracked\n").unwrap();
        symlink(".git/config", repo.join("leak-git.txt")).unwrap();
        symlink(".env", repo.join("leak-env.txt")).unwrap();
        test_git(
            &repo,
            &[
                "add",
                ".gitignore",
                "sub/config",
                "alias/b.txt",
                "leak-git.txt",
                "leak-env.txt",
            ],
        );
        test_git(&repo, &["commit", "-m", "seed tracked symlinks and sub"]);
        let base_sha = test_rev_parse(&repo, "HEAD");

        std::fs::remove_dir_all(repo.join("sub")).unwrap();
        symlink(".git", repo.join("sub")).unwrap();
        std::fs::remove_dir_all(repo.join("alias")).unwrap();
        symlink("ignored", repo.join("alias")).unwrap();

        for path in ["leak-git.txt", "leak-env.txt", "sub/config", "alias/b.txt"] {
            let error = review_file_content(
                &pool,
                repo.to_str().unwrap().into(),
                None,
                base_sha.clone(),
                None,
                false,
                false,
                path.into(),
                false,
            )
            .await
            .expect_err(&format!("expected symlink refusal for {path}"));
            assert_eq!(error.code, "invalid_path", "{path}");
        }

        std::fs::remove_dir_all(repo).unwrap();
    }

    // The working-changes read pins the root to a verified worktree and
    // confirms tracked status in one batch, then rides the fixed POSIX read
    // command. NUL-bearing bytes return raw, so the byte path serves images
    // while the text path's caller-side NUL check refuses the same content.
    #[tokio::test]
    async fn remote_working_content_reads_raw_bytes_after_the_worktree_probe() {
        let bytes = b"png\x00bytes\xff".to_vec();
        let (spawner, scripts) = hybrid_fake_spawner(
            vec![vec![
                (0, b"true\n".to_vec()),
                (0, b"src/asset.bin\0".to_vec()),
            ]],
            vec![(0, bytes.clone(), Vec::new())],
        );
        let target = remote_target("/srv/re po");
        let read = resolve_review_file_bytes_remote_with(
            &spawner,
            &target,
            "HEAD".into(),
            "HEAD".into(),
            false,
            false,
            "src/asset.bin".into(),
            false,
        )
        .await
        .unwrap();
        assert_eq!(read, bytes);
        assert_eq!(scripts.lock().unwrap().len(), 2);
        assert!(scripts.lock().unwrap()[0].contains("'rev-parse' '--is-inside-work-tree'"));
        assert!(scripts.lock().unwrap()[0].contains("':(literal)src/asset.bin'"));
        let read_command = &scripts.lock().unwrap()[1];
        assert!(read_command.starts_with("LC_ALL=C LANG=C sh -c "));
        assert!(read_command.contains("'/srv/re po'"));
        assert!(read_command.contains("'src/asset.bin'"));
        // The text path's caller-side check refuses these bytes.
        assert!(content_is_binary(&bytes));
    }

    #[tokio::test]
    async fn remote_working_content_treats_absence_as_empty() {
        let (spawner, scripts) = hybrid_fake_spawner(
            vec![vec![(0, b"true\n".to_vec()), (0, b"gone.txt\0".to_vec())]],
            vec![(
                1,
                Vec::new(),
                b"wtv-read: No such file or directory\n".to_vec(),
            )],
        );
        let target = remote_target("/srv/re po");
        let read = resolve_review_file_bytes_remote_with(
            &spawner,
            &target,
            "HEAD".into(),
            "HEAD".into(),
            false,
            false,
            "gone.txt".into(),
            false,
        )
        .await
        .unwrap();
        assert!(read.is_empty());
        assert_eq!(scripts.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn remote_working_content_refuses_a_non_worktree_root() {
        let (spawner, scripts) = batch_fake_spawner_with_stderr(
            vec![(128, Vec::new()), (128, Vec::new())],
            b"fatal: not a git repository\n".to_vec(),
        );
        let target = remote_target("/etc");
        let error = resolve_review_file_bytes_remote_with(
            &spawner,
            &target,
            "HEAD".into(),
            "HEAD".into(),
            false,
            false,
            "passwd".into(),
            false,
        )
        .await
        .unwrap_err();
        assert_eq!(error.code, "not_a_work_tree");
        // The read command never ran against the refused root.
        assert_eq!(scripts.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn remote_untracked_content_checks_inventory_then_reads() {
        let bytes = b"bracket\ntext\n".to_vec();
        let (spawner, scripts) = hybrid_fake_spawner(
            vec![vec![(0, b"new[1].txt\0".to_vec())]],
            vec![(0, bytes.clone(), Vec::new())],
        );
        let target = remote_target("/srv/re po");
        let read = resolve_review_file_bytes_remote_with(
            &spawner,
            &target,
            "HEAD".into(),
            "HEAD".into(),
            false,
            false,
            "new[1].txt".into(),
            true,
        )
        .await
        .unwrap();
        assert_eq!(read, bytes);
        assert_eq!(scripts.lock().unwrap().len(), 2);
        assert!(scripts.lock().unwrap()[0].contains("':(literal)new[1].txt'"));
        let read_command = &scripts.lock().unwrap()[1];
        assert!(read_command.starts_with("LC_ALL=C LANG=C sh -c "));
        assert!(read_command.contains("'/srv/re po'"));
        assert!(read_command.contains("'new[1].txt'"));
    }

    #[tokio::test]
    async fn remote_untracked_content_refuses_a_missing_inventory_name() {
        let (spawner, _scripts) =
            hybrid_fake_spawner(vec![vec![(0, b"other\0".to_vec())]], vec![]);
        let target = remote_target("/srv/repo");
        let error = resolve_review_file_bytes_remote_with(
            &spawner,
            &target,
            "HEAD".into(),
            "HEAD".into(),
            false,
            false,
            "missing.txt".into(),
            true,
        )
        .await
        .unwrap_err();
        assert_eq!(error.code, "invalid_path");
    }

    #[tokio::test]
    async fn refs_inventory_lists_remote_names_including_slashed_and_clears_base_when_detached() {
        let pool = test_pool().await;
        let repo = test_repo("refs-inventory-remote-names");
        test_git(&repo, &["remote", "add", "origin", "https://example.invalid/origin.git"]);
        test_git(&repo, &["remote", "add", "team/origin", "https://example.invalid/team.git"]);
        test_git(&repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        test_git(&repo, &["update-ref", "refs/remotes/team/origin/feature", "HEAD"]);

        let inventory = refs_inventory(
            &pool,
            repo.to_str().unwrap().into(),
            Some("detached".into()),
            None,
        )
        .await
        .unwrap();
        assert_eq!(inventory.default_base, None);
        assert!(inventory.remote_names.iter().any(|name| name == "origin"));
        assert!(inventory.remote_names.iter().any(|name| name == "team/origin"));

        std::fs::remove_dir_all(repo).unwrap();
    }

    #[tokio::test]
    async fn refs_inventory_remote_batches_remote_names_in_first_invocation() {
        let (spawner, scripts) = batch_fake_spawner(vec![vec![
            (
                0,
                b"refs/heads/main\nrefs/remotes/team/origin/feature\n".to_vec(),
            ),
            (0, b"origin\nteam/origin\n".to_vec()),
            (0, Vec::new()),
        ]]);
        let target = remote_target("/srv/repo");
        let inventory = refs_inventory_remote_with(
            &spawner,
            &target,
            Some("detached".into()),
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(inventory.remote_names, vec!["origin", "team/origin"]);
        assert_eq!(inventory.default_base, None);
        assert_eq!(scripts.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn local_review_patch_uses_literal_pathspec_and_neutralizes_filters() {
        let repo = test_repo("patch-literal-pathspec");
        std::fs::write(repo.join("secret.mark"), "base\n").unwrap();
        std::fs::create_dir_all(repo.join("app")).unwrap();
        std::fs::write(repo.join("app/[id].txt"), "base\n").unwrap();
        std::fs::write(repo.join(".gitattributes"), "secret.mark filter=marker\n").unwrap();
        test_git(&repo, &["add", "secret.mark", "app/[id].txt", ".gitattributes"]);
        test_git(&repo, &["commit", "--quiet", "-m", "seed files"]);

        test_git(&repo, &["config", "filter.marker.required", "true"]);
        test_git(
            &repo,
            &["config", "filter.marker.clean", "wtv-missing-filter-command"],
        );
        std::fs::write(repo.join("secret.mark"), "secret-changed\n").unwrap();
        std::fs::write(repo.join("app/[id].txt"), "bracket-changed\n").unwrap();

        let pool = test_pool().await;
        // `*.mark` does not match `secret.mark` in `.gitattributes`, so without
        // `:(literal)` and filter overrides `git diff -- *.mark` would expand to
        // `secret.mark` and execute `filter.marker.clean`.
        let glob_patch = review_patch(
            &pool,
            repo.to_str().unwrap().into(),
            None,
            "HEAD".into(),
            None,
            false,
            false,
            "*.mark".into(),
            false,
        )
        .await
        .unwrap();
        assert!(
            glob_patch.text.is_empty(),
            "glob-like filename must not expand to secret.mark: {}",
            glob_patch.text
        );

        let bracket_patch = review_patch(
            &pool,
            repo.to_str().unwrap().into(),
            None,
            "HEAD".into(),
            None,
            false,
            false,
            "app/[id].txt".into(),
            false,
        )
        .await
        .unwrap();
        assert!(bracket_patch.text.contains("+bracket-changed"));

        std::fs::remove_dir_all(repo).unwrap();
    }

    #[tokio::test]
    async fn remote_review_patch_passes_literal_pathspec_and_filter_overrides_and_fails_closed() {
        let target = remote_target("/srv/repo");
        let (spawner, scripts) = batch_fake_spawner(vec![
            vec![
                (0, b"1111111111111111111111111111111111111111\n".to_vec()),
                (0, b"2222222222222222222222222222222222222222\n".to_vec()),
                (0, b"filter.lfs.clean\ngit-lfs clean -- %f\0".to_vec()),
            ],
            vec![(0, b"app/[id].txt\0filter\0unspecified\0".to_vec())],
            vec![
                (0, b"1\t0\tapp/[id].txt\0".to_vec()),
                (0, b"+line\n".to_vec()),
            ],
        ]);
        let patch = review_patch_remote_with(
            &spawner,
            &target,
            "HEAD".into(),
            "HEAD".into(),
            false,
            false,
            "app/[id].txt".into(),
            false,
        )
        .await
        .unwrap();
        assert!(!patch.binary);
        assert_eq!(patch.text, "+line\n");
        let recorded = scripts.lock().unwrap();
        assert_eq!(recorded.len(), 3);
        assert!(recorded[0].contains("'config' '--null' '--get-regexp'"));
        assert!(recorded[2].contains("'-c' 'filter.lfs.clean=cat'"));
        assert!(recorded[2].contains("'-c' 'filter.lfs.process=cat'"));
        assert!(recorded[2].contains("'-c' 'filter.lfs.required=false'"));
        assert_eq!(recorded[2].matches("':(literal)app/[id].txt'").count(), 2);

        for config_stdout in [
            b"filter.a=b.clean\ncmd\0".as_slice(),
            b"filter..clean\ncmd\0".as_slice(),
        ] {
            let (spawner, scripts) = batch_fake_spawner(vec![vec![
                (0, b"1111111111111111111111111111111111111111\n".to_vec()),
                (0, b"2222222222222222222222222222222222222222\n".to_vec()),
                (0, config_stdout.to_vec()),
            ]]);
            let error = review_patch_remote_with(
                &spawner,
                &target,
                "HEAD".into(),
                "HEAD".into(),
                false,
                false,
                "app/[id].txt".into(),
                false,
            )
            .await
            .unwrap_err();
            assert_eq!(error.code, "git_filter_unsupported");
            assert_eq!(
                scripts.lock().unwrap().len(),
                1,
                "unsupported filter name must fail closed before spawning check-attr"
            );
        }
    }

    #[tokio::test]
    async fn remote_review_changes_and_patch_stream_check_attr_over_ssh_stdin() {
        use std::sync::{Arc, Mutex};

        let wrap_with_stdin = |per_invocation: Vec<Vec<(i32, Vec<u8>)>>| {
            let (inner, scripts) = batch_fake_spawner(per_invocation);
            let stdins: Arc<Mutex<Vec<Option<Vec<u8>>>>> = Arc::new(Mutex::new(Vec::new()));
            let recorder = stdins.clone();
            let spawner: crate::git::Spawner = Arc::new(move |spawn| {
                recorder.lock().unwrap().push(spawn.stdin.clone());
                (inner)(spawn)
            });
            (spawner, scripts, stdins)
        };

        let target = remote_target("/srv/repo");
        let pool = test_pool().await;

        // 1. review_changes_remote_with streams NUL-delimited file paths over SshSpawn.stdin
        // with no shell `printf`, and rejects when check-attr matches a configured filter.
        let (spawner, scripts, stdins) = wrap_with_stdin(vec![
            vec![
                (0, b"1111111111111111111111111111111111111111\n".to_vec()),
                (0, b"2222222222222222222222222222222222222222\n".to_vec()),
                (0, b"filter.lfs.clean\ngit-lfs clean -- %f\0".to_vec()),
                (0, Vec::new()),
            ],
            vec![
                (0, b"M\0a.txt\0M\0asset.lfs\0".to_vec()),
                (0, b"1\t0\ta.txt\x001\t0\tasset.lfs\0".to_vec()),
            ],
            vec![(
                0,
                b"a.txt\0filter\0unspecified\0asset.lfs\0filter\0lfs\0".to_vec(),
            )],
        ]);
        let err = review_changes_remote_with(
            &spawner,
            &pool,
            "dev@host.example:/srv/repo",
            &target,
            "HEAD".into(),
            "HEAD".into(),
            false,
            false,
            false,
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, "git_filter_unsupported");
        {
            let recorded_scripts = scripts.lock().unwrap();
            let recorded_stdins = stdins.lock().unwrap();
            assert_eq!(recorded_scripts.len(), 3);
            assert!(!recorded_scripts[2].contains("printf"));
            assert!(recorded_scripts[2].contains("'check-attr' '-z' '--stdin' 'filter'"));
            assert_eq!(
                recorded_stdins[2].as_deref(),
                Some(b"a.txt\0asset.lfs\0".as_slice())
            );
        }

        // 2. review_patch_remote_with streams the single path over SshSpawn.stdin with no printf.
        let (spawner, scripts, stdins) = wrap_with_stdin(vec![
            vec![
                (0, b"1111111111111111111111111111111111111111\n".to_vec()),
                (0, b"2222222222222222222222222222222222222222\n".to_vec()),
                (0, b"filter.lfs.clean\ngit-lfs clean -- %f\0".to_vec()),
            ],
            vec![(0, b"asset.lfs\0filter\0lfs\0".to_vec())],
        ]);
        let err = review_patch_remote_with(
            &spawner,
            &target,
            "HEAD".into(),
            "HEAD".into(),
            false,
            false,
            "asset.lfs".into(),
            false,
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, "git_filter_unsupported");
        {
            let recorded_scripts = scripts.lock().unwrap();
            let recorded_stdins = stdins.lock().unwrap();
            assert_eq!(recorded_scripts.len(), 2);
            assert!(!recorded_scripts[1].contains("printf"));
            assert!(recorded_scripts[1].contains("'check-attr' '-z' '--stdin' 'filter'"));
            assert_eq!(
                recorded_stdins[1].as_deref(),
                Some(b"asset.lfs\0".as_slice())
            );
        }

        // 3. Empty or truncated check-attr stdout fails closed with `git_output_malformed`
        //    rather than silently treating missing records as "no applicable filter".
        for bad_attr in [b"".as_slice(), b"a.txt\0filter\0unspecified\0".as_slice()] {
            let (spawner, _, _) = wrap_with_stdin(vec![
                vec![
                    (0, b"1111111111111111111111111111111111111111\n".to_vec()),
                    (0, b"2222222222222222222222222222222222222222\n".to_vec()),
                    (0, b"filter.lfs.clean\ngit-lfs clean -- %f\0".to_vec()),
                    (0, Vec::new()),
                ],
                vec![
                    (0, b"M\0a.txt\0M\0asset.lfs\0".to_vec()),
                    (0, b"1\t0\ta.txt\x001\t0\tasset.lfs\0".to_vec()),
                ],
                vec![(0, bad_attr.to_vec())],
            ]);
            let err = review_changes_remote_with(
                &spawner,
                &pool,
                "dev@host.example:/srv/repo",
                &target,
                "HEAD".into(),
                "HEAD".into(),
                false,
                false,
                false,
            )
            .await
            .unwrap_err();
            assert_eq!(err.code, "git_output_malformed", "bad_attr={bad_attr:?}");
        }

        let (spawner, _, _) = wrap_with_stdin(vec![
            vec![
                (0, b"1111111111111111111111111111111111111111\n".to_vec()),
                (0, b"2222222222222222222222222222222222222222\n".to_vec()),
                (0, b"filter.lfs.clean\ngit-lfs clean -- %f\0".to_vec()),
            ],
            vec![(0, Vec::new())],
        ]);
        let err = review_patch_remote_with(
            &spawner,
            &target,
            "HEAD".into(),
            "HEAD".into(),
            false,
            false,
            "asset.lfs".into(),
            false,
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, "git_output_malformed");
    }

    #[tokio::test]
    async fn worktrees_sharing_commit_keep_distinct_labels_and_normalized_refs() {
        let repo = test_repo("shared-sha-worktrees");
        let pool = test_pool().await;
        let repo_path = repo.to_str().unwrap().to_string();
        seed_repo(&pool, &repo_path).await;
        test_git(&repo, &["branch", "-M", "main"]);
        test_git(&repo, &["tag", "v1"]);
        let head_sha = test_rev_parse(&repo, "HEAD");

        let detached = test_path("shared-sha-worktrees-detached");
        test_git(
            &repo,
            &["worktree", "add", "--detach", detached.to_str().unwrap(), "HEAD"],
        );
        let detached_path = detached.to_str().unwrap().to_string();

        let main_page = commit_page(&pool, &repo_path, repo_path.clone(), None, None, None, None)
            .await
            .unwrap();
        assert_eq!(main_page.commits[0].sha, head_sha);
        assert!(
            main_page.commits[0]
                .refs
                .iter()
                .all(|r| r != "HEAD" && !r.starts_with("HEAD -> ")),
            "main page leaked HEAD decoration: {:?}",
            main_page.commits[0].refs
        );
        assert!(main_page.commits[0]
            .refs
            .contains(&"refs/heads/main".to_string()));
        assert!(main_page.commits[0]
            .refs
            .contains(&"tag: refs/tags/v1".to_string()));

        // Detached worktree at the exact same SHA S hits the cache (1 spawn for
        // rev-parse HEAD) and still records an empty worktree label instead of
        // inheriting `main`'s branch label.
        let (spawns, detached_page) = spawn_counted(commit_page(
            &pool,
            &repo_path,
            detached_path.clone(),
            None,
            None,
            None,
            None,
        ))
        .await;
        assert_eq!(spawns, 1);
        let detached_page = detached_page.unwrap();
        assert_eq!(detached_page, main_page);

        let main_key = crate::plain_path(&repo.canonicalize().unwrap())
            .to_str()
            .unwrap()
            .to_string();
        let detached_key = crate::plain_path(&detached.canonicalize().unwrap())
            .to_str()
            .unwrap()
            .to_string();
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT identity_key, label FROM retrospected_surfaces \
             WHERE repo_path = ? AND kind = 'worktree' ORDER BY identity_key",
        )
        .bind(&repo_path)
        .fetch_all(&pool)
        .await
        .unwrap();
        let label_for = |key: &str| {
            rows.iter()
                .find(|(k, _)| k == key)
                .map(|(_, label)| label.as_str())
        };
        assert_eq!(label_for(&main_key), Some("main"));
        assert_eq!(label_for(&detached_key), Some(""));

        test_git(&repo, &["worktree", "remove", "--force", &detached_path]);
        std::fs::remove_dir_all(repo).unwrap();
    }

    #[tokio::test]
    async fn literal_sha_supports_sha1_and_sha256_and_zero_spawn_sha256_cache() {
        assert!(literal_sha(&"a".repeat(40)));
        assert!(literal_sha(&"A".repeat(40)));
        assert!(literal_sha(&"0123456789abcdef".repeat(4)));
        assert!(literal_sha(&"0123456789ABCDEF".repeat(4)));
        assert!(!literal_sha(&"a".repeat(39)));
        assert!(!literal_sha(&"a".repeat(41)));
        assert!(!literal_sha(&"a".repeat(63)));
        assert!(!literal_sha(&"a".repeat(65)));
        assert!(!literal_sha(&format!("{}g", "a".repeat(39))));
        assert!(!literal_sha(&format!("{}g", "a".repeat(63))));

        let repo = test_path("sha256-cache");
        std::fs::create_dir(&repo).unwrap();
        test_git(&repo, &["init", "--quiet", "--object-format=sha256"]);
        test_git(&repo, &["config", "user.name", "Test"]);
        test_git(&repo, &["config", "user.email", "test@example.com"]);
        std::fs::write(repo.join("tracked.txt"), "initial\n").unwrap();
        test_git(&repo, &["add", "tracked.txt"]);
        test_git(&repo, &["commit", "--quiet", "-m", "initial"]);
        std::fs::write(repo.join("tracked.txt"), "second\n").unwrap();
        test_git(&repo, &["add", "tracked.txt"]);
        test_git(&repo, &["commit", "--quiet", "-m", "second"]);
        let head_sha = test_rev_parse(&repo, "HEAD");
        assert_eq!(head_sha.len(), 64);

        let pool = test_pool().await;
        let repo_path = repo.to_str().unwrap().to_string();
        seed_repo(&pool, &repo_path).await;

        let first = commit_page(
            &pool,
            &repo_path,
            repo_path.clone(),
            Some(head_sha.clone()),
            None,
            None,
            None,
        )
        .await
        .unwrap();
        let (spawns, second) = spawn_counted(commit_page(
            &pool,
            &repo_path,
            repo_path.clone(),
            Some(head_sha.to_ascii_uppercase()),
            None,
            None,
            None,
        ))
        .await;
        assert_eq!(spawns, 0);
        assert_eq!(second.unwrap(), first);

        std::fs::remove_dir_all(repo).unwrap();
    }

    #[tokio::test]
    async fn git_log_disambiguates_branch_matching_tracked_filename() {
        let repo = test_repo("log-disambiguate");
        let pool = test_pool().await;
        let repo_path = repo.to_str().unwrap().to_string();
        seed_repo(&pool, &repo_path).await;
        test_git(&repo, &["checkout", "--quiet", "-b", "docs"]);
        std::fs::write(repo.join("docs"), "file sharing branch name\n").unwrap();
        test_git(&repo, &["add", "docs"]);
        test_git(&repo, &["commit", "--quiet", "-m", "branch docs"]);
        let docs_sha = test_rev_parse(&repo, "docs");
        // Also create a tracked file matching the literal SHA so git log fails
        // without `--` even after rev-parse resolves `docs` to its SHA.
        std::fs::write(repo.join(&docs_sha), "file sharing commit sha\n").unwrap();
        test_git(&repo, &["add", &docs_sha]);
        test_git(&repo, &["commit", "--quiet", "-m", "file named after sha"]);

        let page = commit_page(
            &pool,
            &repo_path,
            repo_path.clone(),
            Some(docs_sha.clone()),
            None,
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(page.commits[0].sha, docs_sha);

        let detail = commit_detail(&pool, repo_path.clone(), docs_sha.clone())
            .await
            .unwrap();
        assert_eq!(detail.sha, docs_sha);

        let by_branch = commit_page(
            &pool,
            &repo_path,
            repo_path.clone(),
            Some("docs".into()),
            None,
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(by_branch.commits[0].subject, "file named after sha");

        let detail_by_branch = commit_detail(&pool, repo_path.clone(), "docs".into())
            .await
            .unwrap();
        assert_eq!(detail_by_branch.subject, "file named after sha");

        // Remote callers also append `--` after the revision operand.
        let target = remote_target("/srv/repo");
        let remote_repo = "dev@host.example:/srv/repo";
        seed_repo(&pool, remote_repo).await;
        let log_record = format!(
            "{docs_sha}\0branch docs\0A U Thor\02026-01-02T03:04:05+00:00\0refs/heads/docs\0\n"
        );
        let (page_spawner, page_scripts) = batch_fake_spawner(vec![
            vec![(0, format!("{docs_sha}\n").into_bytes())],
            vec![(0, log_record.into_bytes())],
        ]);
        let remote_page = commit_page_remote_with(
            &page_spawner,
            &pool,
            remote_repo,
            &target,
            Some("docs".into()),
            None,
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(remote_page.commits[0].sha, docs_sha);
        {
            let page_scripts = page_scripts.lock().unwrap();
            assert_eq!(page_scripts.len(), 2);
            assert!(
                page_scripts[1].contains(&format!("'{docs_sha}' '--'")),
                "remote commit_page log must terminate revisions with `--`: {}",
                page_scripts[1]
            );
        }

        let detail_record = format!(
            "{docs_sha}\0A U Thor\0Fri Jan 2 03:04:05 2026 +0000\0\0branch docs\0body\n"
        );
        let (detail_spawner, detail_scripts) = batch_fake_spawner(vec![vec![
            (0, format!("{docs_sha}\n").into_bytes()),
            (0, detail_record.into_bytes()),
        ]]);
        let remote_detail = commit_detail_remote_with(&detail_spawner, &target, "docs")
            .await
            .unwrap();
        assert_eq!(remote_detail.sha, docs_sha);
        let detail_scripts = detail_scripts.lock().unwrap();
        assert_eq!(detail_scripts.len(), 1);
        assert!(
            detail_scripts[0].contains("'docs' '--'"),
            "remote commit_detail log must terminate revisions with `--`: {}",
            detail_scripts[0]
        );

        std::fs::remove_dir_all(repo).unwrap();
    }

    #[tokio::test]
    async fn remote_history_cache_hits_misses_and_gc_pruned_shas() {
        let pool = test_pool().await;
        let target = remote_target("/srv/repo");
        let repo_path = "dev@host.example:/srv/repo";
        seed_repo(&pool, repo_path).await;

        let head_sha = "1".repeat(40);
        let base_sha = "2".repeat(40);
        let log_records = format!(
            "{head_sha}\0feature tip\0A U Thor\02026-01-02T03:04:05+00:00\0HEAD -> refs/heads/feature, HEAD, refs/heads/feature, tag: refs/tags/v1\0{base_sha}\n\
             {base_sha}\0base commit\0A U Thor\02026-01-01T03:04:05+00:00\0refs/heads/main\0\n"
        );

        // 1. Cold symbolic HEAD open with no `against`: 2 SSH calls (Batch 1
        // rev-parse HEAD + symbolic-full-name, Batch 2 git log ... --),
        // normalizes decorations, and records the worktree branch label.
        let (cold_spawner, cold_scripts) = batch_fake_spawner(vec![
            vec![(0, format!("{head_sha}\nrefs/heads/feature\n").into_bytes())],
            vec![(0, log_records.as_bytes().to_vec())],
        ]);
        let cold_page = commit_page_remote_with(
            &cold_spawner,
            &pool,
            repo_path,
            &target,
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(cold_scripts.lock().unwrap().len(), 2);
        assert!(cold_scripts.lock().unwrap()[0]
            .contains("'rev-parse' 'HEAD^{commit}' '--symbolic-full-name' 'HEAD'"));
        assert!(cold_scripts.lock().unwrap()[1].contains(&format!("'{head_sha}' '--'")));
        assert_eq!(
            cold_page.commits[0].refs,
            ["refs/heads/feature", "tag: refs/tags/v1"]
        );
        assert_eq!(cold_page.commits[1].refs, ["refs/heads/main"]);
        let recorded: (String, String, String) = sqlx::query_as(
            "SELECT identity_key, label, head_sha FROM retrospected_surfaces \
             WHERE repo_path = ? AND kind = 'worktree'",
        )
        .bind(repo_path)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(recorded, ("/srv/repo".into(), "feature".into(), head_sha.clone()));

        // 2. Cached literal SHA serves with 0 SSH calls even when host would
        // fail GC-pruned `rev-parse` (uppercase input normalizes to lowercase).
        let (zero_spawner, zero_scripts) = batch_fake_spawner(vec![]);
        let cached_literal = commit_page_remote_with(
            &zero_spawner,
            &pool,
            repo_path,
            &target,
            Some(head_sha.to_ascii_uppercase()),
            None,
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(zero_scripts.lock().unwrap().len(), 0);
        assert_eq!(cached_literal, cold_page);

        // 3. Cold symbolic open with `against` populates page + marks, then a
        // warm symbolic open hits BOTH page and marks in 1 SSH call (Batch 1
        // rev-parse only, no git log, no rev-list).
        let (cold_marked_spawner, cold_marked_scripts) = batch_fake_spawner(vec![
            vec![
                (0, format!("{head_sha}\nrefs/heads/feature\n").into_bytes()),
                (0, format!("{base_sha}\n").into_bytes()),
            ],
            vec![(0, log_records.as_bytes().to_vec())],
            vec![(0, format!("{head_sha}\n").into_bytes())],
        ]);
        let cold_marked = commit_page_remote_with(
            &cold_marked_spawner,
            &pool,
            repo_path,
            &target,
            None,
            Some("refs/heads/main".into()),
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(cold_marked_scripts.lock().unwrap().len(), 3);
        assert!(!cold_marked.commits[0].default_base_ancestor);
        assert!(cold_marked.commits[1].default_base_ancestor);

        let (warm_spawner, warm_scripts) = batch_fake_spawner(vec![vec![
            (0, format!("{head_sha}\nrefs/heads/feature\n").into_bytes()),
            (0, format!("{base_sha}\n").into_bytes()),
        ]]);
        let warm_page = commit_page_remote_with(
            &warm_spawner,
            &pool,
            repo_path,
            &target,
            None,
            Some("refs/heads/main".into()),
            None,
            None,
        )
        .await
        .unwrap();
        {
            let warm_scripts = warm_scripts.lock().unwrap();
            assert_eq!(warm_scripts.len(), 1);
            assert!(warm_scripts[0].contains("'rev-parse'"));
            assert!(!warm_scripts[0].contains("'log'"));
            assert!(!warm_scripts[0].contains("'rev-list'"));
        }
        assert_eq!(warm_page, cold_marked);

        // 4. Cached literal SHA with symbolic `against`: resolves `against`
        // only (1 SSH call, no git log) and serves the cached page with marks.
        let (sym_against_spawner, sym_against_scripts) =
            batch_fake_spawner(vec![vec![(0, format!("{base_sha}\n").into_bytes())]]);
        let cached_with_against = commit_page_remote_with(
            &sym_against_spawner,
            &pool,
            repo_path,
            &target,
            Some(head_sha.clone()),
            Some("refs/heads/main".into()),
            None,
            None,
        )
        .await
        .unwrap();
        {
            let sym_against_scripts = sym_against_scripts.lock().unwrap();
            assert_eq!(sym_against_scripts.len(), 1);
            assert!(!sym_against_scripts[0].contains("'log'"));
        }
        assert_eq!(cached_with_against, cold_marked);

        // 5. Uncached GC-pruned literal SHA runs 1 combined batch (rev-parse +
        // log) and maps the failed rev-parse slot to `content_unavailable`.
        let pruned_sha = "9".repeat(40);
        let (pruned_spawner, pruned_scripts) = batch_fake_spawner(vec![vec![
            (128, Vec::new()),
            (128, b"fatal: bad object\n".to_vec()),
        ]]);
        let err = commit_page_remote_with(
            &pruned_spawner,
            &pool,
            repo_path,
            &target,
            Some(pruned_sha.clone()),
            None,
            None,
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, "content_unavailable");
        let pruned_scripts = pruned_scripts.lock().unwrap();
        assert_eq!(pruned_scripts.len(), 1);
        assert!(pruned_scripts[0].contains("'rev-parse'"));
        assert!(pruned_scripts[0].contains(&format!("'{pruned_sha}' '--'")));
    }

    #[tokio::test]
    async fn pre_0012_log_page_refreshes_badges_once_on_symbolic_open() {
        let repo = test_repo("pre-0012-symbolic");
        let pool = test_pool().await;
        let repo_path = repo.to_str().unwrap().to_string();
        seed_repo(&pool, &repo_path).await;
        test_git(&repo, &["branch", "-M", "main"]);
        test_git(&repo, &["tag", "v1"]);
        let head_sha = test_rev_parse(&repo, "HEAD");

        let baseline = commit_page(&pool, &repo_path, repo_path.clone(), None, None, None, None)
            .await
            .unwrap();
        let commit_shas_json = serde_json::to_string(
            &baseline
                .commits
                .iter()
                .map(|c| c.sha.as_str())
                .collect::<Vec<_>>(),
        )
        .unwrap();
        sqlx::query("DELETE FROM log_pages WHERE repo_path = ?")
            .bind(&repo_path)
            .execute(&pool)
            .await
            .unwrap();
        // Omit `commit_refs` so migration 0012's empty-string default marks a
        // pre-0012 row whose badges have not yet been backfilled.
        sqlx::query(
            "INSERT INTO log_pages (repo_path, start_sha, against_sha, skip, limit_value, commit_shas, has_more) \
             VALUES (?, ?, '', 0, 100, ?, 0)",
        )
        .bind(&repo_path)
        .bind(&head_sha)
        .bind(&commit_shas_json)
        .execute(&pool)
        .await
        .unwrap();
        let legacy = cache::lookup_log_page(&pool, &repo_path, &head_sha, "", 0, 100)
            .await
            .unwrap();
        assert!(!legacy.has_refs);
        assert!(legacy.commits[0].refs.is_empty());

        let (spawns, first) = spawn_counted(commit_page(
            &pool,
            &repo_path,
            repo_path.clone(),
            None,
            None,
            None,
            None,
        ))
        .await;
        assert_eq!(spawns, 2);
        let first = first.unwrap();
        assert_eq!(first, baseline);
        assert!(first.commits[0]
            .refs
            .contains(&"refs/heads/main".to_string()));
        assert!(first.commits[0]
            .refs
            .contains(&"tag: refs/tags/v1".to_string()));
        assert!(
            cache::lookup_log_page(&pool, &repo_path, &head_sha, "", 0, 100)
                .await
                .unwrap()
                .has_refs
        );

        let (spawns, second) = spawn_counted(commit_page(
            &pool,
            &repo_path,
            repo_path.clone(),
            None,
            None,
            None,
            None,
        ))
        .await;
        assert_eq!(spawns, 1);
        assert_eq!(second.unwrap(), first);

        // Remote symbolic open follows the same one-time backfill contract.
        let target = remote_target("/srv/repo");
        let remote_repo = "dev@host.example:/srv/repo";
        seed_repo(&pool, remote_repo).await;
        let remote_sha = "3".repeat(40);
        sqlx::query(
            "INSERT INTO commits (sha, subject, author, date, refs, parents) \
             VALUES (?, 'remote tip', 'A U Thor', '2026-01-02T03:04:05+00:00', '[]', '[]')",
        )
        .bind(&remote_sha)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO log_pages (repo_path, start_sha, against_sha, skip, limit_value, commit_shas, has_more) \
             VALUES (?, ?, '', 0, 100, ?, 0)",
        )
        .bind(remote_repo)
        .bind(&remote_sha)
        .bind(format!("[\"{remote_sha}\"]"))
        .execute(&pool)
        .await
        .unwrap();
        let log_record = format!(
            "{remote_sha}\0remote tip\0A U Thor\02026-01-02T03:04:05+00:00\0HEAD -> refs/heads/main, tag: refs/tags/v1\0\n"
        );
        let (refresh_spawner, refresh_scripts) = batch_fake_spawner(vec![
            vec![(0, format!("{remote_sha}\nrefs/heads/main\n").into_bytes())],
            vec![(0, log_record.into_bytes())],
        ]);
        let refreshed = commit_page_remote_with(
            &refresh_spawner,
            &pool,
            remote_repo,
            &target,
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(refresh_scripts.lock().unwrap().len(), 2);
        assert_eq!(
            refreshed.commits[0].refs,
            ["refs/heads/main", "tag: refs/tags/v1"]
        );
        assert!(
            cache::lookup_log_page(&pool, remote_repo, &remote_sha, "", 0, 100)
                .await
                .unwrap()
                .has_refs
        );

        let (warm_spawner, warm_scripts) = batch_fake_spawner(vec![vec![(
            0,
            format!("{remote_sha}\nrefs/heads/main\n").into_bytes(),
        )]]);
        let warm = commit_page_remote_with(
            &warm_spawner,
            &pool,
            remote_repo,
            &target,
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(warm_scripts.lock().unwrap().len(), 1);
        assert!(!warm_scripts.lock().unwrap()[0].contains("'log'"));
        assert_eq!(warm, refreshed);

        std::fs::remove_dir_all(repo).unwrap();
    }

    #[tokio::test]
    async fn pre_0012_log_page_literal_sha_backfills_live_and_falls_back_when_pruned() {
        let repo = test_repo("pre-0012-literal");
        let pool = test_pool().await;
        let repo_path = repo.to_str().unwrap().to_string();
        seed_repo(&pool, &repo_path).await;
        test_git(&repo, &["branch", "-M", "main"]);
        test_git(&repo, &["tag", "v1"]);
        let head_sha = test_rev_parse(&repo, "HEAD");

        // 1. Live local literal SHA with a pre-0012 row backfills badges once
        // and serves with 0 spawns afterward.
        let baseline = commit_page(
            &pool,
            &repo_path,
            repo_path.clone(),
            Some(head_sha.clone()),
            None,
            None,
            None,
        )
        .await
        .unwrap();
        let commit_shas_json = serde_json::to_string(
            &baseline
                .commits
                .iter()
                .map(|c| c.sha.as_str())
                .collect::<Vec<_>>(),
        )
        .unwrap();
        sqlx::query("DELETE FROM log_pages WHERE repo_path = ?")
            .bind(&repo_path)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO log_pages (repo_path, start_sha, against_sha, skip, limit_value, commit_shas, has_more) \
             VALUES (?, ?, '', 0, 100, ?, 0)",
        )
        .bind(&repo_path)
        .bind(&head_sha)
        .bind(&commit_shas_json)
        .execute(&pool)
        .await
        .unwrap();

        let (spawns, refreshed) = spawn_counted(commit_page(
            &pool,
            &repo_path,
            repo_path.clone(),
            Some(head_sha.clone()),
            None,
            None,
            None,
        ))
        .await;
        assert_eq!(spawns, 2);
        let refreshed = refreshed.unwrap();
        assert_eq!(refreshed, baseline);
        assert!(refreshed.commits[0]
            .refs
            .contains(&"tag: refs/tags/v1".to_string()));

        let (spawns, warm) = spawn_counted(commit_page(
            &pool,
            &repo_path,
            repo_path.clone(),
            Some(head_sha.clone()),
            None,
            None,
            None,
        ))
        .await;
        assert_eq!(spawns, 0);
        assert_eq!(warm.unwrap(), refreshed);

        // 2. GC-pruned local literal SHA with a pre-0012 row falls back to the
        // legacy cached page (empty refs) instead of failing content_unavailable.
        let pruned_sha = "9".repeat(40);
        sqlx::query(
            "INSERT INTO commits (sha, subject, author, date, refs, parents) \
             VALUES (?, 'pruned local', 'A U Thor', '2026-01-01T00:00:00+00:00', '[]', '[]')",
        )
        .bind(&pruned_sha)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO log_pages (repo_path, start_sha, against_sha, skip, limit_value, commit_shas, has_more) \
             VALUES (?, ?, '', 0, 100, ?, 0)",
        )
        .bind(&repo_path)
        .bind(&pruned_sha)
        .bind(format!("[\"{pruned_sha}\"]"))
        .execute(&pool)
        .await
        .unwrap();
        let fallback = commit_page(
            &pool,
            &repo_path,
            repo_path.clone(),
            Some(pruned_sha.clone()),
            None,
            None,
            None,
        )
        .await
        .unwrap();
        assert!(!fallback.has_more);
        assert_eq!(fallback.commits.len(), 1);
        assert_eq!(fallback.commits[0].sha, pruned_sha);
        assert_eq!(fallback.commits[0].subject, "pruned local");
        assert!(fallback.commits[0].refs.is_empty());

        let uncached_pruned = commit_page(
            &pool,
            &repo_path,
            repo_path.clone(),
            Some("8".repeat(40)),
            None,
            None,
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(uncached_pruned.code, "content_unavailable");

        // 3. Remote literal SHA with a pre-0012 row backfills when live and
        // falls back cleanly when GC-pruned.
        let target = remote_target("/srv/repo");
        let remote_repo = "dev@host.example:/srv/repo";
        seed_repo(&pool, remote_repo).await;
        let live_remote_sha = "4".repeat(40);
        sqlx::query(
            "INSERT INTO commits (sha, subject, author, date, refs, parents) \
             VALUES (?, 'remote live', 'A U Thor', '2026-01-02T03:04:05+00:00', '[]', '[]')",
        )
        .bind(&live_remote_sha)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO log_pages (repo_path, start_sha, against_sha, skip, limit_value, commit_shas, has_more) \
             VALUES (?, ?, '', 0, 100, ?, 0)",
        )
        .bind(remote_repo)
        .bind(&live_remote_sha)
        .bind(format!("[\"{live_remote_sha}\"]"))
        .execute(&pool)
        .await
        .unwrap();
        let live_record = format!(
            "{live_remote_sha}\0remote live\0A U Thor\02026-01-02T03:04:05+00:00\0refs/heads/release\0\n"
        );
        let (live_spawner, live_scripts) = batch_fake_spawner(vec![vec![
            (0, format!("{live_remote_sha}\n").into_bytes()),
            (0, live_record.into_bytes()),
        ]]);
        let live_page = commit_page_remote_with(
            &live_spawner,
            &pool,
            remote_repo,
            &target,
            Some(live_remote_sha.clone()),
            None,
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(live_scripts.lock().unwrap().len(), 1);
        assert_eq!(live_page.commits[0].refs, ["refs/heads/release"]);

        let (zero_spawner, zero_scripts) = batch_fake_spawner(vec![]);
        let live_warm = commit_page_remote_with(
            &zero_spawner,
            &pool,
            remote_repo,
            &target,
            Some(live_remote_sha.clone()),
            None,
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(zero_scripts.lock().unwrap().len(), 0);
        assert_eq!(live_warm, live_page);

        let pruned_remote_sha = "7".repeat(40);
        sqlx::query(
            "INSERT INTO commits (sha, subject, author, date, refs, parents) \
             VALUES (?, 'pruned remote', 'A U Thor', '2026-01-01T00:00:00+00:00', '[]', '[]')",
        )
        .bind(&pruned_remote_sha)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO log_pages (repo_path, start_sha, against_sha, skip, limit_value, commit_shas, has_more) \
             VALUES (?, ?, '', 0, 100, ?, 0)",
        )
        .bind(remote_repo)
        .bind(&pruned_remote_sha)
        .bind(format!("[\"{pruned_remote_sha}\"]"))
        .execute(&pool)
        .await
        .unwrap();
        let (pruned_spawner, pruned_scripts) = batch_fake_spawner(vec![vec![
            (128, Vec::new()),
            (128, b"fatal: bad object\n".to_vec()),
        ]]);
        let remote_fallback = commit_page_remote_with(
            &pruned_spawner,
            &pool,
            remote_repo,
            &target,
            Some(pruned_remote_sha.clone()),
            None,
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(pruned_scripts.lock().unwrap().len(), 1);
        assert!(!remote_fallback.has_more);
        assert_eq!(remote_fallback.commits.len(), 1);
        assert_eq!(remote_fallback.commits[0].sha, pruned_remote_sha);
        assert_eq!(remote_fallback.commits[0].subject, "pruned remote");
        assert!(remote_fallback.commits[0].refs.is_empty());

        std::fs::remove_dir_all(repo).unwrap();
    }

    #[tokio::test]
    async fn remote_review_patch_skips_empty_first_batch_for_literal_sha_committed_scope() {
        let target = remote_target("/srv/repo");
        let (spawner, scripts) = batch_fake_spawner(vec![vec![
            (0, b"1\t0\ttracked.txt\0".to_vec()),
            (0, b"+line\n".to_vec()),
        ]]);
        let patch = review_patch_remote_with(
            &spawner,
            &target,
            "1".repeat(40),
            "2".repeat(40),
            true,
            false,
            "tracked.txt".into(),
            false,
        )
        .await
        .unwrap();
        assert!(!patch.binary);
        assert_eq!(patch.text, "+line\n");
        let recorded = scripts.lock().unwrap();
        assert_eq!(recorded.len(), 1);
        assert!(recorded[0].contains("'diff'"));
    }

    #[test]
    fn parse_commit_detail_decodes_non_utf8_lossily() {
        let sha = "a".repeat(40);
        let mut raw = Vec::new();
        raw.extend_from_slice(sha.as_bytes());
        raw.extend_from_slice(b"\0Ren\xe9 \xff\0Fri Jan 2 03:04:05 2026 +0000\0");
        raw.extend_from_slice("b".repeat(40).as_bytes());
        raw.extend_from_slice(b"\0caf\xe9 \xff\0body \xfe\n");
        let detail = parse_commit_detail(&raw, &sha).unwrap();
        assert_eq!(detail.sha, sha);
        assert_eq!(detail.author, "Ren\u{FFFD} \u{FFFD}");
        assert_eq!(detail.subject, "caf\u{FFFD} \u{FFFD}");
        assert_eq!(detail.body, "body \u{FFFD}");
    }

    #[tokio::test]
    async fn non_utf8_patches_and_file_content_decode_lossily_while_nul_stays_binary() {
        let repo = test_repo("non-utf8-decode");
        std::fs::write(repo.join("latin1.txt"), b"caf\xe9 \xff\n").unwrap();
        std::fs::write(repo.join("bin.dat"), b"hdr\0\xff\n").unwrap();
        test_git(&repo, &["add", "latin1.txt", "bin.dat"]);
        test_git(&repo, &["commit", "--quiet", "-m", "latin1\u{1f}and\u{1e}bin"]);
        let base_sha = test_rev_parse(&repo, "HEAD");

        std::fs::write(repo.join("latin1.txt"), b"caf\xe9 updated \xfe\n").unwrap();
        std::fs::write(repo.join("bin.dat"), b"hdr\0\xfe\n").unwrap();

        let local_patch = review_patch_local(
            repo.clone(),
            base_sha.clone(),
            "HEAD".into(),
            false,
            false,
            "latin1.txt".into(),
            false,
            false,
        )
        .await
        .unwrap();
        assert!(!local_patch.binary);
        assert!(local_patch.text.contains("caf\u{FFFD}"));
        assert!(local_patch.text.contains('\u{FFFD}'));

        let bin_patch = review_patch_local(
            repo.clone(),
            base_sha.clone(),
            "HEAD".into(),
            false,
            false,
            "bin.dat".into(),
            false,
            false,
        )
        .await
        .unwrap();
        assert!(bin_patch.binary);
        assert!(bin_patch.text.is_empty());

        let pool = test_pool().await;
        let working_file = review_file_content(
            &pool,
            repo.to_str().unwrap().into(),
            None,
            base_sha.clone(),
            None,
            false,
            false,
            "latin1.txt".into(),
            false,
        )
        .await
        .unwrap();
        assert!(!working_file.binary);
        assert_eq!(working_file.text, "caf\u{FFFD} updated \u{FFFD}\n");

        let committed_file = review_file_content(
            &pool,
            repo.to_str().unwrap().into(),
            None,
            base_sha.clone(),
            Some(base_sha.clone()),
            true,
            false,
            "latin1.txt".into(),
            false,
        )
        .await
        .unwrap();
        assert!(!committed_file.binary);
        assert_eq!(committed_file.text, "caf\u{FFFD} \u{FFFD}\n");

        let bin_file = review_file_content(
            &pool,
            repo.to_str().unwrap().into(),
            None,
            base_sha,
            None,
            false,
            false,
            "bin.dat".into(),
            false,
        )
        .await
        .unwrap();
        assert!(bin_file.binary);
        assert!(bin_file.text.is_empty());

        // Real git log with NUL-delimited fields preserves \x1f and \x1e in subjects.
        let repo_str = repo.to_str().unwrap();
        seed_repo(&pool, repo_str).await;
        let page = commit_page(&pool, repo_str, repo_str.into(), None, None, None, None)
            .await
            .unwrap();
        assert_eq!(page.commits[0].subject, "latin1\u{1f}and\u{1e}bin");

        // Remote committed and untracked patches preserve raw invalid UTF-8 bytes
        // through the fake spawner and decode lossily instead of failing.
        let target = remote_target("/srv/repo");
        let (spawner, _scripts) = batch_fake_spawner(vec![
            vec![
                (0, b"1111111111111111111111111111111111111111\n".to_vec()),
                (0, b"2222222222222222222222222222222222222222\n".to_vec()),
            ],
            vec![
                (0, b"1\t1\tlatin1.txt\0".to_vec()),
                (0, b"@@ -1 +1 @@\n-caf\xe9\n+caf\xe9 \xff\n".to_vec()),
            ],
        ]);
        let remote_patch = review_patch_remote_with(
            &spawner,
            &target,
            "refs/heads/main".into(),
            "HEAD".into(),
            true,
            false,
            "latin1.txt".into(),
            false,
        )
        .await
        .unwrap();
        assert!(!remote_patch.binary);
        assert_eq!(remote_patch.text, "@@ -1 +1 @@\n-caf\u{FFFD}\n+caf\u{FFFD} \u{FFFD}\n");

        let (untracked_spawner, _scripts) = batch_fake_spawner(vec![
            vec![(0, b"latin1.txt\0".to_vec())],
            vec![
                (1, b"1\t0\tlatin1.txt\0".to_vec()),
                (1, b"@@ -0,0 +1 @@\n+caf\xe9 \xff\n".to_vec()),
            ],
        ]);
        let untracked_patch =
            review_patch_untracked_remote_with(&untracked_spawner, &target, "latin1.txt")
                .await
                .unwrap();
        assert!(!untracked_patch.binary);
        assert_eq!(untracked_patch.text, "@@ -0,0 +1 @@\n+caf\u{FFFD} \u{FFFD}\n");

        std::fs::remove_dir_all(repo).unwrap();
    }

    #[tokio::test]
    async fn partial_clone_patch_and_committed_file_classify_missing_objects() {
        let file_url = |path: &Path| {
            let plain = crate::plain_path(path);
            let normalized = plain.to_string_lossy().replace('\\', "/");
            if normalized.starts_with('/') {
                format!("file://{normalized}")
            } else {
                format!("file:///{normalized}")
            }
        };
        let seed = test_repo("partial-clone-seed");
        std::fs::write(seed.join("file.txt"), "v1\n").unwrap();
        std::fs::create_dir_all(seed.join("a/b")).unwrap();
        std::fs::write(seed.join("a/b/nested.txt"), "v1\n").unwrap();
        test_git(&seed, &["add", "file.txt", "a/b/nested.txt"]);
        test_git(&seed, &["commit", "--quiet", "-m", "v1"]);
        let base_sha = test_rev_parse(&seed, "HEAD");
        std::fs::write(seed.join("file.txt"), "v2\n").unwrap();
        std::fs::write(seed.join("a/b/nested.txt"), "v2\n").unwrap();
        test_git(&seed, &["add", "file.txt", "a/b/nested.txt"]);
        test_git(&seed, &["commit", "--quiet", "-m", "v2"]);
        let head_sha = test_rev_parse(&seed, "HEAD");

        let origin = test_path("partial-clone-origin.git");
        let bare = StdCommand::new("git")
            .args(["clone", "--quiet", "--bare"])
            .arg(&seed)
            .arg(&origin)
            .output()
            .unwrap();
        assert!(bare.status.success(), "{}", String::from_utf8_lossy(&bare.stderr));
        test_git(&origin, &["config", "uploadpack.allowFilter", "true"]);
        let origin_url = file_url(&origin);

        // (a) Blobless partial clone: review_patch_local and read_committed_file
        // classify missing blobs as partial_clone_content.
        let blobless = test_path("partial-clone-blobless");
        let cloned = StdCommand::new("git")
            .args([
                "clone",
                "--quiet",
                "--filter=blob:none",
                "--no-checkout",
                &origin_url,
            ])
            .arg(&blobless)
            .output()
            .unwrap();
        assert!(
            cloned.status.success(),
            "{}",
            String::from_utf8_lossy(&cloned.stderr)
        );
        let patch_err = review_patch_local(
            blobless.clone(),
            base_sha.clone(),
            head_sha.clone(),
            true,
            false,
            "file.txt".into(),
            false,
            false,
        )
        .await
        .unwrap_err();
        assert_eq!(patch_err.code, "partial_clone_content");

        let blob_err = read_committed_file(&blobless, &head_sha, "file.txt")
            .await
            .unwrap_err();
        assert_eq!(blob_err.code, "partial_clone_content");

        // (b) Treeless partial clone: read_committed_file classifies missing
        // tree on a valid commit as partial_clone_content.
        let treeless = test_path("partial-clone-treeless");
        let cloned = StdCommand::new("git")
            .args([
                "clone",
                "--quiet",
                "--filter=tree:0",
                "--no-checkout",
                &origin_url,
            ])
            .arg(&treeless)
            .output()
            .unwrap();
        assert!(
            cloned.status.success(),
            "{}",
            String::from_utf8_lossy(&cloned.stderr)
        );
        let tree_err = read_committed_file(&treeless, &head_sha, "file.txt")
            .await
            .unwrap_err();
        assert_eq!(tree_err.code, "partial_clone_content");

        // (b2) Depth-filtered partial clone (`--filter=tree:1`): root tree is
        // present, but read_committed_file classifies missing nested subtrees
        // (`error: Could not read <oid>`) as partial_clone_content.
        let depth_filtered = test_path("partial-clone-tree1");
        let cloned = StdCommand::new("git")
            .args([
                "clone",
                "--quiet",
                "--filter=tree:1",
                "--no-checkout",
                &origin_url,
            ])
            .arg(&depth_filtered)
            .output()
            .unwrap();
        assert!(
            cloned.status.success(),
            "{}",
            String::from_utf8_lossy(&cloned.stderr)
        );
        let nested_tree_err = read_committed_file(&depth_filtered, &head_sha, "a/b/nested.txt")
            .await
            .unwrap_err();
        assert_eq!(nested_tree_err.code, "partial_clone_content");
        let bogus_depth_filtered =
            read_committed_file(&depth_filtered, "refs/heads/does-not-exist", "a/b/nested.txt")
                .await
                .unwrap_err();
        assert_eq!(bogus_depth_filtered.code, "git_execution");

        // (c) Negative assertions: nonexistent ref in promisor repo and failures
        // in a non-promisor repo stay git_execution.
        let bogus_promisor = read_committed_file(&treeless, "refs/heads/does-not-exist", "file.txt")
            .await
            .unwrap_err();
        assert_eq!(bogus_promisor.code, "git_execution");
        let bogus_non_promisor = read_committed_file(&seed, "refs/heads/does-not-exist", "file.txt")
            .await
            .unwrap_err();
        assert_eq!(bogus_non_promisor.code, "git_execution");

        let _ = std::fs::remove_dir_all(&seed);
        let _ = std::fs::remove_dir_all(&origin);
        let _ = std::fs::remove_dir_all(&blobless);
        let _ = std::fs::remove_dir_all(&treeless);
        let _ = std::fs::remove_dir_all(&depth_filtered);
    }

    #[tokio::test]
    async fn refs_inventory_remote_uses_origin_head_and_prefers_stored_base() {
        let target = remote_target("/srv/repo");
        let refs_out = b"refs/heads/develop\nrefs/heads/feature\nrefs/remotes/origin/develop\n";

        // No stored base: origin/HEAD selects refs/remotes/origin/develop in Batch 1.
        let (spawner, scripts) = batch_fake_spawner(vec![vec![
            (0, refs_out.to_vec()),
            (0, b"origin\n".to_vec()),
            (0, b"refs/remotes/origin/develop\n".to_vec()),
        ]]);
        let inventory = refs_inventory_remote_with(&spawner, &target, None, None, None)
            .await
            .unwrap();
        assert_eq!(scripts.lock().unwrap().len(), 1);
        assert!(scripts.lock().unwrap()[0]
            .contains("'for-each-ref' 'refs/remotes/origin/HEAD' '--format=%(symref)'"));
        assert_eq!(
            inventory.default_base.as_deref(),
            Some("refs/remotes/origin/develop")
        );

        // Existing stored base wins over origin/HEAD.
        let (spawner, _scripts) = batch_fake_spawner(vec![vec![
            (0, refs_out.to_vec()),
            (0, b"origin\n".to_vec()),
            (0, b"refs/remotes/origin/develop\n".to_vec()),
        ]]);
        let inventory = refs_inventory_remote_with(
            &spawner,
            &target,
            None,
            None,
            Some("refs/heads/feature".into()),
        )
        .await
        .unwrap();
        assert_eq!(
            inventory.default_base.as_deref(),
            Some("refs/heads/feature")
        );

        // Deleted stored base falls back to origin/HEAD.
        let (spawner, _scripts) = batch_fake_spawner(vec![vec![
            (0, refs_out.to_vec()),
            (0, b"origin\n".to_vec()),
            (0, b"refs/remotes/origin/develop\n".to_vec()),
        ]]);
        let inventory = refs_inventory_remote_with(
            &spawner,
            &target,
            None,
            None,
            Some("refs/heads/gone".into()),
        )
        .await
        .unwrap();
        assert_eq!(
            inventory.default_base.as_deref(),
            Some("refs/remotes/origin/develop")
        );
    }

    #[tokio::test]
    async fn literal_against_rejects_non_commits_and_missing_shas_without_poisoning_cache() {
        let repo = test_repo("against-verify-local");
        let pool = test_pool().await;
        let repo_path = repo.to_str().unwrap().to_string();
        seed_repo(&pool, &repo_path).await;
        test_git(&repo, &["branch", "-M", "main"]);
        std::fs::write(repo.join("tracked.txt"), "base\n").unwrap();
        test_git(&repo, &["add", "tracked.txt"]);
        test_git(&repo, &["commit", "--quiet", "-m", "base commit"]);
        let main_sha = test_rev_parse(&repo, "refs/heads/main");
        test_git(&repo, &["checkout", "--quiet", "-b", "feature"]);
        std::fs::write(repo.join("feature.txt"), "feature\n").unwrap();
        test_git(&repo, &["add", "feature.txt"]);
        test_git(&repo, &["commit", "--quiet", "-m", "feature commit"]);
        let head_sha = test_rev_parse(&repo, "HEAD");
        let tree_oid = test_rev_parse(&repo, "HEAD^{tree}");
        let blob_oid = test_rev_parse(&repo, "HEAD:tracked.txt");
        let missing_40 = "f".repeat(40);
        let missing_64 = "e".repeat(64);

        // (a) Tree and blob OIDs in `against` fail with `unresolvable_ref` and
        // never write poisoned rows to `log_pages` or `ancestry_marks`.
        for bad_oid in [&tree_oid, &blob_oid] {
            for start in [None, Some(head_sha.clone())] {
                let err = commit_page(
                    &pool,
                    &repo_path,
                    repo_path.clone(),
                    start,
                    Some(bad_oid.clone()),
                    None,
                    None,
                )
                .await
                .unwrap_err();
                assert_eq!(err.code, "unresolvable_ref", "bad_oid={bad_oid}");
            }
            let log_rows: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM log_pages WHERE repo_path = ? AND against_sha = ?",
            )
            .bind(&repo_path)
            .bind(bad_oid)
            .fetch_one(&pool)
            .await
            .unwrap();
            let mark_rows: i64 =
                sqlx::query_scalar("SELECT COUNT(*) FROM ancestry_marks WHERE against_sha = ?")
                    .bind(bad_oid)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert_eq!(log_rows, 0);
            assert_eq!(mark_rows, 0);
        }

        // Defense in depth: the `^{commit}` peel rejects a tree OID directly at
        // the rev-list sink rather than walking history.
        let mut probe_commits = vec![CommitInfo {
            sha: head_sha.clone(),
            subject: "feature commit".into(),
            author: "Test".into(),
            date: "2026-01-01T00:00:00+00:00".into(),
            refs: Vec::new(),
            parents: Vec::new(),
            default_base_ancestor: false,
        }];
        let sink_err = mark_default_base_ancestors(&repo, &mut probe_commits, &tree_oid)
            .await
            .unwrap_err();
        assert_eq!(sink_err.code, "git_execution");

        // (b) Nonexistent 40- and 64-char SHAs fail with `unresolvable_ref` on
        // both non-empty and empty (`skip` past history) pages without caching.
        for missing in [&missing_40, &missing_64] {
            for skip in [None, Some(100)] {
                for start in [None, Some(head_sha.clone())] {
                    let err = commit_page(
                        &pool,
                        &repo_path,
                        repo_path.clone(),
                        start,
                        Some(missing.clone()),
                        skip,
                        None,
                    )
                    .await
                    .unwrap_err();
                    assert_eq!(err.code, "unresolvable_ref", "missing={missing} skip={skip:?}");
                }
            }
            let log_rows: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM log_pages WHERE repo_path = ? AND against_sha = ?",
            )
            .bind(&repo_path)
            .bind(missing)
            .fetch_one(&pool)
            .await
            .unwrap();
            let mark_rows: i64 =
                sqlx::query_scalar("SELECT COUNT(*) FROM ancestry_marks WHERE against_sha = ?")
                    .bind(missing)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert_eq!(log_rows, 0);
            assert_eq!(mark_rows, 0);
        }

        // (d) Warm (log_pages + ancestry_marks) hit with literal `against`
        // spawns 0 git children and preserves cached GC-pruned pages.
        let warm_seed = commit_page(
            &pool,
            &repo_path,
            repo_path.clone(),
            Some(head_sha.clone()),
            Some(main_sha.clone()),
            None,
            None,
        )
        .await
        .unwrap();
        assert!(!warm_seed.commits[0].default_base_ancestor);
        assert!(warm_seed.commits[1].default_base_ancestor);

        let (spawns, warm_hit) = spawn_counted(commit_page(
            &pool,
            &repo_path,
            repo_path.clone(),
            Some(head_sha.to_ascii_uppercase()),
            Some(main_sha.to_ascii_uppercase()),
            None,
            None,
        ))
        .await;
        assert_eq!(spawns, 0);
        assert_eq!(warm_hit.unwrap(), warm_seed);

        // Marks-miss edge case on a warm `log_pages` row with a tree OID in
        // `against` fails with `unresolvable_ref` before running rev-list.
        cache::store_log_page(
            &pool,
            &repo_path,
            &head_sha,
            &tree_oid,
            0,
            100,
            &warm_seed.commits,
            false,
        )
        .await;
        let marks_miss_err = commit_page(
            &pool,
            &repo_path,
            repo_path.clone(),
            Some(head_sha.clone()),
            Some(tree_oid.clone()),
            None,
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(marks_miss_err.code, "unresolvable_ref");
        let poisoned_marks: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM ancestry_marks WHERE against_sha = ?")
                .bind(&tree_oid)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(poisoned_marks, 0);

        // Prune `feature` and confirm warm (log_pages + ancestry_marks) still
        // serves with 0 spawns.
        test_git(&repo, &["checkout", "--quiet", "main"]);
        test_git(&repo, &["branch", "-D", "feature"]);
        test_git(&repo, &["reflog", "expire", "--expire=now", "--all"]);
        test_git(&repo, &["gc", "--prune=now"]);
        let (spawns, pruned_hit) = spawn_counted(commit_page(
            &pool,
            &repo_path,
            repo_path.clone(),
            Some(head_sha.clone()),
            Some(main_sha.clone()),
            None,
            None,
        ))
        .await;
        assert_eq!(spawns, 0);
        assert_eq!(pruned_hit.unwrap(), warm_seed);

        std::fs::remove_dir_all(repo).unwrap();
    }

    #[tokio::test]
    async fn literal_against_sha256_prefix_canonicalizes_on_page_and_marks_miss() {
        let repo = test_path("against-sha256-prefix");
        std::fs::create_dir(&repo).unwrap();
        test_git(&repo, &["init", "--quiet", "--object-format=sha256"]);
        test_git(&repo, &["config", "user.name", "Test"]);
        test_git(&repo, &["config", "user.email", "test@example.com"]);
        std::fs::write(repo.join("tracked.txt"), "base\n").unwrap();
        test_git(&repo, &["add", "tracked.txt"]);
        test_git(&repo, &["commit", "--quiet", "-m", "base"]);
        let base_sha = test_rev_parse(&repo, "HEAD");
        std::fs::write(repo.join("tracked.txt"), "feature\n").unwrap();
        test_git(&repo, &["add", "tracked.txt"]);
        test_git(&repo, &["commit", "--quiet", "-m", "feature"]);
        let head_sha = test_rev_parse(&repo, "HEAD");
        assert_eq!(base_sha.len(), 64);
        assert_eq!(head_sha.len(), 64);
        let base_prefix = base_sha[..40].to_string();

        let pool = test_pool().await;
        let repo_path = repo.to_str().unwrap().to_string();
        seed_repo(&pool, &repo_path).await;

        // 1. Page miss with 40-char SHA-256 prefix canonicalizes to 64-char OID
        // in both `log_pages` and `ancestry_marks`.
        let page = commit_page(
            &pool,
            &repo_path,
            repo_path.clone(),
            Some(head_sha.clone()),
            Some(base_prefix.clone()),
            None,
            None,
        )
        .await
        .unwrap();
        assert!(!page.commits[0].default_base_ancestor);
        assert!(page.commits[1].default_base_ancestor);
        let prefix_pages: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM log_pages WHERE repo_path = ? AND against_sha = ?",
        )
        .bind(&repo_path)
        .bind(&base_prefix)
        .fetch_one(&pool)
        .await
        .unwrap();
        let canonical_pages: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM log_pages WHERE repo_path = ? AND against_sha = ?",
        )
        .bind(&repo_path)
        .bind(&base_sha)
        .fetch_one(&pool)
        .await
        .unwrap();
        let prefix_marks: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM ancestry_marks WHERE against_sha = ?")
                .bind(&base_prefix)
                .fetch_one(&pool)
                .await
                .unwrap();
        let canonical_marks: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM ancestry_marks WHERE against_sha = ?")
                .bind(&base_sha)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(prefix_pages, 0);
        assert_eq!(canonical_pages, 1);
        assert_eq!(prefix_marks, 0);
        assert_eq!(canonical_marks, 2);

        let (spawns, warm) = spawn_counted(commit_page(
            &pool,
            &repo_path,
            repo_path.clone(),
            Some(head_sha.clone()),
            Some(base_sha.clone()),
            None,
            None,
        ))
        .await;
        assert_eq!(spawns, 0);
        assert_eq!(warm.unwrap(), page);

        // 2. Marks miss on a pre-existing `log_pages` row keyed by the 40-char
        // prefix resolves to the 64-char OID, stores marks under the canonical
        // OID, and populates the canonical `log_pages` key.
        sqlx::query("DELETE FROM ancestry_marks")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM log_pages WHERE repo_path = ?")
            .bind(&repo_path)
            .execute(&pool)
            .await
            .unwrap();
        cache::store_log_page(
            &pool,
            &repo_path,
            &head_sha,
            &base_prefix,
            0,
            100,
            &page.commits,
            false,
        )
        .await;
        let resolved_on_marks_miss = commit_page(
            &pool,
            &repo_path,
            repo_path.clone(),
            Some(head_sha.clone()),
            Some(base_prefix.clone()),
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(resolved_on_marks_miss, page);
        let prefix_marks: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM ancestry_marks WHERE against_sha = ?")
                .bind(&base_prefix)
                .fetch_one(&pool)
                .await
                .unwrap();
        let canonical_marks: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM ancestry_marks WHERE against_sha = ?")
                .bind(&base_sha)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(prefix_marks, 0);
        assert_eq!(canonical_marks, 2);
        let (spawns, canonical_hit) = spawn_counted(commit_page(
            &pool,
            &repo_path,
            repo_path.clone(),
            Some(head_sha.clone()),
            Some(base_sha.clone()),
            None,
            None,
        ))
        .await;
        assert_eq!(spawns, 0);
        assert_eq!(canonical_hit.unwrap(), page);

        std::fs::remove_dir_all(repo).unwrap();
    }

    #[tokio::test]
    async fn remote_literal_against_verifies_canonicalizes_and_keeps_warm_zero_spawn() {
        let pool = test_pool().await;
        let target = remote_target("/srv/repo");
        let repo_path = "dev@host.example:/srv/repo";
        seed_repo(&pool, repo_path).await;

        let head_sha = "1".repeat(40);
        let base_sha = "2".repeat(40);
        let tree_oid = "a".repeat(40);
        let missing_40 = "f".repeat(40);
        let missing_64 = "e".repeat(64);
        let log_records = format!(
            "{head_sha}\0feature tip\0A U Thor\02026-01-02T03:04:05+00:00\0refs/heads/feature\0{base_sha}\n\
             {base_sha}\0base commit\0A U Thor\02026-01-01T03:04:05+00:00\0refs/heads/main\0\n"
        );

        // (a) Tree OID in `against`: literal start batches rev-parse(start) +
        // log + rev-parse(against) in 1 SSH call and rejects with
        // `unresolvable_ref` without caching.
        let (spawner, scripts) = batch_fake_spawner(vec![vec![
            (0, format!("{head_sha}\n").into_bytes()),
            (0, log_records.as_bytes().to_vec()),
            (128, Vec::new()),
        ]]);
        let err = commit_page_remote_with(
            &spawner,
            &pool,
            repo_path,
            &target,
            Some(head_sha.clone()),
            Some(tree_oid.clone()),
            None,
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, "unresolvable_ref");
        {
            let recorded = scripts.lock().unwrap();
            assert_eq!(recorded.len(), 1);
            assert!(recorded[0].contains(&format!("'{tree_oid}^{{commit}}'")));
        }

        // Symbolic start + tree OID in `against`: Batch 1 resolves HEAD, Batch 2
        // batches rev-parse(against) + log (0 extra SSH round trips) and rejects.
        let (spawner, scripts) = batch_fake_spawner(vec![
            vec![(0, format!("{head_sha}\nrefs/heads/feature\n").into_bytes())],
            vec![(128, Vec::new()), (0, log_records.as_bytes().to_vec())],
        ]);
        let err = commit_page_remote_with(
            &spawner,
            &pool,
            repo_path,
            &target,
            None,
            Some(tree_oid.clone()),
            None,
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, "unresolvable_ref");
        {
            let recorded = scripts.lock().unwrap();
            assert_eq!(recorded.len(), 2);
            assert!(recorded[1].contains(&format!("'{tree_oid}^{{commit}}'")));
        }
        let tree_log_rows: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM log_pages WHERE repo_path = ? AND against_sha = ?",
        )
        .bind(repo_path)
        .bind(&tree_oid)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(tree_log_rows, 0);

        // (b) Nonexistent 40- and 64-char SHAs fail with `unresolvable_ref` on
        // both non-empty and empty (`skip` past history) pages without caching.
        for missing in [&missing_40, &missing_64] {
            for (skip, log_out) in [(None, log_records.as_bytes().to_vec()), (Some(100), Vec::new())]
            {
                let (spawner, scripts) = batch_fake_spawner(vec![vec![
                    (0, format!("{head_sha}\n").into_bytes()),
                    (0, log_out),
                    (128, Vec::new()),
                ]]);
                let err = commit_page_remote_with(
                    &spawner,
                    &pool,
                    repo_path,
                    &target,
                    Some(head_sha.clone()),
                    Some(missing.clone()),
                    skip,
                    None,
                )
                .await
                .unwrap_err();
                assert_eq!(err.code, "unresolvable_ref");
                assert_eq!(scripts.lock().unwrap().len(), 1);
            }
            let rows: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM log_pages WHERE repo_path = ? AND against_sha = ?",
            )
            .bind(repo_path)
            .bind(missing)
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(rows, 0);
        }

        // (c) 40-char SHA-256 prefix in `against` resolves to canonical 64-char
        // OID on page miss, passes `--not <canonical>^{commit}` to rev-list,
        // and stores both `log_pages` and `ancestry_marks` under the 64-char OID.
        let head_64 = "1".repeat(64);
        let base_64 = "2".repeat(64);
        let base_prefix = base_64[..40].to_string();
        let sha256_log = format!(
            "{head_64}\0sha256 feature\0A U Thor\02026-01-02T03:04:05+00:00\0refs/heads/feature\0{base_64}\n\
             {base_64}\0sha256 base\0A U Thor\02026-01-01T03:04:05+00:00\0refs/heads/main\0\n"
        );
        let (spawner, scripts) = batch_fake_spawner(vec![
            vec![
                (0, format!("{head_64}\n").into_bytes()),
                (0, sha256_log.as_bytes().to_vec()),
                (0, format!("{base_64}\n").into_bytes()),
            ],
            vec![(0, format!("{head_64}\n").into_bytes())],
        ]);
        let sha256_page = commit_page_remote_with(
            &spawner,
            &pool,
            repo_path,
            &target,
            Some(head_64.clone()),
            Some(base_prefix.clone()),
            None,
            None,
        )
        .await
        .unwrap();
        assert!(!sha256_page.commits[0].default_base_ancestor);
        assert!(sha256_page.commits[1].default_base_ancestor);
        {
            let recorded = scripts.lock().unwrap();
            assert_eq!(recorded.len(), 2);
            assert!(recorded[0].contains(&format!("'{base_prefix}^{{commit}}'")));
            assert!(recorded[1].contains(&format!("'--not' '{base_64}^{{commit}}'")));
        }
        let prefix_pages: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM log_pages WHERE repo_path = ? AND against_sha = ?",
        )
        .bind(repo_path)
        .bind(&base_prefix)
        .fetch_one(&pool)
        .await
        .unwrap();
        let canonical_pages: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM log_pages WHERE repo_path = ? AND against_sha = ?",
        )
        .bind(repo_path)
        .bind(&base_64)
        .fetch_one(&pool)
        .await
        .unwrap();
        let prefix_marks: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM ancestry_marks WHERE against_sha = ?")
                .bind(&base_prefix)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(prefix_pages, 0);
        assert_eq!(canonical_pages, 1);
        assert_eq!(prefix_marks, 0);

        // (d) Warm (log_pages + ancestry_marks) hit with literal `against`
        // (uppercase) serves with 0 SSH calls.
        let (zero_spawner, zero_scripts) = batch_fake_spawner(vec![]);
        let warm = commit_page_remote_with(
            &zero_spawner,
            &pool,
            repo_path,
            &target,
            Some(head_64.to_ascii_uppercase()),
            Some(base_64.to_ascii_uppercase()),
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(zero_scripts.lock().unwrap().len(), 0);
        assert_eq!(warm, sha256_page);

        // Marks-miss edge case on a warm `log_pages` row:
        // 1) Tree OID in `against` batches rev-parse + rev-list(... --not tree^{commit})
        //    in 1 SSH call and rejects with `unresolvable_ref`.
        cache::store_log_page(
            &pool,
            repo_path,
            &head_64,
            &tree_oid,
            0,
            100,
            &sha256_page.commits,
            false,
        )
        .await;
        let (spawner, scripts) = batch_fake_spawner(vec![vec![
            (128, Vec::new()),
            (128, Vec::new()),
        ]]);
        let err = commit_page_remote_with(
            &spawner,
            &pool,
            repo_path,
            &target,
            Some(head_64.clone()),
            Some(tree_oid.clone()),
            None,
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, "unresolvable_ref");
        {
            let recorded = scripts.lock().unwrap();
            assert_eq!(recorded.len(), 1);
            assert!(recorded[0].contains(&format!("'{tree_oid}^{{commit}}'")));
            assert!(recorded[0].contains(&format!("'--not' '{tree_oid}^{{commit}}'")));
        }

        // 2) 40-char SHA-256 prefix on a marks miss canonicalizes in 1 SSH call
        //    and stores marks + canonical log_page under the 64-char OID.
        sqlx::query("DELETE FROM ancestry_marks")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM log_pages WHERE repo_path = ?")
            .bind(repo_path)
            .execute(&pool)
            .await
            .unwrap();
        cache::store_log_page(
            &pool,
            repo_path,
            &head_64,
            &base_prefix,
            0,
            100,
            &sha256_page.commits,
            false,
        )
        .await;
        let (spawner, scripts) = batch_fake_spawner(vec![vec![
            (0, format!("{base_64}\n").into_bytes()),
            (0, format!("{head_64}\n").into_bytes()),
        ]]);
        let marks_miss_page = commit_page_remote_with(
            &spawner,
            &pool,
            repo_path,
            &target,
            Some(head_64.clone()),
            Some(base_prefix.clone()),
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(marks_miss_page, sha256_page);
        assert_eq!(scripts.lock().unwrap().len(), 1);
        let prefix_marks: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM ancestry_marks WHERE against_sha = ?")
                .bind(&base_prefix)
                .fetch_one(&pool)
                .await
                .unwrap();
        let canonical_marks: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM ancestry_marks WHERE against_sha = ?")
                .bind(&base_64)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(prefix_marks, 0);
        assert_eq!(canonical_marks, 2);
        let (zero_spawner, zero_scripts) = batch_fake_spawner(vec![]);
        let canonical_warm = commit_page_remote_with(
            &zero_spawner,
            &pool,
            repo_path,
            &target,
            Some(head_64.clone()),
            Some(base_64.clone()),
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(zero_scripts.lock().unwrap().len(), 0);
        assert_eq!(canonical_warm, sha256_page);

        // (e) Uppercase 40-char hex branch shorthand preserves its original uppercase
        //     spelling on remote rev-parse (and rev-list on marks miss) across all
        //     three cold/marks-miss paths while cache lookups stay lowercase.
        let upper_against = "A".repeat(40);
        let lower_against = upper_against.to_ascii_lowercase();
        let resolved_against = "3".repeat(40);
        let fresh_head = "4".repeat(40);
        let fresh_log = format!(
            "{fresh_head}\0tip\0A U Thor\02026-01-02T03:04:05+00:00\0refs/heads/feature\0{resolved_against}\n\
             {resolved_against}\0base\0A U Thor\02026-01-01T03:04:05+00:00\0refs/heads/main\0\n"
        );

        // 1) Literal start + page miss: rev-parse receives uppercase spelling.
        let (spawner, scripts) = batch_fake_spawner(vec![
            vec![
                (0, format!("{fresh_head}\n").into_bytes()),
                (0, fresh_log.as_bytes().to_vec()),
                (0, format!("{resolved_against}\n").into_bytes()),
            ],
            vec![(0, format!("{fresh_head}\n").into_bytes())],
        ]);
        let page = commit_page_remote_with(
            &spawner,
            &pool,
            repo_path,
            &target,
            Some(fresh_head.clone()),
            Some(upper_against.clone()),
            None,
            None,
        )
        .await
        .unwrap();
        assert!(!page.commits[0].default_base_ancestor);
        assert!(page.commits[1].default_base_ancestor);
        assert!(scripts.lock().unwrap()[0].contains(&format!("'{upper_against}^{{commit}}'")));

        // 2) Symbolic start + page miss: rev-parse receives uppercase spelling.
        sqlx::query("DELETE FROM log_pages WHERE repo_path = ?")
            .bind(repo_path)
            .execute(&pool)
            .await
            .unwrap();
        let (spawner, scripts) = batch_fake_spawner(vec![
            vec![(0, format!("{fresh_head}\nrefs/heads/feature\n").into_bytes())],
            vec![
                (0, format!("{resolved_against}\n").into_bytes()),
                (0, fresh_log.as_bytes().to_vec()),
            ],
            vec![(0, format!("{fresh_head}\n").into_bytes())],
        ]);
        commit_page_remote_with(
            &spawner,
            &pool,
            repo_path,
            &target,
            None,
            Some(upper_against.clone()),
            None,
            None,
        )
        .await
        .unwrap();
        assert!(scripts.lock().unwrap()[1].contains(&format!("'{upper_against}^{{commit}}'")));

        // 3) Warm page hit (keyed lowercase) + marks miss: both rev-parse and rev-list
        //    receive the caller's original uppercase spelling.
        sqlx::query("DELETE FROM ancestry_marks")
            .execute(&pool)
            .await
            .unwrap();
        cache::store_log_page(
            &pool,
            repo_path,
            &fresh_head,
            &lower_against,
            0,
            100,
            &page.commits,
            false,
        )
        .await;
        let (spawner, scripts) = batch_fake_spawner(vec![vec![
            (0, format!("{resolved_against}\n").into_bytes()),
            (0, format!("{fresh_head}\n").into_bytes()),
        ]]);
        commit_page_remote_with(
            &spawner,
            &pool,
            repo_path,
            &target,
            Some(fresh_head.clone()),
            Some(upper_against.clone()),
            None,
            None,
        )
        .await
        .unwrap();
        {
            let recorded = scripts.lock().unwrap();
            assert_eq!(recorded.len(), 1);
            assert!(recorded[0].contains(&format!("'{upper_against}^{{commit}}'")));
            assert!(recorded[0].contains(&format!("'--not' '{upper_against}^{{commit}}'")));
        }
    }

    #[tokio::test]
    async fn remote_untracked_patch_resolves_tilde_and_relative_roots_and_rejects_malformed() {
        // 1. Tilde target batches `rev-parse --show-toplevel` into the untracked
        //    check batch (0 extra SSH round trips) and diffs the resolved root.
        let tilde_target =
            RemoteTarget::from_parts(Some("dev"), "host.example", None, "~/repos/demo").unwrap();
        let (spawner, scripts) = batch_fake_spawner(vec![
            vec![
                (0, b"new.txt\0".to_vec()),
                (0, b"/home/dev/repos/demo\n".to_vec()),
            ],
            vec![
                (1, b"1\t0\tnew.txt\0".to_vec()),
                (1, b"@@ -0,0 +1 @@\n+hello\n".to_vec()),
            ],
        ]);
        let patch = review_patch_untracked_remote_with(&spawner, &tilde_target, "new.txt")
            .await
            .unwrap();
        assert!(!patch.binary);
        assert_eq!(patch.text, "@@ -0,0 +1 @@\n+hello\n");
        {
            let recorded = scripts.lock().unwrap();
            assert_eq!(recorded.len(), 2);
            assert!(recorded[0].contains("'rev-parse' '--show-toplevel'"));
            assert!(recorded[1].contains("'/home/dev/repos/demo/new.txt'"));
            assert!(!recorded[1].contains("'~/repos/demo/new.txt'"));
        }

        // 2. Relative target preserves trailing spaces in the resolved root on LF output.
        let rel_target =
            RemoteTarget::from_parts(Some("dev"), "host.example", None, "repos/demo").unwrap();
        let (spawner, scripts) = batch_fake_spawner(vec![
            vec![
                (0, b"new.txt\0".to_vec()),
                (0, b"/home/dev/my repo \n".to_vec()),
            ],
            vec![
                (1, b"1\t0\tnew.txt\0".to_vec()),
                (1, b"@@ -0,0 +1 @@\n+space\n".to_vec()),
            ],
        ]);
        let patch = review_patch_untracked_remote_with(&spawner, &rel_target, "new.txt")
            .await
            .unwrap();
        assert_eq!(patch.text, "@@ -0,0 +1 @@\n+space\n");
        {
            let recorded = scripts.lock().unwrap();
            assert_eq!(recorded.len(), 2);
            assert!(recorded[1].contains("'/home/dev/my repo /new.txt'"));
        }

        // 3. Malformed `--show-toplevel` outputs (including trailing CR in CRLF)
        //    fail closed with `git_output_malformed` before spawning the diff batch.
        for bad_root in [
            b"".as_slice(),
            b"\n".as_slice(),
            b"repos/demo\n".as_slice(),
            b"/\n".as_slice(),
            b"//srv/repo\n".as_slice(),
            b"/srv/a\n/srv/b\n".as_slice(),
            b"/srv/\x00bad\n".as_slice(),
            b"/srv/\xff\n".as_slice(),
            b"/home/dev/my repo \r\n".as_slice(),
        ] {
            let (spawner, scripts) = batch_fake_spawner(vec![vec![
                (0, b"new.txt\0".to_vec()),
                (0, bad_root.to_vec()),
            ]]);
            let err = review_patch_untracked_remote_with(&spawner, &rel_target, "new.txt")
                .await
                .unwrap_err();
            assert_eq!(err.code, "git_output_malformed", "bad_root={bad_root:?}");
            assert_eq!(scripts.lock().unwrap().len(), 1);
        }

        // 4. Failed `--show-toplevel` fails closed before the diff batch.
        let (spawner, scripts) = batch_fake_spawner(vec![vec![
            (0, b"new.txt\0".to_vec()),
            (128, Vec::new()),
        ]]);
        let err = review_patch_untracked_remote_with(&spawner, &tilde_target, "new.txt")
            .await
            .unwrap_err();
        assert_eq!(err.code, "git_execution");
        assert_eq!(scripts.lock().unwrap().len(), 1);

        // 5. Absolute targets keep the single-fragment check batch.
        let abs_target = remote_target("/srv/repo");
        let (spawner, scripts) = batch_fake_spawner(vec![
            vec![(0, b"new.txt\0".to_vec())],
            vec![
                (1, b"1\t0\tnew.txt\0".to_vec()),
                (1, b"@@ -0,0 +1 @@\n+abs\n".to_vec()),
            ],
        ]);
        let patch = review_patch_untracked_remote_with(&spawner, &abs_target, "new.txt")
            .await
            .unwrap();
        assert_eq!(patch.text, "@@ -0,0 +1 @@\n+abs\n");
        let recorded = scripts.lock().unwrap();
        assert_eq!(recorded.len(), 2);
        assert!(!recorded[0].contains("'--show-toplevel'"));
        assert!(recorded[1].contains("'/srv/repo/new.txt'"));
    }
}
