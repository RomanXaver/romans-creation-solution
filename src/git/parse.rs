#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileStatus {
    pub path: String,
    pub orig_path: Option<String>,
    pub staged: Change,
    pub unstaged: Change,
}

impl FileStatus {
    pub fn is_conflicted(&self) -> bool {
        self.staged == Change::Conflicted || self.unstaged == Change::Conflicted
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    None,
    Modified,
    Added,
    Deleted,
    Renamed,
    Copied,
    TypeChanged,
    Untracked,
    Conflicted,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Branch {
    pub name: String,
    pub current: bool,
    pub upstream: Option<String>,
    pub ahead: usize,
    pub behind: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Commit {
    pub hash: String,
    pub short: String,
    pub author: String,
    pub time: u64,
    pub subject: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stash {
    pub index: usize,
    pub message: String,
}

fn change(code: u8) -> Change {
    match code {
        b'M' => Change::Modified,
        b'A' => Change::Added,
        b'D' => Change::Deleted,
        b'R' => Change::Renamed,
        b'C' => Change::Copied,
        b'T' => Change::TypeChanged,
        b'U' => Change::Conflicted,
        _ => Change::None,
    }
}

fn tracked(xy: &str, path: &str, orig_path: Option<String>) -> FileStatus {
    let xy = xy.as_bytes();
    FileStatus {
        path: path.to_string(),
        orig_path,
        staged: change(xy[0]),
        unstaged: change(xy[1]),
    }
}

pub fn parse_status(porcelain_v2_z: &[u8]) -> Vec<FileStatus> {
    let text = String::from_utf8_lossy(porcelain_v2_z);
    let mut entries = text.split('\0').filter(|entry| !entry.is_empty());
    let mut files = Vec::new();
    while let Some(entry) = entries.next() {
        let fields: Vec<&str> = entry.splitn(11, ' ').collect();
        match fields[0] {
            "1" if fields.len() >= 9 => {
                let path = entry.splitn(9, ' ').nth(8).unwrap_or_default();
                files.push(tracked(fields[1], path, None));
            }
            "2" if fields.len() >= 10 => {
                let path = entry.splitn(10, ' ').nth(9).unwrap_or_default();
                let orig = entries.next().map(str::to_string);
                files.push(tracked(fields[1], path, orig));
            }
            "u" if fields.len() >= 11 => files.push(FileStatus {
                path: fields[10].to_string(),
                orig_path: None,
                staged: Change::Conflicted,
                unstaged: Change::Conflicted,
            }),
            "?" => files.push(FileStatus {
                path: entry[2..].to_string(),
                orig_path: None,
                staged: Change::None,
                unstaged: Change::Untracked,
            }),
            _ => {}
        }
    }
    files
}

pub fn parse_branches(out: &str) -> Vec<Branch> {
    out.lines()
        .filter_map(|line| {
            let mut fields = line.split('\x1f');
            let head = fields.next()?;
            let name = fields.next()?;
            let upstream = fields.next().filter(|upstream| !upstream.is_empty());
            let (ahead, behind) = parse_track(fields.next().unwrap_or_default());
            Some(Branch {
                name: name.to_string(),
                current: head == "*",
                upstream: upstream.map(str::to_string),
                ahead,
                behind,
            })
        })
        .collect()
}

fn parse_track(track: &str) -> (usize, usize) {
    let mut ahead = 0;
    let mut behind = 0;
    for part in track.split(", ") {
        match part.split_once(' ') {
            Some(("ahead", count)) => ahead = count.parse().unwrap_or_default(),
            Some(("behind", count)) => behind = count.parse().unwrap_or_default(),
            _ => {}
        }
    }
    (ahead, behind)
}

pub fn parse_log(out: &str) -> Vec<Commit> {
    out.split('\x1e')
        .map(|record| record.trim_start_matches('\n'))
        .filter_map(|record| {
            let fields: Vec<&str> = record.splitn(5, '\x1f').collect();
            let [hash, short, author, time, subject] = fields[..] else {
                return None;
            };
            Some(Commit {
                hash: hash.to_string(),
                short: short.to_string(),
                author: author.to_string(),
                time: time.parse().unwrap_or_default(),
                subject: subject.to_string(),
            })
        })
        .collect()
}

pub fn parse_stashes(out: &str) -> Vec<Stash> {
    out.lines()
        .filter_map(|line| {
            let (name, message) = line.split_once('\x1f')?;
            let index = name
                .strip_prefix("stash@{")?
                .strip_suffix('}')?
                .parse()
                .ok()?;
            Some(Stash {
                index,
                message: message.to_string(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(path: &str, staged: Change, unstaged: Change) -> FileStatus {
        FileStatus {
            path: path.to_string(),
            orig_path: None,
            staged,
            unstaged,
        }
    }

    #[test]
    fn parses_status_entries_of_every_kind() {
        let zero = "0".repeat(40);
        let out = [
            format!("1 .M N... 100644 100644 100644 {zero} {zero} modified.rs"),
            format!("1 A. N... 000000 100644 100644 {zero} {zero} staged file.rs"),
            format!("2 R. N... 100644 100644 100644 {zero} {zero} R100 new.rs"),
            "old.rs".to_string(),
            format!("u UU N... 100644 100644 100644 100644 {zero} {zero} {zero} both.rs"),
            "? untracked.rs".to_string(),
            "! ignored.rs".to_string(),
            "1 .A N... 000000 000000 100644 0 0 intent.rs".to_string(),
        ]
        .join("\0")
            + "\0";

        let files = parse_status(out.as_bytes());

        assert_eq!(
            files,
            vec![
                status("modified.rs", Change::None, Change::Modified),
                status("staged file.rs", Change::Added, Change::None),
                FileStatus {
                    orig_path: Some("old.rs".to_string()),
                    ..status("new.rs", Change::Renamed, Change::None)
                },
                status("both.rs", Change::Conflicted, Change::Conflicted),
                status("untracked.rs", Change::None, Change::Untracked),
                status("intent.rs", Change::None, Change::Added),
            ]
        );
    }

    #[test]
    fn parses_branches_with_current_upstream_and_tracking() {
        let out = "*\x1fmain\x1forigin/main\x1fahead 1, behind 2\n \x1ffeat/x\x1f\x1f\n \x1fold\x1forigin/old\x1fgone\n";

        assert_eq!(
            parse_branches(out),
            vec![
                Branch {
                    name: "main".to_string(),
                    current: true,
                    upstream: Some("origin/main".to_string()),
                    ahead: 1,
                    behind: 2,
                },
                Branch {
                    name: "feat/x".to_string(),
                    current: false,
                    upstream: None,
                    ahead: 0,
                    behind: 0,
                },
                Branch {
                    name: "old".to_string(),
                    current: false,
                    upstream: Some("origin/old".to_string()),
                    ahead: 0,
                    behind: 0,
                },
            ]
        );
    }

    #[test]
    fn parses_tracking_with_only_ahead_or_only_behind() {
        assert_eq!(parse_track("ahead 3"), (3, 0));
        assert_eq!(parse_track("behind 4"), (0, 4));
        assert_eq!(parse_track(""), (0, 0));
    }

    #[test]
    fn parses_log_records() {
        let out = "abc123\x1fabc\x1fAda\x1f1700000000\x1fFix: a | b\x1e\ndef456\x1fdef\x1fBob\x1f1600000000\x1f\x1e\n";

        assert_eq!(
            parse_log(out),
            vec![
                Commit {
                    hash: "abc123".to_string(),
                    short: "abc".to_string(),
                    author: "Ada".to_string(),
                    time: 1_700_000_000,
                    subject: "Fix: a | b".to_string(),
                },
                Commit {
                    hash: "def456".to_string(),
                    short: "def".to_string(),
                    author: "Bob".to_string(),
                    time: 1_600_000_000,
                    subject: String::new(),
                },
            ]
        );
    }

    #[test]
    fn parses_stash_list() {
        let out = "stash@{0}\x1fOn main: wip\nstash@{1}\x1fWIP on main: abc subject\n";

        assert_eq!(
            parse_stashes(out),
            vec![
                Stash {
                    index: 0,
                    message: "On main: wip".to_string(),
                },
                Stash {
                    index: 1,
                    message: "WIP on main: abc subject".to_string(),
                },
            ]
        );
    }

    #[test]
    fn a_file_is_conflicted_when_either_side_is_conflicted() {
        assert!(status("f", Change::Conflicted, Change::None).is_conflicted());
        assert!(status("f", Change::None, Change::Conflicted).is_conflicted());
        assert!(!status("f", Change::Modified, Change::Untracked).is_conflicted());
    }
}
