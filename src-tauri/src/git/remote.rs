use super::exec::{
    git_execution_error, is_not_a_repository_diagnostic, raw_git_execution_error, read_bounded,
    AbortOnDrop,
};
use super::parse::{parse_framed_output, FragmentOutput};
use super::validate::validate_posix_file;
use crate::CommandError;
use std::future::Future;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::{Arc, OnceLock};
use tokio::io::{AsyncRead, AsyncWriteExt};
use tokio::process::Command;
use tokio::time::{timeout, Duration};

// A remote project target: the user's ssh reaches `host` as `user` and the
// repository lives at POSIX `path` there. `port` is set only for a
// non-default port; 22 collapses so the identity stays scp-shaped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RemoteTarget {
    pub(crate) user: Option<String>,
    pub(crate) host: String,
    pub(crate) port: Option<u16>,
    pub(crate) path: String,
}

const DEFAULT_PORT: u16 = 22;

impl RemoteTarget {
    // IPC entry: typed fields from the add-project form, normalized here so
    // the webview never owns the identity shape.
    pub(crate) fn from_parts(
        user: Option<&str>,
        host: &str,
        port: Option<u16>,
        path: &str,
    ) -> Result<Self, CommandError> {
        let user = user.map(str::trim).filter(|user| !user.is_empty());
        if let Some(user) = user {
            validate_user(user)?;
        }
        let host = host.trim();
        validate_host(host)?;
        if port == Some(0) {
            return Err(malformed("The port must be between 1 and 65535."));
        }
        let port = port.filter(|port| *port != DEFAULT_PORT);
        validate_path(path)?;
        if port.is_some() && !path.starts_with('/') && path != "~" && !path.starts_with("~/") {
            return Err(malformed(
                "A non-default SSH port requires an absolute path or '~/...' home path.",
            ));
        }
        Ok(Self {
            user: user.map(str::to_string),
            host: host.to_string(),
            port,
            path: path.to_string(),
        })
    }

    // Parses the identity string users type (`user@host:path` or
    // `ssh://[user@]host[:port]/path`) into the canonical target.
    pub(crate) fn parse_identity(input: &str) -> Result<Self, CommandError> {
        if input.trim().is_empty() {
            return Err(malformed("Enter a remote target like user@host:path."));
        }
        let input = input.trim_start();
        let lowered = input.to_ascii_lowercase();
        if let Some(rest) = lowered.strip_prefix("ssh://") {
            return Self::from_url(&input[input.len() - rest.len()..]);
        }
        if lowered.contains("://") {
            return Err(malformed("Only ssh remote targets are supported."));
        }
        Self::from_scp(input)
    }

    // `ssh://[user@]host[:port]/path`: the path starts at the first slash.
    fn from_url(rest: &str) -> Result<Self, CommandError> {
        let Some(slash) = rest.find('/') else {
            return Err(malformed("The ssh URL needs a path after the host."));
        };
        let (authority, path) = rest.split_at(slash);
        let path = if path.starts_with("//~") || path.starts_with("/~") {
            &path[1..]
        } else {
            path
        };
        let (user, hostport) = match authority.split_once('@') {
            Some((user, hostport)) => (Some(user), hostport),
            None => (None, authority),
        };
        let (host, port) = split_host_port(hostport)?;
        Self::from_parts(user, host, port, path)
    }

    // `[user@]host:path`: the separator is the first colon outside brackets,
    // so bracketed IPv6 hosts keep their colons; scp syntax carries no port.
    fn from_scp(input: &str) -> Result<Self, CommandError> {
        let separator = find_scp_separator(input).ok_or_else(|| {
            malformed("Enter a remote target like user@host:path.")
        })?;
        let (left, path) = input.split_at(separator);
        let path = &path[1..];
        let (user, host) = match left.split_once('@') {
            Some((user, host)) => (Some(user), host),
            None => (None, left),
        };
        Self::from_parts(user, host, None, path)
    }

    // The stored identity string: canonical and total, so rendering a parsed
    // target reproduces it byte-for-byte. A non-default port keeps the
    // ssh:// form because scp syntax cannot carry a port.
    pub(crate) fn identity(&self) -> String {
        let host = &self.host;
        let path = &self.path;
        // In ssh:// URLs, `/~...` denotes a home path (stripped of one `/` by
        // `from_url`), so both home `~` / `~/...` and literal root `/~...`
        // paths gain one leading `/` on non-default ports (`~/a` -> `/~/a`,
        // `/~a` -> `//~a`). `validate_path` rejects `//...` so `//~` never
        // collides with a multi-slash path or SCP `scheme://` parsing.
        let slash = if path == "~" || path.starts_with("~/") || path.starts_with("/~") {
            "/"
        } else {
            ""
        };
        match (self.user.as_deref(), self.port) {
            (Some(user), None) => format!("{user}@{host}:{path}"),
            (None, None) => format!("{host}:{path}"),
            (Some(user), Some(port)) => format!("ssh://{user}@{host}:{port}{slash}{path}"),
            (None, Some(port)) => format!("ssh://{host}:{port}{slash}{path}"),
        }
    }

    // The display name mirrors the local open's file_name: the path's final
    // segment. Parsing guarantees one exists.
    pub(crate) fn name(&self) -> &str {
        let trimmed = self.path.trim_end_matches('/');
        trimmed.rsplit('/').next().unwrap_or(trimmed)
    }
}

fn malformed(detail: &str) -> CommandError {
    CommandError::new("invalid_remote_target", detail)
}

fn validate_user(user: &str) -> Result<(), CommandError> {
    if user.is_empty()
        || user.starts_with('-')
        || user
            .chars()
            .any(|character| {
                character.is_whitespace()
                    || character.is_control()
                    || matches!(character, '@' | ':' | '/' | '\\')
            })
    {
        return Err(malformed("The user name is not a valid login name."));
    }
    Ok(())
}

fn validate_host(host: &str) -> Result<(), CommandError> {
    if host.is_empty()
        || host.starts_with('-')
        || host.chars().any(|character| {
            character.is_whitespace()
                || character.is_control()
                || matches!(character, '@' | '/' | '\\')
        })
    {
        return Err(malformed("The host name is not valid."));
    }
    let bracketed = host.starts_with('[');
    if bracketed || host.ends_with(']') {
        // A bracketed IPv6 literal must be exactly [addr] or [addr%zone];
        // colons are only allowed inside the brackets.
        if !(bracketed && host.ends_with(']') && host.len() >= 3) {
            return Err(malformed("The host name is not valid."));
        }
        let inner = &host[1..host.len() - 1];
        let valid_ipv6 = match inner.split_once('%') {
            Some((addr, zone)) => {
                !zone.is_empty()
                    && zone
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
                    && addr.parse::<std::net::Ipv6Addr>().is_ok()
            }
            None => inner.parse::<std::net::Ipv6Addr>().is_ok(),
        };
        if !valid_ipv6 {
            return Err(malformed("The IPv6 host literal is not valid."));
        }
    } else if host.contains(':') || host.contains('[') || host.contains(']') {
        return Err(malformed(
            "An IPv6 host must be written in bracket form, like [::1].",
        ));
    }
    Ok(())
}

pub(crate) fn validate_path(path: &str) -> Result<(), CommandError> {
    // Remote hosts are POSIX: a backslash means a local Windows path was
    // pasted by mistake, and refusing it beats storing a target that can
    // never validate. Leading `//` is also rejected so SCP identities never
    // form `scheme://` strings and `ssh://...//~...` unambiguously encodes
    // literal root `/~...` paths.
    if path.trim().is_empty()
        || path.contains('\\')
        || path.starts_with("//")
        || path.chars().any(|character| character.is_control())
    {
        return Err(malformed(
            "The path must be a non-empty POSIX path on the host.",
        ));
    }
    if path.starts_with('~') && path != "~" && !path.starts_with("~/") {
        return Err(malformed("Only '~' and '~/...' home paths are supported."));
    }
    let trimmed = path.trim_end_matches('/');
    if trimmed.trim().is_empty() {
        return Err(malformed("The path must name a repository folder."));
    }
    Ok(())
}

fn find_scp_separator(input: &str) -> Option<usize> {
    let mut bracketed = false;
    for (index, character) in input.char_indices() {
        match character {
            '[' => bracketed = true,
            ']' => bracketed = false,
            ':' if !bracketed => return Some(index),
            _ => {}
        }
    }
    None
}

fn split_host_port(hostport: &str) -> Result<(&str, Option<u16>), CommandError> {
    if let Some(stripped) = hostport.strip_prefix('[') {
        let Some(close) = stripped.find(']') else {
            return Err(malformed("The IPv6 host must close its bracket."));
        };
        let host = &hostport[..=close + 1];
        let tail = &hostport[close + 2..];
        let port = match tail.strip_prefix(':') {
            Some(port) => Some(parse_port(port)?),
            None if tail.is_empty() => None,
            None => return Err(malformed("The host name is not valid.")),
        };
        return Ok((host, port));
    }
    match hostport.rsplit_once(':') {
        Some((host, port)) => Ok((host, Some(parse_port(port)?))),
        None => Ok((hostport, None)),
    }
}

fn parse_port(port: &str) -> Result<u16, CommandError> {
    port.parse::<u16>()
        .ok()
        .filter(|port| *port >= 1)
        .ok_or_else(|| malformed("The port must be between 1 and 65535."))
}

// One tested POSIX shell-quoting helper: every variable slot (paths,
// refnames, any repo- or user-derived argv element) passes through it
// before entering a composed command, because the host interprets the
// command through the login shell.
pub(crate) fn shell_quote(value: &str) -> String {
    let mut quoted = String::with_capacity(value.len() + 2);
    quoted.push('\'');
    for character in value.chars() {
        if character == '\'' {
            quoted.push_str("'\\''");
        } else {
            quoted.push(character);
        }
    }
    quoted.push('\'');
    quoted
}

// Host-side repository/worktree path quoting: expands leading `~` and `~/...`
// via `"${HOME:?}"` (failing closed if HOME is unset/empty) while keeping the
// remainder strictly single-quoted.
pub(crate) fn shell_quote_path(value: &str) -> String {
    if value == "~" {
        return "\"${HOME:?}\"".to_string();
    }
    if let Some(rest) = value.strip_prefix("~/") {
        if rest.is_empty() {
            return "\"${HOME:?}\"".to_string();
        }
        return format!("\"${{HOME:?}}\"/{}", shell_quote(rest));
    }
    shell_quote(value)
}

// Sentinel output framing: one ssh invocation can carry several commands.
// Each allowlisted fragment rides in a subshell (so its own `exit` cannot
// end the batch) between two nonce sentinel lines, and the closing line
// carries the fragment's exit code. The nonce is per-invocation random, so
// fragment output can never forge framing lines it cannot predict.
pub(crate) fn new_nonce() -> Result<String, CommandError> {
    const HEX_DIGITS: &[u8] = b"0123456789abcdef";
    let mut bytes = [0u8; 8];
    getrandom::fill(&mut bytes)
        .map_err(|_| CommandError::new("remote_execution", "Could not generate a batch nonce."))?;
    let mut nonce = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        nonce.push(HEX_DIGITS[usize::from(byte >> 4)] as char);
        nonce.push(HEX_DIGITS[usize::from(byte & 0x0f)] as char);
    }
    Ok(nonce)
}

fn sentinel(nonce: &str) -> String {
    format!("WTV-{nonce}")
}

pub(crate) fn frame_fragment(nonce: &str, fragment: &str) -> String {
    let sentinel = sentinel(nonce);
    format!("echo {sentinel}-begin\n( {fragment} )\necho {sentinel}-exit-$?")
}

// The remote allowlist: the single match deciding which git argv may run on
// the host, mirroring the read-only plumbing set of the local call sites.
// The runner's entry point is the only caller; anything not matched here is
// refused with a typed error. The bounded read command's fixed template is
// gated beside this match (`read_command_string`), the one non-git entry.
fn allowlisted(args: &[String]) -> Result<(), CommandError> {
    let args = leading_globals_and_configs(args)?;
    let Some((subcommand, rest)) = args.split_first() else {
        return Err(refused("The remote command is empty."));
    };
    match subcommand.as_str() {
        "rev-parse" => flags(
            rest,
            &[
                "--is-inside-work-tree",
                "--show-toplevel",
                "--verify",
                "--quiet",
                "--symbolic-full-name",
            ],
            &[],
        ),
        "log" => flags(
            rest,
            &["-1", "--decorate=full", "--"],
            &["--skip=", "--max-count=", "--format="],
        ),
        "diff" => {
            // ext-diff and textconv execute repository-defined converters;
            // both neutralizations are required before `--`, not as path
            // operands. `--no-index` serves the untracked patch, diffing
            // `/dev/null` against the one substituted file operand with its
            // cwd outside the repository.
            let options_end = rest.iter().position(|arg| arg == "--").unwrap_or(rest.len());
            let options = &rest[..options_end];
            if !options.iter().any(|arg| arg == "--no-ext-diff")
                || !options.iter().any(|arg| arg == "--no-textconv")
            {
                return Err(refused("diff requires --no-ext-diff and --no-textconv."));
            }
            flags(
                options,
                &[
                    "--no-index",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--no-color",
                    "--numstat",
                    "--name-status",
                    "-z",
                    "-R",
                    "-U3",
                ],
                &[],
            )
        }
        "status" => {
            // A bare `status` may opportunistically refresh the remote
            // index; the read-only probe shape always carries --porcelain=v1.
            if !rest.iter().any(|arg| arg == "--porcelain=v1") {
                return Err(refused("status must run with --porcelain=v1."));
            }
            flags(
                rest,
                &["--porcelain=v1", "--no-renames", "--untracked-files=all", "-z"],
                &[],
            )
        }
        "worktree" => {
            let allowed = ["list", "--porcelain"];
            if rest.len() != allowed.len()
                || !rest.iter().zip(allowed).all(|(arg, expected)| arg == expected)
            {
                return Err(refused("only `worktree list --porcelain` is allowed."));
            }
            Ok(())
        }
        "for-each-ref" => flags(rest, &[], &["--format=", "--merged="]),
        "rev-list" => flags(rest, &["--no-walk", "--not", "--left-right", "--count"], &[]),
        "merge-base" => operands(rest),
        "cat-file" => match rest {
            [kind, tail @ ..] if kind == "blob" => operands(tail),
            _ => Err(refused("cat-file only reads blobs.")),
        },
        "ls-tree" => flags(rest, &["-z", "--"], &[]),
        "ls-files" => flags(rest, &["--others", "--exclude-standard", "-z", "--"], &[]),
        "remote" if rest.is_empty() => Ok(()),
        // config without a read subcommand writes (`config user.name x`);
        // only the two read forms pass, with optional leading `--null`.
        "config" => {
            let rest = if rest.first().map(String::as_str) == Some("--null") {
                &rest[1..]
            } else {
                rest
            };
            match rest.first().map(String::as_str) {
                Some("--get") | Some("--get-regexp") => operands(&rest[1..]),
                _ => Err(refused("config only reads with --get/--get-regexp.")),
            }
        }
        "hash-object" => {
            if rest != ["-t", "tree", "--stdin"] {
                return Err(refused("hash-object only computes the empty tree."));
            }
            Ok(())
        }
        // The project fetch, one hop removed: the exact argv the local Fetch
        // action runs, remote-tracking refs only, no refspec of any kind.
        "fetch" => {
            if rest != ["--all", "--prune", "--quiet"] {
                return Err(refused("only `fetch --all --prune --quiet` is allowed."));
            }
            Ok(())
        }
        "check-attr" => {
            let allowed_operands = ["filter"];
            for arg in rest {
                if arg.starts_with('-') {
                    if !matches!(arg.as_str(), "-z" | "--stdin") {
                        return Err(refused("unexpected check-attr flag."));
                    }
                } else if !allowed_operands.contains(&arg.as_str()) {
                    return Err(refused("unexpected check-attr attribute."));
                }
            }
            Ok(())
        }
        _ => Err(refused("the subcommand is not in the remote allowlist.")),
    }
}

fn refused(detail: &str) -> CommandError {
    CommandError::new(
        "remote_command_refused",
        format!("The remote command is not allowed: {detail}"),
    )
}

// git's leading global options and -c config pairs precede the subcommand;
// only the shapes the local call sites produce pass.
fn leading_globals_and_configs(args: &[String]) -> Result<&[String], CommandError> {
    let mut rest = args;
    if rest.first().map(String::as_str) == Some("--no-optional-locks") {
        rest = &rest[1..];
    }
    while rest.first().map(String::as_str) == Some("-c") {
        let Some(value) = rest.get(1) else {
            return Err(refused("a -c config pair is missing its value."));
        };
        if !neutralized_config(value) {
            return Err(refused("this -c override is not a neutralization."));
        }
        rest = &rest[2..];
    }
    Ok(rest)
}

// Config overrides may only restate the filter neutralization (identity
// `cat` filters, non-required) or quotePath display; the value is
// shell-quoted downstream regardless.
fn neutralized_config(value: &str) -> bool {
    if value == "core.quotePath=false" {
        return true;
    }
    let Some((key, set)) = value.split_once('=') else {
        return false;
    };
    let Some(rest) = key.strip_prefix("filter.") else {
        return false;
    };
    let filter_name = match set {
        "cat" => rest
            .strip_suffix(".clean")
            .or_else(|| rest.strip_suffix(".process")),
        "false" => rest.strip_suffix(".required"),
        _ => None,
    };
    let Some(filter_name) = filter_name else {
        return false;
    };
    !filter_name.is_empty()
        && filter_name
            .chars()
            .all(|character| character != '=' && !character.is_whitespace() && !character.is_control())
}

