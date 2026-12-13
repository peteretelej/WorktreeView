use super::exec::{
    git_args, git_execution_error, is_not_a_repository_diagnostic, repo_stdin_git_command,
    run_git, run_git_with_env, run_git_with_stdin,
};
use crate::CommandError;
use std::path::Path;

// Git localizes diagnostics via gettext, so only invocations whose stderr is
// machine-parsed run in the C locale; everything else keeps the user's
// language for human-readable errors.
const DIAGNOSTIC_ENV: &[(&str, &str)] = &[("LC_ALL", "C"), ("LANG", "C")];

pub(crate) fn validate_ref(value: &str, name: &str) -> Result<(), CommandError> {
    if value.starts_with('-') {
        return Err(CommandError::new(
            "invalid_path",
            format!("The {name} must not start with '-'."),
        ));
    }
    Ok(())
}

// Fetch positionals must stay positionals: nothing option-shaped, no refspec
// separator or force marker, and only refname-safe characters, so a hostile
// repository cannot turn its own configured remote name into fetch options
// or smuggle a `src:dst` refspec that rewrites local branches.
pub(crate) fn validate_fetch_name(value: &str, name: &str) -> Result<(), CommandError> {
    validate_ref(value, name)?;
    let unsafe_name = value.starts_with('+')
        || value.contains(':')
        || value
            .chars()
            .any(|character| character.is_whitespace() || character.is_control());
    if unsafe_name {
        return Err(CommandError::new(
            "invalid_path",
            format!("The {name} contains characters that are not valid in a ref name."),
        ));
    }
    Ok(())
}

// A stored branch name must be one git would accept under refs/heads/: no
// empty component, none starting with a dot or ending in .lock, and none of
// the characters or sequences git forbids in a ref name. Git's forbidden
// character set is ASCII only (space, control bytes 0x00-0x1F and 0x7F), so
// Unicode whitespace or control characters stay legal.
pub(crate) fn validate_branch_name(value: &str, name: &str) -> Result<(), CommandError> {
    validate_ref(value, name)?;
    let invalid_component =
        |component: &str| component.is_empty() || component.starts_with('.') || component.ends_with(".lock");
    let invalid = value.ends_with('.')
        || value.contains("..")
        || value.contains("@{")
        || value.split('/').any(invalid_component)
        || value
            .chars()
            .any(|character| character.is_ascii_control() || character == ' ' || "~^:?*[\\".contains(character));
    if invalid {
        return Err(CommandError::new(
            "invalid_path",
            format!("The {name} contains characters that are not valid in a ref name."),
        ));
    }
    Ok(())
}

fn is_git_dir_segment(segment: &str) -> bool {
    segment.trim_end_matches(['.', ' ']).eq_ignore_ascii_case(".git")
}

pub(crate) fn has_git_dir_segment(path: &Path) -> bool {
    path.components().any(|component| match component {
        std::path::Component::Normal(part) => is_git_dir_segment(&part.to_string_lossy()),
        _ => false,
    })
}

pub(crate) fn validate_posix_file(value: &str) -> Result<(), CommandError> {
    let invalid_segment = |segment: &str| {
        segment.is_empty() || matches!(segment, "." | "..") || is_git_dir_segment(segment)
    };
    if value.is_empty()
        || value.starts_with('-')
        || value.starts_with('/')
        || value.contains('\0')
        || value.split('/').any(invalid_segment)
    {
        return Err(CommandError::new(
            "invalid_path",
            "The file must be a relative path inside the worktree.",
        ));
    }
    Ok(())
}

