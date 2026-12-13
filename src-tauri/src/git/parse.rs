use crate::CommandError;
use serde::Serialize;

// One allowlisted fragment's result inside a framed ssh batch: its exit code
// and captured stdout. Fragment stderr rides the batch's combined stderr.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct FragmentOutput {
    pub(crate) exit_code: i32,
    pub(crate) stdout: Vec<u8>,
}

// Splits one batch's raw stdout into per-fragment outputs, keyed by the
// invocation's nonce sentinel: bytes before the first begin marker (login
// banners) are ignored, each closing line carries its fragment's exit code,
// and a missing closing line is truncation rather than a silent partial.
// NUL-terminated git output (-z) carries no trailing newline, so the exit
// marker may glue onto the last output line; the nonce is unguessable, so
// locating it mid-line splits the bytes exactly where the fragment ended.
pub(crate) fn parse_framed_output(
    nonce: &str,
    raw: &[u8],
) -> Result<Vec<FragmentOutput>, CommandError> {
    let begin = format!("WTV-{nonce}-begin");
    let exit_prefix = format!("WTV-{nonce}-exit-");
    let malformed = || {
        CommandError::new(
            "remote_framing",
            "The remote batch output was truncated or malformed.",
        )
    };
    let mut fragments = Vec::new();
    let mut collecting: Option<Vec<u8>> = None;
    for line in raw.split(|byte| *byte == b'\n') {
        if line == begin.as_bytes() {
            if collecting.is_some() {
                return Err(malformed());
            }
            collecting = Some(Vec::new());
            continue;
        }
        if let Some(code) = line.strip_prefix(exit_prefix.as_bytes()) {
            let Some(output) = collecting.take() else {
                return Err(malformed());
            };
            let code = std::str::from_utf8(code)
                .ok()
                .and_then(|code| code.trim().parse::<i32>().ok())
                .ok_or_else(malformed)?;
            fragments.push(FragmentOutput {
                exit_code: code,
                stdout: output,
            });
            continue;
        }
        if collecting.is_some() {
            // The exit marker glued onto this line's tail: everything before
            // it is the fragment's last output bytes, byte-for-byte.
            if let Some(position) = line
                .windows(exit_prefix.len())
                .position(|window| window == exit_prefix.as_bytes())
            {
                let code = std::str::from_utf8(&line[position + exit_prefix.len()..])
                    .ok()
                    .and_then(|code| code.trim().parse::<i32>().ok())
                    .ok_or_else(malformed)?;
                let mut output = collecting.take().unwrap();
                if position > 0 {
                    output.extend_from_slice(&line[..position]);
                }
                fragments.push(FragmentOutput {
                    exit_code: code,
                    stdout: output,
                });
                continue;
            }
            if let Some(output) = collecting.as_mut() {
                output.extend_from_slice(line);
                output.push(b'\n');
            }
        }
    }
    if collecting.is_some() {
        return Err(malformed());
    }
    Ok(fragments)
}

#[derive(Debug, Serialize, Clone, PartialEq)]
pub struct Worktree {
    pub(crate) path: String,
    pub(crate) branch: String,
    pub(crate) head: String,
}

#[derive(Debug, Serialize, Clone, PartialEq)]
pub struct ChangedFile {
    pub(crate) path: String,
    pub(crate) status: String,
    pub(crate) untracked: bool,
}

#[derive(Debug, Serialize, Clone, PartialEq)]
pub struct CommitInfo {
    pub sha: String,
    pub subject: String,
    pub author: String,
    pub date: String,
    pub refs: Vec<String>,
    pub parents: Vec<String>,
    pub default_base_ancestor: bool,
}

#[derive(Debug, Serialize, Clone, PartialEq)]
pub struct CommitPage {
    pub commits: Vec<CommitInfo>,
    pub has_more: bool,
}

// One `for-each-ref` record over refs/heads. `upstream` is the configured
// upstream refname (None when the branch has none); `track` is the raw
// `%(upstream:track)` text, resolved into ahead/behind counts by the caller.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct BranchRecord {
    pub(crate) ref_name: String,
    pub(crate) head: String,
    pub(crate) commit_date: i64,
    pub(crate) author: String,
    pub(crate) subject: String,
    pub(crate) upstream: Option<String>,
    pub(crate) track: String,
}

