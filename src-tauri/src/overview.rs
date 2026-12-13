use crate::git::{
    dir_git_command, git_args, git_execution_error, is_default_row, parse_branch_records,
    parse_worktrees, primary_branch_preferring, read_target, run_git, run_git_command,
    run_remote_batch_with, BatchFragment, BranchRecord, BranchSummary, ReadTarget, RemoteTarget,
};
use crate::store::repo_default_base_in_pool;
use crate::CommandError;
use serde::Serialize;
use sqlx::SqlitePool;
use std::collections::HashSet;
use std::path::Path;

#[derive(Debug, Serialize)]
pub struct BranchInventory {
    pub default_branch: Option<String>,
    pub origin_url: Option<String>,
    pub remote_branch_count: u32,
    pub branches: Vec<BranchSummary>,
    pub remote_branches: Vec<BranchSummary>,
}

// One bounded pass over refs/heads and refs/remotes gives the project page
// almost everything: per-branch HEAD, last-commit identity, upstream and its
// ahead/behind track, plus one --merged pass resolving which tips the
// default branch already contains. Local branches checked out in worktrees
// without an upstream get one extra rev-list --count against the default
// branch, so agent-created branches still show their divergence from main;
// remote branches never trigger the fallback probe. The optional fallback
// probe and origin URL degrade to empty values on failure without sinking
// the inventory; structural Git failures still error.
// for-each-ref does not reliably expand %xNN hex escapes (that is a git log
// pretty-format feature), so the record and field separators are embedded as
// literal control characters; the spawn passes args without a shell. The
// parser tolerates these bytes appearing inside commit metadata. Subjects may
// contain any character except the separators, mirroring parse_commits.
const BRANCH_FORMAT: &str = "--format=%(refname)\u{1f}%(objectname)\u{1f}%(committerdate:unix)\u{1f}%(authorname)\u{1f}%(contents:subject)\u{1f}%(upstream)\u{1f}%(upstream:track)\u{1e}";
const BRANCH_INVENTORY_ENV: &[(&str, &str)] = &[("LC_ALL", "C"), ("LANG", "C")];

pub(crate) async fn branch_inventory(
    pool: &SqlitePool,
    path: String,
) -> Result<BranchInventory, CommandError> {
    let stored = repo_default_base_in_pool(pool, &path).await;
    match read_target(pool, &path).await? {
        ReadTarget::Local(path) => branch_inventory_local(&path, stored).await,
        ReadTarget::Remote(target) => branch_inventory_remote(&target, stored.as_deref()).await,
    }
}

fn branch_inventory_command(path: &Path) -> Result<tokio::process::Command, CommandError> {
    dir_git_command(
        path,
        &["for-each-ref", "refs/heads", "refs/remotes", BRANCH_FORMAT],
        BRANCH_INVENTORY_ENV,
    )
}

async fn branch_inventory_local(path: &Path, stored: Option<String>) -> Result<BranchInventory, CommandError> {
    let (exit_code, stdout, stderr) = run_git_command(branch_inventory_command(path)?).await?;
    if exit_code != 0 {
        return Err(git_execution_error(&stderr));
    }
    let records = parse_branch_records(&stdout)?;
    // The symbolic refs/remotes/<remote>/HEAD is a pointer, not a branch.
    let local: Vec<&BranchRecord> = records
        .iter()
        .filter(|record| record.ref_name.starts_with("refs/heads/"))
        .collect();
    let remote: Vec<&BranchRecord> = records
        .iter()
        .filter(|record| {
            record.ref_name.starts_with("refs/remotes/") && !record.ref_name.ends_with("/HEAD")
        })
        .collect();

    let origin_url = origin_url(path).await;

    let heads: Vec<String> = local
        .iter()
        .map(|record| record.ref_name.clone())
        .collect();
    let remote_names: Vec<String> = remote
        .iter()
        .map(|record| record.ref_name.clone())
        .collect();
    let preferred = crate::review::preferred_base(path, &heads, &remote_names, stored.as_deref()).await;
    let default_branch = primary_branch_preferring(&heads, &remote_names, preferred.as_deref()).map(str::to_string);
    // The default contains itself and its remote-tracking twin reads as
    // merged whenever local main is current; neither row may wear the
    // merged flag, in the UI or in what list_review_targets reports.
    let default_row = |refname: &str| {
        default_branch.as_deref().is_some_and(|default| is_default_row(refname, default))
    };

    // One --merged pass answers for every ref at once; no per-branch
    // merge-base probes.
    let merged = match default_branch.as_deref() {
        Some(base) => merged_refs(path, base).await,
        None => HashSet::new(),
    };

    // The fallback is bounded by the worktree count: only local branches
    // actually checked out somewhere get an extra probe.
    let worktree_branches = worktree_branches(path).await;
    let mut branches = Vec::with_capacity(local.len());
    for record in &local {
        let counts = match record.upstream.as_deref() {
            Some(_) => parse_track(&record.track),
            None => {
                let fallback = default_branch.as_deref().filter(|base| {
                    *base != record.ref_name && worktree_branches.contains(&record.ref_name)
                });
                match fallback {
                    Some(base) => {
                        ahead_behind_vs(path, base, &record.ref_name)
                            .await
                            .unwrap_or(None)
                    }
                    None => None,
                }
            }
        };
        let (ahead, behind) = match counts {
            Some((ahead, behind)) => (Some(ahead), Some(behind)),
            None => (None, None),
        };
        let is_default = default_row(&record.ref_name);
        branches.push(branch_summary(
            record,
            ahead,
            behind,
            merged.contains(&record.ref_name) && !is_default,
        ));
    }
    // Remote-tracking branches carry no meaningful upstream track of their
    // own; their sync columns stay unknown.
    let remote_branches: Vec<BranchSummary> = remote
        .iter()
        .map(|record| {
            let is_default = default_row(&record.ref_name);
            branch_summary(record, None, None, merged.contains(&record.ref_name) && !is_default)
        })
        .collect();

    Ok(BranchInventory {
        default_branch,
        origin_url,
        remote_branch_count: remote_branches.len() as u32,
        branches,
        remote_branches,
    })
}

