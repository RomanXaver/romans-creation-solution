use std::path::PathBuf;

use gpui_kit::component::WindowExt as _;
use gpui_kit::component::notification::Notification;
use gpui_kit::{App, AppContext as _, Context, Window};

use super::AppView;
use crate::agents::hub::TaskAgentStatus;
use crate::paths;
use crate::ui::status_bar::UpdateStatus;
use crate::ui::{dialogs, notify_error};
use crate::update::{InstallInfo, commits_behind, load_install, update_command, update_failure};

const INSTALLED_APP: &str = "/Applications/rcs.app";

impl AppView {
    pub(super) fn check_for_update(&mut self, cx: &mut Context<Self>) {
        let check = cx.background_spawn(async move {
            let Some(info) = load_install(&paths::install_file()) else {
                return Ok(0);
            };
            commits_behind(&info)
        });
        cx.spawn(async move |this, cx| match check.await {
            Ok(0) => {}
            Ok(commits) => {
                let _ = this.update(cx, |this, cx| {
                    this.update_status = UpdateStatus::Available(commits);
                    cx.notify();
                });
            }
            Err(err) => log::warn!("could not check for an rcs update: {err:#}"),
        })
        .detach();
    }

    pub(super) fn confirm_update(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.update_status {
            UpdateStatus::Running => return,
            UpdateStatus::Installed => return restart(cx),
            UpdateStatus::Idle | UpdateStatus::Available(_) => {}
        }
        let Some(info) = load_install(&paths::install_file()) else {
            notify_error(
                "~/.rcs/install.json is missing. Run install.sh once to enable updates."
                    .to_string(),
                window,
                cx,
            );
            return;
        };
        let view = cx.entity();
        dialogs::open_confirm_dialog(
            "Update rcs?".into(),
            "Pull, build, install and restart rcs. This takes a few minutes. Running agents stop on restart.",
            "Update",
            window,
            cx,
            move |window, cx| {
                let info = info.clone();
                view.update(cx, |this, cx| this.run_update(info, window, cx));
            },
        );
    }

    fn run_update(&mut self, info: InstallInfo, window: &mut Window, cx: &mut Context<Self>) {
        let previous = std::mem::replace(&mut self.update_status, UpdateStatus::Running);
        cx.notify();
        window.push_notification(Notification::info("Updating rcs\u{2026}"), cx);
        let run = cx.background_spawn(async move { update_command(&info).output() });
        cx.spawn_in(window, async move |this, cx| {
            let failure = match run.await {
                Ok(output) => update_failure(&output),
                Err(err) => Some(format!("Could not start install.sh: {err}")),
            };
            let _ = this.update_in(cx, |this, window, cx| {
                let busy = this.any_agent_busy(cx);
                match after_update(previous, failure.is_some(), busy) {
                    AfterUpdate::Restart => return restart(cx),
                    AfterUpdate::Show(status) => this.update_status = status,
                }
                cx.notify();
                if let Some(message) = failure {
                    notify_error(message, window, cx);
                }
            });
        })
        .detach();
    }

    fn any_agent_busy(&self, cx: &App) -> bool {
        let hub = self.hub.read(cx);
        agents_busy(
            self.state
                .workspaces
                .iter()
                .flat_map(|workspace| &workspace.tasks)
                .map(|task| hub.task_status(task.id, cx)),
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AfterUpdate {
    Restart,
    Show(UpdateStatus),
}

fn after_update(previous: UpdateStatus, failed: bool, agents_busy: bool) -> AfterUpdate {
    if failed {
        return AfterUpdate::Show(previous);
    }
    if agents_busy {
        return AfterUpdate::Show(UpdateStatus::Installed);
    }
    AfterUpdate::Restart
}

fn agents_busy(statuses: impl IntoIterator<Item = Option<TaskAgentStatus>>) -> bool {
    statuses.into_iter().any(|status| {
        matches!(
            status,
            Some(TaskAgentStatus::Working | TaskAgentStatus::WaitingForYou)
        )
    })
}

fn restart(cx: &mut App) {
    cx.set_restart_path(PathBuf::from(INSTALLED_APP));
    cx.restart();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_update_keeps_the_previous_update_status() {
        assert_eq!(
            after_update(UpdateStatus::Available(3), true, false),
            AfterUpdate::Show(UpdateStatus::Available(3))
        );
    }

    #[test]
    fn an_installed_update_restarts_when_no_agent_is_busy() {
        assert_eq!(
            after_update(UpdateStatus::Available(3), false, false),
            AfterUpdate::Restart
        );
    }

    #[test]
    fn an_installed_update_waits_while_agents_are_busy() {
        assert_eq!(
            after_update(UpdateStatus::Available(3), false, true),
            AfterUpdate::Show(UpdateStatus::Installed)
        );
    }

    #[test]
    fn working_or_waiting_agents_are_busy() {
        assert!(agents_busy([None, Some(TaskAgentStatus::Working)]));
        assert!(agents_busy([Some(TaskAgentStatus::WaitingForYou)]));
    }

    #[test]
    fn done_or_idle_agents_are_not_busy() {
        assert!(!agents_busy([None, Some(TaskAgentStatus::Done)]));
    }
}