// Every option-shaped element must be exactly listed (or match a listed
// prefix form); operands pass the match and are shell-quoted downstream.
fn flags(
    args: &[String],
    exact: &[&str],
    prefixes: &[&str],
) -> Result<(), CommandError> {
    for arg in args {
        if !arg.starts_with('-') {
            continue;
        }
        let known = exact.contains(&arg.as_str())
            || prefixes.iter().any(|prefix| arg.starts_with(prefix));
        if !known {
            return Err(refused(&format!("unexpected flag {arg}.")));
        }
    }
    Ok(())
}

fn operands(args: &[String]) -> Result<(), CommandError> {
    if let Some(arg) = args.iter().find(|arg| arg.starts_with('-')) {
        return Err(refused(&format!("unexpected flag {arg}.")));
    }
    Ok(())
}

// Composes the remote command string: the same neutralizations the local
// hardened builder applies (lazy-fetch guard, fsmonitor/autoRefreshIndex
// off, empty attributes file plus GIT_ATTR_NOSYSTEM so repository-defined
// filters never run), with the locale pinned when the output is
// machine-parsed. Every git argv element is quoted, so all variable slots
// necessarily pass the quoting helper.
pub(crate) fn git_command_string(
    target: &RemoteTarget,
    args: &[String],
    machine_parsed: bool,
) -> String {
    let mut command = String::new();
    if machine_parsed {
        command.push_str("LC_ALL=C LANG=C ");
    }
    let is_fetch = leading_globals_and_configs(args)
        .ok()
        .and_then(|rest| rest.first())
        .map(String::as_str)
        == Some("fetch");
    if !is_fetch {
        command.push_str("GIT_NO_LAZY_FETCH=1 ");
    }
    command.push_str(
        "GIT_ATTR_NOSYSTEM=1 GIT_LITERAL_PATHSPECS=0 GIT_GLOB_PATHSPECS=0 GIT_NOGLOB_PATHSPECS=0 GIT_ICASE_PATHSPECS=0 git",
    );
    for config in ["core.fsmonitor=false", "diff.autoRefreshIndex=false", "core.attributesFile="] {
        command.push_str(" -c ");
        command.push_str(&shell_quote(config));
    }
    command.push_str(" -C ");
    command.push_str(&shell_quote_path(&target.path));
    for arg in args {
        command.push(' ');
        command.push_str(&shell_quote(arg));
    }
    command
}

// macOS sun_path is 104 bytes and OpenSSH appends a 16-byte random suffix
// when creating ControlPath sockets, leaving 85 bytes as a safe ceiling.
#[cfg(any(unix, test))]
const MAX_CONTROL_PATH_BYTES: usize = 85;
#[cfg(any(unix, test))]
const SOCKET_SUFFIX_BYTES: usize = 15; // "/s-" + 12 hex chars
#[cfg(any(unix, test))]
const MAX_CONTROL_DIR_BYTES: usize = MAX_CONTROL_PATH_BYTES - SOCKET_SUFFIX_BYTES;

fn escape_control_path(path: &str) -> String {
    path.replace('%', "%%")
}

#[cfg(any(unix, test))]
fn valid_control_dir(dir: &str) -> bool {
    dir.starts_with('/')
        && !dir
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '"' | '\''))
}

#[cfg(any(unix, test))]
fn format_multiplex_socket(dir: &str, identity: &str) -> Option<String> {
    if !valid_control_dir(dir) {
        return None;
    }
    let trimmed = dir.trim_end_matches('/');
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in identity.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    let candidate = format!("{trimmed}/s-{:012x}", hash & 0xffff_ffff_ffff);
    (candidate.len() <= MAX_CONTROL_PATH_BYTES).then_some(candidate)
}

fn control_master_options_for_unix(socket: Option<&str>) -> Vec<String> {
    let Some(socket) = socket else {
        return Vec::new();
    };
    vec![
        "-o".into(),
        "ControlMaster=auto".into(),
        "-o".into(),
        format!("ControlPath={}", escape_control_path(socket)),
        "-o".into(),
        "ControlPersist=60".into(),
    ]
}

// ControlMaster multiplexes connections where the platform supports it;
// Windows OpenSSH has none (Win32-OpenSSH issue #1328), so the options are
// gated on a non-Windows host. The batched reads pass the per-target socket.
pub(crate) fn control_master_options(socket: Option<&str>) -> Vec<String> {
    if cfg!(windows) {
        return Vec::new();
    }
    control_master_options_for_unix(socket)
}

// Everything the spawner needs: ssh's resolved program, explicit argument
// array, and optional stdin payload. No shell ever interpolates these.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SshSpawn {
    pub(crate) program: String,
    pub(crate) args: Vec<String>,
    pub(crate) stdin: Option<Vec<u8>>,
}

// OpenSSH added StdinNull and ForkAfterAuthentication in 8.7; older clients
// (such as OpenSSH 8.6) reject them with exit 255 before connecting. Probe
// the resolved ssh binary offline via `-G -F none` once per process so 8.7+
// overrides `~/.ssh/config` while older clients omit only those two options
// and still rely on check-attr's fail-closed record-count validation.
fn probe_ssh_stdin_overrides(program: &str) -> bool {
    let mut command = std::process::Command::new(program);
    command
        .args([
            "-G",
            "-F",
            "none",
            "-o",
            "StdinNull=no",
            "-o",
            "ForkAfterAuthentication=no",
            "localhost",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command.status().is_ok_and(|status| status.success())
}

fn ssh_stdin_overrides_supported() -> bool {
    static SUPPORTED: OnceLock<bool> = OnceLock::new();
    *SUPPORTED.get_or_init(|| probe_ssh_stdin_overrides(&ssh_program()))
}

fn ssh_invocation(
    target: &RemoteTarget,
    program: &str,
    remote_command: &str,
    multiplex_socket: Option<&str>,
    stdin: Option<Vec<u8>>,
) -> SshSpawn {
    let include_stdin_overrides = stdin.is_some() && ssh_stdin_overrides_supported();
    ssh_invocation_with_stdin_overrides(
        target,
        program,
        remote_command,
        multiplex_socket,
        stdin,
        include_stdin_overrides,
    )
}

fn ssh_invocation_with_stdin_overrides(
    target: &RemoteTarget,
    program: &str,
    remote_command: &str,
    multiplex_socket: Option<&str>,
    stdin: Option<Vec<u8>>,
    include_stdin_overrides: bool,
) -> SshSpawn {
    let mut args: Vec<String> = vec!["-T".into(), "-o".into(), "BatchMode=yes".into()];
    if stdin.is_some() && include_stdin_overrides {
        args.push("-o".into());
        args.push("StdinNull=no".into());
        args.push("-o".into());
        args.push("ForkAfterAuthentication=no".into());
    }
    args.extend(control_master_options(multiplex_socket));
    if let Some(port) = target.port {
        args.push("-p".into());
        args.push(port.to_string());
    }
    args.push("--".into());
    let host = target
        .host
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(&target.host);
    args.push(match &target.user {
        Some(user) => format!("{user}@{host}"),
        None => host.to_string(),
    });
    args.push(remote_command.to_string());
    SshSpawn {
        program: program.to_string(),
        args,
        stdin,
    }
}

type BoxReader = Box<dyn AsyncRead + Unpin + Send>;
type BoxWait<'a> =
    Pin<Box<dyn Future<Output = std::io::Result<std::process::ExitStatus>> + Send + 'a>>;
type BoxKill<'a> = Pin<Box<dyn Future<Output = std::io::Result<()>> + Send + 'a>>;
type BoxStdinWait = Pin<Box<dyn Future<Output = Result<(), CommandError>> + Send>>;

// One spawned remote command. Implementations own kill-on-drop: dropping
// the value ends the remote command.
pub(crate) trait RemoteChild: Send {
    fn stdout(&mut self) -> BoxReader;
    fn stderr(&mut self) -> BoxReader;
    fn wait(&mut self) -> BoxWait<'_>;
    fn kill(&mut self) -> BoxKill<'_>;
    fn wait_stdin(&mut self) -> BoxStdinWait {
        Box::pin(async { Ok(()) })
    }
}

type BoxChild = Box<dyn RemoteChild>;
type SpawnResult = Pin<Box<dyn Future<Output = Result<BoxChild, CommandError>> + Send>>;

// The crate-internal spawner parameter: the only production implementation
// shells to ssh; tests inject a fake runner at this seam.
pub(crate) type Spawner = Arc<dyn Fn(SshSpawn) -> SpawnResult + Send + Sync>;

struct SshChild {
    child: tokio::process::Child,
    stdout: Option<tokio::process::ChildStdout>,
    stderr: Option<tokio::process::ChildStderr>,
    stdin_task: Option<AbortOnDrop<Result<(), CommandError>>>,
}

impl SshChild {
    fn new(mut child: tokio::process::Child) -> Self {
        Self {
            stdout: child.stdout.take(),
            stderr: child.stderr.take(),
            child,
            stdin_task: None,
        }
    }

    fn with_stdin(
        mut child: tokio::process::Child,
        stdin_task: AbortOnDrop<Result<(), CommandError>>,
    ) -> Self {
        Self {
            stdout: child.stdout.take(),
            stderr: child.stderr.take(),
            child,
            stdin_task: Some(stdin_task),
        }
    }
}

impl Drop for SshChild {
    fn drop(&mut self) {
        // Killing on drop ends the remote command even when a caller
        // abandons the child; tokio's kill_on_drop covers the raw Child,
        // this keeps the guarantee behind the RemoteChild seam.
        let _ = self.child.start_kill();
    }
}

impl RemoteChild for SshChild {
    fn stdout(&mut self) -> BoxReader {
        Box::new(self.stdout.take().expect("remote stdout read once"))
    }

    fn stderr(&mut self) -> BoxReader {
        Box::new(self.stderr.take().expect("remote stderr read once"))
    }

    fn wait(&mut self) -> BoxWait<'_> {
        Box::pin(self.child.wait())
    }

    fn kill(&mut self) -> BoxKill<'_> {
        Box::pin(self.child.kill())
    }

    fn wait_stdin(&mut self) -> BoxStdinWait {
        let task = self.stdin_task.take();
        Box::pin(async move {
            match task {
                Some(task) => task.join().await.map_err(|_| {
                    CommandError::new("remote_execution", "The remote stdin task failed.")
                })?,
                None => Ok(()),
            }
        })
    }
}

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[cfg(windows)]
fn hide_console(command: &mut Command) {
    command.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
fn hide_console(_command: &mut Command) {}

fn process_spawner_impl() -> Spawner {
    static SPAWNER: OnceLock<Spawner> = OnceLock::new();
    SPAWNER
        .get_or_init(|| {
            Arc::new(|spawn: SshSpawn| {
                Box::pin(async move {
                    let mut command = Command::new(&spawn.program);
                    command
                        .args(&spawn.args)
                        .stdin(if spawn.stdin.is_some() {
                            Stdio::piped()
                        } else {
                            Stdio::null()
                        })
                        .stdout(Stdio::piped())
                        .stderr(Stdio::piped())
                        .kill_on_drop(true);
                    hide_console(&mut command);
                    let mut child = command.spawn().map_err(|_| {
                        CommandError::new(
                            "remote_spawn",
                            "The ssh client could not be started.",
                        )
                    })?;
                    if let Some(bytes) = spawn.stdin {
                        let Some(mut stdin) = child.stdin.take() else {
                            let _ = child.kill().await;
                            let _ = child.wait().await;
                            return Err(CommandError::new(
                                "remote_execution",
                                "The ssh stdin pipe was unavailable.",
                            ));
                        };
                        let stdin_task = AbortOnDrop::new(tokio::spawn(async move {
                            if let Err(error) = stdin.write_all(&bytes).await {
                                if error.kind() != std::io::ErrorKind::BrokenPipe {
                                    return Err(CommandError::new(
                                        "remote_execution",
                                        "The remote stdin could not be written.",
                                    ));
                                }
                                return Ok(());
                            }
                            if let Err(error) = stdin.shutdown().await {
                                if error.kind() != std::io::ErrorKind::BrokenPipe {
                                    return Err(CommandError::new(
                                        "remote_execution",
                                        "The remote stdin could not be closed.",
                                    ));
                                }
                            }
                            drop(stdin);
                            Ok(())
                        }));
                        return Ok(Box::new(SshChild::with_stdin(child, stdin_task)) as BoxChild);
                    }
                    Ok(Box::new(SshChild::new(child)) as BoxChild)
                }) as SpawnResult
            })
        })
        .clone()
}

#[cfg(windows)]
fn ssh_program() -> String {
    find_on_path("ssh.exe")
        .or_else(|| beside_git("ssh.exe"))
        .unwrap_or_else(|| r"C:\Windows\System32\OpenSSH\ssh.exe".to_string())
}

#[cfg(not(windows))]
fn ssh_program() -> String {
    // Resolved from PATH by the process spawn itself.
    "ssh".to_string()
}

#[cfg(windows)]
fn find_on_path(program: &str) -> Option<String> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|directory| directory.join(program))
        .find(|candidate| candidate.is_file())
        .map(|candidate| candidate.to_string_lossy().into_owned())
}

// Git-for-Windows ships its own ssh beside git.exe; System32's OpenSSH is
// the last resort.
#[cfg(windows)]
fn beside_git(program: &str) -> Option<String> {
    let git = find_on_path("git.exe")?;
    let candidate = std::path::Path::new(&git).parent()?.join(program);
    candidate
        .is_file()
        .then(|| candidate.to_string_lossy().into_owned())
}

// Deadlines sized to include connection setup: 60 s bounds a hung remote
// read without tripping the phase-5 latency gate threshold (8 s); the
// bounded content read inherits the local content budget exactly (30 s),
// and the remote fetch matches the local fetch budget.
pub(crate) const REMOTE_TIMEOUT: Duration = Duration::from_secs(60);
pub(crate) const REMOTE_FETCH_TIMEOUT: Duration = Duration::from_secs(300);
const REMOTE_READ_TIMEOUT: Duration = Duration::from_secs(30);

async fn run_remote_git_budgeted(
    spawner: &Spawner,
    target: &RemoteTarget,
    args: &[String],
    machine_parsed: bool,
    budget: Duration,
) -> Result<(i32, Vec<u8>, Vec<u8>), CommandError> {
    allowlisted(args)?;
    let remote_command = git_command_string(target, args, machine_parsed);
    let spawn = ssh_invocation(target, &ssh_program(), &remote_command, None, None);
    let child = (spawner)(spawn).await?;
    run_child(child, budget).await
}

async fn join_read(
    task: AbortOnDrop<Result<Vec<u8>, CommandError>>,
) -> Result<Vec<u8>, CommandError> {
    task.join()
        .await
        .map_err(|_| CommandError::new("remote_execution", "The remote output could not be read."))?
}

async fn kill_and_reap(child: &mut dyn RemoteChild) {
    let _ = child.kill().await;
    let _ = child.wait().await;
}

async fn run_child(
    mut child: BoxChild,
    budget: Duration,
) -> Result<(i32, Vec<u8>, Vec<u8>), CommandError> {
    let stdout_task = AbortOnDrop::new(tokio::spawn(read_bounded(child.stdout())));
    let stderr_task = AbortOnDrop::new(tokio::spawn(read_bounded(child.stderr())));
    let stdin_future = child.wait_stdin();
    let result = timeout(budget, async {
        tokio::try_join!(
            async {
                child
                    .wait()
                    .await
                    .map_err(|_| CommandError::new("remote_execution", "The remote command did not finish."))
            },
            stdin_future,
            join_read(stdout_task),
            join_read(stderr_task),
        )
    })
    .await;
    match result {
        Ok(Ok((status, (), stdout, stderr))) => Ok((status.code().unwrap_or(-1), stdout, stderr)),
        Ok(Err(error)) => {
            kill_and_reap(child.as_mut()).await;
            Err(error)
        }
        Err(_) => {
            kill_and_reap(child.as_mut()).await;
            log::warn!("remote command timed out after {budget:?}");
            Err(CommandError::new(
                "remote_timeout",
                "The remote host did not respond in time. Check the host and your ssh config; try again if the host was busy.",
            ))
        }
    }
}