pub(crate) fn validate_file(value: &str) -> Result<(), CommandError> {
    let path = Path::new(value);
    let invalid_component = path.components().any(|component| {
        matches!(
            component,
            std::path::Component::Prefix(_)
                | std::path::Component::RootDir
                | std::path::Component::ParentDir
                | std::path::Component::CurDir
        )
    });
    let invalid_segment =
        |segment: &str| matches!(segment, "." | "..") || is_git_dir_segment(segment);
    #[cfg(windows)]
    let has_invalid_segment = value.split(['/', '\\']).any(invalid_segment);
    #[cfg(not(windows))]
    let has_invalid_segment = value.split('/').any(invalid_segment);
    #[cfg(windows)]
    let starts_with_backslash = value.starts_with('\\');
    #[cfg(not(windows))]
    let starts_with_backslash = false;

    if value.is_empty()
        || value.starts_with('-')
        || value.starts_with('/')
        || starts_with_backslash
        || value.contains('\0')
        || !path.is_relative()
        || invalid_component
        || has_invalid_segment
    {
        return Err(CommandError::new(
            "invalid_path",
            "The file must be a relative path inside the worktree.",
        ));
    }
    Ok(())
}

pub(crate) fn validate_untracked_combination(
    untracked: bool,
    committed_only: bool,
    reversed: bool,
) -> Result<(), CommandError> {
    if untracked && (committed_only || reversed) {
        return Err(CommandError::new(
            "git_execution",
            "Untracked files cannot be used with committed-only or reversed review data.",
        ));
    }
    Ok(())
}

pub(crate) async fn ensure_work_tree(canonical: &Path) -> Result<(), CommandError> {
    let (exit_code, stdout, stderr) = run_git_with_env(
        canonical,
        &["rev-parse", "--is-inside-work-tree"],
        DIAGNOSTIC_ENV,
    )
    .await?;
    if exit_code != 0 && !is_not_a_repository_diagnostic(&stderr) {
        return Err(git_execution_error(&stderr));
    }
    if exit_code != 0 || std::str::from_utf8(&stdout).map(|value| value.trim()) != Ok("true") {
        return Err(CommandError::new(
            "not_git_repository",
            "The selected folder is not a Git repository and was not added.",
        ));
    }
    Ok(())
}

pub(crate) fn validate_scope_combination(
    base: &str,
    effective_head_ref: &str,
    committed_only: bool,
) -> Result<(), CommandError> {
    if !committed_only && effective_head_ref != "HEAD" {
        return Err(CommandError::new(
            "scope_requires_worktree",
            "All changes scope requires the worktree's checked-out state.",
        ));
    }
    if !committed_only && base == "empty-tree" {
        return Err(CommandError::new(
            "unresolvable_ref",
            "The empty-tree base is only valid for committed-only reviews.",
        ));
    }
    Ok(())
}

pub(crate) fn effective_head_ref(head_ref: Option<String>) -> String {
    head_ref
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "HEAD".into())
}

pub(crate) async fn resolve_ref(path: &Path, name: &str) -> Result<String, CommandError> {
    let commit = format!("{name}^{{commit}}");
    let owned_args = vec![
        "rev-parse".into(),
        "--verify".into(),
        "--quiet".into(),
        commit,
    ];
    let args = git_args(&owned_args);
    let (exit_code, stdout, _) = run_git(path, &args).await?;
    if exit_code != 0 || stdout.is_empty() {
        return Err(CommandError::new(
            "unresolvable_ref",
            format!("The ref '{name}' does not resolve to a commit."),
        ));
    }
    let value = std::str::from_utf8(&stdout)
        .map_err(|_| CommandError::new("git_output_malformed", "Git returned invalid ref data."))?
        .trim();
    if value.is_empty() {
        return Err(CommandError::new(
            "unresolvable_ref",
            format!("The ref '{name}' does not resolve to a commit."),
        ));
    }
    Ok(value.to_string())
}

// The repository's empty tree object: parentless commits diff against it. The
// hash is computed inside the repository (not from a temp directory) so it
// follows the repository's object format, and without `-w` nothing is written.
pub(crate) async fn resolve_empty_tree(path: &Path) -> Result<String, CommandError> {
    let (exit_code, stdout, stderr) = run_git_with_stdin(
        repo_stdin_git_command(path, &["hash-object", "-t", "tree", "--stdin"])?,
        Vec::new(),
    )
    .await?;
    if exit_code != 0 {
        return Err(git_execution_error(&stderr));
    }
    let sha = std::str::from_utf8(&stdout).map_err(|_| {
        CommandError::new(
            "git_output_malformed",
            "Git returned an invalid empty-tree hash.",
        )
    })?;
    let sha = sha.trim();
    if sha.is_empty() {
        return Err(CommandError::new(
            "git_output_malformed",
            "Git returned no empty-tree hash.",
        ));
    }
    Ok(sha.to_string())
}