// The project-page view of a branch: identity plus just enough history and
// sync state for the worktree table. ahead/behind are None when unknown (no
// upstream and no fallback base, or a gone upstream). merged is whether the
// default branch already contains the branch tip, false when no default
// branch could be resolved and never set on the default's own rows (the
// local branch and its remote-tracking twin), which it always contains.
#[derive(Debug, Serialize, Clone, PartialEq)]
pub struct BranchSummary {
    pub(crate) ref_name: String,
    pub(crate) head: String,
    pub(crate) author: String,
    pub(crate) subject: String,
    pub(crate) commit_date: i64,
    pub(crate) upstream: Option<String>,
    pub(crate) ahead: Option<u32>,
    pub(crate) behind: Option<u32>,
    pub(crate) merged: bool,
}

pub(crate) fn parse_untracked_paths(output: &[u8]) -> Result<Vec<String>, CommandError> {
    output
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
        .map(|path| {
            std::str::from_utf8(path).map(str::to_string).map_err(|_| {
                CommandError::new(
                    "git_output_malformed",
                    "Git returned invalid untracked path data.",
                )
            })
        })
        .collect()
}

// Counts `status --porcelain=v1 -z` entries. With --no-renames every entry is
// exactly one NUL-terminated field, so non-empty segments are the count.
pub(crate) fn parse_status_count(output: &[u8]) -> u32 {
    output
        .split(|byte| *byte == 0)
        .filter(|entry| !entry.is_empty())
        .count() as u32
}

pub(crate) fn parse_name_status(output: &[u8]) -> Result<Vec<ChangedFile>, CommandError> {
    let mut fields = output.split(|byte| *byte == 0);
    let mut files = Vec::new();
    while let Some(status) = fields.next() {
        if status.is_empty() {
            continue;
        }
        let status = std::str::from_utf8(status).map_err(|_| {
            CommandError::new("git_output_malformed", "Git returned invalid change data.")
        })?;
        let path = fields.next().ok_or_else(|| {
            CommandError::new(
                "git_output_malformed",
                "Git returned incomplete change data.",
            )
        })?;
        let path = std::str::from_utf8(path).map_err(|_| {
            CommandError::new("git_output_malformed", "Git returned invalid change data.")
        })?;
        let path = if status.starts_with('R') || status.starts_with('C') {
            let new_path = fields.next().ok_or_else(|| {
                CommandError::new(
                    "git_output_malformed",
                    "Git returned incomplete rename data.",
                )
            })?;
            std::str::from_utf8(new_path).map_err(|_| {
                CommandError::new("git_output_malformed", "Git returned invalid change data.")
            })?
        } else {
            path
        };
        files.push(ChangedFile {
            path: path.to_string(),
            status: status.to_string(),
            untracked: false,
        });
    }
    Ok(files)
}

pub(crate) fn parse_numstat(output: &[u8]) -> Result<(i64, i64, bool), CommandError> {
    let malformed = || {
        CommandError::new(
            "git_output_malformed",
            "Git returned malformed numstat data.",
        )
    };
    let mut fields = output.split(|byte| *byte == 0);
    let mut additions = 0;
    let mut deletions = 0;
    let mut binary = false;
    while let Some(record) = fields.next() {
        if record.is_empty() {
            continue;
        }
        let mut parts = record.splitn(3, |byte| *byte == b'\t');
        let added =
            std::str::from_utf8(parts.next().ok_or_else(malformed)?).map_err(|_| malformed())?;
        let deleted =
            std::str::from_utf8(parts.next().ok_or_else(malformed)?).map_err(|_| malformed())?;
        let path = parts.next().ok_or_else(malformed)?;
        let parse_count = |value: &str| {
            if value == "-" {
                Ok(None)
            } else {
                value.parse::<i64>().map(Some).map_err(|_| malformed())
            }
        };
        match (parse_count(added)?, parse_count(deleted)?) {
            (Some(added), Some(deleted)) => {
                additions += added;
                deletions += deleted;
            }
            _ => binary = true,
        }
        if path.is_empty() {
            let old_path = fields.next().ok_or_else(malformed)?;
            let new_path = fields.next().ok_or_else(malformed)?;
            if old_path.is_empty() || new_path.is_empty() {
                return Err(malformed());
            }
            std::str::from_utf8(old_path).map_err(|_| malformed())?;
            std::str::from_utf8(new_path).map_err(|_| malformed())?;
        } else {
            std::str::from_utf8(path).map_err(|_| malformed())?;
        }
    }
    Ok((additions, deletions, binary))
}