#[cfg(unix)]
fn ensure_private_subdir(parent: &std::path::Path, child_name: &str) -> Option<std::path::PathBuf> {
    use std::fs::{DirBuilder, Permissions};
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
    use std::path::Path;

    if !parent.is_absolute() {
        return None;
    }
    let parent_str = parent.to_str()?;
    let normalized_parent = if parent_str == "/" {
        Path::new("/")
    } else {
        let trimmed = parent_str.trim_end_matches('/');
        if trimmed.is_empty() {
            Path::new("/")
        } else {
            Path::new(trimmed)
        }
    };
    let parent_meta = std::fs::symlink_metadata(normalized_parent).ok()?;
    if parent_meta.file_type().is_symlink()
        || !parent_meta.is_dir()
        || (parent_meta.mode() & 0o077) != 0
    {
        return None;
    }
    let dir = normalized_parent.join(child_name);
    let dir_str = dir.to_str()?;
    if !valid_control_dir(dir_str) || dir_str.len() > MAX_CONTROL_DIR_BYTES {
        return None;
    }
    let mut builder = DirBuilder::new();
    builder.mode(0o700);
    match builder.create(&dir) {
        Ok(()) => {
            if std::fs::set_permissions(&dir, Permissions::from_mode(0o700)).is_ok() {
                Some(dir)
            } else {
                let _ = std::fs::remove_dir(&dir);
                None
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            let dir_meta = std::fs::symlink_metadata(&dir).ok()?;
            if !dir_meta.file_type().is_symlink()
                && dir_meta.is_dir()
                && (dir_meta.mode() & 0o077) == 0
                && dir_meta.uid() == parent_meta.uid()
            {
                Some(dir)
            } else {
                None
            }
        }
        Err(_) => None,
    }
}

#[cfg(unix)]
fn create_fallback_socket_dir() -> Option<std::path::PathBuf> {
    use std::fs::{DirBuilder, Permissions};
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    use std::path::PathBuf;

    let mut builder = DirBuilder::new();
    builder.mode(0o700);
    for _ in 0..8 {
        let nonce = new_nonce().ok()?;
        let dir = PathBuf::from(format!("/tmp/wtv-{}", &nonce[..8]));
        match builder.create(&dir) {
            Ok(()) => {
                if std::fs::set_permissions(&dir, Permissions::from_mode(0o700)).is_ok() {
                    return Some(dir);
                }
                let _ = std::fs::remove_dir(&dir);
                return None;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => break,
        }
    }
    None
}

#[cfg(unix)]
fn unix_socket_dir() -> Option<&'static std::path::Path> {
    static SOCKET_DIR: OnceLock<Option<std::path::PathBuf>> = OnceLock::new();
    SOCKET_DIR
        .get_or_init(|| {
            if let Some(xdg) = std::env::var_os("XDG_RUNTIME_DIR") {
                if let Some(dir) = ensure_private_subdir(std::path::Path::new(&xdg), "wtv") {
                    return Some(dir);
                }
            }
            if let Some(dir) = ensure_private_subdir(&std::env::temp_dir(), "wtv") {
                return Some(dir);
            }
            create_fallback_socket_dir()
        })
        .as_deref()
}

// Stable per-target socket path inside a private 0700 directory so
// ControlMaster=auto multiplexes invocations on Unix without exceeding
// sun_path bounds; Windows runs one-shot.
#[cfg(unix)]
fn multiplex_socket(target: &RemoteTarget) -> Option<String> {
    let dir = unix_socket_dir()?.to_str()?;
    format_multiplex_socket(dir, &target.identity())
}

#[cfg(not(unix))]
fn multiplex_socket(_target: &RemoteTarget) -> Option<String> {
    None
}

// One allowlisted git command inside a read group. `cwd` addresses a
// specific worktree on the host instead of the target's repository path
// (per-worktree probes).
pub(crate) struct BatchFragment {
    pub(crate) cwd: Option<String>,
    pub(crate) args: Vec<String>,
}

// One ssh invocation's demultiplexed result: per-fragment outputs plus the
// batch's combined stderr, which carries a failing fragment's diagnostic.
#[derive(Debug)]
pub(crate) struct BatchOutput {
    pub(crate) fragments: Vec<FragmentOutput>,
    pub(crate) stderr: Vec<u8>,
}

impl BatchOutput {
    // The fragment's output, or the git execution error its nonzero exit
    // and the batch stderr describe.
    pub(crate) fn ok(&self, index: usize) -> Result<&FragmentOutput, CommandError> {
        let fragment = &self.fragments[index];
        if fragment.exit_code != 0 {
            return Err(git_execution_error(&self.stderr));
        }
        Ok(fragment)
    }

    // The raw exit code, for callers that distinguish codes (config reads
    // treat 1 as "no matches").
    pub(crate) fn code(&self, index: usize) -> i32 {
        self.fragments[index].exit_code
    }
}

// Runs every read group through the production spawner.
pub(crate) fn process_spawner() -> Spawner {
    process_spawner_impl()
}

// Runs every read group through the production spawner.
pub(crate) async fn run_remote_batch(
    target: &RemoteTarget,
    fragments: &[BatchFragment],
) -> Result<BatchOutput, CommandError> {
    run_remote_batch_with(&process_spawner_impl(), target, fragments).await
}

// One ssh invocation per read group: the fragments compose into one framed
// script, the allowlist gates each fragment's argv before anything spawns,
// and the demultiplexer returns per-fragment outputs. Connection-level
// failures (ssh refused, dropped mid-batch, timed out) surface as the typed
// offline classifications; host-side git failures stay per-fragment exit
// codes the caller maps to git execution errors.
pub(crate) async fn run_remote_batch_with(
    spawner: &Spawner,
    target: &RemoteTarget,
    fragments: &[BatchFragment],
) -> Result<BatchOutput, CommandError> {
    if fragments.is_empty() {
        return Ok(BatchOutput {
            fragments: Vec::new(),
            stderr: Vec::new(),
        });
    }
    let nonce = new_nonce()?;
    let mut script = String::new();
    for fragment in fragments {
        allowlisted(&fragment.args)?;
        let effective = match &fragment.cwd {
            Some(cwd) => RemoteTarget {
                user: target.user.clone(),
                host: target.host.clone(),
                port: target.port,
                path: cwd.clone(),
            },
            None => target.clone(),
        };
        let command = git_command_string(&effective, &fragment.args, true);
        if !script.is_empty() {
            script.push('\n');
        }
        script.push_str(&frame_fragment(&nonce, &command));
    }
    let spawn = ssh_invocation(
        target,
        &ssh_program(),
        &script,
        multiplex_socket(target).as_deref(),
        None,
    );
    let child = (spawner)(spawn).await?;
    let (exit_code, stdout, stderr) = run_child(child, REMOTE_TIMEOUT).await?;
    if exit_code == 255 {
        return Err(ssh_failure(&stderr));
    }
    let outputs = parse_framed_output(&nonce, &stdout)?;
    if outputs.len() != fragments.len() {
        return Err(CommandError::new(
            "remote_framing",
            "The remote batch output was truncated or malformed.",
        ));
    }
    Ok(BatchOutput {
        fragments: outputs,
        stderr,
    })
}

// Runs one allowlisted remote git command with raw bytes streamed over SSH
// stdin and framed stdout so login banners cannot corrupt machine-parsed
// responses (such as NUL-delimited `check-attr --stdin`).
pub(crate) async fn run_remote_git_with_stdin_with(
    spawner: &Spawner,
    target: &RemoteTarget,
    args: &[String],
    stdin: Vec<u8>,
) -> Result<(i32, Vec<u8>, Vec<u8>), CommandError> {
    allowlisted(args)?;
    let nonce = new_nonce()?;
    let command = git_command_string(target, args, true);
    let script = frame_fragment(&nonce, &command);
    let spawn = ssh_invocation(
        target,
        &ssh_program(),
        &script,
        multiplex_socket(target).as_deref(),
        Some(stdin),
    );
    let child = (spawner)(spawn).await?;
    let (exit_code, stdout, stderr) = run_child(child, REMOTE_TIMEOUT).await?;
    if exit_code == 255 {
        return Err(ssh_failure(&stderr));
    }
    let outputs = parse_framed_output(&nonce, &stdout)?;
    if outputs.len() != 1 {
        return Err(CommandError::new(
            "remote_framing",
            "The remote batch output was truncated or malformed.",
        ));
    }
    let output = outputs.into_iter().next().unwrap();
    Ok((output.exit_code, output.stdout, stderr))
}

// Adding a remote project validates and canonicalizes the target work tree
// in one framed SSH round-trip, stripping login banners and resolving tilde
// or relative paths to the host's absolute toplevel path.
pub(crate) async fn resolve_work_tree_with(
    spawner: &Spawner,
    target: &RemoteTarget,
) -> Result<String, CommandError> {
    let args = vec![
        "rev-parse".to_string(),
        "--is-inside-work-tree".to_string(),
        "--show-toplevel".to_string(),
    ];
    let batch =
        run_remote_batch_with(spawner, target, &[BatchFragment { cwd: None, args }]).await?;
    let fragment = &batch.fragments[0];
    let exit_code = fragment.exit_code;
    let stdout = &fragment.stdout;
    let stderr = &batch.stderr;

    let (first_line, rest) = match stdout.iter().position(|&b| b == b'\n') {
        Some(index) => (&stdout[..index], Some(&stdout[index + 1..])),
        None => (stdout.as_slice(), None),
    };
    let first_line = first_line.strip_suffix(b"\r").unwrap_or(first_line);

    if first_line == b"false"
        || (exit_code != 0
            && String::from_utf8_lossy(stderr)
                .to_ascii_lowercase()
                .contains("must be run in a work tree"))
    {
        return Err(CommandError::new(
            "not_a_work_tree",
            "The remote path is not a Git work tree and was not added.",
        ));
    }
    if exit_code != 0 && !is_not_a_repository_diagnostic(stderr) {
        return Err(git_execution_error(stderr));
    }
    if exit_code != 0 || first_line != b"true" {
        return Err(CommandError::new(
            "not_a_work_tree",
            "The remote path is not a Git work tree and was not added.",
        ));
    }

    let second_line = rest.ok_or_else(|| {
        CommandError::new(
            "git_output_malformed",
            "Git returned an invalid remote work tree path.",
        )
    })?;
    parse_remote_toplevel(second_line)
}

pub(crate) fn parse_remote_toplevel(stdout: &[u8]) -> Result<String, CommandError> {
    let malformed_path = || {
        CommandError::new(
            "git_output_malformed",
            "Git returned an invalid remote work tree path.",
        )
    };
    let line = stdout.strip_suffix(b"\n").unwrap_or(stdout);
    let resolved = std::str::from_utf8(line).map_err(|_| malformed_path())?;
    if !resolved.starts_with('/') || validate_path(resolved).is_err() {
        return Err(malformed_path());
    }
    Ok(resolved.to_string())
}

pub(crate) fn classify_work_tree_probe(
    exit_code: i32,
    stdout: &[u8],
    stderr: &[u8],
) -> Result<(), CommandError> {
    if exit_code != 0 && !is_not_a_repository_diagnostic(stderr) {
        return Err(git_execution_error(stderr));
    }
    if exit_code != 0 || std::str::from_utf8(stdout).map(str::trim) != Ok("true") {
        return Err(CommandError::new(
            "not_a_work_tree",
            "The remote path is not a Git work tree and was not added.",
        ));
    }
    Ok(())
}

pub(crate) async fn validate_work_tree_with(
    spawner: &Spawner,
    target: &RemoteTarget,
) -> Result<(), CommandError> {
    let args = vec![
        "rev-parse".to_string(),
        "--is-inside-work-tree".to_string(),
    ];
    let batch =
        run_remote_batch_with(spawner, target, &[BatchFragment { cwd: None, args }]).await?;
    classify_work_tree_probe(batch.code(0), &batch.fragments[0].stdout, &batch.stderr)
}

fn ssh_failure(stderr: &[u8]) -> CommandError {
    let text = String::from_utf8_lossy(stderr);
    let lowered = text.to_ascii_lowercase();
    // BatchMode turns passphrase and host-key prompts into these failures:
    // point at the terminal-side fixes instead of hanging on a prompt the
    // app can never answer.
    if lowered.contains("permission denied")
        || lowered.contains("host key verification failed")
        || lowered.contains("no supported authentication")
        || lowered.contains("too many authentication failures")
    {
        return CommandError::new(
            "auth_failed",
            format!(
                "The host refused authentication. Add the key to your ssh-agent and accept the host key once from your own terminal ssh; the app never answers passphrase or host-key prompts. Host: {}",
                text.trim()
            ),
        );
    }
    CommandError::new(
        "unreachable_host",
        format!(
            "The remote host could not be reached. Check the host name and your ssh config. Host: {}",
            text.trim()
        ),
    )
}

// The reviewed file's host-side path: the target's worktree path joined with
// the validated diff-relative name. Both halves are POSIX and neither
// contains a traversal, so plain composition stays inside the worktree.
fn host_file_path(worktree: &str, file: &str) -> String {
    format!("{}/{}", worktree.trim_end_matches('/'), file)
}

// POSIX.1-2001 regular-file containment script: unsets CDPATH and anchors
// relative worktree roots, preserves trailing newlines in physical symlinked
// paths via a sentinel suffix on `pwd -P`, walks directory components one by
// one (rejecting intermediate symlinks and `.git` segments while surfacing
// `EACCES` on unsearchable parents as exit 3 rather than `Missing`), and
// verifies the final path is a non-symlink regular file before `exec cat --`.
const REMOTE_READ_SCRIPT: &str = "\
CDPATH=; unset CDPATH; \
wt=$1; rel=$2; \
case \"$wt\" in /*) ;; *) wt=./$wt ;; esac; \
cd -P -- \"$wt\" >/dev/null 2>&1 || { printf '%s\\n' 'wtv-read: invalid worktree' >&2; exit 2; }; \
root=$(pwd -P && printf x) || { printf '%s\\n' 'wtv-read: invalid worktree' >&2; exit 2; }; \
root=${root%x}; root=${root%?}; \
rest=$rel; \
while :; do \
case \"$rest\" in \
*/*) \
seg=${rest%%/*}; rest=${rest#*/}; \
case \"$seg\" in \"\"|.|..|.[gG][iI][tT]) printf '%s\\n' 'wtv-read: Path outside worktree' >&2; exit 2 ;; esac; \
if [ -L \"./$seg\" ]; then printf '%s\\n' 'wtv-read: Path outside worktree' >&2; exit 2; fi; \
if [ ! -e \"./$seg\" ]; then printf '%s\\n' 'wtv-read: No such file or directory' >&2; exit 1; fi; \
if [ ! -d \"./$seg\" ]; then printf '%s\\n' 'wtv-read: Not a regular file' >&2; exit 2; fi; \
cd -- \"./$seg\" >/dev/null || exit 3 ;; \
*) break ;; \
esac; \
done; \
base=$rest; \
case \"$base\" in \"\"|.|..|.[gG][iI][tT]) printf '%s\\n' 'wtv-read: Not a regular file' >&2; exit 2 ;; esac; \
rdir=$(pwd -P && printf x) || { printf '%s\\n' 'wtv-read: invalid parent' >&2; exit 2; }; \
rdir=${rdir%x}; rdir=${rdir%?}; \
case \"$root\" in \
/) rrel=$rdir ;; \
*) case \"$rdir\" in \"$root\"|\"$root\"/*) rrel=${rdir#\"$root\"} ;; *) printf '%s\\n' 'wtv-read: Path outside worktree' >&2; exit 2 ;; esac ;; \
esac; \
case \"$rrel\" in /.[gG][iI][tT]|/.[gG][iI][tT]/*|*/.[gG][iI][tT]|*/.[gG][iI][tT]/*) printf '%s\\n' 'wtv-read: Path outside worktree' >&2; exit 2 ;; esac; \
target=./$base; \
if [ -L \"$target\" ]; then printf '%s\\n' 'wtv-read: Not a regular file' >&2; exit 2; fi; \
if [ ! -e \"$target\" ]; then printf '%s\\n' 'wtv-read: No such file or directory' >&2; exit 1; fi; \
if [ ! -f \"$target\" ]; then printf '%s\\n' 'wtv-read: Not a regular file' >&2; exit 2; fi; \
exec cat -- \"$target\"";

// The bounded read command: one fixed POSIX `sh -c` template whose only
// variable slots are the shell-quoted worktree root and relative file path.
// It is the allowlist's single non-git entry, so the template builder is the
// gate: nothing else can reach the host through it. Output is bounded per
// stream by the runner and raw bytes return to the caller; the C locale is
// pinned because stderr is machine-classified.
pub(crate) fn read_command_string(worktree: &str, file: &str) -> Result<String, CommandError> {
    validate_path(worktree)?;
    validate_posix_file(file)?;
    if file.chars().any(|character| character.is_control()) {
        return Err(CommandError::new(
            "invalid_path",
            "The file contains invalid control characters.",
        ));
    }
    Ok(format!(
        "LC_ALL=C LANG=C sh -c {} sh {} {}",
        shell_quote(REMOTE_READ_SCRIPT),
        shell_quote_path(worktree),
        shell_quote(file)
    ))
}

// What the read command saw: `File` carries the raw bounded bytes, `Missing`
// marks a file that does not exist on the host (the caller decides whether
// absence is empty content or a failure).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RemoteRead {
    File(Vec<u8>),
    Missing,
}

// Missing-file diagnostic, matched only because the command pins the C locale;
// every other failure keeps its own diagnostic.
fn is_missing_file_diagnostic(stderr: &[u8]) -> bool {
    String::from_utf8_lossy(stderr)
        .to_ascii_lowercase()
        .contains("no such file or directory")
}

fn is_remote_read_refusal(stderr: &[u8]) -> bool {
    String::from_utf8_lossy(stderr).contains("wtv-read:")
}

