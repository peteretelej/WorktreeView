use crate::CommandError;
#[cfg(test)]
use std::cell::Cell;
#[cfg(test)]
use std::future::Future;
use std::path::Path;
use std::process::Stdio;
#[cfg(test)]
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(test)]
use std::sync::Mutex;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};
use tokio::time::{timeout, Duration};

// Azure DevOps clones carry thousands of remote branches, and cold-cache
// probes on such repositories can legitimately run for tens of seconds.
pub(crate) const MAX_OUTPUT: usize = 16 * 1024 * 1024;
pub(crate) const GIT_TIMEOUT: Duration = Duration::from_secs(30);
// Fetch crosses the network; slow remotes must not trip the local probe
// budget, and the child stays kill_on_drop so cancellation still works. A
// fetch --all over thousands of remote refs takes minutes on slow links.
pub(crate) const FETCH_TIMEOUT: Duration = Duration::from_secs(300);

// Test-only spawn counter: one increment per spawned git child, the
// assertion mechanism for cache tests. While a counting window is open,
// spawns from other threads pause at the gate, so exact spawn-delta
// assertions observe exactly the window's own children. Spawns inside the
// window bypass the gate via its thread flag.
#[cfg(test)]
static SPAWN_COUNT: AtomicU64 = AtomicU64::new(0);
#[cfg(test)]
static SPAWN_GATE: Mutex<()> = Mutex::new(());
#[cfg(test)]
thread_local! {
    static SPAWN_COUNTING: Cell<bool> = const { Cell::new(false) };
}

#[cfg(test)]
pub(crate) fn reset_spawn_count() {
    SPAWN_COUNT.store(0, Ordering::Relaxed);
}

#[cfg(test)]
pub(crate) fn spawn_count() -> u64 {
    SPAWN_COUNT.load(Ordering::Relaxed)
}

#[cfg(test)]
fn count_spawn() {
    let counting = SPAWN_COUNTING.with(Cell::get);
    // Hold the gate across the increment so a spawn either completes before
    // a counting window opens or waits until one closes, never in between.
    let _guard = (!counting).then(|| {
        SPAWN_GATE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    });
    SPAWN_COUNT.fetch_add(1, Ordering::Relaxed);
}

// Runs `future` inside an exclusive counting window and returns its output
// plus the number of git children it spawned.
#[cfg(test)]
pub(crate) async fn spawn_counted<F, T>(future: F) -> (u64, T)
where
    F: Future<Output = T>,
{
    let guard = SPAWN_GATE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    SPAWN_COUNTING.with(|counting| counting.set(true));
    reset_spawn_count();
    let output = future.await;
    let count = spawn_count();
    SPAWN_COUNTING.with(|counting| counting.set(false));
    drop(guard);
    (count, output)
}