// The empty tree hashes to a constant of the object format, not to
// repository data, so a base carrying the computed hash is recognized
// without a git call. Reviews key on the reserved "empty-tree" literal
// (review.rs); the hash spellings collapse onto it at the identity boundary,
// case-insensitively, so a mangled uppercase echo cannot spawn an orphan row.
pub(crate) fn canonical_base_sha(base: &str) -> &str {
    if base.eq_ignore_ascii_case("4b825dc642cb6eb9a060e54bf8d69288fbee4904")
        || base.eq_ignore_ascii_case(
            "6ef19b41225c5369f1c104d45d8d85efa9b057b53b14b4b9b939dd74decc5321",
        )
    {
        "empty-tree"
    } else {
        base
    }
}

// The stored project base wins while it still exists, local or remote-tracking.
pub(crate) fn primary_branch_preferring<'a>(
    branches: &'a [String],
    remotes: &'a [String],
    preferred: Option<&str>,
) -> Option<&'a str> {
    let stored = preferred.and_then(|preferred| {
        branches.iter().chain(remotes).find(|branch| branch.as_str() == preferred)
    });
    stored.map(String::as_str).or_else(|| primary_branch(branches))
}

// The branch name alone: the refs/ hierarchy and, for remote-tracking refs,
// the remote segment come off, so a local branch and its remote-tracking
// twin compare equal.
pub(crate) fn bare_branch_name(refname: &str) -> &str {
    if let Some(rest) = refname.strip_prefix("refs/remotes/") {
        rest.split_once('/').map_or(rest, |(_, name)| name)
    } else {
        refname.strip_prefix("refs/heads/").unwrap_or(refname)
    }
}

// Whether a ref is one of the default's own rows: the default itself, or
// the local branch behind a remote-tracking default and vice versa. A
// same-named branch of another remote stays an ordinary row.
pub(crate) fn is_default_row(refname: &str, default: &str) -> bool {
    refname == default
        || (bare_branch_name(refname) == bare_branch_name(default)
            && refname.starts_with("refs/heads/") != default.starts_with("refs/heads/"))
}

pub(crate) fn primary_branch(branches: &[String]) -> Option<&str> {
    if branches.iter().any(|branch| branch == "refs/heads/main") {
        Some("refs/heads/main")
    } else if branches.iter().any(|branch| branch == "refs/heads/master") {
        Some("refs/heads/master")
    } else {
        None
    }
}

// A partial clone stores no blob content until something fetches it (and a
// treeless clone stores no trees either), and review reads refuse lazy
// fetches, so a diff over unfetched content fails with a distinctive
// promisor or missing-object diagnostic. Git localizes that stderr, so the
// failing diff is re-run once in the C locale before matching, and the
// repository must also actually configure a promisor remote, so an
// unrelated failure never masquerades as one.
async fn has_promisor_remote(path: &Path) -> bool {
    let Ok((exit_code, stdout, _)) = run_git_with_env(
        path,
        &[
            "config",
            "--type=bool",
            "--get-regexp",
            r"^remote\..*\.promisor$",
        ],
        DIAGNOSTIC_ENV,
    )
    .await
    else {
        return false;
    };
    if exit_code != 0 {
        return false;
    }
    std::str::from_utf8(&stdout).ok().is_some_and(|configured| {
        configured
            .lines()
            .any(|line| line.split_whitespace().last() == Some("true"))
    })
}

fn partial_clone_error() -> CommandError {
    CommandError::new(
        "partial_clone_content",
        "This repository is a partial clone, and the file content for this review is not stored on disk. Fetch the branch content to continue.",
    )
}

