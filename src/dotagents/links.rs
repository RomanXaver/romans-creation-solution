use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::paths::links_file_in;
use crate::store::read_optional;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    pub source: PathBuf,
    pub target: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkState {
    Ok,
    Missing,
    WrongTarget(PathBuf),
    NotALink,
}

#[derive(Deserialize)]
struct LinksFile {
    #[serde(default)]
    link: Vec<LinkEntry>,
}

#[derive(Deserialize)]
struct LinkEntry {
    source: PathBuf,
    target: String,
}

pub fn load_links(agents_dir: &Path, home: &Path) -> Result<Vec<Link>> {
    let path = links_file_in(agents_dir);
    let Some(text) = read_optional(&path)? else {
        return Ok(Vec::new());
    };
    let file: LinksFile =
        toml::from_str(&text).with_context(|| format!("parse {}", path.display()))?;
    file.link
        .into_iter()
        .map(|entry| link_from_entry(entry, agents_dir, home))
        .collect()
}

fn link_from_entry(entry: LinkEntry, agents_dir: &Path, home: &Path) -> Result<Link> {
    let name = format!(
        "link source = \"{}\", target = \"{}\"",
        entry.source.display(),
        entry.target
    );
    let leaves_agents_dir = entry
        .source
        .components()
        .any(|part| !matches!(part, Component::Normal(_) | Component::CurDir));
    if leaves_agents_dir {
        bail!("{name}: source must be a path inside the agents folder");
    }
    let target = expand_home(&entry.target, home);
    if !target.is_absolute() || target == home || target == Path::new("/") {
        bail!("{name}: target must be an absolute path other than ~ and /");
    }
    Ok(Link {
        source: agents_dir.join(entry.source),
        target,
    })
}

fn expand_home(path: &str, home: &Path) -> PathBuf {
    if path == "~" {
        return home.to_path_buf();
    }
    path.strip_prefix("~/")
        .map_or_else(|| PathBuf::from(path), |rest| home.join(rest))
}

pub fn check_link(link: &Link) -> LinkState {
    match std::fs::read_link(&link.target) {
        Ok(actual) if actual == link.source => LinkState::Ok,
        Ok(actual) => LinkState::WrongTarget(actual),
        Err(_) if link.target.symlink_metadata().is_ok() => LinkState::NotALink,
        Err(_) => LinkState::Missing,
    }
}