// `list_commits` log records: six NUL-separated single-line fields per
// newline-terminated record. Commit metadata cannot carry NUL bytes, and
// lossy UTF-8 decoding tolerates legacy non-UTF-8 commits.
pub(crate) fn parse_commits(output: &[u8]) -> Result<Vec<CommitInfo>, CommandError> {
    let malformed = || {
        CommandError::new(
            "git_output_malformed",
            "Git returned malformed commit data.",
        )
    };
    let text = String::from_utf8_lossy(output);
    let mut commits = Vec::new();
    for raw_line in text.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if line.is_empty() {
            continue;
        }
        let fields: Vec<&str> = line.split('\0').collect();
        if fields.len() != 6 || fields[0].is_empty() {
            return Err(malformed());
        }
        commits.push(CommitInfo {
            sha: fields[0].to_string(),
            subject: fields[1].to_string(),
            author: fields[2].to_string(),
            date: fields[3].to_string(),
            refs: if fields[4].is_empty() {
                Vec::new()
            } else {
                fields[4].split(", ").map(str::to_string).collect()
            },
            parents: fields[5].split_whitespace().map(str::to_string).collect(),
            default_base_ancestor: false,
        });
    }
    Ok(commits)
}

// `for-each-ref` records over refs/heads and refs/remotes: a fixed five-field
// prefix (refname, sha, committer date, author, subject) followed by upstream
// and track, all joined by \x1f, each record terminated by \x1e. Crafted
// commits can carry the separator bytes inside author or subject, so records
// with extra fields reassemble the subject from the record end; structurally
// truncated records are skipped rather than denying the whole inventory.
pub(crate) fn parse_branch_records(output: &[u8]) -> Result<Vec<BranchRecord>, CommandError> {
    let malformed = || {
        CommandError::new(
            "git_output_malformed",
            "Git returned malformed branch data.",
        )
    };
    let mut branches = Vec::new();
    for raw_record in output.split(|&byte| byte == 0x1e) {
        let record = raw_record.trim_ascii();
        if record.is_empty() {
            continue;
        }
        let fields: Vec<&[u8]> = record.split(|&byte| byte == 0x1f).collect();
        // A record separator inside commit metadata truncates both halves;
        // dropping those rows beats denying the whole inventory.
        if fields.len() < 7 {
            continue;
        }
        let ref_name = std::str::from_utf8(fields[0]).map_err(|_| malformed())?;
        if !ref_name.starts_with("refs/heads/") && !ref_name.starts_with("refs/remotes/") {
            return Err(malformed());
        }
        let head = std::str::from_utf8(fields[1]).map_err(|_| malformed())?;
        let commit_date = std::str::from_utf8(fields[2])
            .map_err(|_| malformed())?
            .parse::<i64>()
            .map_err(|_| malformed())?;
        let last = fields.len();
        let author = String::from_utf8_lossy(fields[3]).into_owned();
        let subject = fields[4..last - 2]
            .iter()
            .map(|part| String::from_utf8_lossy(part))
            .collect::<Vec<_>>()
            .join("\u{1f}");
        let upstream_raw = std::str::from_utf8(fields[last - 2]).map_err(|_| malformed())?;
        let track = std::str::from_utf8(fields[last - 1]).map_err(|_| malformed())?;
        branches.push(BranchRecord {
            ref_name: ref_name.to_string(),
            head: head.to_string(),
            commit_date,
            author,
            subject,
            upstream: if upstream_raw.is_empty() {
                None
            } else {
                Some(upstream_raw.to_string())
            },
            track: track.to_string(),
        });
    }
    Ok(branches)
}