// Suppresses console windows when a GUI-parented git spawn would otherwise
// flash one (children inherit the hidden console).
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[cfg(windows)]
fn hide_console(command: &mut Command) {
    command.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
fn hide_console(_command: &mut Command) {}

pub(crate) async fn read_bounded<R: AsyncRead + Unpin>(mut reader: R) -> Result<Vec<u8>, CommandError> {
    let mut output = Vec::new();
    let mut buffer = [0; 8192];
    loop {
        let count = reader
            .read(&mut buffer)
            .await
            .map_err(|_| CommandError::new("git_execution", "Git output could not be read."))?;
        if count == 0 {
            return Ok(output);
        }
        if output.len() + count > MAX_OUTPUT {
            return Err(CommandError::new(
                "git_output_too_large",
                "Git output was too large.",
            ));
        }
        output.extend_from_slice(&buffer[..count]);
    }
}

async fn reap_after_kill(child: &mut Child) {
    let _ = child.kill().await;
    let _ = child.wait().await;
}

// One-line command identity for failure logs: spawns use explicit argument
// arrays, so joining argv is faithful, and the cap keeps a runaway pathspec
// from writing an enormous line.
fn command_label(command: &Command) -> String {
    let mut label = String::from("git");
    for argument in command.as_std().get_args() {
        label.push(' ');
        label.push_str(&argument.to_string_lossy());
    }
    label.chars().take(400).collect()
}

// Git stderr rides the app log so support can see why a surface failed even
// when the UI shows a shortened message.
fn log_excerpt(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .chars()
        .map(|character| if character.is_control() { ' ' } else { character })
        .take(400)
        .collect()
}

// One shared explanation for a stored folder that is gone: the project
// page's recovery actions key off the code, and the message must read the
// same wherever the check happens (path resolution or the spawn builder).
pub(crate) fn project_missing_error(path: &str) -> CommandError {
    CommandError::new(
        "project_missing",
        format!("The folder {path} no longer exists on disk. It may have been deleted or moved."),
    )
}

pub(crate) fn git_execution_error(stderr: &[u8]) -> CommandError {
    // A stored project whose repository identity is gone is a routine state
    // (the folder was deleted or moved), not a command failure worth quoting
    // Git's raw fatal over; the code drives the project page's recovery
    // actions. Localized stderr does not match and keeps the raw diagnostic.
    if is_not_a_repository_diagnostic(stderr) {
        return CommandError::new(
            "not_git_repository",
            "This folder is no longer a Git repository. It may have been deleted or moved.",
        );
    }
    raw_git_execution_error(stderr)
}

// Fetch failures relay the remote side's stderr, where "not a git
// repository" describes a path on the host, not the local project; those
// callers keep Git's own diagnostic.
pub(crate) fn raw_git_execution_error(stderr: &[u8]) -> CommandError {
    let message = if stderr.is_empty() {
        "Git command failed.".to_string()
    } else {
        String::from_utf8_lossy(stderr).into_owned()
    };
    CommandError::new("git_execution", message)
}

// Git localizes this diagnostic, so only invocations whose stderr is
// machine-parsed match reliably; everything else keeps Git's own text.
pub(crate) fn is_not_a_repository_diagnostic(stderr: &[u8]) -> bool {
    String::from_utf8_lossy(stderr)
        .to_ascii_lowercase()
        .contains("not a git repository")
}

pub(crate) fn dir_git_command(
    path: &Path,
    args: &[&str],
    env: &[(&str, &str)],
) -> Result<Command, CommandError> {
    let path = path.to_str().ok_or_else(|| {
        CommandError::new("invalid_path", "The selected path is not valid UTF-8.")
    })?;
    // Git's own diagnostic for a vanished working directory is a localized
    // spawn failure or "cannot change to"; checking the folder directly gives
    // every command one deterministic, locale-independent explanation.
    if !Path::new(path).is_dir() {
        return Err(project_missing_error(path));
    }
    let mut command = Command::new("git");
    command
        .args([
            "-c",
            "core.fsmonitor=false",
            "-c",
            "diff.autoRefreshIndex=false",
        ])
        .env("GIT_NO_LAZY_FETCH", "1")
        // Git honors these over -C discovery, so an ambient variable from
        // the launcher environment could redirect a spawn to another
        // repository.
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_ATTR_SOURCE")
        // Ambient pathspec mode variables alter how Git parses `:(literal)`
        // pathspecs (GIT_LITERAL_PATHSPECS=1 makes Git treat `:(literal)` as
        // filename text), so every local spawn strips them.
        .env_remove("GIT_LITERAL_PATHSPECS")
        .env_remove("GIT_NOGLOB_PATHSPECS")
        .env_remove("GIT_GLOB_PATHSPECS")
        .env_remove("GIT_ICASE_PATHSPECS");
    for (name, value) in env {
        command.env(name, value);
    }
    if args.starts_with(&["-c", "core.quotePath=false"]) {
        command
            .args(["-c", "core.quotePath=false", "-C", path])
            .args(&args[2..]);
    } else {
        command.args(["-C", path]).args(args);
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    hide_console(&mut command);
    Ok(command)
}

pub(crate) async fn run_git_command(
    command: Command,
) -> Result<(i32, Vec<u8>, Vec<u8>), CommandError> {
    run_bounded(command, GIT_TIMEOUT).await
}

pub(crate) async fn run_git_with_env(
    path: &Path,
    args: &[&str],
    env: &[(&str, &str)],
) -> Result<(i32, Vec<u8>, Vec<u8>), CommandError> {
    let command = dir_git_command(path, args, env)?;
    run_git_command(command).await
}

pub(crate) async fn run_git(path: &Path, args: &[&str]) -> Result<(i32, Vec<u8>, Vec<u8>), CommandError> {
    run_git_with_env(path, args, &[]).await
}

// The app's one deliberate network operation: fetch updates only
// remote-tracking refs and never feeds a review computation directly, so it
// drops the ambient GIT_NO_LAZY_FETCH guard that read-only passes carry.
// Repository-configured transports and credential helpers stay in play, as
// documented in the safety model.
pub(crate) async fn fetch_remotes(path: &Path) -> Result<(i32, Vec<u8>, Vec<u8>), CommandError> {
    let mut command = dir_git_command(
        path,
        &["fetch", "--all", "--prune", "--quiet"],
        &[],
    )?;
    command.env_remove("GIT_NO_LAZY_FETCH");
    run_bounded(command, FETCH_TIMEOUT).await
}

// The review-content fetch: one named branch's objects, fetched with the
// configured partial-clone filter suspended so a blobless clone gains the
// blobs a review needs without converting the whole clone. It shares
// fetch_remotes' safety shape: the repository's own configured remote and
// credential helpers stay in play, with bounded output, a deadline, and
// kill-on-drop. Like the refresh fetch it never runs as part of a review
// computation; the review then re-reads whatever state it left behind.
pub(crate) async fn fetch_remote_branch(path: &Path, remote: &str, branch: &str) -> Result<(), CommandError> {
    let mut command = dir_git_command(
        path,
        // The `--` keeps repository-configured remote names from parsing as
        // fetch options; refspec metacharacters are refused by validation.
        &["fetch", "--quiet", "--refetch", "--no-filter", "--", remote, branch],
        &[],
    )?;
    command.env_remove("GIT_NO_LAZY_FETCH");
    let (exit_code, _, stderr) = run_bounded(command, FETCH_TIMEOUT).await?;
    if exit_code != 0 {
        return Err(raw_git_execution_error(&stderr));
    }
    Ok(())
}

pub(super) struct AbortOnDrop<T>(tokio::task::JoinHandle<T>);

impl<T> AbortOnDrop<T> {
    pub(super) fn new(handle: tokio::task::JoinHandle<T>) -> Self {
        Self(handle)
    }

    pub(super) async fn join(mut self) -> Result<T, tokio::task::JoinError> {
        (&mut self.0).await
    }
}

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn run_bounded(
    mut command: Command,
    budget: Duration,
) -> Result<(i32, Vec<u8>, Vec<u8>), CommandError> {
    let mut child = command
        .spawn()
        .map_err(|_| CommandError::new("git_execution", "Git could not be started."))?;
    #[cfg(test)]
    count_spawn();
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| CommandError::new("git_execution", "Git stdout was unavailable."))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| CommandError::new("git_execution", "Git stderr was unavailable."))?;
    let stdout_task = AbortOnDrop::new(tokio::spawn(read_bounded(stdout)));
    let stderr_task = AbortOnDrop::new(tokio::spawn(read_bounded(stderr)));
    let result = timeout(budget, async {
        tokio::try_join!(
            async {
                child
                    .wait()
                    .await
                    .map_err(|_| CommandError::new("git_execution", "Git did not finish."))
            },
            async {
                stdout_task
                    .join()
                    .await
                    .map_err(|_| CommandError::new("git_execution", "Git stdout failed."))?
            },
            async {
                stderr_task
                    .join()
                    .await
                    .map_err(|_| CommandError::new("git_execution", "Git stderr failed."))?
            },
        )
    })
    .await;
    match result {
        Ok(Ok((status, stdout, stderr))) => {
            if !status.success() {
                log::warn!(
                    "git failed ({}): {} | stderr: {}",
                    status,
                    command_label(&command),
                    log_excerpt(&stderr)
                );
            }
            Ok((status.code().unwrap_or(-1), stdout, stderr))
        }
        Ok(Err(error)) => {
            reap_after_kill(&mut child).await;
            Err(error)
        }
        Err(_) => {
            reap_after_kill(&mut child).await;
            log::warn!(
                "git timed out after {budget:?}: {}",
                command_label(&command)
            );
            Err(CommandError::new(
                "git_timeout",
                "Git took too long to respond. If this keeps happening, the repository may be busy or still being indexed; try again.",
            ))
        }
    }
}