// The bounded read through the injected spawner; entry points pass the
// production spawner, tests inject a fake.
pub(crate) async fn run_remote_read_with(
    spawner: &Spawner,
    target: &RemoteTarget,
    file: &str,
) -> Result<RemoteRead, CommandError> {
    let remote_command = read_command_string(&target.path, file)?;
    let spawn = ssh_invocation(
        target,
        &ssh_program(),
        &remote_command,
        multiplex_socket(target).as_deref(),
        None,
    );
    let child = (spawner)(spawn).await?;
    let (exit_code, stdout, stderr) = run_child(child, REMOTE_READ_TIMEOUT).await?;
    if exit_code == 255 {
        return Err(ssh_failure(&stderr));
    }
    if exit_code != 0 {
        if exit_code == 1 && is_missing_file_diagnostic(&stderr) {
            return Ok(RemoteRead::Missing);
        }
        if exit_code == 2 && is_remote_read_refusal(&stderr) {
            return Err(CommandError::new(
                "invalid_path",
                "The selected file could not be opened.",
            ));
        }
        return Err(git_execution_error(&stderr));
    }
    Ok(RemoteRead::File(stdout))
}

// The no-index untracked diff, executed on the host with its cwd outside any
// repository (the temp directory, mirroring the local spawn hygiene), so
// repository attributes cannot apply to it. The file operand is the only
// substituted slot; `/dev/null` is the empty old side, exactly as the local
// stdin-fed shape diffs it.
pub(crate) fn no_index_diff_fragment(
    worktree: &str,
    file: &str,
    numstat: bool,
) -> BatchFragment {
    let mut args = vec![
        "diff".into(),
        "--no-index".into(),
        "--no-ext-diff".into(),
        "--no-textconv".into(),
    ];
    if numstat {
        args.extend(["--numstat".into(), "-z".into()]);
    } else {
        args.extend(["--no-color".into(), "-U3".into()]);
    }
    args.extend([
        "--".into(),
        "/dev/null".into(),
        host_file_path(worktree, file),
    ]);
    BatchFragment {
        cwd: Some("/tmp".into()),
        args,
    }
}

