use std::collections::BTreeMap;
use std::ops::Range;

use gpui_kit::{App, Global, Pixels, px};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pane {
    Sidebar,
    MrList,
    MrDescription,
    GitPanel,
    StagePanel,
    BoardPanel,
    SettingsNav,
    SettingsList,
    FileTree,
}

impl Pane {
    pub fn key(self) -> &'static str {
        match self {
            Pane::Sidebar => "sidebar",
            Pane::MrList => "mr_list",
            Pane::MrDescription => "mr_description",
            Pane::GitPanel => "git_panel",
            Pane::StagePanel => "stage_panel",
            Pane::BoardPanel => "board_panel",
            Pane::SettingsNav => "settings_nav",
            Pane::SettingsList => "settings_list",
            Pane::FileTree => "file_tree",
        }
    }

    pub fn default_size(self) -> f32 {
        match self {
            Pane::Sidebar => 260.,
            Pane::MrList => 400.,
            Pane::MrDescription => 200.,
            Pane::GitPanel => 340.,
            Pane::StagePanel => 260.,
            Pane::BoardPanel => 420.,
            Pane::SettingsNav => 200.,
            Pane::SettingsList => 340.,
            Pane::FileTree => 240.,
        }
    }

    pub fn size_range(self) -> Range<f32> {
        match self {
            Pane::MrDescription => 80.0..800.0,
            Pane::MrList | Pane::BoardPanel => 240.0..900.0,
            Pane::SettingsNav => 140.0..400.0,
            Pane::Sidebar
            | Pane::GitPanel
            | Pane::StagePanel
            | Pane::SettingsList
            | Pane::FileTree => 160.0..600.0,
        }
    }
}

pub fn saved_size(sizes: &BTreeMap<String, f32>, pane: Pane) -> f32 {
    let range = pane.size_range();
    sizes.get(pane.key()).map_or(pane.default_size(), |size| {
        size.clamp(range.start, range.end)
    })
}

#[derive(Default)]
pub struct PaneSizes(pub BTreeMap<String, f32>);

impl Global for PaneSizes {}

pub fn size(pane: Pane, cx: &App) -> Pixels {
    px(cx
        .try_global::<PaneSizes>()
        .map_or(pane.default_size(), |sizes| saved_size(&sizes.0, pane)))
}

pub fn group_size(sizes: &[Pixels], ix: usize) -> Option<f32> {
    sizes.get(ix).map(|size| size.as_f32())
}

pub fn set_size(pane: Pane, size: Pixels, cx: &mut App) {
    cx.default_global::<PaneSizes>()
        .0
        .insert(pane.key().to_string(), size.as_f32());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_saved_pane_size_is_used() {
        let sizes = BTreeMap::from([(Pane::Sidebar.key().to_string(), 300.0)]);

        assert_eq!(saved_size(&sizes, Pane::Sidebar), 300.0);
    }

    #[test]
    fn a_missing_pane_size_falls_back_to_the_default() {
        let sizes = BTreeMap::from([(Pane::Sidebar.key().to_string(), 300.0)]);

        assert_eq!(
            saved_size(&sizes, Pane::FileTree),
            Pane::FileTree.default_size()
        );
    }

    #[test]
    fn a_saved_size_outside_the_range_is_clamped() {
        let range = Pane::GitPanel.size_range();
        let too_small = BTreeMap::from([(Pane::GitPanel.key().to_string(), 1.0)]);
        let too_large = BTreeMap::from([(Pane::GitPanel.key().to_string(), 10_000.0)]);

        assert_eq!(saved_size(&too_small, Pane::GitPanel), range.start);
        assert_eq!(saved_size(&too_large, Pane::GitPanel), range.end);
    }

    #[test]
    fn the_resized_pane_size_is_read_from_its_group_slot() {
        let sizes = [px(260.), px(512.), px(400.)];

        assert_eq!(group_size(&sizes, 1), Some(512.0));
        assert_eq!(group_size(&sizes, 3), None);
    }
}