pub(crate) fn stdin_git_command(args: &[&str]) -> Command {
    let mut command = Command::new("git");
    command
        .args(["-c", "core.fsmonitor=false", "-c", "core.attributesFile="])
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env_remove("GIT_ATTR_SOURCE")
        // Spawn outside the launcher's directory: Git discovers repositories from
        // the current directory, which would let that repository's .gitattributes
        // and path prefix leak into these no-repository diffs.
        .current_dir(std::env::temp_dir())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    hide_console(&mut command);
    command
}

pub(crate) async fn run_git_with_stdin(
    mut command: Command,
    input: Vec<u8>,
) -> Result<(i32, Vec<u8>, Vec<u8>), CommandError> {
    let mut child = command
        .spawn()
        .map_err(|_| CommandError::new("git_execution", "Git could not be started."))?;
    #[cfg(test)]
    count_spawn();
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| CommandError::new("git_execution", "Git stdin was unavailable."))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| CommandError::new("git_execution", "Git stdout was unavailable."))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| CommandError::new("git_execution", "Git stderr was unavailable."))?;
    let stdin_task = AbortOnDrop::new(tokio::spawn(async move {
        if let Err(error) = stdin.write_all(&input).await {
            if error.kind() != std::io::ErrorKind::BrokenPipe {
                return Err(CommandError::new(
                    "git_execution",
                    "Git stdin could not be written.",
                ));
            }
            return Ok(());
        }
        if let Err(error) = stdin.shutdown().await {
            if error.kind() != std::io::ErrorKind::BrokenPipe {
                return Err(CommandError::new(
                    "git_execution",
                    "Git stdin could not be closed.",
                ));
            }
        }
        Ok(())
    }));
    let stdout_task = AbortOnDrop::new(tokio::spawn(read_bounded(stdout)));
    let stderr_task = AbortOnDrop::new(tokio::spawn(read_bounded(stderr)));
    let result = timeout(GIT_TIMEOUT, async {
        tokio::try_join!(
            async {
                child
                    .wait()
                    .await
                    .map_err(|_| CommandError::new("git_execution", "Git did not finish."))
            },
            async {
                stdin_task
                    .join()
                    .await
                    .map_err(|_| CommandError::new("git_execution", "Git stdin failed."))?
            },
            async {
                stdout_task
                    .join()
                    .await
                    .map_err(|_| CommandError::new("git_execution", "Git stdout failed."))?
            },
            async {
                stderr_task
                    .join()
                    .await
                    .map_err(|_| CommandError::new("git_execution", "Git stderr failed."))?
            },
        )
    })
    .await;
    match result {
        Ok(Ok((status, (), stdout, stderr))) => {
            if !status.success() {
                log::warn!(
                    "git failed ({}): {} | stderr: {}",
                    status,
                    command_label(&command),
                    log_excerpt(&stderr)
                );
            }
            Ok((status.code().unwrap_or(-1), stdout, stderr))
        }
        Ok(Err(error)) => {
            reap_after_kill(&mut child).await;
            Err(error)
        }
        Err(_) => {
            reap_after_kill(&mut child).await;
            log::warn!(
                "git timed out after {GIT_TIMEOUT:?}: {}",
                command_label(&command)
            );
            Err(CommandError::new(
                "git_timeout",
                "Git took too long to respond. If this keeps happening, the repository may be busy or still being indexed; try again.",
            ))
        }
    }
}