pub(crate) async fn partial_clone_failure(path: &Path, failing_args: &[&str]) -> Option<CommandError> {
    if !has_promisor_remote(path).await {
        return None;
    }
    let (exit_code, _, rerun_stderr) = run_git_with_env(path, failing_args, DIAGNOSTIC_ENV).await.ok()?;
    if exit_code == 0 || !is_promisor_failure(&rerun_stderr) {
        return None;
    }
    Some(partial_clone_error())
}

// `git cat-file blob <sha>` on a tree-resolved blob OID exits 128 with
// `fatal: git cat-file <sha>: bad file` when lazy fetch is disabled in a
// blobless partial clone.
pub(crate) async fn partial_clone_blob_failure(path: &Path, sha: &str) -> Option<CommandError> {
    if !has_promisor_remote(path).await {
        return None;
    }
    let (exit_code, _, rerun_stderr) =
        run_git_with_env(path, &["cat-file", "blob", sha], DIAGNOSTIC_ENV)
            .await
            .ok()?;
    if exit_code == 0 {
        return None;
    }
    let is_missing_blob = is_promisor_failure(&rerun_stderr)
        || String::from_utf8_lossy(&rerun_stderr)
            .to_ascii_lowercase()
            .contains("bad file");
    is_missing_blob.then(partial_clone_error)
}

// `git ls-tree -z <rev> -- <file>` exits 128 with `fatal: not a tree object`
// on `--filter=tree:0` clones (and on nonexistent refs) or exits 1 with
// `error: Could not read <oid>` on depth-filtered (`--filter=tree:1`) clones
// with unfetched subtrees, so classify only after confirming `<rev>^{commit}`
// resolves to a real commit.
pub(crate) async fn partial_clone_tree_failure(
    path: &Path,
    rev: &str,
    file: &str,
) -> Option<CommandError> {
    if !has_promisor_remote(path).await {
        return None;
    }
    let commit_spec = format!("{rev}^{{commit}}");
    let (verify_code, _, _) = run_git_with_env(
        path,
        &["rev-parse", "--verify", "--quiet", &commit_spec],
        DIAGNOSTIC_ENV,
    )
    .await
    .ok()?;
    if verify_code != 0 {
        return None;
    }
    let (exit_code, _, rerun_stderr) =
        run_git_with_env(path, &["ls-tree", "-z", rev, "--", file], DIAGNOSTIC_ENV)
            .await
            .ok()?;
    if exit_code == 0 {
        return None;
    }
    let text = String::from_utf8_lossy(&rerun_stderr).to_ascii_lowercase();
    let is_missing_tree = is_promisor_failure(&rerun_stderr)
        || text.contains("not a tree object")
        || text
            .lines()
            .any(|line| line.starts_with("error: could not read "));
    is_missing_tree.then(partial_clone_error)
}

fn is_promisor_failure(stderr: &[u8]) -> bool {
    let text = String::from_utf8_lossy(stderr).to_ascii_lowercase();
    // Promisor-fetch diagnostics (blobless clones) and missing-object
    // diagnostics (treeless clones fail diffs with "unable to read tree").
    text.contains("from promisor remote")
        || (text.contains("promisor") && text.contains("could not fetch"))
        || text.contains("unable to read tree")
        || text.contains("unable to read blob")
        || text.contains("unable to read commit")
}