fn branch_summary(
    record: &BranchRecord,
    ahead: Option<u32>,
    behind: Option<u32>,
    merged: bool,
) -> BranchSummary {
    BranchSummary {
        ref_name: record.ref_name.clone(),
        head: record.head.clone(),
        author: record.author.clone(),
        subject: record.subject.clone(),
        commit_date: record.commit_date,
        upstream: record.upstream.clone(),
        ahead,
        behind,
        merged,
    }
}

// The remote inventory rides at most two batched invocations: the
// unconditional reads (branch records, origin URL, worktree list, origin/HEAD)
// in one, then the conditional merged/fallback probes, which need the resolved
// default branch, in a second sized exactly to what is needed. Batch-level
// failures propagate like local spawn failures; fragment-level failures
// degrade exactly like the local probes.
async fn branch_inventory_remote(target: &RemoteTarget, preferred: Option<&str>) -> Result<BranchInventory, CommandError> {
    branch_inventory_remote_with(&crate::git::process_spawner(), target, preferred).await
}

async fn branch_inventory_remote_with(
    spawner: &crate::git::Spawner,
    target: &RemoteTarget,
    preferred: Option<&str>,
) -> Result<BranchInventory, CommandError> {
    let unconditional = run_remote_batch_with(
        spawner,
        target,
        &[
            crate::git::batch_fragment(vec![
                "for-each-ref".into(),
                "refs/heads".into(),
                "refs/remotes".into(),
                BRANCH_FORMAT.into(),
            ]),
            crate::git::batch_fragment(vec![
                "config".into(),
                "--get".into(),
                "remote.origin.url".into(),
            ]),
            crate::git::worktree_list_fragment(),
            crate::git::batch_fragment(vec![
                "for-each-ref".into(),
                "refs/remotes/origin/HEAD".into(),
                "--format=%(symref)".into(),
            ]),
        ],
    )
    .await?;
    let records = parse_branch_records(&unconditional.ok(0)?.stdout)?;
    let origin_url = match unconditional.ok(1) {
        Ok(fragment) => {
            let url = String::from_utf8_lossy(&fragment.stdout).trim().to_string();
            (!url.is_empty()).then_some(url)
        }
        Err(_) => None,
    };
    let worktree_branches: Vec<String> = parse_worktrees(&unconditional.ok(2)?.stdout)?
        .into_iter()
        .filter(|worktree| worktree.branch.starts_with("refs/heads/"))
        .map(|worktree| worktree.branch)
        .collect();
    let origin_head = unconditional
        .ok(3)
        .ok()
        .and_then(|fragment| crate::review::parse_origin_head(&fragment.stdout));

    // The symbolic refs/remotes/<remote>/HEAD is a pointer, not a branch.
    let local: Vec<&BranchRecord> = records
        .iter()
        .filter(|record| record.ref_name.starts_with("refs/heads/"))
        .collect();
    let remote: Vec<&BranchRecord> = records
        .iter()
        .filter(|record| {
            record.ref_name.starts_with("refs/remotes/") && !record.ref_name.ends_with("/HEAD")
        })
        .collect();
    let heads: Vec<String> = local
        .iter()
        .map(|record| record.ref_name.clone())
        .collect();
    let remote_names: Vec<String> = remote
        .iter()
        .map(|record| record.ref_name.clone())
        .collect();
    let effective_preferred =
        crate::review::select_preferred_base(&heads, &remote_names, preferred, origin_head);
    let default_branch =
        primary_branch_preferring(&heads, &remote_names, effective_preferred.as_deref())
            .map(str::to_string);
    // The default's own rows never wear the merged flag; see the local
    // inventory.
    let default_row = |refname: &str| {
        default_branch.as_deref().is_some_and(|default| is_default_row(refname, default))
    };

    let mut second: Vec<BatchFragment> = Vec::new();
    let mut merged_slot = None;
    if let Some(base) = default_branch.as_deref() {
        merged_slot = Some(second.len());
        second.push(crate::git::batch_fragment(vec![
            "for-each-ref".into(),
            "refs/heads".into(),
            "refs/remotes".into(),
            format!("--merged={base}"),
            "--format=%(refname)".into(),
        ]));
    }
    // The fallback is bounded by the worktree count: only local branches
    // actually checked out somewhere get an extra probe.
    let mut fallbacks: Vec<(String, Option<(u32, u32)>)> = Vec::new();
    for record in &local {
        let fallback = record
            .upstream
            .is_none()
            .then(|| {
                default_branch.as_deref().filter(|base| {
                    *base != record.ref_name && worktree_branches.contains(&record.ref_name)
                })
            })
            .flatten();
        if let Some(base) = fallback {
            fallbacks.push((record.ref_name.clone(), None));
            second.push(crate::git::batch_fragment(vec![
                "rev-list".into(),
                "--left-right".into(),
                "--count".into(),
                format!("{base}...{}", record.ref_name),
            ]));
        }
    }

    let mut merged = HashSet::new();
    if !second.is_empty() {
        let probed = run_remote_batch_with(spawner, target, &second).await?;
        if let Some(slot) = merged_slot {
            if let Ok(fragment) = probed.ok(slot) {
                merged.extend(
                    String::from_utf8_lossy(&fragment.stdout)
                        .lines()
                        .map(str::to_string),
                );
            }
        }
        for (offset, (_, counts)) in fallbacks.iter_mut().enumerate() {
            let slot = merged_slot.map_or(0, |merged| merged + 1) + offset;
            *counts = probed
                .ok(slot)
                .ok()
                .and_then(|fragment| parse_ahead_behind(&fragment.stdout).ok())
                .flatten();
        }
    }

    let mut branches = Vec::with_capacity(local.len());
    for record in &local {
        let counts = match record.upstream.as_deref() {
            Some(_) => parse_track(&record.track),
            None => fallbacks
                .iter()
                .find(|(ref_name, _)| *ref_name == record.ref_name)
                .and_then(|(_, counts)| *counts),
        };
        let (ahead, behind) = match counts {
            Some((ahead, behind)) => (Some(ahead), Some(behind)),
            None => (None, None),
        };
        let is_default = default_row(&record.ref_name);
        branches.push(branch_summary(
            record,
            ahead,
            behind,
            merged.contains(&record.ref_name) && !is_default,
        ));
    }
    // Remote-tracking branches carry no meaningful upstream track of their
    // own; their sync columns stay unknown.
    let remote_branches: Vec<BranchSummary> = remote
        .iter()
        .map(|record| {
            let is_default = default_row(&record.ref_name);
            branch_summary(record, None, None, merged.contains(&record.ref_name) && !is_default)
        })
        .collect();

    Ok(BranchInventory {
        default_branch,
        origin_url,
        remote_branch_count: remote_branches.len() as u32,
        branches,
        remote_branches,
    })
}

