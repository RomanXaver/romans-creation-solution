use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use uuid::Uuid;

use super::thread::ThreadRecord;
use crate::store;

const CLAUDE_AGENT: &str = "claude";

pub fn save_thread(dir: &Path, record: &ThreadRecord) -> Result<()> {
    store::write_json(&thread_file(dir, record), record)
}

pub fn load_threads(dir: &Path) -> Result<Vec<ThreadRecord>> {
    let Some(entries) = store::read_dir_optional(dir)? else {
        return Ok(Vec::new());
    };
    let mut records = Vec::new();
    for entry in entries {
        let path = entry?.path();
        if path.extension().is_none_or(|extension| extension != "json") {
            continue;
        }
        let mut record = match load_thread(&path) {
            Ok(Some(record)) => record,
            Ok(None) => continue,
            Err(error) => {
                log::warn!("skipping a saved thread: {error:#}");
                continue;
            }
        };
        if record.is_busy() {
            record.interrupt();
        }
        records.push(record);
    }
    Ok(records)
}

pub fn delete_thread(
    threads_dir: &Path,
    claude_projects_dir: &Path,
    record: &ThreadRecord,
) -> Result<()> {
    if let Some(session) = claude_session(record) {
        delete_claude_session(claude_projects_dir, &session)?;
    }
    store::remove_if_present(&thread_file(threads_dir, record))
}

fn thread_file(threads_dir: &Path, record: &ThreadRecord) -> PathBuf {
    threads_dir.join(format!("{}.json", record.id.0))
}

fn claude_session(record: &ThreadRecord) -> Option<String> {
    if record.agent != CLAUDE_AGENT {
        return None;
    }
    let session_id = record.session_id.as_deref()?;
    match Uuid::try_parse(session_id) {
        Ok(session) => Some(session.hyphenated().to_string()),
        Err(error) => {
            log::warn!("not deleting the Claude session {session_id:?}: {error}");
            None
        }
    }
}

fn delete_claude_session(projects_dir: &Path, session: &str) -> Result<()> {
    let Some(projects) = store::read_dir_optional(projects_dir)? else {
        return Ok(());
    };
    for project in projects {
        let project = project.with_context(|| format!("read {}", projects_dir.display()))?;
        if !project.file_type()?.is_dir() {
            continue;
        }
        let folder = project.path();
        store::remove_if_present(&folder.join(format!("{session}.jsonl")))?;
        remove_dir_if_present(&folder.join(session))?;
    }
    Ok(())
}

fn remove_dir_if_present(path: &Path) -> Result<()> {
    match std::fs::remove_dir_all(path) {
        Err(error) if error.kind() != ErrorKind::NotFound => {
            Err(error).with_context(|| format!("delete {}", path.display()))
        }
        _ => Ok(()),
    }
}