// Splits a remote-tracking ref ("refs/remotes/origin/feature") into its
// remote and the branch on that remote. Remote names may contain slashes,
// so the configured remotes disambiguate by longest match; a name no remote
// claims yields None and the caller keeps the generic failure.
pub(crate) async fn remote_branch_of_tracking_ref(
    path: &Path,
    ref_name: &str,
) -> Option<(String, String)> {
    let remainder = ref_name.strip_prefix("refs/remotes/")?;
    let (exit_code, stdout, _) = run_git_with_env(path, &["remote"], DIAGNOSTIC_ENV)
        .await
        .ok()?;
    if exit_code != 0 {
        return None;
    }
    let listing = std::str::from_utf8(&stdout).ok()?;
    let mut remotes: Vec<&str> = listing
        .lines()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .collect();
    remotes.sort_by_key(|name| std::cmp::Reverse(name.len()));
    let remote = remotes
        .into_iter()
        .find(|name| remainder.starts_with(&format!("{name}/")))?;
    let branch = &remainder[remote.len() + 1..];
    if branch.is_empty() {
        return None;
    }
    Some((remote.to_string(), branch.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::review::review_changes;
    use crate::testutil::{test_git, test_path, test_pool, test_repo, test_rev_parse};
    use std::process::Command as StdCommand;

    #[test]
    fn canonical_base_collapses_empty_tree_hashes() {
        assert_eq!(
            canonical_base_sha("4b825dc642cb6eb9a060e54bf8d69288fbee4904"),
            "empty-tree"
        );
        assert_eq!(
            canonical_base_sha("6ef19b41225c5369f1c104d45d8d85efa9b057b53b14b4b9b939dd74decc5321"),
            "empty-tree"
        );
        // Uppercase echoes collapse too, so a mangled agent payload cannot
        // resolve as an unknown ref.
        assert_eq!(
            canonical_base_sha("4B825DC642CB6EB9A060E54BF8D69288FBEE4904"),
            "empty-tree"
        );
        assert_eq!(
            canonical_base_sha(
                "6EF19B41225C5369F1C104D45D8D85EFA9B057B53B14B4B9B939DD74DECC5321"
            ),
            "empty-tree"
        );
        assert_eq!(canonical_base_sha("empty-tree"), "empty-tree");
        assert_eq!(canonical_base_sha("main"), "main");
        assert_eq!(canonical_base_sha("3f2a"), "3f2a");
    }

    #[test]
    fn validates_review_arguments() {
        assert!(validate_ref("-main", "base").is_err());
        assert!(validate_ref("-branch", "worktree_branch").is_err());
        assert!(validate_file("-file.txt").is_err());
        assert!(validate_file("../file.txt").is_err());
        assert!(validate_file("src/file.txt").is_ok());
    }

    #[test]
    fn validate_file_blocks_escapes_and_git_metadata_while_keeping_valid_paths() {
        for rejected in [
            "/etc/passwd",
            "a/./b",
            ".",
            "..",
            "src/../secret",
            "a\0b",
            ".git/config",
            ".GIT/HEAD",
            "sub/.git/config",
            ".git./config",
            ".git /config",
        ] {
            let error = validate_file(rejected)
                .expect_err(&format!("expected validate_file to reject {rejected:?}"));
            assert_eq!(error.code, "invalid_path", "{rejected:?}");
        }
        #[cfg(windows)]
        {
            for rejected in [
                r"\Windows\win.ini",
                r"\\server\share\file",
                "C:secret.txt",
                r"C:\secret.txt",
                r"a\.\b",
                r"sub\.git\config",
            ] {
                let error = validate_file(rejected)
                    .expect_err(&format!("expected validate_file to reject {rejected:?}"));
                assert_eq!(error.code, "invalid_path", "{rejected:?}");
            }
        }
        for accepted in [
            "src/file.txt",
            ".gitignore",
            ".gitattributes",
            ".github/workflows/ci.yml",
        ] {
            assert!(validate_file(accepted).is_ok(), "{accepted:?}");
        }
        #[cfg(unix)]
        {
            for accepted in [
                r"\notes.txt",
                r"dir/a\b.txt",
                r"\Windows\win.ini",
                "C:notes.txt",
            ] {
                assert!(validate_file(accepted).is_ok(), "{accepted:?}");
            }
        }
    }

    #[test]
    fn validate_posix_file_follows_posix_rules_regardless_of_host_os() {
        for rejected in [
            "",
            "-file.txt",
            "/etc/passwd",
            "a/./b",
            "a//b",
            "dir/",
            ".",
            "..",
            "src/../secret",
            "a\0b",
            ".git/config",
            ".GIT/HEAD",
            "sub/.git/config",
            ".git./config",
            ".git /config",
        ] {
            let error = validate_posix_file(rejected)
                .expect_err(&format!("expected validate_posix_file to reject {rejected:?}"));
            assert_eq!(error.code, "invalid_path", "{rejected:?}");
        }
        for accepted in [
            "src/file.txt",
            "C:notes.txt",
            r"\notes.txt",
            r"dir/a\b.txt",
            r"a\.\b",
            ".gitignore",
            ".github/workflows/ci.yml",
        ] {
            assert!(validate_posix_file(accepted).is_ok(), "{accepted:?}");
        }
    }

    #[test]
    fn branch_names_follow_git_ascii_character_rules() {
        // Git only forbids ASCII space and control bytes, so Unicode
        // whitespace such as NBSP stays legal under refs/heads/.
        assert!(validate_branch_name("feature\u{00A0}flag", "base").is_ok());
        assert!(validate_branch_name("feature flag", "base").is_err());
        assert!(validate_branch_name("feature\u{01}flag", "base").is_err());
        assert!(validate_branch_name("feature\u{7F}flag", "base").is_err());
        assert!(validate_branch_name("feature.lock", "base").is_err());
    }

    #[test]
    fn bare_names_match_a_local_branch_with_its_remote_tracking_twin() {
        assert_eq!(bare_branch_name("refs/heads/main"), "main");
        assert_eq!(bare_branch_name("refs/remotes/origin/main"), "main");
        assert_eq!(bare_branch_name("refs/remotes/upstream/release/4.1"), "release/4.1");
        assert_eq!(bare_branch_name("main"), "main");
    }

    #[test]
    fn default_rows_are_the_default_and_its_local_or_remote_twin() {
        let remote_default = "refs/remotes/origin/main";
        assert!(is_default_row(remote_default, remote_default));
        assert!(is_default_row("refs/heads/main", remote_default));
        // A same-named branch of another remote is an ordinary row.
        assert!(!is_default_row("refs/remotes/upstream/main", remote_default));
        // The same rule mirrored under a local default.
        assert!(is_default_row("refs/heads/main", "refs/heads/main"));
        assert!(is_default_row("refs/remotes/origin/main", "refs/heads/main"));
        assert!(!is_default_row("refs/heads/develop", "refs/heads/main"));
        assert!(!is_default_row("refs/heads/main", "refs/heads/master"));
    }

    #[test]
    fn stored_choice_wins_only_while_the_branch_exists() {
        let heads: Vec<String> = vec!["refs/heads/main".into(), "refs/heads/develop".into()];
        let remotes: Vec<String> = vec!["refs/remotes/origin/develop".into()];
        let pick = |preferred| primary_branch_preferring(&heads, &remotes, preferred);
        assert_eq!(pick(Some("refs/heads/develop")), Some("refs/heads/develop"));
        assert_eq!(pick(Some("refs/remotes/origin/develop")), Some("refs/remotes/origin/develop"));
        assert_eq!(pick(Some("refs/remotes/origin/gone")), Some("refs/heads/main"));
        assert_eq!(pick(None), Some("refs/heads/main"));
        let gitflow: Vec<String> = vec!["refs/heads/develop".into()];
        assert_eq!(primary_branch_preferring(&gitflow, &[], None), None);
    }

    #[test]
    fn selects_main_then_master_as_primary_branch() {
        assert_eq!(
            primary_branch(&["refs/heads/master".into(), "refs/heads/main".into()]),
            Some("refs/heads/main")
        );
        assert_eq!(
            primary_branch(&["refs/heads/master".into()]),
            Some("refs/heads/master")
        );
        assert_eq!(primary_branch(&["refs/heads/develop".into()]), None);
        assert_eq!(
            primary_branch(&["refs/tags/main".into(), "refs/heads/master".into()]),
            Some("refs/heads/master")
        );
    }

    #[test]
    fn rejects_invalid_untracked_combinations() {
        assert!(validate_untracked_combination(true, true, false).is_err());
        assert!(validate_untracked_combination(true, false, true).is_err());
        assert!(validate_untracked_combination(true, false, false).is_ok());
    }

    #[tokio::test]
    async fn splits_remote_tracking_refs_by_longest_configured_remote() {
        let repo = test_repo("tracking-ref-split");
        test_git(&repo, &["remote", "add", "origin", "https://example.com/origin.git"]);
        test_git(&repo, &["remote", "add", "feature/one", "https://example.com/feature.git"]);
        assert_eq!(
            remote_branch_of_tracking_ref(&repo, "refs/remotes/feature/one/topic").await,
            Some(("feature/one".into(), "topic".into()))
        );
        assert_eq!(
            remote_branch_of_tracking_ref(&repo, "refs/remotes/origin/main").await,
            Some(("origin".into(), "main".into()))
        );
        // Local refs, bare remote namespaces, and unclaimed remotes do not split.
        assert_eq!(remote_branch_of_tracking_ref(&repo, "refs/heads/main").await, None);
        assert_eq!(remote_branch_of_tracking_ref(&repo, "refs/remotes/origin").await, None);
        assert_eq!(remote_branch_of_tracking_ref(&repo, "refs/remotes/unknown/main").await, None);
        std::fs::remove_dir_all(repo).unwrap();
    }

    #[test]
    fn matches_only_promisor_failure_markers() {
        // Real git output for a blocked lazy fetch, byte for byte.
        assert!(is_promisor_failure(
            b"warning: lazy fetching disabled; some objects may not be available\n\
              fatal: could not fetch abc123 from promisor remote"
        ));
        // Real git output for a treeless clone's diff, byte for byte
        // (field log, work PC).
        assert!(is_promisor_failure(
            b"fatal: unable to read tree (50e4819897caa16292a5262f3b438585cd8496b7)"
        ));
        assert!(is_promisor_failure(b"fatal: unable to read blob object abc123"));
        // Corruptions and unrelated fetch errors stay generic.
        assert!(!is_promisor_failure(b"fatal: bad object HEAD"));
        assert!(!is_promisor_failure(b"error: could not fetch refs/heads/main"));
        assert!(!is_promisor_failure(b""));
    }

    #[tokio::test]
    async fn classifies_promisor_failures_only_with_promisor_config() {
        let repo = test_repo("promisor-classify");
        // A failing diff with no promisor config stays generic: the config
        // probe finds nothing, so no re-run or classification happens.
        let failing = ["diff", "--numstat", "refs/heads/main~1..refs/heads/main"];
        assert!(partial_clone_failure(&repo, &failing).await.is_none());
        test_git(&repo, &["config", "remote.origin.promisor", "true"]);
        test_git(&repo, &["config", "remote.origin.url", "https://example.com/repo.git"]);
        // With promisor config but a re-run whose stderr carries no promisor
        // marker, the failure stays generic too.
        let not_a_diff = ["rev-parse", "--verify", "refs/heads/missing-probe"];
        assert!(partial_clone_failure(&repo, &not_a_diff).await.is_none());
        std::fs::remove_dir_all(repo).unwrap();
    }

    #[tokio::test]
    async fn partial_clone_blob_and_tree_helpers_classify_only_promisor_missing_objects() {
        let file_url = |path: &Path| {
            let plain = crate::plain_path(path);
            let normalized = plain.to_string_lossy().replace('\\', "/");
            if normalized.starts_with('/') {
                format!("file://{normalized}")
            } else {
                format!("file:///{normalized}")
            }
        };
        let seed = test_repo("validate-partial-seed");
        std::fs::write(seed.join("file.txt"), "hello\n").unwrap();
        std::fs::create_dir_all(seed.join("a/b")).unwrap();
        std::fs::write(seed.join("a/b/nested.txt"), "nested\n").unwrap();
        test_git(&seed, &["add", "file.txt", "a/b/nested.txt"]);
        test_git(&seed, &["commit", "--quiet", "-m", "add file"]);
        let head_sha = test_rev_parse(&seed, "HEAD");
        let blob_sha = test_rev_parse(&seed, "HEAD:file.txt");

        let origin = test_path("validate-partial-origin.git");
        let bare = StdCommand::new("git")
            .args(["clone", "--quiet", "--bare"])
            .arg(&seed)
            .arg(&origin)
            .output()
            .unwrap();
        assert!(bare.status.success(), "{}", String::from_utf8_lossy(&bare.stderr));
        test_git(&origin, &["config", "uploadpack.allowFilter", "true"]);
        let origin_url = file_url(&origin);

        let blobless = test_path("validate-partial-blobless");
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
        let blob_err = partial_clone_blob_failure(&blobless, &blob_sha)
            .await
            .unwrap();
        assert_eq!(blob_err.code, "partial_clone_content");
        assert!(partial_clone_tree_failure(&blobless, &head_sha, "file.txt")
            .await
            .is_none());

        let treeless = test_path("validate-partial-treeless");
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
        let tree_err = partial_clone_tree_failure(&treeless, &head_sha, "file.txt")
            .await
            .unwrap();
        assert_eq!(tree_err.code, "partial_clone_content");
        assert!(partial_clone_tree_failure(&treeless, "refs/heads/missing", "file.txt")
            .await
            .is_none());

        let depth_filtered = test_path("validate-partial-tree1");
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
        let nested_err = partial_clone_tree_failure(&depth_filtered, &head_sha, "a/b/nested.txt")
            .await
            .unwrap();
        assert_eq!(nested_err.code, "partial_clone_content");
        assert!(
            partial_clone_tree_failure(&depth_filtered, "refs/heads/missing", "a/b/nested.txt")
                .await
                .is_none()
        );

        // Non-promisor repos stay unclassified.
        assert!(partial_clone_blob_failure(&seed, &"0".repeat(40)).await.is_none());
        assert!(partial_clone_tree_failure(&seed, &head_sha, "file.txt")
            .await
            .is_none());

        let _ = std::fs::remove_dir_all(&seed);
        let _ = std::fs::remove_dir_all(&origin);
        let _ = std::fs::remove_dir_all(&blobless);
        let _ = std::fs::remove_dir_all(&treeless);
        let _ = std::fs::remove_dir_all(&depth_filtered);
    }

    #[test]
    fn rejects_non_worktree_all_changes_scope() {
        let error =
            validate_scope_combination("refs/heads/main", "refs/heads/main", false).unwrap_err();
        assert_eq!(error.code, "scope_requires_worktree");
        assert!(validate_scope_combination("refs/heads/main", "HEAD", false).is_ok());
        assert!(validate_scope_combination("refs/heads/main", "refs/heads/main", true).is_ok());
    }
    #[test]
    fn rejects_empty_tree_base_outside_committed_scope() {
        let error = validate_scope_combination("empty-tree", "HEAD", false).unwrap_err();
        assert_eq!(error.code, "unresolvable_ref");
        assert!(validate_scope_combination("empty-tree", "refs/heads/main", true).is_ok());
    }
    #[tokio::test]
    async fn rejects_unresolvable_review_refs() {
        let repo = test_repo("unresolvable-ref");
        let pool = test_pool().await;
        let error = review_changes(
            &pool,
            repo.to_str().unwrap(),
            repo.to_str().unwrap().into(),
            "refs/heads/missing".into(),
            None,
            true,
            false,
        )
        .await
        .unwrap_err();
        assert_eq!(error.code, "unresolvable_ref");
        assert!(error.message.contains("refs/heads/missing"));
        std::fs::remove_dir_all(repo).unwrap();
    }

    #[tokio::test]
    async fn has_promisor_remote_normalizes_git_boolean_values() {
        let repo = test_repo("promisor-bool-values");
        assert!(!has_promisor_remote(&repo).await);

        test_git(&repo, &["config", "remote.origin.promisor", "on"]);
        assert!(has_promisor_remote(&repo).await);

        test_git(&repo, &["config", "remote.origin.promisor", "true"]);
        assert!(has_promisor_remote(&repo).await);

        test_git(&repo, &["config", "remote.origin.promisor", "false"]);
        assert!(!has_promisor_remote(&repo).await);

        test_git(&repo, &["config", "remote.origin.promisor", "off"]);
        assert!(!has_promisor_remote(&repo).await);

        std::fs::remove_dir_all(repo).unwrap();
    }
}
