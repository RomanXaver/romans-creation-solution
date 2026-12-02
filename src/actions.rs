use gpui_kit::{App, KeyBinding, actions};

actions!(
    rcs,
    [
        ShowNeedsYou,
        ShowBoard,
        ShowMergeRequests,
        NewTask,
        OpenSettings,
        AddWorkspace,
        ShowAgent,
        ShowWorkflow,
        ShowGit,
        ShowEditor,
        ShowTerminal,
        NewTerminalTab,
        CloseTerminalTab,
        GitStageToggle,
        GitStageAll,
        GitDiscard,
        GitCommit,
        GitNewBranch,
        GitStash,
        GitPop,
        GitPull,
        GitPush,
        GitFetch,
        GitRename,
        GitMerge,
        GitRevert,
        GitOpen,
        GitBack,
        GitSwitchSide,
        GitUp,
        GitDown,
        GitPrevPanel,
        GitNextPanel,
        GitFiles,
        GitBranches,
        GitCommits,
        GitStashes,
        SaveFile,
        CloseEditorTab,
        Quit
    ]
);

pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("cmd-0", ShowNeedsYou, None),
        KeyBinding::new("cmd-shift-b", ShowBoard, None),
        KeyBinding::new("cmd-shift-m", ShowMergeRequests, None),
        KeyBinding::new("cmd-n", NewTask, None),
        KeyBinding::new("cmd-,", OpenSettings, None),
        KeyBinding::new("cmd-o", AddWorkspace, None),
        KeyBinding::new("cmd-1", ShowAgent, None),
        KeyBinding::new("cmd-2", ShowWorkflow, None),
        KeyBinding::new("cmd-3", ShowGit, None),
        KeyBinding::new("cmd-4", ShowEditor, None),
        KeyBinding::new("cmd-5", ShowTerminal, None),
        KeyBinding::new("cmd-q", Quit, None),
        KeyBinding::new("cmd-t", NewTerminalTab, Some("TerminalPanel")),
        KeyBinding::new("cmd-w", CloseTerminalTab, Some("TerminalPanel")),
        KeyBinding::new("space", GitStageToggle, Some("GitView")),
        KeyBinding::new("a", GitStageAll, Some("GitView")),
        KeyBinding::new("d", GitDiscard, Some("GitView")),
        KeyBinding::new("c", GitCommit, Some("GitView")),
        KeyBinding::new("n", GitNewBranch, Some("GitView")),
        KeyBinding::new("s", GitStash, Some("GitView")),
        KeyBinding::new("g", GitPop, Some("GitView")),
        KeyBinding::new("p", GitPull, Some("GitView")),
        KeyBinding::new("shift-p", GitPush, Some("GitView")),
        KeyBinding::new("f", GitFetch, Some("GitView")),
        KeyBinding::new("r", GitRename, Some("GitView")),
        KeyBinding::new("m", GitMerge, Some("GitView")),
        KeyBinding::new("t", GitRevert, Some("GitView")),
        KeyBinding::new("enter", GitOpen, Some("GitView")),
        KeyBinding::new("escape", GitBack, Some("GitView")),
        KeyBinding::new("tab", GitSwitchSide, Some("GitView")),
        KeyBinding::new("up", GitUp, Some("GitView")),
        KeyBinding::new("k", GitUp, Some("GitView")),
        KeyBinding::new("down", GitDown, Some("GitView")),
        KeyBinding::new("j", GitDown, Some("GitView")),
        KeyBinding::new("h", GitPrevPanel, Some("GitView")),
        KeyBinding::new("left", GitPrevPanel, Some("GitView")),
        KeyBinding::new("l", GitNextPanel, Some("GitView")),
        KeyBinding::new("right", GitNextPanel, Some("GitView")),
        KeyBinding::new("1", GitFiles, Some("GitView")),
        KeyBinding::new("2", GitBranches, Some("GitView")),
        KeyBinding::new("3", GitCommits, Some("GitView")),
        KeyBinding::new("4", GitStashes, Some("GitView")),
        KeyBinding::new("cmd-s", SaveFile, Some("EditorView")),
        KeyBinding::new("cmd-w", CloseEditorTab, Some("EditorView")),
    ]);
    cx.on_action(|_: &Quit, cx: &mut App| cx.quit());
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::{Action, Keystroke, TestAppContext};

    fn bound(cx: &mut TestAppContext, keys: &'static str, action: &dyn Action) -> bool {
        cx.update(|cx| {
            bind_keys(cx);
            let input = [Keystroke::parse(keys).unwrap()];
            cx.key_bindings()
                .borrow()
                .all_bindings_for_input(&input)
                .first()
                .is_some_and(|binding| binding.action().partial_eq(action))
        })
    }

    #[gpui_kit::test]
    fn cmd_2_shows_the_workflow(cx: &mut TestAppContext) {
        assert!(bound(cx, "cmd-2", &ShowWorkflow));
    }

    #[gpui_kit::test]
    fn cmd_3_shows_git(cx: &mut TestAppContext) {
        assert!(bound(cx, "cmd-3", &ShowGit));
    }

    #[gpui_kit::test]
    fn cmd_4_shows_the_editor(cx: &mut TestAppContext) {
        assert!(bound(cx, "cmd-4", &ShowEditor));
    }

    #[gpui_kit::test]
    fn cmd_5_shows_the_terminal(cx: &mut TestAppContext) {
        assert!(bound(cx, "cmd-5", &ShowTerminal));
    }
}