// `--merged` lists refs whose tip the base already contains, i.e. fully
// merged work. A failed probe degrades to an empty set like the other
// optional inventory extras: branches stay unmarked rather than sinking
// the inventory.
async fn merged_refs(path: &Path, base: &str) -> HashSet<String> {
    let owned_args = vec![
        "for-each-ref".to_string(),
        "refs/heads".to_string(),
        "refs/remotes".to_string(),
        format!("--merged={base}"),
        "--format=%(refname)".to_string(),
    ];
    let args = git_args(&owned_args);
    let Ok((exit_code, stdout, _)) = run_git(path, &args).await else {
        return HashSet::new();
    };
    if exit_code != 0 {
        return HashSet::new();
    }
    std::str::from_utf8(&stdout)
        .map(|text| text.lines().map(str::to_string).collect())
        .unwrap_or_default()
}

// `%(upstream:track)` shapes: "" when in sync, "[ahead N]", "[behind N]",
// "[ahead N, behind M]", "[gone]" when the upstream ref no longer exists.
// Anything unparseable counts as unknown.
fn parse_track(track: &str) -> Option<(u32, u32)> {
    let inner = track.trim().trim_start_matches('[').trim_end_matches(']');
    if inner.is_empty() {
        return Some((0, 0));
    }
    let mut ahead = 0;
    let mut behind = 0;
    for part in inner.split(',') {
        let part = part.trim();
        let Some((kind, count)) = part.split_once(' ') else {
            return None;
        };
        let Ok(count) = count.trim().parse::<u32>() else {
            return None;
        };
        match kind {
            "ahead" => ahead = count,
            "behind" => behind = count,
            _ => return None,
        }
    }
    Some((ahead, behind))
}

async fn ahead_behind_vs(
    path: &Path,
    base: &str,
    branch: &str,
) -> Result<Option<(u32, u32)>, CommandError> {
    let owned_args = vec![
        "rev-list".to_string(),
        "--left-right".to_string(),
        "--count".to_string(),
        format!("{base}...{branch}"),
    ];
    let args = git_args(&owned_args);
    let (exit_code, stdout, _) = run_git(path, &args).await?;
    if exit_code != 0 {
        return Ok(None);
    }
    parse_ahead_behind(&stdout)
}