fn load_thread(path: &Path) -> Result<Option<ThreadRecord>> {
    let Some(text) = store::read_optional(path)? else {
        return Ok(None);
    };
    let record =
        serde_json::from_str(&text).with_context(|| format!("parse {}", path.display()))?;
    Ok(Some(record))
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_client_protocol::v1::schema as acp;

    use crate::agents::thread::{Chunk, Entry, ThreadStatus, ToolStatus};
    use crate::model::TaskId;

    fn record(status: ThreadStatus) -> ThreadRecord {
        let mut record =
            ThreadRecord::new(TaskId::new(), "claude".to_string(), "Claude".to_string());
        record.session_id = Some("s1".to_string());
        record.entries = vec![
            Entry::User {
                text: "hi".to_string(),
            },
            Entry::Assistant {
                chunks: vec![Chunk::Message("hello".to_string())],
            },
        ];
        record.status = status;
        record
    }

    #[test]
    fn saved_threads_load_back_equal() {
        let dir = tempfile::tempdir().unwrap();
        let threads = dir.path().join("threads");
        let done = record(ThreadStatus::Done);
        let failed = record(ThreadStatus::Failed("boom".to_string()));

        save_thread(&threads, &done).unwrap();
        save_thread(&threads, &failed).unwrap();
        let mut loaded = load_threads(&threads).unwrap();
        loaded.sort_by_key(|record| record.id == failed.id);

        assert_eq!(loaded, vec![done.clone(), failed]);
        let file = threads.join(format!("{}.json", done.id.0));
        assert!(file.exists());
        assert_eq!(std::fs::read_dir(&threads).unwrap().count(), 2);
    }

    #[test]
    fn transient_statuses_become_idle_on_load() {
        let dir = tempfile::tempdir().unwrap();
        for status in [
            ThreadStatus::Working,
            ThreadStatus::Queued,
            ThreadStatus::WaitingForInput,
        ] {
            save_thread(dir.path(), &record(status)).unwrap();
        }

        let loaded = load_threads(dir.path()).unwrap();

        assert_eq!(loaded.len(), 3);
        assert!(
            loaded
                .iter()
                .all(|record| record.status == ThreadStatus::Idle)
        );
    }

    #[test]
    fn a_loaded_thread_has_no_open_permission_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let mut waiting = record(ThreadStatus::Working);
        waiting.request_permission(
            acp::ToolCallUpdate::new("t1", acp::ToolCallUpdateFields::new()),
            vec![acp::PermissionOption::new(
                "allow",
                "Allow",
                acp::PermissionOptionKind::AllowOnce,
            )],
        );
        save_thread(dir.path(), &waiting).unwrap();

        let loaded = load_threads(dir.path()).unwrap();

        let call = loaded[0].tool_call("t1").unwrap();
        assert_eq!(call.permission, None);
        assert_eq!(call.status, ToolStatus::Canceled);
    }

    #[test]
    fn a_corrupt_file_is_skipped_and_the_rest_load() {
        let dir = tempfile::tempdir().unwrap();
        let good = record(ThreadStatus::Done);
        save_thread(dir.path(), &good).unwrap();
        std::fs::write(dir.path().join("broken.json"), "{ not json").unwrap();

        let loaded = load_threads(dir.path()).unwrap();

        assert_eq!(loaded, vec![good]);
    }

    #[test]
    fn a_deleted_thread_is_not_loaded_again() {
        let dir = tempfile::tempdir().unwrap();
        let threads = dir.path().join("threads");
        let (deleted, kept) = (record(ThreadStatus::Done), record(ThreadStatus::Done));
        save_thread(&threads, &deleted).unwrap();
        save_thread(&threads, &kept).unwrap();

        delete_thread(&threads, &dir.path().join("projects"), &deleted).unwrap();

        assert_eq!(load_threads(&threads).unwrap(), vec![kept]);
        assert!(!threads.join(format!("{}.json", deleted.id.0)).exists());
    }

    #[test]
    fn deleting_a_thread_whose_file_is_already_gone_succeeds() {
        let dir = tempfile::tempdir().unwrap();

        let result = delete_thread(
            &dir.path().join("threads"),
            &dir.path().join("projects"),
            &record(ThreadStatus::Done),
        );

        assert!(result.is_ok());
    }

    const SESSION: &str = "6f1c2a4e-8b3d-4c5e-9f7a-1b2c3d4e5f60";
    const OTHER_SESSION: &str = "0a9b8c7d-6e5f-4a3b-8c1d-2e3f4a5b6c7d";

    fn fake_claude_projects(root: &Path) -> PathBuf {
        let projects = root.join("projects");
        for project in ["-Users-me-repo", "-Users-me-other"] {
            let folder = projects.join(project);
            for session in [SESSION, OTHER_SESSION] {
                std::fs::create_dir_all(folder.join(session).join("subagents")).unwrap();
                std::fs::write(folder.join(session).join("subagents").join("a.jsonl"), "{}")
                    .unwrap();
                std::fs::write(folder.join(format!("{session}.jsonl")), "{}").unwrap();
            }
        }
        projects
    }

    fn session_files(projects: &Path) -> Vec<PathBuf> {
        let mut files: Vec<PathBuf> = std::fs::read_dir(projects)
            .unwrap()
            .flat_map(|project| std::fs::read_dir(project.unwrap().path()).unwrap())
            .map(|entry| entry.unwrap().path())
            .collect();
        files.sort();
        files
    }

    fn claude_record(session_id: Option<&str>) -> ThreadRecord {
        let mut record = record(ThreadStatus::Done);
        record.session_id = session_id.map(str::to_string);
        record
    }

    #[test]
    fn deleting_a_claude_thread_removes_its_session_log_and_keeps_other_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let projects = fake_claude_projects(dir.path());

        delete_thread(
            &dir.path().join("threads"),
            &projects,
            &claude_record(Some(SESSION)),
        )
        .unwrap();

        let left = session_files(&projects);
        assert_eq!(left.len(), 4);
        assert!(
            left.iter()
                .all(|path| path.to_string_lossy().contains(OTHER_SESSION))
        );
    }

    #[test]
    fn only_a_claude_thread_with_a_session_id_touches_claude_files() {
        let dir = tempfile::tempdir().unwrap();
        let projects = fake_claude_projects(dir.path());
        let before = session_files(&projects);
        let mut other_agent = claude_record(Some(SESSION));
        other_agent.agent = "pi".to_string();

        for record in [claude_record(None), claude_record(Some("..")), other_agent] {
            delete_thread(&dir.path().join("threads"), &projects, &record).unwrap();
        }

        assert_eq!(session_files(&projects), before);
    }

    #[test]
    fn a_missing_folder_has_no_threads() {
        let dir = tempfile::tempdir().unwrap();

        assert!(load_threads(&dir.path().join("none")).unwrap().is_empty());
    }
}