pub(crate) fn acceptable_diff_exit(exit_code: i32, no_index: bool) -> bool {
    exit_code == 0 || (no_index && exit_code == 1)
}

pub(crate) fn git_args<'a>(args: &'a [String]) -> Vec<&'a str> {
    args.iter().map(String::as_str).collect()
}

pub(crate) fn repo_stdin_git_command(
    root: &Path,
    args: &[&str],
) -> Result<Command, CommandError> {
    let mut command = dir_git_command(root, args, &[])?;
    command.stdin(Stdio::piped());
    Ok(command)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::test_repo;
    use std::ffi::OsStr;
    #[cfg(unix)]
    use crate::testutil::{test_git, test_pool};
    #[cfg(unix)]
    use crate::review::review_changes;
    #[cfg(unix)]
    use crate::review::review_patch;
    #[cfg(unix)]
    use std::process::Command as StdCommand;

    #[test]
    fn accepts_only_no_index_difference_exit_code() {
        assert!(acceptable_diff_exit(0, false));
        assert!(acceptable_diff_exit(1, true));
        assert!(!acceptable_diff_exit(1, false));
        assert!(!acceptable_diff_exit(2, true));
    }

    #[test]
    fn execution_errors_classify_a_vanished_repository() {
        let error = git_execution_error(
            b"fatal: not a git repository (or any of the parent directories): .git",
        );
        assert_eq!(error.code, "not_git_repository");
        assert!(error.message.contains("no longer a Git repository"));
        // Localized output does not match, which is why the probe pins the locale.
        let error = git_execution_error(
            b"fatal: kein Git-Repository (oder eines der \\303\\274bergeordneten Verzeichnisse): .git",
        );
        assert_eq!(error.code, "git_execution");
        assert!(error.message.contains("kein Git-Repository"));
        let error = git_execution_error(b"fatal: unable to access '.git': Permission denied");
        assert_eq!(error.code, "git_execution");
        let error = git_execution_error(b"");
        assert_eq!(error.code, "git_execution");
        assert_eq!(error.message, "Git command failed.");
        // Fetch paths use the raw constructor: a relayed "not a git
        // repository" describes the remote host, not the local folder.
        let error = raw_git_execution_error(
            b"fatal: not a git repository (or any of the parent directories): .git",
        );
        assert_eq!(error.code, "git_execution");
        assert!(error.message.contains("fatal:"));
    }

    #[test]
    fn dir_commands_refuse_a_missing_folder() {
        let missing = std::env::temp_dir().join("worktreeview-missing-folder-probe");
        let error = dir_git_command(&missing, &["status"], &[]).unwrap_err();
        assert_eq!(error.code, "project_missing");
        assert!(error.message.contains("no longer exists on disk"));
        assert!(error.message.contains(missing.to_str().unwrap()));
    }

    #[test]
    fn dir_commands_apply_only_requested_extra_environment() {
        let dir = std::env::temp_dir();
        let probe_args = ["rev-parse", "--is-inside-work-tree"];
        let pinned_command =
            dir_git_command(&dir, &probe_args, &[("LC_ALL", "C"), ("LANG", "C")]).unwrap();
        let pinned = pinned_command.as_std().get_envs().collect::<Vec<_>>();
        assert_eq!(
            pinned
                .iter()
                .find(|(name, _)| *name == OsStr::new("LC_ALL"))
                .and_then(|(_, value)| *value),
            Some(OsStr::new("C"))
        );
        assert_eq!(
            pinned
                .iter()
                .find(|(name, _)| *name == OsStr::new("LANG"))
                .and_then(|(_, value)| *value),
            Some(OsStr::new("C"))
        );
        let plain_command = dir_git_command(&dir, &probe_args, &[]).unwrap();
        let plain = plain_command.as_std().get_envs().collect::<Vec<_>>();
        assert!(plain
            .iter()
            .all(|(name, _)| *name != OsStr::new("LC_ALL") && *name != OsStr::new("LANG")));
    }

    #[test]
    fn stdin_diff_commands_isolate_attribute_environment() {
        let numstat = [
            "diff",
            "--no-index",
            "--no-ext-diff",
            "--no-textconv",
            "--numstat",
            "-z",
            "--",
            "/dev/null",
            "-",
        ];
        let patch = [
            "diff",
            "--no-index",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "-U3",
            "--",
            "/dev/null",
            "-",
        ];
        for args in [&numstat[..], &patch[..]] {
            let command = stdin_git_command(args);
            let environments = command.as_std().get_envs().collect::<Vec<_>>();
            assert_eq!(
                environments
                    .iter()
                    .find(|(name, _)| *name == OsStr::new("GIT_ATTR_NOSYSTEM"))
                    .and_then(|(_, value)| *value),
                Some(OsStr::new("1"))
            );
            assert!(environments.iter().any(|(name, value)| {
                *name == OsStr::new("GIT_ATTR_SOURCE") && value.is_none()
            }));
            assert!(environments
                .iter()
                .any(|(name, value)| *name == OsStr::new("GIT_DIR") && value.is_none()));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn review_commands_disable_repository_helpers() {
        use std::os::unix::fs::PermissionsExt;

        let repo = test_repo("repository-helpers");
        let marker = repo.join("helper-ran");
        let helper = repo.join("helper.sh");
        std::fs::write(&helper, format!("#!/bin/sh\n: > '{}'\n", marker.display())).unwrap();
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o755)).unwrap();
        test_git(
            &repo,
            &["config", "core.fsmonitor", helper.to_str().unwrap()],
        );
        test_git(
            &repo,
            &["config", "diff.external", helper.to_str().unwrap()],
        );
        std::fs::write(repo.join("tracked.txt"), "changed\n").unwrap();

        let _ = StdCommand::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["status", "--short"])
            .output()
            .unwrap();
        assert!(marker.exists());
        std::fs::remove_file(&marker).unwrap();

        let _ = StdCommand::new("git")
            .args(["-c", "core.fsmonitor=false", "-C"])
            .arg(&repo)
            .args(["diff", "--", "tracked.txt"])
            .output()
            .unwrap();
        assert!(marker.exists());
        std::fs::remove_file(&marker).unwrap();

        let pool = test_pool().await;
        let index = review_changes(
            &pool,
            repo.to_str().unwrap(),
            repo.to_str().unwrap().into(),
            "HEAD".into(),
            None,
            false,
            false,
        )
        .await
        .unwrap();
        assert!(index.files.iter().any(|file| file.path == "tracked.txt"));
        assert!(!marker.exists());

        let patch = review_patch(
            &pool,
            repo.to_str().unwrap().into(),
            None,
            "HEAD".into(),
            None,
            false,
            false,
            "tracked.txt".into(),
            false,
        )
        .await
        .unwrap();
        assert!(patch.text.contains("changed"));
        assert!(!marker.exists());

        std::fs::remove_dir_all(repo).unwrap();
    }

    #[test]
    fn dir_and_stdin_commands_strip_ambient_attr_source_and_work_tree() {
        let dir = std::env::temp_dir();
        let dir_command = dir_git_command(&dir, &["status"], &[]).unwrap();
        let dir_envs = dir_command.as_std().get_envs().collect::<Vec<_>>();
        assert!(dir_envs
            .iter()
            .any(|(name, value)| *name == OsStr::new("GIT_ATTR_SOURCE") && value.is_none()));

        let stdin_command = stdin_git_command(&["diff", "--no-index", "--", "/dev/null", "-"]);
        let stdin_envs = stdin_command.as_std().get_envs().collect::<Vec<_>>();
        assert!(stdin_envs
            .iter()
            .any(|(name, value)| *name == OsStr::new("GIT_WORK_TREE") && value.is_none()));

        let missing = dir.join("worktreeview-missing-repo-stdin-probe");
        let missing_err = repo_stdin_git_command(&missing, &["check-attr", "-z", "--stdin", "filter"])
            .unwrap_err();
        assert_eq!(missing_err.code, "project_missing");

        let repo_stdin =
            repo_stdin_git_command(&dir, &["check-attr", "-z", "--stdin", "filter"]).unwrap();
        let repo_envs = repo_stdin.as_std().get_envs().collect::<Vec<_>>();
        for stripped in [
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_INDEX_FILE",
            "GIT_OBJECT_DIRECTORY",
            "GIT_COMMON_DIR",
            "GIT_ATTR_SOURCE",
            "GIT_LITERAL_PATHSPECS",
            "GIT_NOGLOB_PATHSPECS",
            "GIT_GLOB_PATHSPECS",
            "GIT_ICASE_PATHSPECS",
        ] {
            assert!(
                repo_envs
                    .iter()
                    .any(|(name, value)| *name == OsStr::new(stripped) && value.is_none()),
                "expected {stripped} to be stripped"
            );
        }
        assert_eq!(
            repo_envs
                .iter()
                .find(|(name, _)| *name == OsStr::new("GIT_NO_LAZY_FETCH"))
                .and_then(|(_, value)| *value),
            Some(OsStr::new("1"))
        );
        let repo_args: Vec<&OsStr> = repo_stdin.as_std().get_args().collect();
        assert!(repo_args.windows(2).any(|w| w == [OsStr::new("-c"), OsStr::new("core.fsmonitor=false")]));
        assert!(repo_args.windows(2).any(|w| w == [OsStr::new("-c"), OsStr::new("diff.autoRefreshIndex=false")]));
    }

    #[tokio::test]
    async fn run_git_with_stdin_tolerates_broken_pipe_on_early_exit() {
        let repo = test_repo("stdin-broken-pipe");
        let mut command = repo_stdin_git_command(
            &repo,
            &["rev-parse", "--verify", "refs/heads/nonexistent-pipe-probe"],
        )
        .unwrap();
        command.env("LC_ALL", "C").env("LANG", "C");
        let input = vec![b'x'; 512 * 1024];
        let (exit_code, _stdout, stderr) = run_git_with_stdin(command, input).await.unwrap();
        assert_ne!(exit_code, 0);
        assert!(
            !stderr.is_empty(),
            "expected git stderr diagnostic when child exits early"
        );
        std::fs::remove_dir_all(repo).unwrap();
    }
}