fn parse_ahead_behind(stdout: &[u8]) -> Result<Option<(u32, u32)>, CommandError> {
    let text = std::str::from_utf8(stdout)
        .map_err(|_| CommandError::new("git_output_malformed", "Git returned invalid count data."))?;
    let mut parts = text.split_whitespace();
    let behind = parts.next().and_then(|value| value.parse::<u32>().ok());
    let ahead = parts.next().and_then(|value| value.parse::<u32>().ok());
    Ok(match (behind, ahead) {
        (Some(behind), Some(ahead)) => Some((ahead, behind)),
        _ => None,
    })
}

async fn origin_url(path: &Path) -> Option<String> {
    // --default= keeps a repository without an origin remote off the failed
    // command log; --get alone exits 1 for the missing key.
    let (exit_code, stdout, _) = run_git(path, &["config", "--get", "--default=", "remote.origin.url"])
        .await
        .ok()?;
    if exit_code != 0 {
        return None;
    }
    let url = std::str::from_utf8(&stdout).ok()?.trim();
    (!url.is_empty()).then(|| url.to_string())
}

async fn worktree_branches(path: &Path) -> Vec<String> {
    let (exit_code, stdout, _) = match run_git(
        path,
        &[
            "-c",
            "core.quotePath=false",
            "worktree",
            "list",
            "--porcelain",
        ],
    )
    .await
    {
        Ok(result) => result,
        Err(_) => return Vec::new(),
    };
    if exit_code != 0 {
        return Vec::new();
    }
    parse_worktrees(&stdout)
        .unwrap_or_default()
        .into_iter()
        .filter(|worktree| worktree.branch.starts_with("refs/heads/"))
        .map(|worktree| worktree.branch)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::batch_fake_spawner;
    use crate::testutil::{test_git, test_path, test_pool, test_repo};
    use std::process::Command as StdCommand;

    #[test]
    fn track_text_resolves_to_counts() {
        assert_eq!(parse_track(""), Some((0, 0)));
        assert_eq!(parse_track("[ahead 2]"), Some((2, 0)));
        assert_eq!(parse_track("[behind 3]"), Some((0, 3)));
        assert_eq!(parse_track("[ahead 1, behind 4]"), Some((1, 4)));
        assert_eq!(parse_track("[gone]"), None);
        assert_eq!(parse_track("[ahead x]"), None);
        assert_eq!(parse_track("[sideways 2]"), None);
    }

    #[tokio::test]
    async fn inventory_reports_history_sync_and_fallback_counts() {
        let repo = test_repo("inventory-main");
        // The init default branch is environment-dependent; pin it.
        test_git(&repo, &["branch", "-M", "master"]);

        // feature: one commit ahead of main, no upstream; the fallback
        // computes its divergence from the default branch.
        test_git(&repo, &["checkout", "--quiet", "-b", "feature"]);
        std::fs::write(repo.join("feature.txt"), "feature\n").unwrap();
        test_git(&repo, &["add", "feature.txt"]);
        test_git(&repo, &["commit", "--quiet", "-m", "feature work"]);
        test_git(&repo, &["checkout", "--quiet", "master"]);
        // main moves on, leaving feature also behind.
        std::fs::write(repo.join("tracked.txt"), "changed\n").unwrap();
        test_git(&repo, &["commit", "--quiet", "-am", "main moves"]);
        // Fake an upstream for master: the remote must exist in config for
        // %(upstream) to resolve, then the tracking ref pins its position.
        test_git(
            &repo,
            &["remote", "add", "origin", repo.to_str().unwrap()],
        );
        test_git(
            &repo,
            &[
                "update-ref",
                "refs/remotes/origin/master",
                &crate::testutil::test_rev_parse(&repo, "master"),
            ],
        );
        test_git(&repo, &["config", "branch.master.remote", "origin"]);
        test_git(&repo, &["config", "branch.master.merge", "refs/heads/master"]);

        let pool = test_pool().await;
        let inventory = branch_inventory(&pool, repo.to_str().unwrap().into())
            .await
            .unwrap();
        assert_eq!(inventory.default_branch, Some("refs/heads/master".into()));
        // The fake remote points at the repository itself.
        assert_eq!(
            inventory.origin_url.as_deref(),
            Some(repo.to_str().unwrap())
        );
        assert_eq!(inventory.remote_branch_count, 1);
        let remote_master = inventory
            .remote_branches
            .iter()
            .find(|branch| branch.ref_name == "refs/remotes/origin/master")
            .unwrap();
        assert_eq!(remote_master.subject, "main moves");
        assert_eq!(remote_master.upstream, None);
        assert_eq!((remote_master.ahead, remote_master.behind), (None, None));
        // The default's remote-tracking twin is contained by the --merged
        // pass, yet it must not read as merged.
        assert!(!remote_master.merged);

        let master = inventory
            .branches
            .iter()
            .find(|branch| branch.ref_name == "refs/heads/master")
            .unwrap();
        assert_eq!((master.ahead, master.behind), (Some(0), Some(0)));
        assert!(!master.merged);
        assert_eq!(master.subject, "main moves");
        assert_eq!(master.author, "WorktreeView Tests");
        assert_eq!(
            master.upstream.as_deref(),
            Some("refs/remotes/origin/master")
        );

        let feature = inventory
            .branches
            .iter()
            .find(|branch| branch.ref_name == "refs/heads/feature")
            .unwrap();
        // No upstream and not checked out in any worktree: the fallback
        // probe is bounded to worktree branches, so this stays unknown.
        assert_eq!(feature.upstream, None);
        assert_eq!((feature.ahead, feature.behind), (None, None));
        assert!(!feature.merged);
        assert_eq!(feature.subject, "feature work");

        std::fs::remove_dir_all(repo).unwrap();
    }

    #[tokio::test]
    async fn inventory_reads_the_origin_url_when_configured() {
        let repo = test_repo("inventory-origin");
        test_git(
            &repo,
            &[
                "remote",
                "add",
                "origin",
                "https://github.com/example/demo.git",
            ],
        );
        let pool = test_pool().await;
        let inventory = branch_inventory(&pool, repo.to_str().unwrap().into())
            .await
            .unwrap();
        assert_eq!(
            inventory.origin_url.as_deref(),
            Some("https://github.com/example/demo.git")
        );
        std::fs::remove_dir_all(repo).unwrap();
    }

    #[tokio::test]
    async fn inventory_marks_branches_the_default_branch_contains() {
        let repo = test_repo("inventory-merged");
        test_git(&repo, &["branch", "-M", "master"]);

        test_git(&repo, &["checkout", "--quiet", "-b", "landed"]);
        std::fs::write(repo.join("landed.txt"), "landed\n").unwrap();
        test_git(&repo, &["add", "landed.txt"]);
        test_git(&repo, &["commit", "--quiet", "-m", "landed work"]);
        test_git(&repo, &["checkout", "--quiet", "-b", "open"]);
        std::fs::write(repo.join("open.txt"), "open\n").unwrap();
        test_git(&repo, &["add", "open.txt"]);
        test_git(&repo, &["commit", "--quiet", "-m", "open work"]);
        test_git(&repo, &["checkout", "--quiet", "master"]);
        test_git(&repo, &["merge", "--quiet", "--ff-only", "landed"]);

        let pool = test_pool().await;
        let inventory = branch_inventory(&pool, repo.to_str().unwrap().into())
            .await
            .unwrap();
        let merged_of = |name: &str| {
            inventory
                .branches
                .iter()
                .find(|branch| branch.ref_name == format!("refs/heads/{name}"))
                .unwrap()
                .merged
        };
        assert!(merged_of("landed"));
        assert!(!merged_of("open"));
        // The default contains itself, yet its own row never reads as merged.
        assert!(!merged_of("master"));

        std::fs::remove_dir_all(repo).unwrap();
    }

    #[tokio::test]
    async fn inventory_keeps_the_default_and_its_twin_unmerged_under_a_remote_tracking_default() {
        let repo = test_repo("inventory-remote-default-merged");
        test_git(&repo, &["branch", "-M", "master"]);

        test_git(&repo, &["checkout", "--quiet", "-b", "landed"]);
        std::fs::write(repo.join("landed.txt"), "landed\n").unwrap();
        test_git(&repo, &["add", "landed.txt"]);
        test_git(&repo, &["commit", "--quiet", "-m", "landed work"]);
        test_git(&repo, &["checkout", "--quiet", "-b", "open"]);
        std::fs::write(repo.join("open.txt"), "open\n").unwrap();
        test_git(&repo, &["add", "open.txt"]);
        test_git(&repo, &["commit", "--quiet", "-m", "open work"]);
        test_git(&repo, &["checkout", "--quiet", "master"]);
        test_git(&repo, &["merge", "--quiet", "--ff-only", "landed"]);
        // An ordinary clone: the twin points at master and origin/HEAD names it.
        test_git(&repo, &["update-ref", "refs/remotes/origin/master", "HEAD"]);
        test_git(&repo, &["symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/master"]);
        // A fork's other remote carries a same-named branch of its own.
        test_git(&repo, &["update-ref", "refs/remotes/upstream/master", "HEAD"]);

        let pool = test_pool().await;
        let inventory = branch_inventory(&pool, repo.to_str().unwrap().into())
            .await
            .unwrap();
        assert_eq!(inventory.default_branch.as_deref(), Some("refs/remotes/origin/master"));
        let merged_of = |name: &str| {
            inventory
                .branches
                .iter()
                .find(|branch| branch.ref_name == format!("refs/heads/{name}"))
                .unwrap()
                .merged
        };
        assert!(!merged_of("master"));
        assert!(merged_of("landed"));
        assert!(!merged_of("open"));
        let remote_merged = |ref_name: &str| {
            inventory
                .remote_branches
                .iter()
                .find(|branch| branch.ref_name == ref_name)
                .unwrap()
                .merged
        };
        assert!(!remote_merged("refs/remotes/origin/master"));
        // Another remote's same-named branch is an ordinary row.
        assert!(remote_merged("refs/remotes/upstream/master"));
        std::fs::remove_dir_all(repo).unwrap();
    }

    #[tokio::test]
    async fn inventory_follows_the_stored_project_base_while_it_exists() {
        let repo = test_repo("inventory-stored-base");
        test_git(&repo, &["branch", "-M", "master"]);
        test_git(&repo, &["checkout", "--quiet", "-b", "trunk"]);
        std::fs::write(repo.join("trunk.txt"), "trunk\n").unwrap();
        test_git(&repo, &["add", "trunk.txt"]);
        test_git(&repo, &["commit", "--quiet", "-m", "trunk work"]);
        test_git(&repo, &["checkout", "--quiet", "master"]);

        let pool = test_pool().await;
        let path = repo.to_str().unwrap().to_string();
        sqlx::query("INSERT INTO repos (path, name, last_opened_at, created_at) VALUES (?, 'demo', 1, 1)")
            .bind(&path)
            .execute(&pool)
            .await
            .unwrap();
        crate::store::set_repo_default_base_in_pool(&pool, &path, Some("trunk")).await.unwrap();
        let inventory = branch_inventory(&pool, path.clone()).await.unwrap();
        assert_eq!(inventory.default_branch.as_deref(), Some("refs/heads/trunk"));

        test_git(&repo, &["branch", "--quiet", "-D", "trunk"]);
        let inventory = branch_inventory(&pool, path).await.unwrap();
        assert_eq!(inventory.default_branch.as_deref(), Some("refs/heads/master"));
        std::fs::remove_dir_all(repo).unwrap();
    }

    #[tokio::test]
    async fn inventory_returns_to_origin_head_when_the_stored_base_is_deleted() {
        let repo = test_repo("inventory-deleted-base");
        test_git(&repo, &["branch", "-M", "master"]);
        test_git(&repo, &["checkout", "--quiet", "-b", "trunk"]);
        std::fs::write(repo.join("trunk.txt"), "trunk\n").unwrap();
        test_git(&repo, &["add", "trunk.txt"]);
        test_git(&repo, &["commit", "--quiet", "-m", "trunk work"]);
        test_git(&repo, &["checkout", "--quiet", "master"]);
        test_git(&repo, &["update-ref", "refs/remotes/origin/develop", "HEAD"]);
        test_git(&repo, &["symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/develop"]);

        let pool = test_pool().await;
        let path = repo.to_str().unwrap().to_string();
        sqlx::query("INSERT INTO repos (path, name, last_opened_at, created_at) VALUES (?, 'demo', 1, 1)")
            .bind(&path)
            .execute(&pool)
            .await
            .unwrap();
        crate::store::set_repo_default_base_in_pool(&pool, &path, Some("trunk")).await.unwrap();
        let inventory = branch_inventory(&pool, path.clone()).await.unwrap();
        assert_eq!(inventory.default_branch.as_deref(), Some("refs/heads/trunk"));

        test_git(&repo, &["branch", "--quiet", "-D", "trunk"]);
        let inventory = branch_inventory(&pool, path).await.unwrap();
        // The deleted base returns to origin's default, not past it to the
        // local primary.
        assert_eq!(inventory.default_branch.as_deref(), Some("refs/remotes/origin/develop"));
        std::fs::remove_dir_all(repo).unwrap();
    }

    #[tokio::test]
    async fn inventory_follows_origin_head_until_a_base_is_stored() {
        let repo = test_repo("inventory-origin-head");
        test_git(&repo, &["branch", "-M", "master"]);
        test_git(&repo, &["update-ref", "refs/remotes/origin/develop", "HEAD"]);
        test_git(&repo, &["symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/develop"]);

        let pool = test_pool().await;
        let path = repo.to_str().unwrap().to_string();
        sqlx::query("INSERT INTO repos (path, name, last_opened_at, created_at) VALUES (?, 'demo', 1, 1)")
            .bind(&path)
            .execute(&pool)
            .await
            .unwrap();
        let inventory = branch_inventory(&pool, path.clone()).await.unwrap();
        assert_eq!(inventory.default_branch.as_deref(), Some("refs/remotes/origin/develop"));

        crate::store::set_repo_default_base_in_pool(&pool, &path, Some("master")).await.unwrap();
        let inventory = branch_inventory(&pool, path).await.unwrap();
        assert_eq!(inventory.default_branch.as_deref(), Some("refs/heads/master"));
        std::fs::remove_dir_all(repo).unwrap();
    }

    #[tokio::test]
    async fn inventory_accepts_a_remote_tracking_project_base() {
        let repo = test_repo("inventory-remote-base");
        test_git(&repo, &["branch", "-M", "master"]);
        test_git(&repo, &["update-ref", "refs/remotes/origin/develop", "HEAD"]);

        let pool = test_pool().await;
        let path = repo.to_str().unwrap().to_string();
        sqlx::query("INSERT INTO repos (path, name, last_opened_at, created_at) VALUES (?, 'demo', 1, 1)")
            .bind(&path)
            .execute(&pool)
            .await
            .unwrap();
        crate::store::set_repo_default_base_in_pool(&pool, &path, Some("refs/remotes/origin/develop"))
            .await
            .unwrap();
        let inventory = branch_inventory(&pool, path.clone()).await.unwrap();
        assert_eq!(inventory.default_branch.as_deref(), Some("refs/remotes/origin/develop"));

        test_git(&repo, &["update-ref", "-d", "refs/remotes/origin/develop"]);
        let inventory = branch_inventory(&pool, path).await.unwrap();
        assert_eq!(inventory.default_branch.as_deref(), Some("refs/heads/master"));
        std::fs::remove_dir_all(repo).unwrap();
    }

    #[tokio::test]
    async fn worktree_branches_without_upstream_get_the_fallback() {
        let repo = test_repo("inventory-worktree");
        let linked = crate::testutil::test_path("inventory-worktree-linked");
        std::fs::create_dir(&linked).unwrap();
        test_git(
            &repo,
            &[
                "worktree",
                "add",
                "--quiet",
                "-b",
                "agent/fix",
                linked.to_str().unwrap(),
            ],
        );
        std::fs::write(linked.join("fix.txt"), "fix\n").unwrap();
        test_git(&linked, &["add", "fix.txt"]);
        test_git(&linked, &["commit", "--quiet", "-m", "agent fix"]);

        let pool = test_pool().await;
        let inventory = branch_inventory(&pool, repo.to_str().unwrap().into())
            .await
            .unwrap();
        let agent = inventory
            .branches
            .iter()
            .find(|branch| branch.ref_name == "refs/heads/agent/fix")
            .unwrap();
        assert_eq!((agent.ahead, agent.behind), (Some(1), Some(0)));

        let _ = StdCommand::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["worktree", "remove", linked.to_str().unwrap()])
            .output()
            .unwrap();
        std::fs::remove_dir_all(repo).unwrap();
    }

    // The remote inventory rides two batched invocations: unconditional
    // reads first, then the merged/fallback probes that need the resolved
    // default branch.
    #[tokio::test]
    async fn remote_branch_inventory_batches_unconditional_then_conditional_reads() {
        let record = |refname: &str, upstream: &str, track: &str| {
            format!(
                "{refname}\u{1f}{}\u{1f}1768176000\u{1f}A U Thor\u{1f}subject\u{1f}{upstream}\u{1f}{track}\u{1e}\n",
                "a".repeat(40)
            )
        };
        let records = format!(
            "{}{}{}",
            record("refs/heads/master", "refs/remotes/origin/master", ""),
            record("refs/heads/feature", "", ""),
            record("refs/remotes/origin/master", "", ""),
        );
        let (spawner, scripts) = batch_fake_spawner(vec![
            vec![
                (0, records.into_bytes()),
                (1, Vec::new()),
                (
                    0,
                    b"worktree /srv/main\nHEAD a\nbranch refs/heads/master\n\nworktree /srv/feature\nHEAD b\nbranch refs/heads/feature\n\n".to_vec(),
                ),
                (0, Vec::new()),
            ],
            vec![(0, b"refs/heads/master\n".to_vec()), (0, b"0 1\n".to_vec())],
        ]);
        let target = crate::git::RemoteTarget::from_parts(
            Some("dev"),
            "host.example",
            None,
            "/srv/repo",
        )
        .unwrap();
        let inventory = branch_inventory_remote_with(&spawner, &target, None)
            .await
            .unwrap();
        assert_eq!(scripts.lock().unwrap().len(), 2);
        assert_eq!(
            inventory.default_branch.as_deref(),
            Some("refs/heads/master")
        );
        assert_eq!(inventory.remote_branch_count, 1);
        assert_eq!(inventory.origin_url, None);
        let feature = inventory
            .branches
            .iter()
            .find(|branch| branch.ref_name == "refs/heads/feature")
            .unwrap();
        assert_eq!((feature.ahead, feature.behind), (Some(1), Some(0)));
        let master = inventory
            .branches
            .iter()
            .find(|branch| branch.ref_name == "refs/heads/master")
            .unwrap();
        assert!(!master.merged);
    }

    #[tokio::test]
    async fn remote_branch_inventory_uses_origin_head_and_prefers_stored_base() {
        let record = |refname: &str, upstream: &str, track: &str| {
            format!(
                "{refname}\u{1f}{}\u{1f}1768176000\u{1f}A U Thor\u{1f}subject\u{1f}{upstream}\u{1f}{track}\u{1e}\n",
                "a".repeat(40)
            )
        };
        let records = format!(
            "{}{}{}",
            record("refs/heads/develop", "refs/remotes/origin/develop", ""),
            record("refs/heads/feature", "", ""),
            record("refs/remotes/origin/develop", "", ""),
        );
        let worktrees = b"worktree /srv/dev\nHEAD a\nbranch refs/heads/develop\n\n".to_vec();
        let target = crate::git::RemoteTarget::from_parts(
            Some("dev"),
            "host.example",
            None,
            "/srv/repo",
        )
        .unwrap();

        // Without a stored base, origin/HEAD selects refs/remotes/origin/develop
        // in Batch 1 with no extra SSH round trip.
        let (spawner, scripts) = batch_fake_spawner(vec![
            vec![
                (0, records.as_bytes().to_vec()),
                (1, Vec::new()),
                (0, worktrees.clone()),
                (0, b"refs/remotes/origin/develop\n".to_vec()),
            ],
            vec![(0, b"refs/remotes/origin/develop\n".to_vec())],
        ]);
        let inventory = branch_inventory_remote_with(&spawner, &target, None)
            .await
            .unwrap();
        assert_eq!(scripts.lock().unwrap().len(), 2);
        assert!(scripts.lock().unwrap()[0]
            .contains("'for-each-ref' 'refs/remotes/origin/HEAD' '--format=%(symref)'"));
        assert_eq!(
            inventory.default_branch.as_deref(),
            Some("refs/remotes/origin/develop")
        );

        // An existing stored base wins over origin/HEAD.
        let (spawner, _scripts) = batch_fake_spawner(vec![
            vec![
                (0, records.as_bytes().to_vec()),
                (1, Vec::new()),
                (0, worktrees.clone()),
                (0, b"refs/remotes/origin/develop\n".to_vec()),
            ],
            vec![(0, b"refs/heads/feature\n".to_vec())],
        ]);
        let inventory = branch_inventory_remote_with(&spawner, &target, Some("refs/heads/feature"))
            .await
            .unwrap();
        assert_eq!(
            inventory.default_branch.as_deref(),
            Some("refs/heads/feature")
        );

        // A deleted stored base falls back to origin/HEAD.
        let (spawner, _scripts) = batch_fake_spawner(vec![
            vec![
                (0, records.into_bytes()),
                (1, Vec::new()),
                (0, worktrees),
                (0, b"refs/remotes/origin/develop\n".to_vec()),
            ],
            vec![(0, b"refs/remotes/origin/develop\n".to_vec())],
        ]);
        let inventory = branch_inventory_remote_with(&spawner, &target, Some("refs/heads/gone"))
            .await
            .unwrap();
        assert_eq!(
            inventory.default_branch.as_deref(),
            Some("refs/remotes/origin/develop")
        );
    }

    #[tokio::test]
    async fn local_branch_inventory_pins_c_locale_for_upstream_track() {
        use std::ffi::OsStr;

        let origin = test_repo("locale-track-origin");
        test_git(&origin, &["branch", "-M", "main"]);
        let clone = test_path("locale-track-clone");
        let cloned = StdCommand::new("git")
            .args(["clone", "--quiet"])
            .arg(&origin)
            .arg(&clone)
            .output()
            .unwrap();
        assert!(
            cloned.status.success(),
            "{}",
            String::from_utf8_lossy(&cloned.stderr)
        );
        test_git(&clone, &["config", "user.name", "WorktreeView Tests"]);
        test_git(&clone, &["config", "user.email", "tests@example.com"]);

        std::fs::write(clone.join("local.txt"), "local\n").unwrap();
        test_git(&clone, &["add", "local.txt"]);
        test_git(&clone, &["commit", "--quiet", "-m", "local ahead"]);

        for n in 1..=2 {
            std::fs::write(origin.join(format!("remote-{n}.txt")), "remote\n").unwrap();
            test_git(&origin, &["add", &format!("remote-{n}.txt")]);
            test_git(&origin, &["commit", "--quiet", "-m", &format!("remote {n}")]);
        }
        test_git(&clone, &["fetch", "--quiet", "origin"]);

        // Assert directly on the production command builder used by
        // `branch_inventory_local` so dropping the locale pin fails this test.
        let prod_command = branch_inventory_command(&clone).unwrap();
        let prod_envs = prod_command.as_std().get_envs().collect::<Vec<_>>();
        assert_eq!(
            prod_envs
                .iter()
                .find(|(name, _)| *name == OsStr::new("LC_ALL"))
                .and_then(|(_, value)| *value),
            Some(OsStr::new("C"))
        );
        assert_eq!(
            prod_envs
                .iter()
                .find(|(name, _)| *name == OsStr::new("LANG"))
                .and_then(|(_, value)| *value),
            Some(OsStr::new("C"))
        );

        let inventory = branch_inventory_local(&clone, None).await.unwrap();
        let main = inventory
            .branches
            .iter()
            .find(|branch| branch.ref_name == "refs/heads/main")
            .unwrap();
        assert_eq!((main.ahead, main.behind), (Some(1), Some(2)));

        // Isolated child git seeded with German locale env and overridden by
        // the production command's env still emits English `[ahead 1, behind 2]`.
        let mut cmd = StdCommand::new("git");
        cmd.arg("-C")
            .arg(&clone)
            .args(["for-each-ref", "refs/heads", "--format=%(upstream:track)"])
            .env("LC_ALL", "de_DE.UTF-8")
            .env("LANG", "de_DE.UTF-8")
            .env("LANGUAGE", "de");
        for (name, value) in prod_envs {
            if let Some(value) = value {
                cmd.env(name, value);
            }
        }
        let output = cmd.output().unwrap();
        assert!(output.status.success());
        let track = String::from_utf8_lossy(&output.stdout);
        assert_eq!(track.trim(), "[ahead 1, behind 2]");
        assert_eq!(parse_track(track.trim()), Some((1, 2)));

        let _ = std::fs::remove_dir_all(&origin);
        let _ = std::fs::remove_dir_all(&clone);
    }
}