pub fn fix_link(link: &Link) -> Result<()> {
    if link.source.symlink_metadata().is_err() {
        bail!("source {} does not exist", link.source.display());
    }
    let target = &link.target;
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    if let Ok(metadata) = target.symlink_metadata() {
        let removed = if metadata.is_dir() {
            std::fs::remove_dir_all(target)
        } else {
            std::fs::remove_file(target)
        };
        removed.with_context(|| format!("remove {}", target.display()))?;
    }
    std::os::unix::fs::symlink(&link.source, target)
        .with_context(|| format!("link {} to {}", target.display(), link.source.display()))
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    struct Fixture {
        _tmp: tempfile::TempDir,
        link: Link,
    }

    fn fixture() -> Fixture {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let source = base.join("agents/AGENTS.md");
        std::fs::create_dir_all(source.parent().unwrap()).unwrap();
        std::fs::write(&source, "rules").unwrap();
        Fixture {
            _tmp: tmp,
            link: Link {
                source,
                target: base.join("home/.claude/CLAUDE.md"),
            },
        }
    }

    fn make_parent(path: &Path) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn links_load_with_sources_in_agents_dir_and_home_expanded() {
        let tmp = tempfile::tempdir().unwrap();
        let agents = tmp.path().join("agents");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&agents).unwrap();
        std::fs::write(
            links_file_in(&agents),
            "[[link]]\nsource = \"AGENTS.md\"\ntarget = \"~/.claude/CLAUDE.md\"\n\n\
             [[link]]\nsource = \"skills\"\ntarget = \"/opt/skills\"\n",
        )
        .unwrap();

        let links = load_links(&agents, &home).unwrap();

        assert_eq!(
            links,
            [
                Link {
                    source: agents.join("AGENTS.md"),
                    target: home.join(".claude/CLAUDE.md"),
                },
                Link {
                    source: agents.join("skills"),
                    target: PathBuf::from("/opt/skills"),
                },
            ]
        );
    }

    fn load_single(source: &str, target: &str) -> Result<Vec<Link>> {
        let tmp = tempfile::tempdir().unwrap();
        let agents = tmp.path().join("agents");
        std::fs::create_dir_all(&agents).unwrap();
        std::fs::write(
            links_file_in(&agents),
            format!("[[link]]\nsource = \"{source}\"\ntarget = \"{target}\"\n"),
        )
        .unwrap();
        load_links(&agents, Path::new("/home/me"))
    }

    #[test]
    fn a_relative_target_is_rejected_naming_the_entry() {
        let error = load_single("AGENTS.md", "relative/CLAUDE.md").unwrap_err();

        assert!(error.to_string().contains("relative/CLAUDE.md"), "{error}");
    }

    #[test]
    fn a_target_equal_to_home_is_rejected() {
        let error = load_single("AGENTS.md", "~").unwrap_err();

        assert!(error.to_string().contains('~'), "{error}");
    }

    #[test]
    fn a_target_equal_to_root_is_rejected() {
        let error = load_single("AGENTS.md", "/").unwrap_err();

        assert!(error.to_string().contains("AGENTS.md"), "{error}");
    }

    #[test]
    fn an_absolute_source_is_rejected() {
        let error = load_single("/etc/passwd", "~/.claude/CLAUDE.md").unwrap_err();

        assert!(error.to_string().contains("/etc/passwd"), "{error}");
    }

    #[test]
    fn a_source_leaving_the_agents_dir_is_rejected() {
        let error = load_single("../secrets", "~/.claude/CLAUDE.md").unwrap_err();

        assert!(error.to_string().contains("../secrets"), "{error}");
    }

    #[test]
    fn fix_with_a_missing_source_fails_and_keeps_the_target_folder() {
        let f = fixture();
        std::fs::remove_file(&f.link.source).unwrap();
        std::fs::create_dir_all(&f.link.target).unwrap();
        std::fs::write(f.link.target.join("inner"), "keep").unwrap();

        assert!(fix_link(&f.link).is_err());
        assert_eq!(
            std::fs::read_to_string(f.link.target.join("inner")).unwrap(),
            "keep"
        );
    }

    #[test]
    fn a_missing_links_file_loads_no_links() {
        let tmp = tempfile::tempdir().unwrap();

        assert!(load_links(tmp.path(), tmp.path()).unwrap().is_empty());
    }

    #[test]
    fn a_symlink_to_the_source_is_ok() {
        let f = fixture();
        make_parent(&f.link.target);
        symlink(&f.link.source, &f.link.target).unwrap();

        assert_eq!(check_link(&f.link), LinkState::Ok);
    }

    #[test]
    fn a_missing_target_is_missing() {
        let f = fixture();

        assert_eq!(check_link(&f.link), LinkState::Missing);
    }

    #[test]
    fn a_symlink_elsewhere_reports_where_it_points() {
        let f = fixture();
        make_parent(&f.link.target);
        symlink("/elsewhere", &f.link.target).unwrap();

        assert_eq!(
            check_link(&f.link),
            LinkState::WrongTarget(PathBuf::from("/elsewhere"))
        );
    }

    #[test]
    fn a_real_file_or_folder_is_not_a_link() {
        let f = fixture();
        make_parent(&f.link.target);
        std::fs::write(&f.link.target, "copy").unwrap();
        assert_eq!(check_link(&f.link), LinkState::NotALink);

        std::fs::remove_file(&f.link.target).unwrap();
        std::fs::create_dir(&f.link.target).unwrap();
        assert_eq!(check_link(&f.link), LinkState::NotALink);
    }

    #[test]
    fn fix_creates_missing_parent_folders_and_the_link() {
        let f = fixture();

        fix_link(&f.link).unwrap();

        assert_eq!(check_link(&f.link), LinkState::Ok);
    }

    #[test]
    fn fix_replaces_a_file_a_folder_and_a_wrong_link() {
        let f = fixture();
        make_parent(&f.link.target);
        std::fs::write(&f.link.target, "copy").unwrap();
        fix_link(&f.link).unwrap();
        assert_eq!(check_link(&f.link), LinkState::Ok);

        std::fs::remove_file(&f.link.target).unwrap();
        std::fs::create_dir(&f.link.target).unwrap();
        std::fs::write(f.link.target.join("inner"), "x").unwrap();
        fix_link(&f.link).unwrap();
        assert_eq!(check_link(&f.link), LinkState::Ok);

        std::fs::remove_file(&f.link.target).unwrap();
        symlink("/elsewhere", &f.link.target).unwrap();
        fix_link(&f.link).unwrap();
        assert_eq!(check_link(&f.link), LinkState::Ok);
    }
}
