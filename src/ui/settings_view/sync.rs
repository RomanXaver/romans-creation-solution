use std::path::PathBuf;
use std::time::SystemTime;

use gpui_kit::component::WindowExt as _;
use gpui_kit::component::notification::Notification;
use gpui_kit::{AppContext as _, Context, Window};

use super::SettingsView;
use crate::dotagents::{SyncReport, sync};
use crate::paths;
use crate::ui::dialogs::open_confirm_dialog;
use crate::ui::notify_error;

pub(super) fn sync_text(report: &SyncReport) -> String {
    let committed = if report.committed {
        "committed"
    } else {
        "nothing to commit"
    };
    let pushed = if report.pushed {
        "pushed"
    } else {
        "nothing to push"
    };
    format!(
        "Synced .agents: pulled {}, {committed}, {pushed}",
        report.pulled
    )
}

pub(super) struct ConfigStamps(Vec<(PathBuf, Option<SystemTime>)>);

impl ConfigStamps {
    pub(super) fn take(files: &[PathBuf]) -> Self {
        Self(
            files
                .iter()
                .map(|file| {
                    let modified = std::fs::metadata(file).and_then(|meta| meta.modified());
                    (file.clone(), modified.ok())
                })
                .collect(),
        )
    }

    pub(super) fn changed_since(&self, earlier: &Self) -> Vec<String> {
        self.0
            .iter()
            .zip(&earlier.0)
            .filter(|((_, now), (_, before))| now != before)
            .filter_map(|((file, _), _)| file.file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .collect()
    }
}

pub(super) fn restart_notice(changed: &[String]) -> Option<String> {
    if changed.is_empty() {
        return None;
    }
    Some(format!(
        "Restart rcs to use the new {}",
        changed.join(" and ")
    ))
}

impl SettingsView {
    pub(super) fn confirm_sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.syncing {
            return;
        }
        let view = cx.entity();
        open_confirm_dialog(
            "Sync .agents?".into(),
            "Pull ~/.agents, commit memory/ and push.",
            "Sync",
            window,
            cx,
            move |window, cx| view.update(cx, |this, cx| this.run_sync(window, cx)),
        );
    }

    fn run_sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.syncing = true;
        cx.notify();
        let agents_dir = self.agents_dir.clone();
        let configs = [paths::workflow_file(), paths::agents_file()];
        let run = cx.background_spawn(async move {
            let before = ConfigStamps::take(&configs);
            let result = sync(&agents_dir);
            (result, ConfigStamps::take(&configs).changed_since(&before))
        });
        cx.spawn_in(window, async move |this, cx| {
            let (result, changed) = run.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.syncing = false;
                match result {
                    Ok(report) => {
                        window.push_notification(Notification::success(sync_text(&report)), cx)
                    }
                    Err(err) => notify_error(format!("Sync failed: {err:#}"), window, cx),
                }
                if let Some(notice) = restart_notice(&changed) {
                    window.push_notification(Notification::info(notice), cx);
                }
                this.reload(window, cx);
            });
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use std::fs::File;
    use std::time::{Duration, SystemTime};

    use super::*;

    #[test]
    fn the_sync_text_names_each_step() {
        let report = SyncReport {
            pulled: 2,
            committed: true,
            pushed: true,
        };

        assert_eq!(
            sync_text(&report),
            "Synced .agents: pulled 2, committed, pushed"
        );
    }

    #[test]
    fn the_sync_text_says_when_nothing_was_committed_or_pushed() {
        let report = SyncReport::default();

        assert_eq!(
            sync_text(&report),
            "Synced .agents: pulled 0, nothing to commit, nothing to push"
        );
    }

    #[test]
    fn a_config_file_with_a_new_mtime_or_created_counts_as_changed() {
        let dir = tempfile::tempdir().unwrap();
        let (workflow, agents, links) = (
            dir.path().join("workflow.toml"),
            dir.path().join("agents.toml"),
            dir.path().join("links.toml"),
        );
        std::fs::write(&workflow, "a").unwrap();
        std::fs::write(&links, "a").unwrap();
        let files = [workflow.clone(), agents.clone(), links];
        let before = ConfigStamps::take(&files);

        let later = SystemTime::now() + Duration::from_secs(60);
        File::options()
            .write(true)
            .open(&workflow)
            .unwrap()
            .set_modified(later)
            .unwrap();
        std::fs::write(&agents, "b").unwrap();

        assert_eq!(
            ConfigStamps::take(&files).changed_since(&before),
            ["workflow.toml", "agents.toml"]
        );
    }

    #[test]
    fn the_restart_notice_names_the_changed_files() {
        assert_eq!(restart_notice(&[]), None);
        assert_eq!(
            restart_notice(&["workflow.toml".to_string(), "agents.toml".to_string()]).as_deref(),
            Some("Restart rcs to use the new workflow.toml and agents.toml")
        );
    }
}
