use std::path::Path;

use anyhow::{Result, bail};
use gpui_kit::component::button::Button;
use gpui_kit::component::{ActiveTheme as _, Sizable as _, Theme, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, AppContext as _, Context, Hsla, InteractiveElement as _, IntoElement,
    ParentElement as _, StatefulInteractiveElement as _, Styled as _, Window, div,
};

use super::{SettingsView, title};
use crate::dotagents::{Link, LinkState, check_link, fix_link, load_links};
use crate::paths::links_file_in;
use crate::ui::dialogs::open_confirm_dialog;
use crate::ui::muted;
use crate::ui::notify_error;

#[derive(Debug, Default)]
pub(super) struct Harnesses {
    pub file_missing: bool,
    pub checked: Vec<(Link, LinkState)>,
}

pub(super) fn load_harnesses(agents_dir: &Path, home: &Path) -> Result<Harnesses> {
    let checked = load_links(agents_dir, home)?
        .into_iter()
        .map(|link| {
            let state = check_link(&link);
            (link, state)
        })
        .collect();
    Ok(Harnesses {
        file_missing: !links_file_in(agents_dir).exists(),
        checked,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Tone {
    Success,
    Warning,
    Danger,
}

pub(super) fn state_tone(state: &LinkState) -> Tone {
    match state {
        LinkState::Ok => Tone::Success,
        LinkState::Missing | LinkState::WrongTarget(_) => Tone::Warning,
        LinkState::NotALink => Tone::Danger,
    }
}

pub(super) fn state_label(state: &LinkState) -> String {
    match state {
        LinkState::Ok => "linked".to_string(),
        LinkState::Missing => "missing".to_string(),
        LinkState::WrongTarget(actual) => format!("points to {}", actual.display()),
        LinkState::NotALink => "a real file or folder, not a link".to_string(),
    }
}

pub(super) fn broken_links(checked: &[(Link, LinkState)]) -> Vec<(Link, LinkState)> {
    checked
        .iter()
        .filter(|(_, state)| *state != LinkState::Ok)
        .cloned()
        .collect()
}

pub(super) fn fix_confirm_text(link: &Link, state: &LinkState) -> String {
    let (target, source) = (link.target.display(), link.source.display());
    match state {
        LinkState::NotALink => format!(
            "{target} is a real file or folder. It will be deleted and replaced by a link to {source}."
        ),
        _ => format!("Link {target} to {source}."),
    }
}

pub(super) fn fix_all_confirm_text(broken: &[(Link, LinkState)]) -> String {
    broken
        .iter()
        .map(|(link, state)| fix_confirm_text(link, state))
        .collect::<Vec<_>>()
        .join("\n")
}

pub(super) fn fix_all(links: &[Link]) -> Result<()> {
    for (done, link) in links.iter().enumerate() {
        let Err(err) = fix_link(link) else {
            continue;
        };
        let fixed: Vec<_> = links[..done]
            .iter()
            .map(|link| link.target.display().to_string())
            .collect();
        let fixed = if fixed.is_empty() {
            "none".to_string()
        } else {
            fixed.join(", ")
        };
        bail!(
            "Could not fix {}: {err:#}. Already fixed: {fixed}.",
            link.target.display()
        );
    }
    Ok(())
}

fn tone_color(tone: Tone, theme: &Theme) -> Hsla {
    match tone {
        Tone::Success => theme.success,
        Tone::Warning => theme.warning,
        Tone::Danger => theme.danger,
    }
}

impl SettingsView {
    pub(super) fn harnesses(&self, cx: &mut Context<Self>) -> AnyElement {
        let broken = broken_links(&self.harnesses.checked);
        let header = h_flex()
            .gap_2()
            .child(title("Harnesses", cx))
            .child(muted("~/.agents/links.toml", cx))
            .child(div().flex_1())
            .when(!broken.is_empty(), |this| {
                this.child(
                    Button::new("fix-all-links")
                        .outline()
                        .small()
                        .label("Fix all")
                        .on_click(
                            cx.listener(|this, _, window, cx| this.confirm_fix_all(window, cx)),
                        ),
                )
            });
        if self.harnesses.file_missing {
            return v_flex()
                .gap_2()
                .child(header)
                .child(muted(
                    "There is no ~/.agents/links.toml, so there are no links to check.",
                    cx,
                ))
                .into_any_element();
        }
        let rows = self
            .harnesses
            .checked
            .iter()
            .enumerate()
            .map(|(ix, (link, state))| self.link_row(ix, link, state, cx));
        v_flex()
            .size_full()
            .gap_2()
            .child(header)
            .child(
                v_flex()
                    .id("harness-links")
                    .flex_1()
                    .min_h_0()
                    .gap_2()
                    .overflow_y_scroll()
                    .children(rows),
            )
            .into_any_element()
    }

    fn link_row(
        &self,
        ix: usize,
        link: &Link,
        state: &LinkState,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let color = tone_color(state_tone(state), cx.theme());
        let (fix_link, fix_state) = (link.clone(), state.clone());
        h_flex()
            .gap_3()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(div().text_sm().truncate().child(format!(
                        "{} \u{2192} {}",
                        link.source.display(),
                        link.target.display()
                    )))
                    .child(div().text_xs().text_color(color).child(state_label(state))),
            )
            .when(*state != LinkState::Ok, |this| {
                this.child(
                    Button::new(("fix-link", ix))
                        .outline()
                        .small()
                        .label("Fix")
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.confirm_fix(fix_link.clone(), fix_state.clone(), window, cx)
                        })),
                )
            })
            .into_any_element()
    }

    fn confirm_fix(
        &mut self,
        link: Link,
        state: LinkState,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let view = cx.entity();
        open_confirm_dialog(
            "Fix link?".into(),
            fix_confirm_text(&link, &state),
            "Fix",
            window,
            cx,
            move |window, cx| {
                let links = vec![link.clone()];
                view.update(cx, |this, cx| this.fix_links(links, window, cx));
            },
        );
    }

    fn confirm_fix_all(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let broken = broken_links(&self.harnesses.checked);
        let text = fix_all_confirm_text(&broken);
        let links: Vec<_> = broken.into_iter().map(|(link, _)| link).collect();
        let view = cx.entity();
        open_confirm_dialog(
            format!("Fix {} links?", links.len()).into(),
            text,
            "Fix all",
            window,
            cx,
            move |window, cx| {
                let links = links.clone();
                view.update(cx, |this, cx| this.fix_links(links, window, cx));
            },
        );
    }

    fn fix_links(&mut self, links: Vec<Link>, window: &mut Window, cx: &mut Context<Self>) {
        let fix = cx.background_spawn(async move { fix_all(&links) });
        cx.spawn_in(window, async move |this, cx| {
            let result = fix.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if let Err(err) = result {
                    notify_error(format!("{err:#}"), window, cx);
                }
                this.recheck_links(window, cx);
            });
        })
        .detach();
    }

    fn recheck_links(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (agents_dir, home) = (self.agents_dir.clone(), self.home.clone());
        let load = cx.background_spawn(async move { load_harnesses(&agents_dir, &home) });
        cx.spawn_in(window, async move |this, cx| {
            let result = load.await;
            let _ = this.update_in(cx, |this, window, cx| match result {
                Ok(harnesses) => {
                    this.harnesses = harnesses;
                    cx.notify();
                }
                Err(err) => notify_error(format!("Could not check the links: {err:#}"), window, cx),
            });
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn link(name: &str) -> Link {
        Link {
            source: PathBuf::from(format!("/agents/{name}")),
            target: PathBuf::from(format!("/home/.claude/{name}")),
        }
    }

    #[test]
    fn a_missing_links_file_is_noted() {
        let dir = tempfile::tempdir().unwrap();

        let harnesses = load_harnesses(dir.path(), dir.path()).unwrap();

        assert!(harnesses.file_missing);
        assert!(harnesses.checked.is_empty());
    }

    #[test]
    fn each_link_is_loaded_with_its_state() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            links_file_in(dir.path()),
            "[[link]]\nsource = \"AGENTS.md\"\ntarget = \"~/CLAUDE.md\"\n",
        )
        .unwrap();

        let harnesses = load_harnesses(dir.path(), dir.path()).unwrap();

        assert!(!harnesses.file_missing);
        assert_eq!(
            harnesses.checked,
            [(
                Link {
                    source: dir.path().join("AGENTS.md"),
                    target: dir.path().join("CLAUDE.md"),
                },
                LinkState::Missing
            )]
        );
    }

    #[test]
    fn an_ok_link_is_a_success() {
        assert_eq!(state_tone(&LinkState::Ok), Tone::Success);
        assert_eq!(state_label(&LinkState::Ok), "linked");
    }

    #[test]
    fn a_missing_or_wrong_link_is_a_warning() {
        assert_eq!(state_tone(&LinkState::Missing), Tone::Warning);
        assert_eq!(state_label(&LinkState::Missing), "missing");
        let wrong = LinkState::WrongTarget(PathBuf::from("/elsewhere"));
        assert_eq!(state_tone(&wrong), Tone::Warning);
        assert_eq!(state_label(&wrong), "points to /elsewhere");
    }

    #[test]
    fn a_real_file_in_place_of_the_link_is_a_danger() {
        assert_eq!(state_tone(&LinkState::NotALink), Tone::Danger);
        assert_eq!(
            state_label(&LinkState::NotALink),
            "a real file or folder, not a link"
        );
    }

    #[test]
    fn fix_all_touches_only_broken_links() {
        let checked = vec![
            (link("a"), LinkState::Ok),
            (link("b"), LinkState::Missing),
            (link("c"), LinkState::NotALink),
        ];

        assert_eq!(
            broken_links(&checked),
            [
                (link("b"), LinkState::Missing),
                (link("c"), LinkState::NotALink)
            ]
        );
    }

    #[test]
    fn fix_all_stops_at_the_first_error_and_names_the_fixed_links() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let fixable = |name: &str| {
            let source = base.join(format!("agents/{name}"));
            std::fs::create_dir_all(source.parent().unwrap()).unwrap();
            std::fs::write(&source, name).unwrap();
            Link {
                source,
                target: base.join(format!("home/{name}")),
            }
        };
        let broken = Link {
            source: base.join("agents/gone"),
            target: base.join("home/gone"),
        };
        let links = [fixable("a"), broken, fixable("c")];

        let error = fix_all(&links).unwrap_err().to_string();

        assert!(
            error.contains(&format!("Could not fix {}", links[1].target.display())),
            "{error}"
        );
        assert!(
            error.contains(&format!("Already fixed: {}.", links[0].target.display())),
            "{error}"
        );
        assert_eq!(check_link(&links[0]), LinkState::Ok);
        assert_eq!(check_link(&links[2]), LinkState::Missing);
    }

    #[test]
    fn fixing_a_real_file_warns_that_it_will_be_deleted() {
        let text = fix_confirm_text(&link("a"), &LinkState::NotALink);

        assert_eq!(
            text,
            "/home/.claude/a is a real file or folder. It will be deleted and replaced by a link to /agents/a."
        );
    }

    #[test]
    fn fixing_a_missing_link_only_creates_it() {
        assert_eq!(
            fix_confirm_text(&link("a"), &LinkState::Missing),
            "Link /home/.claude/a to /agents/a."
        );
    }

    #[test]
    fn fix_all_lists_every_broken_link_and_the_deletions() {
        let checked = vec![
            (link("a"), LinkState::Ok),
            (link("b"), LinkState::Missing),
            (link("c"), LinkState::NotALink),
        ];

        assert_eq!(
            fix_all_confirm_text(&broken_links(&checked)),
            "Link /home/.claude/b to /agents/b.\n\
             /home/.claude/c is a real file or folder. It will be deleted and replaced by a link to /agents/c."
        );
    }
}