// The project fetch, one hop removed: the same `fetch --all --prune` the
// local Fetch action runs, executed on the host against the host's own
// remotes. Remote-tracking refs only; the one-Git-write invariant is
// unchanged. Output keeps the user's locale exactly as the local fetch does.
pub(crate) async fn run_remote_fetch_with(
    spawner: &Spawner,
    target: &RemoteTarget,
) -> Result<(), CommandError> {
    let args = [
        "fetch".to_string(),
        "--all".to_string(),
        "--prune".to_string(),
        "--quiet".to_string(),
    ];
    let (exit_code, _, stderr) =
        run_remote_git_budgeted(spawner, target, &args, false, REMOTE_FETCH_TIMEOUT).await?;
    if exit_code == 255 {
        return Err(ssh_failure(&stderr));
    }
    if exit_code != 0 {
        return Err(raw_git_execution_error(&stderr));
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use super::super::batch_fragment;
    use std::sync::atomic::{AtomicBool, Ordering};

// A fake spawner for read-group tests: it records every composed ssh
// invocation, extracts the batch nonce from the script's echo lines, and
// emits one canned framed output per begin marker, so module tests can
// drive full remote loads without a host. Recorded scripts are the
// composition assertions: one entry per invocation, one frame per fragment.
#[cfg(test)]
pub(crate) fn batch_fake_spawner(
    per_invocation: Vec<Vec<(i32, Vec<u8>)>>,
) -> (Spawner, Arc<std::sync::Mutex<Vec<String>>>) {
    let scripts: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorder = scripts.clone();
    let spawner: Spawner = Arc::new(move |spawn: SshSpawn| {
        let script = spawn.args.last().cloned().unwrap_or_default();
        let nonce = script
            .lines()
            .find_map(|line| {
                line.strip_prefix("echo WTV-")
                    .and_then(|rest| rest.strip_suffix("-begin"))
            })
            .unwrap_or_default()
            .to_string();
        let index = recorder.lock().unwrap().len();
        let frames = per_invocation.get(index).cloned().unwrap_or_default();
        let mut output = Vec::new();
        for (exit_code, body) in frames {
            output.extend_from_slice(format!("WTV-{nonce}-begin\n").as_bytes());
            output.extend_from_slice(&body);
            // The host's exit echo glues onto fragment output that lacks a
            // trailing newline, exactly as the real shell produces it.
            output.extend_from_slice(format!("WTV-{nonce}-exit-{exit_code}\n").as_bytes());
        }
        recorder.lock().unwrap().push(script);
        let child = canned_child(0, &output, b"");
        Box::pin(async move { Ok(child) }) as SpawnResult
    });
    (spawner, scripts)
}

    fn target() -> RemoteTarget {
        RemoteTarget::from_parts(Some("dev"), "host.example", None, "/srv/repo").unwrap()
    }

    #[test]
    fn parses_scp_identity_and_round_trips() {
        for identity in [
            "user@host:/srv/repo",
            "host:/srv/repo",
            "user@host:repos/demo",
            "user@[2001:db8::1]:/srv/repo",
            "user@host:/srv/re po",
            "user@host:~/repos/demo",
        ] {
            let parsed = RemoteTarget::parse_identity(identity).unwrap();
            assert_eq!(parsed.identity(), identity, "{identity}");
            assert_eq!(RemoteTarget::parse_identity(&parsed.identity()).unwrap(), parsed);
        }
        let parsed = RemoteTarget::parse_identity("dev@host.example:/srv/repo").unwrap();
        assert_eq!(parsed.user.as_deref(), Some("dev"));
        assert_eq!(parsed.host, "host.example");
        assert_eq!(parsed.port, None);
        assert_eq!(parsed.path, "/srv/repo");
    }

    #[test]
    fn collapses_default_port_to_scp_form() {
        let parsed = RemoteTarget::parse_identity("ssh://user@host:22/srv/repo").unwrap();
        assert_eq!(parsed.port, None);
        assert_eq!(parsed.identity(), "user@host:/srv/repo");
        let from_parts = RemoteTarget::from_parts(Some("user"), "host", Some(DEFAULT_PORT), "/srv/repo").unwrap();
        assert_eq!(from_parts.identity(), "user@host:/srv/repo");
    }

    #[test]
    fn keeps_non_default_port_in_ssh_url_form() {
        let parsed = RemoteTarget::parse_identity("ssh://user@host:2200/srv/repo").unwrap();
        assert_eq!(parsed.port, Some(2200));
        assert_eq!(parsed.identity(), "ssh://user@host:2200/srv/repo");
        assert_eq!(
            RemoteTarget::parse_identity(&parsed.identity()).unwrap(),
            parsed
        );
        let without_user = RemoteTarget::parse_identity("ssh://host:2200/srv/repo").unwrap();
        assert_eq!(without_user.identity(), "ssh://host:2200/srv/repo");
    }

    #[test]
    fn keeps_ipv6_hosts_bracketed() {
        let scp = RemoteTarget::parse_identity("user@[2001:db8::1]:/srv/repo").unwrap();
        assert_eq!(scp.host, "[2001:db8::1]");
        assert_eq!(scp.identity(), "user@[2001:db8::1]:/srv/repo");
        let url = RemoteTarget::parse_identity("ssh://user@[2001:db8::1]:2222/srv/repo").unwrap();
        assert_eq!(url.port, Some(2222));
        assert_eq!(url.identity(), "ssh://user@[2001:db8::1]:2222/srv/repo");
        let no_port_url = RemoteTarget::parse_identity("ssh://[::1]/srv/repo").unwrap();
        assert_eq!(no_port_url.identity(), "[::1]:/srv/repo");
    }

    #[test]
    fn derives_repo_name_from_the_path() {
        assert_eq!(target().name(), "repo");
        assert_eq!(
            RemoteTarget::parse_identity("user@host:/home/dev/repos/demo/").unwrap().name(),
            "demo"
        );
        assert_eq!(
            RemoteTarget::parse_identity("user@host:~/repos/demo").unwrap().name(),
            "demo"
        );
    }

    #[test]
    fn rejects_malformed_targets() {
        for bad in [
            "",
            "   ",
            "host",
            "host:",
            ":/repo",
            "user@:repo",
            "user@host:",
            "-host:/repo",
            "-user@host:/repo",
            r"user@host:\repo",
            r"C:\repos\demo",
            "user name@host:/repo",
            "user@ho st:/repo",
            "user@host:/re\u{0}po",
            "ssh://host",
            "ssh://host:",
            "ssh://host:abc/repo",
            "ssh://host:99999/repo",
            "ssh://host:0/repo",
            "ssh://[::1/repo",
            "ssh://user@/repo",
            "file://host/repo",
        ] {
            let error = RemoteTarget::parse_identity(bad).unwrap_err();
            assert_eq!(error.code, "invalid_remote_target", "{bad}");
        }
        let zero_port = RemoteTarget::from_parts(Some("u"), "host", Some(0), "/repo").unwrap_err();
        assert_eq!(zero_port.code, "invalid_remote_target");
    }

    #[test]
    fn shell_quote_escapes_metacharacters() {
        assert_eq!(shell_quote("plain"), "'plain'");
        assert_eq!(shell_quote(""), "''");
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
        assert_eq!(shell_quote("a b$(rm -rf)/;x|y"), "'a b$(rm -rf)/;x|y'");
        assert_eq!(shell_quote("new\nline"), "'new\nline'");
    }

    #[test]
    fn composed_command_quotes_every_variable_slot() {
        let target =
            RemoteTarget::from_parts(Some("dev"), "host.example", None, "/srv/my repo").unwrap();
        let machine =
            git_command_string(&target, &["log".to_string(), "it's".to_string()], true);
        assert!(machine.starts_with(
            "LC_ALL=C LANG=C GIT_NO_LAZY_FETCH=1 GIT_ATTR_NOSYSTEM=1 GIT_LITERAL_PATHSPECS=0 GIT_GLOB_PATHSPECS=0 GIT_NOGLOB_PATHSPECS=0 GIT_ICASE_PATHSPECS=0 git"
        ));
        assert!(machine.contains("-C '/srv/my repo'"));
        assert!(machine.contains("'it'\\''s'"));
        assert!(machine.contains("-c 'core.fsmonitor=false'"));
        assert!(machine.contains("-c 'core.attributesFile='"));
        let plain = git_command_string(&target, &[], false);
        assert!(plain.starts_with(
            "GIT_NO_LAZY_FETCH=1 GIT_ATTR_NOSYSTEM=1 GIT_LITERAL_PATHSPECS=0 GIT_GLOB_PATHSPECS=0 GIT_NOGLOB_PATHSPECS=0 GIT_ICASE_PATHSPECS=0 git"
        ));
        assert!(!plain.starts_with("LC_ALL"));
    }

    #[test]
    fn read_command_template_quotes_the_only_variable_slot() {
        let simple = read_command_string("/srv/repo", "src/file.rs").unwrap();
        assert!(simple.starts_with("LC_ALL=C LANG=C sh -c "));
        assert!(simple.contains("exec cat --"));
        assert!(simple.ends_with(&format!(
            " sh {} {}",
            shell_quote("/srv/repo"),
            shell_quote("src/file.rs")
        )));

        let quoted = read_command_string("/srv/re po", "it's file.txt").unwrap();
        assert!(quoted.starts_with("LC_ALL=C LANG=C sh -c "));
        assert!(quoted.ends_with(&format!(
            " sh {} {}",
            shell_quote("/srv/re po"),
            shell_quote("it's file.txt")
        )));

        // Valid POSIX relative names that Windows Path::components would
        // reject (drive-like prefixes, literal backslashes) stay legal on
        // remote POSIX hosts regardless of the desktop host OS.
        assert!(read_command_string("/srv/repo", "C:notes.txt").is_ok());
        assert!(read_command_string("/srv/repo", r"\notes.txt").is_ok());
        assert!(read_command_string("/srv/repo", r"dir/a\b.txt").is_ok());

        // The template is the gate: traversal, absolute paths, option-shaped
        // names, .git paths, control characters, and invalid worktree paths
        // are refused before anything spawns.
        assert_eq!(
            read_command_string("/srv/repo", "../outside").unwrap_err().code,
            "invalid_path"
        );
        assert_eq!(
            read_command_string("/srv/repo", "-flag").unwrap_err().code,
            "invalid_path"
        );
        assert_eq!(
            read_command_string("/srv/repo", ".git/config").unwrap_err().code,
            "invalid_path"
        );
        assert_eq!(
            read_command_string("/srv/repo", "secret\n").unwrap_err().code,
            "invalid_path"
        );
        assert_eq!(
            read_command_string("", "src/file.rs").unwrap_err().code,
            "invalid_remote_target"
        );
    }

    #[test]
    fn no_index_fragments_diff_outside_the_repository() {
        let fragment = no_index_diff_fragment("/srv/re po", "new.txt", true);
        assert_eq!(fragment.cwd.as_deref(), Some("/tmp"));
        assert_eq!(
            fragment.args,
            args_of(&[
                "diff",
                "--no-index",
                "--no-ext-diff",
                "--no-textconv",
                "--numstat",
                "-z",
                "--",
                "/dev/null",
                "/srv/re po/new.txt",
            ])
        );
        assert!(allowlisted(&fragment.args).is_ok());
        let patch = no_index_diff_fragment("/srv/repo", "src/new.txt", false);
        assert_eq!(
            patch.args,
            args_of(&[
                "diff",
                "--no-index",
                "--no-ext-diff",
                "--no-textconv",
                "--no-color",
                "-U3",
                "--",
                "/dev/null",
                "/srv/repo/src/new.txt",
            ])
        );
        assert!(allowlisted(&patch.args).is_ok());
    }

    #[test]
    fn nonces_are_random_hex() {
        let first = new_nonce().unwrap();
        let second = new_nonce().unwrap();
        assert_ne!(first, second);
        assert_eq!(first.len(), 16);
        assert!(first.chars().all(|character| character.is_ascii_hexdigit()));
    }

    fn args_of(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| item.to_string()).collect()
    }

    #[test]
    fn allowlists_the_read_only_plumbing_set() {
        let accepted: &[&[&str]] = &[
            &["rev-parse", "--is-inside-work-tree"],
            &["rev-parse", "--verify", "--quiet", "abc123"],
            &["rev-parse", "--verify", "abc123^{{commit}}"],
            &[
                "log",
                "--skip=0",
                "--max-count=51",
                "--decorate=full",
                "--format=%H%x1f%s",
                "abc123",
            ],
            // The exact shape `commit_detail` spawns for the history quick look.
            &[
                "log",
                "-1",
                "--format=%H%x00%an%x00%cd%x00%P%x00%s%x00%b",
                "abc123",
            ],
            &[
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--no-color",
                "--name-status",
                "-z",
                "a...b",
                "--",
            ],
            &[
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--numstat",
                "-z",
                "-R",
                "a...b",
                "--",
                "src/file.rs",
            ],
            // The no-index untracked shapes: neutralized, `/dev/null` old
            // side, the substituted file operand, run from outside the repo.
            &[
                "diff",
                "--no-index",
                "--no-ext-diff",
                "--no-textconv",
                "--numstat",
                "-z",
                "--",
                "/dev/null",
                "/srv/repo/new.txt",
            ],
            &[
                "diff",
                "--no-index",
                "--no-ext-diff",
                "--no-textconv",
                "--no-color",
                "-U3",
                "--",
                "/dev/null",
                "/srv/re po/new.txt",
            ],
            // The project fetch's exact argv.
            &["fetch", "--all", "--prune", "--quiet"],
            &[
                "status",
                "--porcelain=v1",
                "--no-renames",
                "--untracked-files=all",
                "-z",
            ],
            &["worktree", "list", "--porcelain"],
            &["for-each-ref", "refs/heads", "refs/remotes", "--format=%(refname)"],
            &["for-each-ref", "refs/heads", "--merged=abc123", "--format=%(refname)"],
            &["rev-list", "--no-walk", "a", "b", "--not", "c"],
            &["rev-list", "--left-right", "--count", "a...b"],
            &["merge-base", "a", "b"],
            &["cat-file", "blob", "abc123"],
            &["ls-tree", "-z", "abc123", "--", "src/file.rs"],
            &["ls-files", "--others", "--exclude-standard", "-z"],
            &["ls-files", "--others", "--exclude-standard", "-z", ":(literal)name"],
            &["remote"],
            &["config", "--get-regexp", r"^remote\..*\.promisor$"],
            &["config", "--get", "remote.origin.url"],
            &["hash-object", "-t", "tree", "--stdin"],
            &["check-attr", "-z", "--stdin", "filter"],
            &[
                "--no-optional-locks",
                "status",
                "--porcelain=v1",
                "--no-renames",
                "--untracked-files=all",
                "-z",
            ],
            // The change-count probe with its filter neutralizations: the
            // lock flag leads, the -c pairs follow, exactly as the parser
            // above strips them.
            &[
                "--no-optional-locks",
                "-c",
                "filter.x.clean=cat",
                "-c",
                "filter.x.process=cat",
                "-c",
                "filter.x.required=false",
                "status",
                "--porcelain=v1",
                "--no-renames",
                "--untracked-files=all",
                "-z",
            ],
            &["-c", "core.quotePath=false", "worktree", "list", "--porcelain"],
            &[
                "-c",
                "filter.x.clean=cat",
                "-c",
                "filter.x.process=cat",
                "-c",
                "filter.x.required=false",
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--name-status",
                "-z",
                "a...b",
                "--",
            ],
        ];
        for argv in accepted {
            assert!(
                allowlisted(&args_of(argv)).is_ok(),
                "expected allowlisted: {argv:?}"
            );
        }
    }

    #[test]
    fn refuses_everything_outside_the_allowlist() {
        let refused: &[&[&str]] = &[
            &["push", "origin"],
            &["fetch", "--all"],
            &["clone", "https://example.com/repo.git"],
            &["worktree", "add", "/tmp/elsewhere"],
            &["worktree", "list"],
            &["remote", "-v"],
            &["remote", "add", "origin", "https://example.com/repo.git"],
            &["config", "--unset", "user.name"],
            &["config", "user.name", "someone"],
            &["status", "--porcelain=v2", "-z"],
            &["cat-file", "commit", "abc123"],
            &["hash-object", "-t", "blob", "--stdin"],
            &["rev-parse", "--upload-pack", "evil"],
            // Missing the required diff neutralizations, no-index included.
            &["diff", "--numstat", "-z", "a...b"],
            &["diff", "--no-index", "--numstat", "-z", "a", "b"],
            &["fetch", "--all", "--prune"],
            &["fetch", "--all", "--prune", "--quiet", "refs/heads/main"],
            &["check-attr", "-z", "diff", "--", "file"],
            &["-c", "core.fsmonitor=true", "status", "--porcelain=v1"],
            &[
                "--no-optional-locks",
                "-c",
                "filter.x.clean=evil",
                "status",
                "--porcelain=v1",
            ],
            &["--no-optional-locks", "-c", "filter.x.clean=cat", "status"],
            &["-c", "filter.x.clean=evil", "diff", "--no-ext-diff", "--no-textconv"],
            &["-c", "filter.x.clean", "diff", "--no-ext-diff", "--no-textconv"],
            &["status"],
            &[],
        ];
        for argv in refused {
            let error = allowlisted(&args_of(argv)).unwrap_err();
            assert_eq!(error.code, "remote_command_refused", "{argv:?}");
        }
    }

    #[test]
    fn control_master_options_stay_gated() {
        let options = control_master_options(Some("/tmp/wtv-ssh.sock"));
        if cfg!(windows) {
            assert!(options.is_empty());
        } else {
            let text = options.join(" ");
            assert!(text.contains("ControlMaster=auto"));
            assert!(text.contains("ControlPath=/tmp/wtv-ssh.sock"));
            assert!(text.contains("ControlPersist=60"));
        }
        assert!(control_master_options(None).is_empty());
    }

    fn exit_status(code: i32) -> std::process::ExitStatus {
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            std::process::ExitStatus::from_raw(code << 8)
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::ExitStatusExt;
            std::process::ExitStatus::from_raw(code as u32)
        }
    }

    fn canned_child(exit_code: i32, stdout: &[u8], stderr: &[u8]) -> BoxChild {
        struct Canned {
            stdout: std::io::Cursor<Vec<u8>>,
            stderr: std::io::Cursor<Vec<u8>>,
            status: std::process::ExitStatus,
        }
        impl RemoteChild for Canned {
            fn stdout(&mut self) -> BoxReader {
                Box::new(self.stdout.clone())
            }
            fn stderr(&mut self) -> BoxReader {
                Box::new(self.stderr.clone())
            }
            fn wait(&mut self) -> BoxWait<'_> {
                let status = self.status;
                Box::pin(async move { Ok(status) })
            }
            fn kill(&mut self) -> BoxKill<'_> {
                Box::pin(async { Ok(()) })
            }
        }
        Box::new(Canned {
            stdout: std::io::Cursor::new(stdout.to_vec()),
            stderr: std::io::Cursor::new(stderr.to_vec()),
            status: exit_status(exit_code),
        })
    }

    fn canned_spawner(exit_code: i32, stdout: &'static [u8], stderr: &'static [u8]) -> Spawner {
        Arc::new(move |_spawn: SshSpawn| {
            let child = canned_child(exit_code, stdout, stderr);
            Box::pin(async move { Ok(child) }) as SpawnResult
        })
    }

    pub(crate) fn batch_fake_spawner_with_stderr(
        frames: Vec<(i32, Vec<u8>)>,
        stderr: Vec<u8>,
    ) -> (Spawner, Arc<std::sync::Mutex<Vec<String>>>) {
        let scripts: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorder = scripts.clone();
        let spawner: Spawner = Arc::new(move |spawn: SshSpawn| {
            let script = spawn.args.last().cloned().unwrap_or_default();
            let nonce = script
                .lines()
                .find_map(|line| {
                    line.strip_prefix("echo WTV-")
                        .and_then(|rest| rest.strip_suffix("-begin"))
                })
                .unwrap_or_default()
                .to_string();
            let mut output = Vec::new();
            for (exit_code, body) in &frames {
                output.extend_from_slice(format!("WTV-{nonce}-begin\n").as_bytes());
                output.extend_from_slice(body);
                output.extend_from_slice(format!("WTV-{nonce}-exit-{exit_code}\n").as_bytes());
            }
            recorder.lock().unwrap().push(script);
            let child = canned_child(0, &output, &stderr);
            Box::pin(async move { Ok(child) }) as SpawnResult
        });
        (spawner, scripts)
    }

    pub(crate) fn batch_fake_spawner_with_per_invocation_stderr(
        per_invocation: Vec<(Vec<(i32, Vec<u8>)>, Vec<u8>)>,
    ) -> (Spawner, Arc<std::sync::Mutex<Vec<String>>>) {
        let scripts: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorder = scripts.clone();
        let spawner: Spawner = Arc::new(move |spawn: SshSpawn| {
            let script = spawn.args.last().cloned().unwrap_or_default();
            let nonce = script
                .lines()
                .find_map(|line| {
                    line.strip_prefix("echo WTV-")
                        .and_then(|rest| rest.strip_suffix("-begin"))
                })
                .unwrap_or_default()
                .to_string();
            let index = recorder.lock().unwrap().len();
            let (frames, stderr) = per_invocation
                .get(index)
                .cloned()
                .unwrap_or_else(|| (Vec::new(), Vec::new()));
            let mut output = Vec::new();
            for (exit_code, body) in frames {
                output.extend_from_slice(format!("WTV-{nonce}-begin\n").as_bytes());
                output.extend_from_slice(&body);
                output.extend_from_slice(format!("WTV-{nonce}-exit-{exit_code}\n").as_bytes());
            }
            recorder.lock().unwrap().push(script);
            let child = canned_child(0, &output, &stderr);
            Box::pin(async move { Ok(child) }) as SpawnResult
        });
        (spawner, scripts)
    }

    // A fake runner for flows that mix framed batches with single-shot
    // commands (a batched probe followed by the raw read or fetch): scripts
    // containing a begin marker get the next canned batch's frames, every
    // other invocation gets the next canned raw (exit, stdout, stderr).
    // Recorded scripts are the composition assertions either way.
    pub(crate) fn hybrid_fake_spawner(
        batched: Vec<Vec<(i32, Vec<u8>)>>,
        raw: Vec<(i32, Vec<u8>, Vec<u8>)>,
    ) -> (Spawner, Arc<std::sync::Mutex<Vec<String>>>) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let scripts: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorder = scripts.clone();
        let batch_cursor = Arc::new(AtomicUsize::new(0));
        let raw_cursor = Arc::new(AtomicUsize::new(0));
        let spawner: Spawner = Arc::new(move |spawn: SshSpawn| {
            let script = spawn.args.last().cloned().unwrap_or_default();
            recorder.lock().unwrap().push(script.clone());
            if script.contains("-begin") {
                let index = batch_cursor.fetch_add(1, Ordering::Relaxed);
                let frames = batched.get(index).cloned().unwrap_or_default();
                let nonce = script
                    .lines()
                    .find_map(|line| {
                        line.strip_prefix("echo WTV-")
                            .and_then(|rest| rest.strip_suffix("-begin"))
                    })
                    .unwrap_or_default()
                    .to_string();
                let mut output = Vec::new();
                for (exit_code, body) in frames {
                    output.extend_from_slice(format!("WTV-{nonce}-begin\n").as_bytes());
                    output.extend_from_slice(&body);
                    output.extend_from_slice(format!("WTV-{nonce}-exit-{exit_code}\n").as_bytes());
                }
                let child = canned_child(0, &output, b"");
                Box::pin(async move { Ok(child) }) as SpawnResult
            } else {
                let index = raw_cursor.fetch_add(1, Ordering::Relaxed);
                let (exit_code, stdout, stderr) = raw
                    .get(index)
                    .cloned()
                    .unwrap_or((1, Vec::new(), b"unexpected invocation".to_vec()));
                let child = canned_child(exit_code, &stdout, &stderr);
                Box::pin(async move { Ok(child) }) as SpawnResult
            }
        });
        (spawner, scripts)
    }

    // A fake runner that spawns a real local process in ssh's place, for
    // the pipeline properties (bounded output, deadline) that need a live
    // child.
    fn process_spawning_fake(program: &str, args: &[&str]) -> Spawner {
        let program = program.to_string();
        let args: Vec<String> = args.iter().map(|argument| argument.to_string()).collect();
        Arc::new(move |_spawn: SshSpawn| {
            let program = program.clone();
            let args = args.clone();
            Box::pin(async move {
                let mut command = Command::new(&program);
                command
                    .args(&args)
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .kill_on_drop(true);
                let child = command.spawn().map_err(|_| {
                    CommandError::new("remote_spawn", "The fake child could not start.")
                })?;
                Ok(Box::new(SshChild::new(child)) as BoxChild)
            }) as SpawnResult
        })
    }

    #[tokio::test]
    async fn spawn_composes_batchmode_port_and_quoted_command() {
        let target = RemoteTarget::from_parts(
            Some("dev"),
            "host.example",
            Some(2200),
            "/srv/re po",
        )
        .unwrap();
        let git_args = args_of(&["rev-parse", "--is-inside-work-tree"]);
        let recorded: Arc<std::sync::Mutex<Option<SshSpawn>>> =
            Arc::new(std::sync::Mutex::new(None));
        let recorder = recorded.clone();
        let spawner: Spawner = Arc::new(move |spawn: SshSpawn| {
            *recorder.lock().unwrap() = Some(spawn);
            let child = canned_child(0, b"true\n", b"");
            Box::pin(async move { Ok(child) }) as SpawnResult
        });
        let outcome = run_remote_git_budgeted(
            &spawner,
            &target,
            &git_args,
            true,
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        assert_eq!(outcome.0, 0);
        let spawn = recorded.lock().unwrap().take().unwrap();
        assert_eq!(spawn.args[0], "-T");
        assert_eq!(spawn.args[1], "-o");
        assert_eq!(spawn.args[2], "BatchMode=yes");
        let port_at = spawn.args.iter().position(|argument| argument == "-p").unwrap();
        assert_eq!(spawn.args[port_at + 1], "2200");
        assert_eq!(spawn.args[spawn.args.len() - 3], "--");
        assert_eq!(spawn.args[spawn.args.len() - 2], "dev@host.example");
        assert_eq!(
            spawn.args.last().unwrap(),
            &git_command_string(&target, &git_args, true)
        );
        assert!(spawn.args.last().unwrap().contains("'/srv/re po'"));
        assert_eq!(spawn.stdin, None);

        let ipv6_target = RemoteTarget::from_parts(
            Some("dev"),
            "[2001:db8::1]",
            None,
            "/srv/repo",
        )
        .unwrap();
        let ipv6_spawn = ssh_invocation(&ipv6_target, "ssh", "true", None, None);
        assert_eq!(ipv6_spawn.args[0], "-T");
        assert_eq!(ipv6_spawn.args[ipv6_spawn.args.len() - 3], "--");
        assert_eq!(ipv6_spawn.args[ipv6_spawn.args.len() - 2], "dev@2001:db8::1");

        let zoned = RemoteTarget::from_parts(None, "[fe80::1%eth0]", Some(2222), "/srv/repo")
            .unwrap();
        let zoned_spawn = ssh_invocation(&zoned, "ssh", "true", None, None);
        assert_eq!(zoned_spawn.args[zoned_spawn.args.len() - 3], "--");
        assert_eq!(zoned_spawn.args[zoned_spawn.args.len() - 2], "fe80::1%eth0");
    }

    #[tokio::test]
    async fn allowlist_refusal_happens_before_any_spawn() {
        let spawned = Arc::new(AtomicBool::new(false));
        let flag = spawned.clone();
        let spawner: Spawner = Arc::new(move |_spawn: SshSpawn| {
            flag.store(true, Ordering::Relaxed);
            let child = canned_child(0, b"", b"");
            Box::pin(async move { Ok(child) }) as SpawnResult
        });
        let error = run_remote_git_budgeted(
            &spawner,
            &target(),
            &args_of(&["push", "origin"]),
            false,
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
        assert_eq!(error.code, "remote_command_refused");
        assert!(!spawned.load(Ordering::Relaxed));
    }

    #[tokio::test]
    async fn read_command_spawns_the_fixed_template_and_returns_raw_bytes() {
        let bytes: Vec<u8> = [b'a', 0, b'b', 0xff].repeat(64);
        let raw = bytes.clone();
        let recorded: Arc<std::sync::Mutex<Option<SshSpawn>>> =
            Arc::new(std::sync::Mutex::new(None));
        let recorder = recorded.clone();
        let spawner: Spawner = Arc::new(move |spawn: SshSpawn| {
            *recorder.lock().unwrap() = Some(spawn);
            let child = canned_child(0, &raw, b"");
            Box::pin(async move { Ok(child) }) as SpawnResult
        });
        let read = run_remote_read_with(&spawner, &target(), "src/asset.bin")
            .await
            .unwrap();
        // NUL-bearing bytes return untouched: the byte path serves images.
        assert_eq!(read, RemoteRead::File(bytes));
        let spawn = recorded.lock().unwrap().take().unwrap();
        assert_eq!(
            spawn.args.last().unwrap(),
            &read_command_string("/srv/repo", "src/asset.bin").unwrap()
        );
    }

    #[tokio::test]
    async fn read_command_classifies_missing_and_keeps_other_failures() {
        let missing: &'static [u8] = b"cat: /srv/repo/gone.txt: No such file or directory\n";
        let spawner: Spawner = Arc::new(move |_spawn: SshSpawn| {
            let child = canned_child(1, b"", missing);
            Box::pin(async move { Ok(child) }) as SpawnResult
        });
        let read = run_remote_read_with(&spawner, &target(), "gone.txt")
            .await
            .unwrap();
        assert_eq!(read, RemoteRead::Missing);

        let spawner: Spawner = Arc::new(move |_spawn: SshSpawn| {
            let child = canned_child(1, b"", b"cat: /srv/repo/x: Permission denied\n");
            Box::pin(async move { Ok(child) }) as SpawnResult
        });
        let error = run_remote_read_with(&spawner, &target(), "x")
            .await
            .unwrap_err();
        assert_eq!(error.code, "git_execution");

        let spawner: Spawner = Arc::new(move |_spawn: SshSpawn| {
            let child = canned_child(255, b"", b"host.example: Permission denied.\n");
            Box::pin(async move { Ok(child) }) as SpawnResult
        });
        let error = run_remote_read_with(&spawner, &target(), "x")
            .await
            .unwrap_err();
        assert_eq!(error.code, "auth_failed");
    }

    #[tokio::test]
    async fn read_command_refuses_output_beyond_the_bound() {
        let big = vec![0u8; super::super::MAX_OUTPUT + 1];
        let spawner: Spawner = Arc::new(move |_spawn: SshSpawn| {
            let child = canned_child(0, &big, b"");
            Box::pin(async move { Ok(child) }) as SpawnResult
        });
        let error = run_remote_read_with(&spawner, &target(), "big.bin")
            .await
            .unwrap_err();
        assert_eq!(error.code, "git_output_too_large");
    }

    #[tokio::test]
    async fn read_command_rejects_control_chars_and_classifies_containment_refusals() {
        assert_eq!(
            read_command_string("/srv/repo", "secret\n").unwrap_err().code,
            "invalid_path"
        );
        assert_eq!(
            read_command_string("/srv/repo", "a\rb").unwrap_err().code,
            "invalid_path"
        );
        assert_eq!(
            read_command_string("/srv/repo", ".git/config").unwrap_err().code,
            "invalid_path"
        );
        assert_eq!(
            read_command_string(r"\srv\repo", "src/file.rs").unwrap_err().code,
            "invalid_remote_target"
        );

        let spawner: Spawner = Arc::new(move |_spawn: SshSpawn| {
            let child = canned_child(1, b"", b"wtv-read: No such file or directory\n");
            Box::pin(async move { Ok(child) }) as SpawnResult
        });
        assert_eq!(
            run_remote_read_with(&spawner, &target(), "gone.txt")
                .await
                .unwrap(),
            RemoteRead::Missing
        );

        for refusal in [
            b"wtv-read: Not a regular file\n".as_slice(),
            b"wtv-read: Path outside worktree\n".as_slice(),
        ] {
            let spawner: Spawner = Arc::new(move |_spawn: SshSpawn| {
                let child = canned_child(2, b"", refusal);
                Box::pin(async move { Ok(child) }) as SpawnResult
            });
            let error = run_remote_read_with(&spawner, &target(), "escape")
                .await
                .unwrap_err();
            assert_eq!(error.code, "invalid_path");
        }

        let spawner: Spawner = Arc::new(move |_spawn: SshSpawn| {
            let child = canned_child(2, b"", b"sh: unexpected failure\n");
            Box::pin(async move { Ok(child) }) as SpawnResult
        });
        let error = run_remote_read_with(&spawner, &target(), "x")
            .await
            .unwrap_err();
        assert_eq!(error.code, "git_execution");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn read_command_enforces_posix_regular_file_containment_on_real_shell() {
        use std::os::unix::fs::symlink;

        let base = crate::testutil::test_path("remote-read-posix");
        let worktree = base.join("wt");
        let dash_wt = base.join("-wt");
        let wt_link = base.join("wt-link");
        let outside = base.join("outside");
        std::fs::create_dir_all(worktree.join("src")).unwrap();
        std::fs::create_dir_all(worktree.join(".git")).unwrap();
        std::fs::create_dir_all(worktree.join("ignored-dir")).unwrap();
        std::fs::create_dir_all(dash_wt.join("dir")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        std::fs::write(worktree.join("src/normal.txt"), b"hello normal\n").unwrap();
        std::fs::write(worktree.join("it's file.txt"), b"quoted ok\n").unwrap();
        std::fs::write(worktree.join(".git/config"), b"[core]\n").unwrap();
        std::fs::write(worktree.join("ignored-dir/b.txt"), b"IGNORED\n").unwrap();
        std::fs::write(dash_wt.join("dir/-file.txt"), b"dash ok\n").unwrap();
        std::fs::write(outside.join("secret.txt"), b"OUTSIDE SECRET\n").unwrap();
        std::fs::write(worktree.join("secret\n"), b"NEWLINE FILE\n").unwrap();

        symlink(&worktree, &wt_link).unwrap();
        symlink(outside.join("secret.txt"), worktree.join("escape-link.txt")).unwrap();
        symlink(worktree.join("src/normal.txt"), worktree.join("inside-link.txt")).unwrap();
        symlink(worktree.join("does-not-exist"), worktree.join("broken-link.txt")).unwrap();
        symlink(&outside, worktree.join("sub-outside")).unwrap();
        symlink(worktree.join(".git"), worktree.join("sub-git")).unwrap();
        symlink(worktree.join("ignored-dir"), worktree.join("in-root-link")).unwrap();
        symlink(outside.join("secret.txt"), worktree.join("secret")).unwrap();

        let fifo_path = worktree.join("pipe.fifo");
        let mkfifo = std::process::Command::new("mkfifo")
            .arg(&fifo_path)
            .status()
            .unwrap();
        assert!(mkfifo.success());

        let sh_spawner: Spawner = Arc::new(|spawn: SshSpawn| {
            let remote_cmd = spawn.args.last().cloned().unwrap_or_default();
            Box::pin(async move {
                let mut command = Command::new("/bin/sh");
                command
                    .args(["-c", &remote_cmd])
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .kill_on_drop(true);
                let child = command.spawn().map_err(|_| {
                    CommandError::new("remote_spawn", "The /bin/sh child could not start.")
                })?;
                Ok(Box::new(SshChild::new(child)) as BoxChild)
            }) as SpawnResult
        });

        let wt_target =
            RemoteTarget::from_parts(Some("dev"), "host.example", None, worktree.to_str().unwrap())
                .unwrap();
        let dash_target =
            RemoteTarget::from_parts(Some("dev"), "host.example", None, dash_wt.to_str().unwrap())
                .unwrap();
        let link_target =
            RemoteTarget::from_parts(Some("dev"), "host.example", None, wt_link.to_str().unwrap())
                .unwrap();

        assert_eq!(
            run_remote_read_with(&sh_spawner, &wt_target, "src/normal.txt")
                .await
                .unwrap(),
            RemoteRead::File(b"hello normal\n".to_vec())
        );
        assert_eq!(
            run_remote_read_with(&sh_spawner, &wt_target, "it's file.txt")
                .await
                .unwrap(),
            RemoteRead::File(b"quoted ok\n".to_vec())
        );
        assert_eq!(
            run_remote_read_with(&sh_spawner, &dash_target, "dir/-file.txt")
                .await
                .unwrap(),
            RemoteRead::File(b"dash ok\n".to_vec())
        );
        assert_eq!(
            run_remote_read_with(&sh_spawner, &link_target, "src/normal.txt")
                .await
                .unwrap(),
            RemoteRead::File(b"hello normal\n".to_vec())
        );

        // Missing file and missing parent directory map to RemoteRead::Missing (exit 1).
        assert_eq!(
            run_remote_read_with(&sh_spawner, &wt_target, "gone.txt")
                .await
                .unwrap(),
            RemoteRead::Missing
        );
        assert_eq!(
            run_remote_read_with(&sh_spawner, &wt_target, "missing/dir/file.txt")
                .await
                .unwrap(),
            RemoteRead::Missing
        );

        // Symlinks, escaping parent symlinks (existing and missing targets),
        // .git parent symlinks, and FIFOs all exit 2 with wtv-read: -> invalid_path.
        for disallowed in [
            "escape-link.txt",
            "inside-link.txt",
            "broken-link.txt",
            "sub-outside/secret.txt",
            "sub-outside/nonexistent.txt",
            "sub-git/config",
            "in-root-link/b.txt",
            "in-root-link/missing.txt",
            "pipe.fifo",
        ] {
            let error = run_remote_read_with(&sh_spawner, &wt_target, disallowed)
                .await
                .expect_err(&format!("expected refusal for {disallowed}"));
            assert_eq!(error.code, "invalid_path", "{disallowed}");
        }

        // Trailing newline in a symlinked physical worktree directory name
        // must survive `pwd -P` command substitution.
        let nl_dir = base.join("real\n");
        let nl_link = base.join("nl-link");
        std::fs::create_dir_all(nl_dir.join("sub")).unwrap();
        std::fs::write(nl_dir.join("sub/f.txt"), b"nl root ok\n").unwrap();
        symlink(&nl_dir, &nl_link).unwrap();
        let nl_target =
            RemoteTarget::from_parts(Some("dev"), "host.example", None, nl_link.to_str().unwrap())
                .unwrap();
        assert_eq!(
            run_remote_read_with(&sh_spawner, &nl_target, "sub/f.txt")
                .await
                .unwrap(),
            RemoteRead::File(b"nl root ok\n".to_vec())
        );

        // Exported CDPATH must not divert a relative remote worktree path.
        let cdpath_decoy = base.join("decoy");
        let cdpath_cwd = base.join("cwd");
        std::fs::create_dir_all(cdpath_decoy.join("relwt")).unwrap();
        std::fs::create_dir_all(cdpath_cwd.join("relwt")).unwrap();
        std::fs::write(cdpath_decoy.join("relwt/a.txt"), b"DECOY\n").unwrap();
        std::fs::write(cdpath_cwd.join("relwt/a.txt"), b"REAL\n").unwrap();
        let cdpath_out = std::process::Command::new("/bin/sh")
            .args(["-c", REMOTE_READ_SCRIPT, "sh", "relwt", "a.txt"])
            .current_dir(&cdpath_cwd)
            .env("CDPATH", &cdpath_decoy)
            .output()
            .unwrap();
        assert!(cdpath_out.status.success());
        assert_eq!(cdpath_out.stdout, b"REAL\n");

        // Unsearchable parent directory (`chmod 000`) must fail as a read
        // error, never collapse into RemoteRead::Missing (skip when root).
        let is_root = std::process::Command::new("id")
            .arg("-u")
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim() == "0")
            .unwrap_or(false);
        if !is_root {
            use std::os::unix::fs::PermissionsExt;
            let private = worktree.join("private");
            std::fs::create_dir_all(private.join("nested")).unwrap();
            std::fs::write(private.join("nested/f.txt"), b"secret\n").unwrap();
            std::fs::set_permissions(&private, std::fs::Permissions::from_mode(0o000)).unwrap();
            let err = run_remote_read_with(&sh_spawner, &wt_target, "private/nested/f.txt")
                .await
                .expect_err("expected unsearchable parent to fail rather than return Missing");
            std::fs::set_permissions(&private, std::fs::Permissions::from_mode(0o700)).unwrap();
            assert_eq!(err.code, "git_execution");
        }

        // Direct REMOTE_READ_SCRIPT check for a filename with trailing newline beside
        // a symlink missing that newline: reads "secret\n" verbatim, never outside secret.
        let nl_output = std::process::Command::new("/bin/sh")
            .args([
                "-c",
                REMOTE_READ_SCRIPT,
                "sh",
                worktree.to_str().unwrap(),
                "secret\n",
            ])
            .output()
            .unwrap();
        assert!(nl_output.status.success());
        assert_eq!(nl_output.stdout, b"NEWLINE FILE\n");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn output_beyond_the_bound_is_refused() {
        let dir = crate::testutil::test_path("remote-runner-bound");
        std::fs::create_dir_all(&dir).unwrap();
        let big = dir.join("big.txt");
        let content = "0123456789abcdef\n".repeat(65536 * 17);
        std::fs::write(&big, &content).unwrap();
        let path = big.to_string_lossy().into_owned();
        let spawner = if cfg!(windows) {
            process_spawning_fake("cmd", &["/c", "type", &path])
        } else {
            process_spawning_fake("cat", &[&path])
        };
        let child = (spawner)(SshSpawn {
            program: String::new(),
            args: Vec::new(),
            stdin: None,
        })
        .await
        .unwrap();
        let error = run_child(child, Duration::from_secs(60)).await.unwrap_err();
        assert_eq!(error.code, "git_output_too_large");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn deadline_aborts_a_hung_remote_command() {
        let spawner = if cfg!(windows) {
            process_spawning_fake("ping", &["-n", "30", "127.0.0.1"])
        } else {
            process_spawning_fake("sleep", &["30"])
        };
        let child = (spawner)(SshSpawn {
            program: String::new(),
            args: Vec::new(),
            stdin: None,
        })
        .await
        .unwrap();
        let started = std::time::Instant::now();
        let error = run_child(child, Duration::from_millis(700)).await.unwrap_err();
        assert_eq!(error.code, "remote_timeout");
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn kill_on_drop_ends_the_child() {
        struct Dropped {
            killed: Arc<AtomicBool>,
        }
        impl RemoteChild for Dropped {
            fn stdout(&mut self) -> BoxReader {
                Box::new(std::io::Cursor::new(Vec::new()))
            }
            fn stderr(&mut self) -> BoxReader {
                Box::new(std::io::Cursor::new(Vec::new()))
            }
            fn wait(&mut self) -> BoxWait<'_> {
                let status = exit_status(0);
                Box::pin(async move { Ok(status) })
            }
            fn kill(&mut self) -> BoxKill<'_> {
                self.killed.store(true, Ordering::Relaxed);
                Box::pin(async { Ok(()) })
            }
        }
        impl Drop for Dropped {
            fn drop(&mut self) {
                // Mirrors SshChild's kill-on-drop contract.
                self.killed.store(true, Ordering::Relaxed);
            }
        }
        let killed = Arc::new(AtomicBool::new(false));
        let child: BoxChild = Box::new(Dropped {
            killed: killed.clone(),
        });
        drop(child);
        assert!(killed.load(Ordering::Relaxed));
    }

    #[tokio::test]
    async fn validation_accepts_a_work_tree() {
        let (spawner, scripts) = batch_fake_spawner(vec![vec![(0, b"true\n".to_vec())]]);
        validate_work_tree_with(&spawner, &target()).await.unwrap();
        let scripts = scripts.lock().unwrap();
        assert_eq!(scripts.len(), 1);
        assert!(scripts[0].contains("'rev-parse' '--is-inside-work-tree'"));
    }

    #[tokio::test]
    async fn validation_strips_stdout_login_banners() {
        let seen_args: Arc<std::sync::Mutex<Vec<Vec<String>>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorder = seen_args.clone();
        let banner_spawner: Spawner = Arc::new(move |spawn: SshSpawn| {
            let script = spawn.args.last().cloned().unwrap_or_default();
            let nonce = script
                .lines()
                .find_map(|line| {
                    line.strip_prefix("echo WTV-")
                        .and_then(|rest| rest.strip_suffix("-begin"))
                })
                .unwrap()
                .to_string();
            recorder.lock().unwrap().push(spawn.args);
            let output = format!(
                "Welcome to Ubuntu 24.04 LTS\nMOTD line 2\nWTV-{nonce}-begin\ntrue\nWTV-{nonce}-exit-0\n"
            );
            let child = canned_child(0, output.as_bytes(), b"");
            Box::pin(async move { Ok(child) }) as SpawnResult
        });
        let probe_target = target();
        validate_work_tree_with(&banner_spawner, &probe_target)
            .await
            .unwrap();
        let recorded = seen_args.lock().unwrap();
        assert_eq!(recorded.len(), 1);
        if let Some(socket) = multiplex_socket(&probe_target) {
            assert!(recorded[0].contains(&"ControlMaster=auto".to_string()));
            assert!(recorded[0].contains(&format!(
                "ControlPath={}",
                escape_control_path(&socket)
            )));
        }
    }

    #[tokio::test]
    async fn validation_rejects_a_non_work_tree() {
        let (spawner, _) = batch_fake_spawner_with_stderr(
            vec![(128, Vec::new())],
            b"fatal: not a git repository (or any of the parent directories): .git\n".to_vec(),
        );
        let error = validate_work_tree_with(&spawner, &target()).await.unwrap_err();
        assert_eq!(error.code, "not_a_work_tree");
        // Any other git failure keeps git's own diagnostic.
        let (spawner, _) = batch_fake_spawner_with_stderr(
            vec![(1, Vec::new())],
            b"fatal: something else\n".to_vec(),
        );
        let error = validate_work_tree_with(&spawner, &target()).await.unwrap_err();
        assert_eq!(error.code, "git_execution");
    }

    #[tokio::test]
    async fn validation_classifies_host_and_auth_failures() {
        let unreachable = canned_spawner(
            255,
            b"",
            b"ssh: Could not resolve hostname host.example: Name or service not known\n",
        );
        let error = validate_work_tree_with(&unreachable, &target())
            .await
            .unwrap_err();
        assert_eq!(error.code, "unreachable_host");

        let refused = canned_spawner(
            255,
            b"",
            b"host.example: Permission denied (publickey,password).\n",
        );
        let error = validate_work_tree_with(&refused, &target())
            .await
            .unwrap_err();
        assert_eq!(error.code, "auth_failed");
        assert!(error.message.contains("ssh-agent"));

        let host_key = canned_spawner(255, b"", b"Host key verification failed.\n");
        let error = validate_work_tree_with(&host_key, &target())
            .await
            .unwrap_err();
        assert_eq!(error.code, "auth_failed");
        assert!(error.message.contains("host key"));
    }

    #[tokio::test]
    async fn batch_runs_one_invocation_per_group_and_demultiplexes() {
        let (spawner, scripts) = batch_fake_spawner(vec![vec![
            (0, b"one\n".to_vec()),
            (3, b"two".to_vec()),
            (0, Vec::new()),
        ]]);
        let output = run_remote_batch_with(
            &spawner,
            &target(),
            &[
                batch_fragment(args_of(&["worktree", "list", "--porcelain"])),
                batch_fragment(args_of(&["status", "--porcelain=v1"])),
                batch_fragment(args_of(&["remote"])),
            ],
        )
        .await
        .unwrap();
        // Exactly one ssh invocation carries the whole read group.
        assert_eq!(scripts.lock().unwrap().len(), 1);
        assert_eq!(scripts.lock().unwrap()[0].matches("-begin").count(), 3);
        // Outputs come back per fragment with their own exit codes.
        assert_eq!(output.fragments.len(), 3);
        assert_eq!(output.fragments[0].exit_code, 0);
        assert_eq!(output.fragments[0].stdout, b"one\n");
        assert_eq!(output.fragments[1].exit_code, 3);
        assert_eq!(output.fragments[2].exit_code, 0);
        assert!(output.ok(0).is_ok());
        // A failing fragment maps onto the git execution error.
        assert_eq!(output.ok(1).unwrap_err().code, "git_execution");
        assert!(output.ok(2).is_ok());
    }

    #[tokio::test]
    async fn batch_refuses_non_allowlisted_fragments_before_spawning() {
        let (spawner, scripts) = batch_fake_spawner(vec![]);
        let error = run_remote_batch_with(
            &spawner,
            &target(),
            &[
                batch_fragment(args_of(&["remote"])),
                batch_fragment(args_of(&["push", "origin"])),
            ],
        )
        .await
        .unwrap_err();
        assert_eq!(error.code, "remote_command_refused");
        assert!(scripts.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn batch_composes_quoted_fragments_without_shell_stdin_expansion() {
        let (spawner, scripts) =
            batch_fake_spawner(vec![vec![(0, b"abc123\n".to_vec())]]);
        run_remote_batch_with(
            &spawner,
            &target(),
            &[BatchFragment {
                cwd: Some("/srv/re po".into()),
                args: args_of(&["rev-parse", "--verify", "--quiet", "it's a ref"]),
            }],
        )
        .await
        .unwrap();
        let script = scripts.lock().unwrap()[0].clone();
        // Every variable slot rides the quoting helper, and machine-parsed
        // output keeps the locale pin with no shell printf stdin pipeline.
        assert!(script.contains("'/srv/re po'"));
        assert!(script.contains("'it'\\''s a ref'"));
        assert!(!script.contains("printf"));
        assert!(script.contains("LC_ALL=C LANG=C"));
        assert!(script.contains("GIT_NO_LAZY_FETCH=1"));
    }

    #[tokio::test]
    async fn batch_maps_ssh_failures_and_output_truncation() {
        // ssh's own exit 255 classifies through the phase-1 failure map.
        let spawner = canned_spawner(255, b"", b"host.example: Permission denied.\n");
        let error = run_remote_batch_with(
            &spawner,
            &target(),
            &[batch_fragment(args_of(&["remote"]))],
        )
        .await
        .unwrap_err();
        assert_eq!(error.code, "auth_failed");

        // Fewer closing frames than fragments is truncation, never a
        // silent partial result.
        let (spawner, _scripts) = batch_fake_spawner(vec![vec![(0, b"partial".to_vec())]]);
        let error = run_remote_batch_with(
            &spawner,
            &target(),
            &[
                batch_fragment(args_of(&["remote"])),
                batch_fragment(args_of(&["worktree", "list", "--porcelain"])),
            ],
        )
        .await
        .unwrap_err();
        assert_eq!(error.code, "remote_framing");
    }

    #[tokio::test]
    async fn batch_short_circuits_empty_fragments_without_spawning() {
        let (spawner, scripts) = batch_fake_spawner(vec![]);
        let output = run_remote_batch_with(&spawner, &target(), &[])
            .await
            .unwrap();
        assert!(output.fragments.is_empty());
        assert!(output.stderr.is_empty());
        assert!(scripts.lock().unwrap().is_empty());
    }

    #[test]
    fn allowlist_requires_diff_safety_flags_before_double_dash_and_null_config() {
        for argv in [
            &[
                "config",
                "--null",
                "--get-regexp",
                r"^filter\..*\.(clean|process)$",
            ][..],
            &[
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--numstat",
                "-z",
                "HEAD",
                "--",
                ":(literal)src/app.rs",
            ][..],
            &[
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--",
                "-weird-name.txt",
            ][..],
        ] {
            assert!(
                allowlisted(&args_of(argv)).is_ok(),
                "expected allowlisted: {argv:?}"
            );
        }

        for argv in [
            &["config", "--null", "user.name", "x"][..],
            &[
                "-c",
                "filter..clean=cat",
                "diff",
                "--no-ext-diff",
                "--no-textconv",
            ][..],
            &["diff", "--", "--no-ext-diff", "--no-textconv"][..],
            &["diff", "--no-ext-diff", "--", "--no-textconv"][..],
        ] {
            let error = allowlisted(&args_of(argv)).unwrap_err();
            assert_eq!(error.code, "remote_command_refused", "{argv:?}");
        }
    }

    #[tokio::test]
    async fn run_child_fast_fails_oversized_output_kills_child_and_aborts_stderr_reader() {
        struct PendingReader {
            _drop_tx: tokio::sync::oneshot::Sender<()>,
        }
        impl AsyncRead for PendingReader {
            fn poll_read(
                self: Pin<&mut Self>,
                _cx: &mut std::task::Context<'_>,
                _buf: &mut tokio::io::ReadBuf<'_>,
            ) -> std::task::Poll<std::io::Result<()>> {
                std::task::Poll::Pending
            }
        }
        struct OversizedStallingChild {
            stdout: Option<BoxReader>,
            stderr: Option<BoxReader>,
            killed: Arc<AtomicBool>,
        }
        impl RemoteChild for OversizedStallingChild {
            fn stdout(&mut self) -> BoxReader {
                self.stdout.take().unwrap()
            }
            fn stderr(&mut self) -> BoxReader {
                self.stderr.take().unwrap()
            }
            fn wait(&mut self) -> BoxWait<'_> {
                let killed = self.killed.clone();
                Box::pin(async move {
                    if killed.load(Ordering::SeqCst) {
                        Ok(exit_status(1))
                    } else {
                        std::future::pending().await
                    }
                })
            }
            fn kill(&mut self) -> BoxKill<'_> {
                self.killed.store(true, Ordering::SeqCst);
                Box::pin(async { Ok(()) })
            }
        }

        let (drop_tx, drop_rx) = tokio::sync::oneshot::channel();
        let killed = Arc::new(AtomicBool::new(false));
        let child: BoxChild = Box::new(OversizedStallingChild {
            stdout: Some(Box::new(std::io::Cursor::new(vec![
                b'a';
                super::super::MAX_OUTPUT + 1
            ]))),
            stderr: Some(Box::new(PendingReader { _drop_tx: drop_tx })),
            killed: killed.clone(),
        });

        let started = std::time::Instant::now();
        let error = run_child(child, Duration::from_secs(5)).await.unwrap_err();
        assert_eq!(error.code, "git_output_too_large");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "expected fast-fail in <1s, took {:?}",
            started.elapsed()
        );
        assert!(killed.load(Ordering::SeqCst), "expected child.kill() to run");
        let drop_outcome = tokio::time::timeout(Duration::from_secs(1), drop_rx)
            .await
            .expect("stderr reader task should be aborted promptly");
        assert!(drop_outcome.is_err(), "expected drop sentinel sender to be dropped");
    }

    #[test]
    fn validates_bracketed_ipv6_literals_and_zone_ids() {
        for good in [
            "user@[::1]:/srv/repo",
            "user@[2001:db8::1]:/srv/repo",
            "user@[fe80::1%eth0]:/srv/repo",
            "user@[fe80::1%en0.1]:/srv/repo",
            "ssh://user@[fe80::1%eth_0-1]:2222/srv/repo",
        ] {
            let parsed = RemoteTarget::parse_identity(good).unwrap();
            assert_eq!(parsed.identity(), good, "{good}");
        }
        for bad in [
            "user@[-oProxyCommand=id]:/srv/repo",
            "user@[not-an-ip]:/srv/repo",
            "user@[fe80::1%]:/srv/repo",
            "user@[fe80::1%a/b]:/srv/repo",
            "user@[fe80::1%a:b]:/srv/repo",
            "user@[fe80::1%a b]:/srv/repo",
            "ssh://[-oProxyCommand=id]:2222/srv/repo",
        ] {
            let error = RemoteTarget::parse_identity(bad).unwrap_err();
            assert_eq!(error.code, "invalid_remote_target", "{bad}");
        }
    }

    #[test]
    fn enforces_tilde_and_port_identity_rules() {
        for identity in [
            "ssh://user@host:2200/~/repos/demo",
            "ssh://user@host:2200/~",
            "ssh://host:2200/~/repos/demo",
            "user@host:~",
            "user@host:~/repos/demo",
        ] {
            let parsed = RemoteTarget::parse_identity(identity).unwrap();
            assert_eq!(parsed.identity(), identity, "{identity}");
            assert_eq!(RemoteTarget::parse_identity(&parsed.identity()).unwrap(), parsed);
        }
        let default_port_tilde =
            RemoteTarget::parse_identity("ssh://user@host:22/~/repos/demo").unwrap();
        assert_eq!(default_port_tilde.port, None);
        assert_eq!(default_port_tilde.path, "~/repos/demo");
        assert_eq!(default_port_tilde.identity(), "user@host:~/repos/demo");

        for bad in [
            "user@host:~otheruser/repo",
            "user@host:~otheruser",
            "ssh://user@host:2200/~bob/repo",
            "ssh://user@host:2200///~demo",
            "ssh://user@host:2200//srv/repo",
            "user@host:   ",
            "user@host:   /",
            "user@host:/srv/repo\n",
            "ssh://user@host:2200/srv/repo\r",
        ] {
            let error = RemoteTarget::parse_identity(bad).unwrap_err();
            assert_eq!(error.code, "invalid_remote_target", "{bad}");
        }
        for blank_or_double_slash in ["", "   ", "/", "   /", "//~demo", "//srv/repo"] {
            for port in [None, Some(2200)] {
                let error = RemoteTarget::from_parts(Some("user"), "host", port, blank_or_double_slash)
                    .unwrap_err();
                assert_eq!(
                    error.code,
                    "invalid_remote_target",
                    "port={port:?} path={blank_or_double_slash:?}"
                );
            }
        }
        let port_relative =
            RemoteTarget::from_parts(Some("user"), "host", Some(2200), "repos/demo").unwrap_err();
        assert_eq!(port_relative.code, "invalid_remote_target");
        // Default port 22 collapses to None so relative scp paths stay valid.
        let default_port_relative =
            RemoteTarget::from_parts(Some("user"), "host", Some(22), "repos/demo").unwrap();
        assert_eq!(default_port_relative.identity(), "user@host:repos/demo");

        // Round-trip home paths, literal root `/~...` paths, normal paths, and
        // trailing-space paths across default and non-default ports without
        // collisions.
        for port in [None, Some(2200)] {
            for path in [
                "~",
                "~/repos/demo",
                "/~",
                "/~demo",
                "/~/demo",
                "/srv/repo",
                "/home/dev/my repo ",
            ] {
                let built = RemoteTarget::from_parts(Some("dev"), "host", port, path).unwrap();
                let identity = built.identity();
                let reparsed = RemoteTarget::parse_identity(&identity).unwrap();
                assert_eq!(reparsed, built, "port={port:?} path={path:?} identity={identity:?}");
                assert_eq!(reparsed.identity(), identity, "port={port:?} path={path:?}");
            }
        }
        assert_eq!(
            RemoteTarget::from_parts(Some("dev"), "host", Some(2200), "/~demo")
                .unwrap()
                .identity(),
            "ssh://dev@host:2200//~demo"
        );
        assert_eq!(
            RemoteTarget::from_parts(Some("dev"), "host", Some(2200), "/~/demo")
                .unwrap()
                .identity(),
            "ssh://dev@host:2200//~/demo"
        );
        assert_eq!(
            RemoteTarget::parse_identity("ssh://dev@host:22//~demo")
                .unwrap()
                .identity(),
            "dev@host:/~demo"
        );
        assert_eq!(
            RemoteTarget::from_parts(Some("dev"), "host", Some(2200), "/home/dev/my repo ")
                .unwrap()
                .identity(),
            "ssh://dev@host:2200/home/dev/my repo "
        );
        assert_ne!(
            RemoteTarget::parse_identity("ssh://dev@host:2200/~/demo").unwrap(),
            RemoteTarget::parse_identity("ssh://dev@host:2200//~/demo").unwrap()
        );
        assert_ne!(
            RemoteTarget::parse_identity("dev@host:/srv/repo").unwrap(),
            RemoteTarget::parse_identity("dev@host:/srv/repo ").unwrap()
        );
        let leading_trimmed =
            RemoteTarget::parse_identity("  dev@host:/home/dev/my repo ").unwrap();
        assert_eq!(leading_trimmed.path, "/home/dev/my repo ");
        assert_eq!(leading_trimmed.identity(), "dev@host:/home/dev/my repo ");
    }

    #[tokio::test]
    async fn remote_fetch_omits_lazy_fetch_and_preserves_upstream_error() {
        let fetch_cmd = git_command_string(
            &target(),
            &args_of(&["fetch", "--all", "--prune", "--quiet"]),
            false,
        );
        assert!(!fetch_cmd.contains("GIT_NO_LAZY_FETCH=1"));
        assert!(fetch_cmd.contains("GIT_ATTR_NOSYSTEM=1"));
        assert!(fetch_cmd.contains("GIT_LITERAL_PATHSPECS=0"));

        for read_args in [
            &["log", "-1", "HEAD"][..],
            &["diff", "--no-ext-diff", "--no-textconv", "a...b", "--"][..],
            &["rev-parse", "--is-inside-work-tree"][..],
        ] {
            let cmd = git_command_string(&target(), &args_of(read_args), true);
            assert!(cmd.contains("GIT_NO_LAZY_FETCH=1"), "{read_args:?}");
        }

        let spawner = canned_spawner(
            128,
            b"",
            b"fatal: '/srv/upstream.git' does not appear to be a git repository\nfatal: not a git repository\n",
        );
        let error = run_remote_fetch_with(&spawner, &target()).await.unwrap_err();
        assert_eq!(error.code, "git_execution");
    }

    #[test]
    fn allowlists_rev_parse_toplevel_symbolic_and_log_double_dash() {
        for argv in [
            &["rev-parse", "--is-inside-work-tree", "--show-toplevel"][..],
            &["rev-parse", "HEAD^{commit}", "--symbolic-full-name", "HEAD"][..],
            &[
                "log",
                "--skip=0",
                "--max-count=51",
                "--decorate=full",
                "--format=%H%x1f%s",
                "abc123",
                "--",
            ][..],
        ] {
            assert!(
                allowlisted(&args_of(argv)).is_ok(),
                "expected allowlisted: {argv:?}"
            );
        }
        let error = allowlisted(&args_of(&["log", "--", "--exec=evil"])).unwrap_err();
        assert_eq!(error.code, "remote_command_refused");
    }

    #[test]
    fn shell_quote_path_expands_home_and_quotes_rest() {
        assert_eq!(shell_quote_path("~"), "\"${HOME:?}\"");
        assert_eq!(shell_quote_path("~/"), "\"${HOME:?}\"");
        assert_eq!(shell_quote_path("~/repos/demo"), "\"${HOME:?}\"/'repos/demo'");
        assert_eq!(
            shell_quote_path("~/my 'repo' $(id)"),
            "\"${HOME:?}\"/'my '\\''repo'\\'' $(id)'"
        );
        assert_eq!(shell_quote_path("/srv/repo"), "'/srv/repo'");
        assert_eq!(shell_quote_path("repos/demo"), "'repos/demo'");

        let tilde_target =
            RemoteTarget::from_parts(Some("dev"), "host.example", None, "~/repos/my 'demo'")
                .unwrap();
        let git_cmd = git_command_string(&tilde_target, &args_of(&["remote"]), true);
        assert!(git_cmd.contains("-C \"${HOME:?}\"/'repos/my '\\''demo'\\'''"));

        let read_cmd = read_command_string("~/repos/demo", "src/file.rs").unwrap();
        assert!(read_cmd.ends_with(" sh \"${HOME:?}\"/'repos/demo' 'src/file.rs'"));
    }

    #[tokio::test]
    async fn resolve_work_tree_canonicalizes_strips_banners_and_classifies_errors() {
        let tilde =
            RemoteTarget::from_parts(Some("dev"), "host.example", None, "~/repos/demo").unwrap();

        // Strips leading SSH login banner via framing and preserves embedded and trailing spaces.
        let banner_spawner: Spawner = Arc::new(|spawn: SshSpawn| {
            let script = spawn.args.last().cloned().unwrap_or_default();
            let nonce = script
                .lines()
                .find_map(|line| {
                    line.strip_prefix("echo WTV-")
                        .and_then(|rest| rest.strip_suffix("-begin"))
                })
                .unwrap()
                .to_string();
            let output = format!(
                "Welcome to Ubuntu 24.04 LTS\nMOTD line 2\nWTV-{nonce}-begin\ntrue\n/home/dev/my repo \nWTV-{nonce}-exit-0\n"
            );
            let child = canned_child(0, output.as_bytes(), b"");
            Box::pin(async move { Ok(child) }) as SpawnResult
        });
        let resolved = resolve_work_tree_with(&banner_spawner, &tilde)
            .await
            .unwrap();
        assert_eq!(resolved, "/home/dev/my repo ");

        // Bare repo or `.git` directory returns exit 128, stdout "false\n", stderr "...must be run in a work tree".
        let (bare_spawner, _) = batch_fake_spawner_with_stderr(
            vec![(128, b"false\n".to_vec())],
            b"fatal: this operation must be run in a work tree\n".to_vec(),
        );
        assert_eq!(
            resolve_work_tree_with(&bare_spawner, &tilde)
                .await
                .unwrap_err()
                .code,
            "not_a_work_tree"
        );

        // Non-git directory maps to not_a_work_tree.
        let (not_repo, _) = batch_fake_spawner_with_stderr(
            vec![(128, Vec::new())],
            b"fatal: not a git repository (or any of the parent directories): .git\n".to_vec(),
        );
        assert_eq!(
            resolve_work_tree_with(&not_repo, &tilde)
                .await
                .unwrap_err()
                .code,
            "not_a_work_tree"
        );

        // Other git failures preserve git_execution.
        let (other_err, _) = batch_fake_spawner_with_stderr(
            vec![(128, Vec::new())],
            b"fatal: cannot change to '/nope': No such file or directory\n".to_vec(),
        );
        assert_eq!(
            resolve_work_tree_with(&other_err, &tilde)
                .await
                .unwrap_err()
                .code,
            "git_execution"
        );

        // Noisy stderr text matching the bare-repo diagnostic must not fail an exit-0 work tree probe.
        let (noisy_stderr, _) = batch_fake_spawner_with_stderr(
            vec![(0, b"true\n/srv/repo\n".to_vec())],
            b"warning: shell profile said must be run in a work tree\n".to_vec(),
        );
        assert_eq!(
            resolve_work_tree_with(&noisy_stderr, &tilde).await.unwrap(),
            "/srv/repo"
        );

        // Missing second line, non-absolute path, slash-only, control chars (including CR), or invalid UTF-8 -> git_output_malformed.
        for bad_stdout in [
            b"true".as_slice(),
            b"true\n".as_slice(),
            b"true\nrelative/path\n".as_slice(),
            b"true\n/\n".as_slice(),
            b"true\n/srv/a\n/srv/b\n".as_slice(),
            b"true\n/srv/\x00bad\n".as_slice(),
            b"true\n/srv/repo\r\n".as_slice(),
            b"true\n/home/dev/my repo \r\n".as_slice(),
        ] {
            let (spawner, _) = batch_fake_spawner(vec![vec![(0, bad_stdout.to_vec())]]);
            assert_eq!(
                resolve_work_tree_with(&spawner, &tilde)
                    .await
                    .unwrap_err()
                    .code,
                "git_output_malformed",
                "{bad_stdout:?}"
            );
        }
        // Invalid UTF-8 bytes passed directly without lossy conversion in the fake spawner.
        let non_utf8_spawner: Spawner = Arc::new(|spawn: SshSpawn| {
            let script = spawn.args.last().cloned().unwrap_or_default();
            let nonce = script
                .lines()
                .find_map(|line| {
                    line.strip_prefix("echo WTV-")
                        .and_then(|rest| rest.strip_suffix("-begin"))
                })
                .unwrap()
                .to_string();
            let mut out = format!("WTV-{nonce}-begin\ntrue\n/srv/").into_bytes();
            out.push(0xff);
            out.extend_from_slice(format!("\nWTV-{nonce}-exit-0\n").as_bytes());
            let child = canned_child(0, &out, b"");
            Box::pin(async move { Ok(child) }) as SpawnResult
        });
        assert_eq!(
            resolve_work_tree_with(&non_utf8_spawner, &tilde)
                .await
                .unwrap_err()
                .code,
            "git_output_malformed"
        );

        // SSH exit 255 maps through ssh_failure.
        let ssh_err = canned_spawner(255, b"", b"host.example: Permission denied.\n");
        assert_eq!(
            resolve_work_tree_with(&ssh_err, &tilde)
                .await
                .unwrap_err()
                .code,
            "auth_failed"
        );
    }

    #[tokio::test]
    async fn run_remote_git_with_stdin_streams_bytes_frames_and_guards_allowlist() {
        let recorded: Arc<std::sync::Mutex<Option<SshSpawn>>> =
            Arc::new(std::sync::Mutex::new(None));
        let recorder = recorded.clone();
        let spawner: Spawner = Arc::new(move |spawn: SshSpawn| {
            let script = spawn.args.last().cloned().unwrap_or_default();
            let nonce = script
                .lines()
                .find_map(|line| {
                    line.strip_prefix("echo WTV-")
                        .and_then(|rest| rest.strip_suffix("-begin"))
                })
                .unwrap()
                .to_string();
            *recorder.lock().unwrap() = Some(spawn);
            let mut out = format!("SSH login banner\nWTV-{nonce}-begin\n").into_bytes();
            out.extend_from_slice(b"a.lfs\0filter\0lfs\0");
            out.extend_from_slice(format!("WTV-{nonce}-exit-0\n").as_bytes());
            let child = canned_child(0, &out, b"");
            Box::pin(async move { Ok(child) }) as SpawnResult
        });
        let payload = b"a.lfs\0it's a file.txt\0".to_vec();
        let (exit_code, stdout, stderr) = run_remote_git_with_stdin_with(
            &spawner,
            &target(),
            &args_of(&["check-attr", "-z", "--stdin", "filter"]),
            payload.clone(),
        )
        .await
        .unwrap();
        assert_eq!(exit_code, 0);
        assert_eq!(stdout, b"a.lfs\0filter\0lfs\0");
        assert!(stderr.is_empty());
        let spawn = recorded.lock().unwrap().take().unwrap();
        assert_eq!(spawn.stdin.as_deref(), Some(payload.as_slice()));
        assert!(!spawn.args.last().unwrap().contains("printf"));
        let sep = spawn.args.iter().position(|arg| arg == "--").unwrap();
        let before_sep = &spawn.args[..sep];
        let expected_overrides = ssh_stdin_overrides_supported();
        assert_eq!(
            before_sep
                .windows(2)
                .any(|pair| pair == ["-o", "StdinNull=no"]),
            expected_overrides,
            "StdinNull=no mismatch for supported={expected_overrides}: {:?}",
            spawn.args
        );
        assert_eq!(
            before_sep
                .windows(2)
                .any(|pair| pair == ["-o", "ForkAfterAuthentication=no"]),
            expected_overrides,
            "ForkAfterAuthentication=no mismatch for supported={expected_overrides}: {:?}",
            spawn.args
        );

        // Explicitly exercise both OpenSSH 8.7+ (supported) and OpenSSH <= 8.6
        // (unsupported) client argument paths.
        let modern = ssh_invocation_with_stdin_overrides(
            &target(),
            "ssh",
            "true",
            None,
            Some(payload.clone()),
            true,
        );
        let modern_sep = modern.args.iter().position(|arg| arg == "--").unwrap();
        assert!(modern.args[..modern_sep]
            .windows(2)
            .any(|pair| pair == ["-o", "StdinNull=no"]));
        assert!(modern.args[..modern_sep]
            .windows(2)
            .any(|pair| pair == ["-o", "ForkAfterAuthentication=no"]));

        let legacy = ssh_invocation_with_stdin_overrides(
            &target(),
            "ssh",
            "true",
            None,
            Some(payload.clone()),
            false,
        );
        assert_eq!(legacy.stdin.as_deref(), Some(payload.as_slice()));
        assert!(!legacy.args.iter().any(|arg| arg == "StdinNull=no"));
        assert!(!legacy
            .args
            .iter()
            .any(|arg| arg == "ForkAfterAuthentication=no"));
        assert!(legacy.args.iter().any(|arg| arg == "-T"));
        assert!(legacy
            .args
            .windows(2)
            .any(|pair| pair == ["-o", "BatchMode=yes"]));
        assert!(!probe_ssh_stdin_overrides("nonexistent-wtv-ssh-binary-12345"));

        let no_stdin = ssh_invocation_with_stdin_overrides(
            &target(),
            "ssh",
            "true",
            None,
            None,
            true,
        );
        assert!(!no_stdin.args.iter().any(|arg| arg == "StdinNull=no"));
        assert!(!no_stdin
            .args
            .iter()
            .any(|arg| arg == "ForkAfterAuthentication=no"));

        // Truncated/missing frame maps to remote_framing.
        let truncated = canned_spawner(0, b"banner only\n", b"");
        let err = run_remote_git_with_stdin_with(
            &truncated,
            &target(),
            &args_of(&["check-attr", "-z", "--stdin", "filter"]),
            b"a.txt\0".to_vec(),
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, "remote_framing");

        // SSH exit 255 maps via ssh_failure.
        let auth_err = canned_spawner(255, b"", b"host.example: Permission denied.\n");
        let err = run_remote_git_with_stdin_with(
            &auth_err,
            &target(),
            &args_of(&["check-attr", "-z", "--stdin", "filter"]),
            b"a.txt\0".to_vec(),
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, "auth_failed");

        // Refuses non-allowlisted commands before spawn.
        let spawned = Arc::new(AtomicBool::new(false));
        let flag = spawned.clone();
        let guard_spawner: Spawner = Arc::new(move |_spawn: SshSpawn| {
            flag.store(true, Ordering::Relaxed);
            let child = canned_child(0, b"", b"");
            Box::pin(async move { Ok(child) }) as SpawnResult
        });
        let err = run_remote_git_with_stdin_with(
            &guard_spawner,
            &target(),
            &args_of(&["push", "origin"]),
            b"x\0".to_vec(),
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, "remote_command_refused");
        assert!(!spawned.load(Ordering::Relaxed));
    }

    #[tokio::test]
    async fn process_spawner_streams_large_stdin_handles_broken_pipe_and_fails_closed() {
        // 1. Stream >128 KiB (5,000 NUL-delimited paths) through real local child
        // process stdin via process_spawner_impl without pipe deadlock.
        let repo = crate::testutil::test_repo("remote-stdin-large");
        std::fs::write(repo.join(".gitattributes"), "*.lfs filter=lfs\n").unwrap();
        let mut payload = Vec::with_capacity(160 * 1024);
        payload.extend_from_slice(b"matched.lfs\0");
        for i in 1..5000 {
            payload.extend_from_slice(
                format!("dir_{i:04}/sub_{:02}/file_{i:04}.txt\0", i % 97).as_bytes(),
            );
        }
        assert!(payload.len() > 128 * 1024);

        let spawner = process_spawner_impl();
        let child = (spawner)(SshSpawn {
            program: "git".into(),
            args: vec![
                "--git-dir".into(),
                repo.join(".git").to_string_lossy().into_owned(),
                "--work-tree".into(),
                repo.to_string_lossy().into_owned(),
                "-C".into(),
                repo.to_string_lossy().into_owned(),
                "check-attr".into(),
                "-z".into(),
                "--stdin".into(),
                "filter".into(),
            ],
            stdin: Some(payload),
        })
        .await
        .unwrap();
        let (exit_code, stdout, stderr) = run_child(child, REMOTE_TIMEOUT).await.unwrap();
        assert_eq!(exit_code, 0, "stderr: {}", String::from_utf8_lossy(&stderr));
        let applicable =
            super::super::parse_applicable_filter_paths(&stdout, 5000, &["lfs".to_string()])
                .unwrap();
        assert_eq!(applicable, vec!["matched.lfs".to_string()]);
        let nul_count = stdout.iter().filter(|&&b| b == 0).count();
        assert_eq!(nul_count, 5000 * 3);
        let _ = std::fs::remove_dir_all(&repo);

        // 2. Early child exit closes stdin pipe: BrokenPipe must be ignored so
        // the child's nonzero exit code and stderr remain unmasked.
        let missing = crate::testutil::test_path("remote-stdin-missing");
        let child = (spawner)(SshSpawn {
            program: "git".into(),
            args: vec![
                "--git-dir".into(),
                missing.join(".git").to_string_lossy().into_owned(),
                "-C".into(),
                missing.to_string_lossy().into_owned(),
                "rev-parse".into(),
                "--git-dir".into(),
            ],
            stdin: Some(vec![b'a'; 512 * 1024]),
        })
        .await
        .unwrap();
        let (exit_code, _stdout, stderr) = run_child(child, REMOTE_TIMEOUT).await.unwrap();
        assert_ne!(exit_code, 0);
        assert!(!stderr.is_empty());

        // 3. Non-BrokenPipe wait_stdin failure must fail closed and kill child.
        struct StdinFailChild {
            killed: Arc<AtomicBool>,
        }
        impl RemoteChild for StdinFailChild {
            fn stdout(&mut self) -> BoxReader {
                Box::new(std::io::Cursor::new(Vec::new()))
            }
            fn stderr(&mut self) -> BoxReader {
                Box::new(std::io::Cursor::new(Vec::new()))
            }
            fn wait(&mut self) -> BoxWait<'_> {
                let killed = self.killed.clone();
                Box::pin(async move {
                    if killed.load(Ordering::SeqCst) {
                        Ok(exit_status(1))
                    } else {
                        std::future::pending().await
                    }
                })
            }
            fn kill(&mut self) -> BoxKill<'_> {
                self.killed.store(true, Ordering::SeqCst);
                Box::pin(async { Ok(()) })
            }
            fn wait_stdin(&mut self) -> BoxStdinWait {
                Box::pin(async {
                    Err(CommandError::new(
                        "remote_execution",
                        "The remote stdin could not be written.",
                    ))
                })
            }
        }
        let killed = Arc::new(AtomicBool::new(false));
        let failing_child: BoxChild = Box::new(StdinFailChild {
            killed: killed.clone(),
        });
        let err = run_child(failing_child, Duration::from_secs(5))
            .await
            .unwrap_err();
        assert_eq!(err.code, "remote_execution");
        assert!(killed.load(Ordering::SeqCst));
    }

    #[test]
    fn control_path_enforces_length_guard_characters_and_percent_escaping() {
        assert_eq!(MAX_CONTROL_DIR_BYTES + SOCKET_SUFFIX_BYTES, MAX_CONTROL_PATH_BYTES);

        let macos_dir = "/var/folders/xx/012345678901234567890123456789/T/wtv";
        let socket = format_multiplex_socket(macos_dir, "dev@host.example:/srv/repo").unwrap();
        assert!(socket.starts_with(&format!("{macos_dir}/s-")));
        assert_eq!(socket.len(), macos_dir.len() + SOCKET_SUFFIX_BYTES);
        assert!(socket.len() <= MAX_CONTROL_PATH_BYTES);

        // Exact 70-byte directory hits the 85-byte ceiling; 71 bytes fails open to None.
        let dir_70 = format!("/{}", "a".repeat(MAX_CONTROL_DIR_BYTES - 1));
        assert_eq!(dir_70.len(), MAX_CONTROL_DIR_BYTES);
        let at_limit = format_multiplex_socket(&dir_70, "dev@host:/repo").unwrap();
        assert_eq!(at_limit.len(), MAX_CONTROL_PATH_BYTES);

        let dir_71 = format!("/{}", "a".repeat(MAX_CONTROL_DIR_BYTES));
        assert_eq!(dir_71.len(), MAX_CONTROL_DIR_BYTES + 1);
        assert_eq!(format_multiplex_socket(&dir_71, "dev@host:/repo"), None);

        // Reject relative paths, whitespace, quotes, and control characters.
        for bad_dir in [
            "tmp/wtv",
            "",
            "/tmp/with space",
            "/tmp/with\"quote",
            "/tmp/user's/wtv",
            "/tmp/'a'/wtv",
            "/tmp/with\nnewline",
            "/tmp/with\ttab",
        ] {
            assert_eq!(
                format_multiplex_socket(bad_dir, "dev@host:/repo"),
                None,
                "{bad_dir:?}"
            );
        }

        // Percent signs in ControlPath must be escaped as %% for OpenSSH token safety.
        assert_eq!(escape_control_path("/tmp/100%safe/s-1"), "/tmp/100%%safe/s-1");
        let opts = control_master_options_for_unix(Some("/tmp/100%safe/s-0123456789ab"));
        assert!(opts.contains(&"ControlMaster=auto".to_string()));
        assert!(opts.contains(&"ControlPath=/tmp/100%%safe/s-0123456789ab".to_string()));
        assert!(opts.contains(&"ControlPersist=60".to_string()));
        assert!(control_master_options_for_unix(None).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn unix_socket_dir_creates_0700_non_symlink_and_strips_trailing_slash() {
        use std::fs::{DirBuilder, Permissions};
        use std::os::unix::fs::{symlink, DirBuilderExt, MetadataExt, PermissionsExt};

        let nonce = new_nonce().unwrap();
        let base = std::path::PathBuf::from(format!("/tmp/wtv-t-{}", &nonce[..8]));
        std::fs::create_dir_all(&base).unwrap();

        // Private 0700 parent creates 0700 child and reuses it on subsequent calls.
        let private_parent = base.join("p");
        let mut builder = DirBuilder::new();
        builder.mode(0o700);
        builder.create(&private_parent).unwrap();
        std::fs::set_permissions(&private_parent, Permissions::from_mode(0o700)).unwrap();

        let created = ensure_private_subdir(&private_parent, "wtv").unwrap();
        let meta = std::fs::symlink_metadata(&created).unwrap();
        assert!(!meta.file_type().is_symlink());
        assert!(meta.is_dir());
        assert_eq!(meta.mode() & 0o777, 0o700);
        assert_eq!(ensure_private_subdir(&private_parent, "wtv"), Some(created));

        // Trailing slash on a symlinked parent must be stripped before lstat so
        // the symlink is rejected rather than silently followed.
        let link_parent = base.join("l");
        symlink(&private_parent, &link_parent).unwrap();
        let with_trailing = std::path::PathBuf::from(format!("{}/", link_parent.display()));
        assert_eq!(ensure_private_subdir(&with_trailing, "wtv"), None);

        // World-writable parent (mode & 0o077 != 0) is rejected.
        let open_parent = base.join("o");
        std::fs::create_dir(&open_parent).unwrap();
        std::fs::set_permissions(&open_parent, Permissions::from_mode(0o777)).unwrap();
        assert_eq!(ensure_private_subdir(&open_parent, "wtv"), None);

        // Process-wide unix_socket_dir() resolves a real 0700 non-symlink directory
        // whose formatted socket fits within MAX_CONTROL_PATH_BYTES.
        let dir = unix_socket_dir().expect("expected private unix socket dir");
        let dir_meta = std::fs::symlink_metadata(dir).unwrap();
        assert!(!dir_meta.file_type().is_symlink());
        assert!(dir_meta.is_dir());
        assert_eq!(dir_meta.mode() & 0o077, 0);
        let socket = format_multiplex_socket(dir.to_str().unwrap(), "dev@host:/srv/repo").unwrap();
        assert!(socket.len() <= MAX_CONTROL_PATH_BYTES);

        let _ = std::fs::remove_dir_all(&base);
    }
}