fn decode_git_path(value: &str) -> Result<String, ()> {
    if !value.starts_with('"') {
        return Ok(value.to_string());
    }
    if !value.ends_with('"') || value.len() < 2 {
        return Err(());
    }
    let bytes = value.as_bytes();
    let mut decoded = Vec::new();
    let mut index = 1;
    while index < bytes.len() - 1 {
        if bytes[index] != b'\\' {
            decoded.push(bytes[index]);
            index += 1;
            continue;
        }
        index += 1;
        if index >= bytes.len() - 1 {
            return Err(());
        }
        match bytes[index] {
            b'a' => decoded.push(7),
            b'b' => decoded.push(8),
            b't' => decoded.push(9),
            b'n' => decoded.push(10),
            b'v' => decoded.push(11),
            b'f' => decoded.push(12),
            b'r' => decoded.push(13),
            b'"' => decoded.push(b'"'),
            b'\\' => decoded.push(b'\\'),
            digit @ b'0'..=b'7' => {
                let mut number = digit - b'0';
                for _ in 0..2 {
                    index += 1;
                    if index >= bytes.len() - 1 || !(b'0'..=b'7').contains(&bytes[index]) {
                        return Err(());
                    }
                    number = number * 8 + bytes[index] - b'0';
                }
                decoded.push(number);
            }
            _ => return Err(()),
        }
        index += 1;
    }
    String::from_utf8(decoded).map_err(|_| ())
}

pub(crate) fn parse_worktrees(output: &[u8]) -> Result<Vec<Worktree>, CommandError> {
    let text = std::str::from_utf8(output)
        .map_err(|_| CommandError::new("git_output_malformed", "Git returned invalid text."))?;
    let mut records = Vec::new();
    let mut current = Vec::new();
    for line in text.lines() {
        if line.is_empty() {
            if !current.is_empty() {
                records.push(std::mem::take(&mut current));
            }
        } else {
            current.push(line);
        }
    }
    if !current.is_empty() {
        records.push(current);
    }
    let mut worktrees = Vec::new();
    for record in records {
        if record.iter().any(|line| *line == "bare") {
            continue;
        }
        if !record
            .first()
            .is_some_and(|line| line.starts_with("worktree "))
        {
            return Err(CommandError::new(
                "git_output_malformed",
                "Git returned malformed worktree data.",
            ));
        }
        let mut path = None;
        let mut head = None;
        let mut branch = None;
        let mut detached = false;
        for line in record {
            if let Some(value) = line.strip_prefix("worktree ") {
                path = decode_git_path(value)
                    .ok()
                    .filter(|value| !value.is_empty());
            } else if let Some(value) = line.strip_prefix("HEAD ") {
                if value.is_empty() {
                    return Err(CommandError::new(
                        "git_output_malformed",
                        "Git returned an empty worktree HEAD.",
                    ));
                }
                head = Some(value.to_string());
            } else if let Some(value) = line.strip_prefix("branch ") {
                if value.is_empty() {
                    return Err(CommandError::new(
                        "git_output_malformed",
                        "Git returned an empty worktree branch.",
                    ));
                }
                branch = Some(value.to_string());
            } else if line == "detached" {
                detached = true;
            } else if line == "locked"
                || line.starts_with("locked ")
                || line.starts_with("prunable ")
                || line
                    .split_once(' ')
                    .is_some_and(|(key, value)| !key.is_empty() && !value.is_empty())
            {
                continue;
            } else {
                return Err(CommandError::new(
                    "git_output_malformed",
                    "Git returned malformed worktree data.",
                ));
            }
        }
        let path = path.ok_or_else(|| {
            CommandError::new(
                "git_output_malformed",
                "Git returned a worktree without a path.",
            )
        })?;
        let head = head.ok_or_else(|| {
            CommandError::new(
                "git_output_malformed",
                "Git returned a worktree without a HEAD.",
            )
        })?;
        let branch = if detached {
            "detached".into()
        } else {
            branch.ok_or_else(|| {
                CommandError::new(
                    "git_output_malformed",
                    "Git returned a worktree without a branch.",
                )
            })?
        };
        worktrees.push(Worktree { path, branch, head });
    }
    Ok(worktrees)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::remote::{frame_fragment, new_nonce};

    #[test]
    fn parses_porcelain_records() {
        let output = br#"worktree /tmp/main
HEAD abc123
branch refs/heads/main
locked reason
unknown value

worktree "/tmp/space\040name"
HEAD def456
detached
prunable stale

bare
"#;
        assert_eq!(
            parse_worktrees(output).unwrap(),
            vec![
                Worktree {
                    path: "/tmp/main".into(),
                    branch: "refs/heads/main".into(),
                    head: "abc123".into()
                },
                Worktree {
                    path: "/tmp/space name".into(),
                    branch: "detached".into(),
                    head: "def456".into()
                }
            ]
        );
    }
    #[test]
    fn rejects_incomplete_porcelain() {
        assert!(parse_worktrees(b"worktree /tmp/main\nbranch refs/heads/main\n").is_err());
    }
    #[test]
    fn parses_name_status_records_and_renames() {
        let output = b"A\0new.txt\0M\0changed.txt\0R100\0old.txt\0new.txt\0";
        let files = parse_name_status(output).unwrap();
        assert_eq!(files[0].path, "new.txt");
        assert_eq!(files[1].status, "M");
        assert_eq!(files[2].path, "new.txt");
        assert!(parse_name_status(b"A\0\xff\0").is_err());
    }
    #[test]
    fn parses_numstat_records_and_binary_rows() {
        let output = b"3\t2\tfile.txt\00\t0\t\0old.txt\0new.txt\0-\t-\timage.png\01\t0\t\0/dev/null\0new-file.txt\0";
        assert_eq!(parse_numstat(output).unwrap(), (4, 2, true));
        assert!(parse_numstat(b"3\t2\t\0old.txt\0").is_err());
    }
    #[test]
    fn parses_untracked_paths() {
        assert_eq!(
            parse_untracked_paths(b"a.txt\0dir/b.txt\0").unwrap(),
            ["a.txt", "dir/b.txt"]
        );
        assert!(parse_untracked_paths(b"a\0\xff\0").is_err());
    }

    #[test]
    fn parses_branch_records_with_edge_fields() {
        let record = |refname: &str, upstream: &str, track: &str| {
            format!(
                "{refname}\u{1f}{}\u{1f}1768176000\u{1f}A U Thor\u{1f}handles, commas, 100% signs and naïve 🌲 subjects\u{1f}{upstream}\u{1f}{track}\u{1e}\n",
                "a".repeat(40)
            )
        };
        let output = format!(
            "{}{}{}",
            record("refs/heads/main", "refs/remotes/origin/main", ""),
            record("refs/heads/feature", "", "[ahead 2, behind 1]"),
            record("refs/heads/gone-upstream", "refs/remotes/origin/gone", "[gone]"),
        );
        let branches = parse_branch_records(output.as_bytes()).unwrap();
        assert_eq!(branches.len(), 3);
        assert_eq!(branches[0].ref_name, "refs/heads/main");
        assert_eq!(branches[0].commit_date, 1768176000);
        assert_eq!(branches[0].subject, "handles, commas, 100% signs and naïve 🌲 subjects");
        assert_eq!(branches[0].upstream.as_deref(), Some("refs/remotes/origin/main"));
        assert_eq!(branches[1].upstream, None);
        assert_eq!(branches[1].track, "[ahead 2, behind 1]");
        assert_eq!(branches[2].track, "[gone]");

        assert!(parse_branch_records(b"").unwrap().is_empty());
        // Truncated records (separator bytes inside metadata) are skipped.
        let short_record = format!("refs/heads/main\u{1f}{}\u{1f}0\u{1f}a\u{1f}s\u{1e}\n", "a".repeat(40));
        assert!(parse_branch_records(short_record.as_bytes()).unwrap().is_empty());
        let not_a_branch = format!(
            "refs/tags/v1\u{1f}{}\u{1f}0\u{1f}a\u{1f}s\u{1f}\u{1f}\u{1e}\n",
            "a".repeat(40)
        );
        assert!(parse_branch_records(not_a_branch.as_bytes()).is_err());
        let bad_date = format!(
            "refs/heads/main\u{1f}{}\u{1f}not-a-date\u{1f}a\u{1f}s\u{1f}\u{1f}\u{1e}\n",
            "a".repeat(40)
        );
        assert!(parse_branch_records(bad_date.as_bytes()).is_err());
        // Separator bytes inside the subject reassemble into one record.
        let split_subject = format!(
            "refs/heads/main\u{1f}{}\u{1f}1768176000\u{1f}A\u{1f}broken\u{1f}subject\u{1f}refs/remotes/origin/main\u{1f}\u{1e}\n",
            "a".repeat(40)
        );
        let branches = parse_branch_records(split_subject.as_bytes()).unwrap();
        assert_eq!(branches.len(), 1);
        assert_eq!(branches[0].subject, "broken\u{1f}subject");
        assert_eq!(
            branches[0].upstream.as_deref(),
            Some("refs/remotes/origin/main")
        );
    }

    #[test]
    fn parse_branch_records_decodes_non_utf8_lossily() {
        let mut raw = Vec::new();
        raw.extend_from_slice(b"refs/heads/main\x1f");
        raw.extend_from_slice("a".repeat(40).as_bytes());
        raw.extend_from_slice(b"\x1f1768176000\x1fRen\xe9 \xff\x1fcaf\xe9 \xff\x1frefs/remotes/origin/main\x1f[ahead 1]\x1e\n");
        let branches = parse_branch_records(&raw).unwrap();
        assert_eq!(branches.len(), 1);
        assert_eq!(branches[0].ref_name, "refs/heads/main");
        assert_eq!(branches[0].author, "Ren\u{FFFD} \u{FFFD}");
        assert_eq!(branches[0].subject, "caf\u{FFFD} \u{FFFD}");
        assert_eq!(
            branches[0].upstream.as_deref(),
            Some("refs/remotes/origin/main")
        );
        assert_eq!(branches[0].track, "[ahead 1]");

        // Non-UTF-8 in machine-interpreted ref/head/date/upstream/track fields fails closed.
        let sha = "a".repeat(40);
        let bad_cases: &[Vec<u8>] = &[
            [
                b"refs/heads/bad\xff\x1f".as_slice(),
                sha.as_bytes(),
                b"\x1f1768176000\x1fA\x1fS\x1frefs/remotes/origin/main\x1f\x1e\n",
            ]
            .concat(),
            [
                b"refs/heads/main\x1f".as_slice(),
                sha.as_bytes(),
                b"\x1f1768176000\x1fA\x1fS\x1frefs/remotes/origin/bad\xff\x1f\x1e\n",
            ]
            .concat(),
            [
                b"refs/heads/main\x1f".as_slice(),
                b"bad\xffsha",
                b"\x1f1768176000\x1fA\x1fS\x1f\x1f\x1e\n",
            ]
            .concat(),
            [
                b"refs/heads/main\x1f".as_slice(),
                sha.as_bytes(),
                b"\x1f1768176000\x1fA\x1fS\x1f\x1f[bad\xff]\x1e\n",
            ]
            .concat(),
        ];
        for bad in bad_cases {
            let err = parse_branch_records(bad).unwrap_err();
            assert_eq!(err.code, "git_output_malformed", "bad={bad:?}");
        }
    }

    #[test]
    fn parses_commit_log_records_with_edge_subjects() {
        let record = |sha: &str, subject: &str, refs: &str, parents: &str| {
            format!("{sha}\0{subject}\0A U Thor\02026-01-02T03:04:05+00:00\0{refs}\0{parents}\n")
        };
        let output = format!(
            "{}{}{}",
            record(
                &"a".repeat(40),
                "handles\u{1f}control\u{1e}, commas, 100% signs and naïve 🌲 subjects",
                "refs/heads/main, refs/remotes/origin/main",
                "",
            ),
            record(&"b".repeat(40), "merge commit", "", "1111111 2222222 3333333"),
            record(&"c".repeat(40), "tagged root", "refs/tags/v1", ""),
        );
        let commits = parse_commits(output.as_bytes()).unwrap();
        assert_eq!(commits.len(), 3);
        assert_eq!(
            commits[0].subject,
            "handles\u{1f}control\u{1e}, commas, 100% signs and naïve 🌲 subjects"
        );
        assert_eq!(
            commits[0].refs,
            ["refs/heads/main", "refs/remotes/origin/main"]
        );
        assert!(commits[0].parents.is_empty());
        assert!(!commits[0].default_base_ancestor);
        assert_eq!(commits[1].parents, ["1111111", "2222222", "3333333"]);
        assert!(commits[1].refs.is_empty());
        assert_eq!(commits[2].refs, ["refs/tags/v1"]);
        assert!(commits[2].parents.is_empty());

        // CRLF line endings and non-UTF-8 bytes decode lossily without error.
        let mut raw = Vec::new();
        raw.extend_from_slice("d".repeat(40).as_bytes());
        raw.extend_from_slice(b"\0caf\xe9 \xff\0Ren\xe9\x002026-01-02T03:04:05+00:00\0\0\r\n");
        let lossy = parse_commits(&raw).unwrap();
        assert_eq!(lossy.len(), 1);
        assert_eq!(lossy[0].subject, "caf\u{FFFD} \u{FFFD}");
        assert_eq!(lossy[0].author, "Ren\u{FFFD}");

        assert!(parse_commits(b"").unwrap().is_empty());
        assert!(parse_commits(b"\n").unwrap().is_empty());
        assert!(parse_commits(b"\r\n").unwrap().is_empty());
        let short_record = format!("{}\0subject\n", "b".repeat(40));
        assert!(parse_commits(short_record.as_bytes()).is_err());
        let extra_record = format!(
            "{}\0sub\0ject\0author\0date\0refs\0parents\n",
            "c".repeat(40)
        );
        assert!(parse_commits(extra_record.as_bytes()).is_err());
        let empty_sha = b"\0subject\0author\0date\0\0\n";
        assert!(parse_commits(empty_sha).is_err());
        let no_fields = b"garbage-without-separators";
        assert!(parse_commits(no_fields).is_err());
    }

    #[test]
    fn framed_fragments_round_trip_with_exit_codes() {
        let nonce = new_nonce().unwrap();
        let sentinel = format!("WTV-{nonce}");
        let first = frame_fragment(&nonce, "echo one");
        let second = frame_fragment(&nonce, "echo two; exit 3");
        // The frame wraps the fragment in a subshell so its own `exit`
        // cannot end the batch, and the closing echo rides on $?.
        assert_eq!(
            first,
            format!("echo {sentinel}-begin\n( echo one )\necho {sentinel}-exit-$?")
        );
        assert_eq!(
            second,
            format!("echo {sentinel}-begin\n( echo two; exit 3 )\necho {sentinel}-exit-$?")
        );
        // What the host shell prints for the two-frame batch: sentinel
        // lines from the echoes, fragment output between them, and each
        // fragment's exit code on its closing line.
        let simulated = format!(
            "{sentinel}-begin\none\n{sentinel}-exit-0\n\
             {sentinel}-begin\ntwo\n{sentinel}-exit-3\n"
        );
        let fragments = parse_framed_output(&nonce, simulated.as_bytes()).unwrap();
        assert_eq!(fragments.len(), 2);
        assert_eq!(fragments[0].exit_code, 0);
        assert_eq!(String::from_utf8_lossy(&fragments[0].stdout).trim(), "one");
        assert_eq!(fragments[1].exit_code, 3);
        assert_eq!(String::from_utf8_lossy(&fragments[1].stdout).trim(), "two");
    }

    #[test]
    fn framing_ignores_banner_bytes_and_refuses_truncation() {
        let nonce = new_nonce().unwrap();
        let sentinel = format!("WTV-{nonce}");
        // Login banners and other leading bytes are ignored.
        let simulated =
            format!("Welcome to the host.\n{sentinel}-begin\nabc123\n{sentinel}-exit-0\n");
        let fragments = parse_framed_output(&nonce, simulated.as_bytes()).unwrap();
        assert_eq!(fragments.len(), 1);
        assert_eq!(fragments[0].exit_code, 0);
        assert_eq!(String::from_utf8_lossy(&fragments[0].stdout).trim(), "abc123");

        // A missing closing sentinel is truncation, never a silent partial.
        let truncated = format!("{sentinel}-begin\nabc123\n");
        assert_eq!(
            parse_framed_output(&nonce, truncated.as_bytes())
                .unwrap_err()
                .code,
            "remote_framing"
        );
        // Command text is not output: only the host's echo lines carry the
        // markers, so the raw frame yields no fragments when parsed.
        let framed = frame_fragment(&nonce, "git rev-parse HEAD");
        assert!(parse_framed_output(&nonce, framed.as_bytes())
            .unwrap()
            .is_empty());
    }

    #[test]
    fn framing_splits_exit_markers_glued_onto_nul_output() {
        let nonce = new_nonce().unwrap();
        let sentinel = format!("WTV-{nonce}");
        // NUL-terminated git output (-z) carries no trailing newline, so the
        // exit echo glues onto the last output line; the split keeps the
        // fragment's bytes exact, trailing NUL included.
        let simulated = format!("{sentinel}-begin\nM\0file.rs\0{sentinel}-exit-0\n");
        let fragments = parse_framed_output(&nonce, simulated.as_bytes()).unwrap();
        assert_eq!(fragments.len(), 1);
        assert_eq!(fragments[0].exit_code, 0);
        assert_eq!(fragments[0].stdout, b"M\0file.rs\0");
    }
}
