use std::path::Path;
use std::rc::Rc;

use anyhow::{Result, anyhow, bail};
use gpui_kit::component::WindowExt as _;
use gpui_kit::component::notification::Notification;
use gpui_kit::component::{Theme, ThemeConfig};
use gpui_kit::{App, Global, Hsla, Rgba, SharedString, Window, WindowAppearance};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use toml::Value as TomlValue;

use crate::{paths, store};

pub const SYSTEM: &str = "System";

const BUILTIN_FILES: [&str; 1] = [include_str!("../../themes/system.toml")];

const BRIGHT_GAIN: f32 = 0.15;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    Light,
    Dark,
}

#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
pub struct Syntax {
    pub keyword: Rgba,
    #[serde(rename = "type")]
    pub type_: Rgba,
    pub function: Rgba,
    pub string: Rgba,
    pub number: Rgba,
    pub comment: Rgba,
}

#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
pub struct Palette {
    pub mode: Mode,
    pub bg: Rgba,
    pub panel: Rgba,
    pub elevated: Rgba,
    pub border: Rgba,
    pub text: Rgba,
    pub text_bright: Rgba,
    pub muted: Rgba,
    pub accent: Rgba,
    pub accent_2: Rgba,
    pub on_accent: Rgba,
    pub selection: Rgba,
    pub success: Rgba,
    pub warning: Rgba,
    pub danger: Rgba,
    pub diff_add_bg: Rgba,
    pub diff_remove_bg: Rgba,
    pub syntax: Syntax,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct ThemeEntry {
    pub name: String,
    pub light: Palette,
    pub dark: Option<Palette>,
}

struct Current {
    name: String,
    palette: Palette,
    names: Vec<String>,
}

impl Global for Current {}

struct ThemeNotice;

pub fn builtin_themes() -> Vec<ThemeEntry> {
    BUILTIN_FILES
        .iter()
        .map(|file| parse_theme(file).expect("built-in theme is valid"))
        .collect()
}

pub fn parse_theme(toml: &str) -> Result<ThemeEntry> {
    let mut table: toml::Table = toml::from_str(toml).map_err(one_line)?;
    let Some(TomlValue::String(name)) = table.remove("name") else {
        return Err(anyhow!("missing token `name`"));
    };
    let (light, dark) = match (table.remove("light"), table.remove("dark")) {
        (Some(light), Some(dark)) => (light, dark),
        (None, None) => {
            return Ok(ThemeEntry {
                name,
                light: palette_from(table)?,
                dark: None,
            });
        }
        _ => bail!(
            "single-mode themes are flat with mode = \"light\" or \"dark\" and the tokens at the top level; two-mode themes need both [light] and [dark]"
        ),
    };
    Ok(ThemeEntry {
        name,
        light: mode_palette(light, Mode::Light)?,
        dark: Some(mode_palette(dark, Mode::Dark)?),
    })
}

fn mode_palette(value: TomlValue, mode: Mode) -> Result<Palette> {
    let TomlValue::Table(mut table) = value else {
        return Err(anyhow!("`{}` must be a table", mode_name(mode)));
    };
    table.insert("mode".into(), TomlValue::String(mode_name(mode).into()));
    palette_from(table)
}

fn mode_name(mode: Mode) -> &'static str {
    match mode {
        Mode::Light => "light",
        Mode::Dark => "dark",
    }
}

fn palette_from(table: toml::Table) -> Result<Palette> {
    TomlValue::Table(table).try_into().map_err(one_line)
}

fn one_line(error: toml::de::Error) -> anyhow::Error {
    anyhow!("{}", error.message().replace('\n', " "))
}

pub fn load_user_themes(dir: &Path) -> (Vec<ThemeEntry>, Vec<String>) {
    let Ok(dir_entries) = std::fs::read_dir(dir) else {
        return (Vec::new(), Vec::new());
    };
    let mut files: Vec<_> = dir_entries
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.extension().is_some_and(|ext| ext == "toml"))
        .collect();
    files.sort();
    let builtin_names: Vec<String> = builtin_themes()
        .into_iter()
        .map(|entry| entry.name)
        .collect();
    let mut themes = Vec::new();
    let mut notices = Vec::new();
    for file in files {
        match load_theme_file(&file) {
            Ok(Some(entry)) if builtin_names.contains(&entry.name) => notices.push(format!(
                "Theme file {} skipped: \"{}\" is the name of a built-in theme",
                file.file_name().unwrap_or_default().to_string_lossy(),
                entry.name
            )),
            Ok(Some(entry)) => themes.push(entry),
            Ok(None) => {}
            Err(error) => notices.push(format!(
                "Theme file {} skipped: {error:#}",
                file.file_name().unwrap_or_default().to_string_lossy()
            )),
        }
    }
    (themes, notices)
}

fn load_theme_file(file: &Path) -> Result<Option<ThemeEntry>> {
    store::read_optional(file)?
        .map(|text| parse_theme(&text))
        .transpose()
}

fn find_theme<'a>(
    entries: &'a [ThemeEntry],
    choice: Option<&str>,
) -> (&'a ThemeEntry, Option<String>) {
    let system = entries
        .iter()
        .find(|entry| entry.name == SYSTEM)
        .expect("System is built in");
    let Some(name) = choice else {
        return (system, None);
    };
    match entries.iter().find(|entry| entry.name == name) {
        Some(entry) => (entry, None),
        None => (
            system,
            Some(format!("Theme \"{name}\" not found, using System")),
        ),
    }
}

pub fn palette_for(entry: &ThemeEntry, system_dark: bool) -> &Palette {
    match (&entry.dark, system_dark) {
        (Some(dark), true) => dark,
        _ => &entry.light,
    }
}

pub fn contrast(a: Rgba, b: Rgba) -> f32 {
    let (a, b) = (luminance(a), luminance(b));
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

pub fn black_or_white_on(color: Rgba) -> Rgba {
    let black = Rgba {
        r: 0.,
        g: 0.,
        b: 0.,
        a: 1.,
    };
    let white = Rgba {
        r: 1.,
        g: 1.,
        b: 1.,
        a: 1.,
    };
    if contrast(black, color) >= contrast(white, color) {
        black
    } else {
        white
    }
}

fn luminance(color: Rgba) -> f32 {
    let channel = |value: f32| {
        if value <= 0.03928 {
            value / 12.92
        } else {
            ((value + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * channel(color.r) + 0.7152 * channel(color.g) + 0.0722 * channel(color.b)
}

pub fn ansi_palette(palette: &Palette) -> [Rgba; 16] {
    let [black, white] = black_and_white(palette.mode, palette.bg, palette.text);
    let normal = [
        black,
        palette.danger,
        palette.success,
        palette.warning,
        palette.syntax.function,
        palette.syntax.keyword,
        palette.syntax.type_,
        white,
    ];
    std::array::from_fn(|index| match index {
        0..8 => normal[index],
        _ => brighten(normal[index - 8]),
    })
}

fn black_and_white(mode: Mode, bg: Rgba, text: Rgba) -> [Rgba; 2] {
    match mode {
        Mode::Dark => [bg, text],
        Mode::Light => [text, bg],
    }
}

fn brighten(color: Rgba) -> Rgba {
    let mut hsla = Hsla::from(color);
    hsla.l = (hsla.l + BRIGHT_GAIN).min(1.);
    hsla.into()
}

pub fn themes(cx: &App) -> Vec<String> {
    cx.global::<Current>().names.clone()
}

pub fn apply(choice: Option<&str>, window: Option<&mut Window>, cx: &mut App) {
    let (user, mut notices) = load_user_themes(&paths::user_themes_dir());
    let entries: Vec<ThemeEntry> = builtin_themes().into_iter().chain(user).collect();
    let (entry, notice) = find_theme(&entries, choice);
    notices.extend(notice);
    let appearance = window
        .as_ref()
        .map(|window| window.appearance())
        .unwrap_or_else(|| cx.window_appearance());
    let system_dark = matches!(
        appearance,
        WindowAppearance::Dark | WindowAppearance::VibrantDark
    );
    let palette = *palette_for(entry, system_dark);
    let config = Rc::new(gpui_config(&entry.name, &palette));
    let selection = Hsla::from(palette.selection);
    Theme::update(cx, |theme| {
        theme.apply_config(&config);
        theme.colors.selection = selection;
        theme.colors.list_active = selection;
        theme.colors.table_active = selection;
        theme.tokens.selection = selection.into();
        theme.tokens.list_active = selection.into();
        theme.tokens.table_active = selection.into();
    });
    cx.set_global(Current {
        name: entry.name.clone(),
        palette,
        names: entries.iter().map(|entry| entry.name.clone()).collect(),
    });
    show_notices(notices, window, cx);
}

fn show_notices(notices: Vec<String>, window: Option<&mut Window>, cx: &mut App) {
    for notice in notices {
        log::warn!("{notice}");
        let Some(window) = window.as_deref() else {
            continue;
        };
        window.defer(cx, move |window, cx| {
            let key = SharedString::from(notice.clone());
            window.push_notification(Notification::warning(notice).id1::<ThemeNotice>(key), cx);
        });
    }
}

pub fn current(cx: &App) -> &Palette {
    &cx.global::<Current>().palette
}

pub fn current_name(cx: &App) -> &str {
    &cx.global::<Current>().name
}

pub fn gpui_config(name: &str, palette: &Palette) -> ThemeConfig {
    let mode = mode_name(palette.mode);
    serde_json::from_value(json!({
        "name": name,
        "mode": mode,
        "font.family": "Arial",
        "radius": 0,
        "radius.lg": 0,
        "shadow": false,
        "colors": gpui_colors(palette),
        "highlight": highlight(palette),
    }))
    .expect("theme config matches gpui-kit")
}

fn gpui_colors(p: &Palette) -> Map<String, Value> {
    let hover = |color: Rgba| color.blend(p.bg.opacity(0.12));
    let active = |color: Rgba| color.blend(p.bg.opacity(0.24));
    let ansi = ansi_palette(p);
    let mut colors: Vec<(String, Rgba)> = [
        ("background", p.bg),
        ("foreground", p.text),
        ("border", p.border),
        ("input.border", p.border),
        ("ring", p.accent),
        ("caret", p.accent),
        ("selection.background", p.selection),
        ("accent.background", p.elevated),
        ("accent.foreground", p.text_bright),
        ("accordion.background", p.panel),
        ("muted.background", p.panel),
        ("muted.foreground", p.muted),
        ("primary.background", p.accent),
        ("primary.foreground", p.on_accent),
        ("primary.hover.background", hover(p.accent)),
        ("primary.active.background", active(p.accent)),
        ("secondary.background", p.elevated),
        ("secondary.foreground", p.text),
        ("secondary.hover.background", p.selection),
        ("secondary.active.background", p.border),
        ("button.background", p.elevated),
        ("button.foreground", p.text),
        ("button.hover.background", p.selection),
        ("button.active.background", p.border),
        ("button.primary.background", p.accent),
        ("button.primary.foreground", p.on_accent),
        ("button.primary.hover.background", hover(p.accent)),
        ("button.primary.active.background", active(p.accent)),
        ("button.secondary.background", p.elevated),
        ("button.secondary.foreground", p.text),
        ("button.secondary.hover.background", p.selection),
        ("button.secondary.active.background", p.border),
        ("group_box.background", p.panel),
        ("group_box.foreground", p.text),
        ("group_box.title.foreground", p.muted),
        ("chart.1", p.accent),
        ("chart.2", p.accent_2),
        ("chart.3", p.success),
        ("chart.4", p.warning),
        ("chart.5", p.danger),
        ("chart.bullish", p.success),
        ("chart.bearish", p.danger),
        ("chart.grid", p.border),
        ("description_list.label.background", p.panel),
        ("description_list.label.foreground", p.muted),
        ("drag.border", p.accent),
        ("drop_target.background", p.accent.opacity(0.2)),
        ("link", p.accent_2),
        ("link.active", p.accent_2),
        ("link.hover", p.accent_2),
        ("list.background", p.bg),
        ("list.active.background", p.selection),
        ("list.active.border", p.selection),
        ("list.even.background", p.bg),
        ("list.head.background", p.panel),
        ("list.hover.background", p.elevated),
        ("list.highlight.foreground", p.accent_2),
        ("popover.background", p.elevated),
        ("popover.foreground", p.text),
        ("progress.bar.background", p.accent),
        ("scrollbar.background", p.bg.opacity(0.)),
        ("scrollbar.thumb.background", p.border),
        ("scrollbar.thumb.hover.background", p.muted),
        ("sidebar.background", p.panel),
        ("sidebar.accent.background", p.elevated),
        ("sidebar.accent.foreground", p.text_bright),
        ("sidebar.border", p.border),
        ("sidebar.foreground", p.text),
        ("sidebar.primary.background", p.accent),
        ("sidebar.primary.foreground", p.on_accent),
        ("skeleton.background", p.elevated),
        ("slider.background", p.accent),
        ("slider.thumb.background", p.on_accent),
        ("switch.background", p.border),
        ("switch.thumb.background", p.bg),
        ("tab.background", p.panel),
        ("tab.active.background", p.bg),
        ("tab.active.foreground", p.text_bright),
        ("tab.foreground", p.muted),
        ("tab_bar.background", p.panel),
        ("tab_bar.segmented.background", p.elevated),
        ("table.background", p.bg),
        ("table.active.background", p.selection),
        ("table.active.border", p.selection),
        ("table.even.background", p.bg),
        ("table.head.background", p.panel),
        ("table.head.foreground", p.muted),
        ("table.foot.background", p.panel),
        ("table.foot.foreground", p.muted),
        ("table.hover.background", p.elevated),
        ("table.row.border", p.border),
        ("title_bar.background", p.panel),
        ("title_bar.border", p.border),
        ("status_bar.background", p.panel),
        ("status_bar.border", p.border),
        ("overlay", p.bg.opacity(0.6)),
        ("window.border", p.border),
        ("base.red", ansi[1]),
        ("base.red.light", ansi[9]),
        ("base.green", ansi[2]),
        ("base.green.light", ansi[10]),
        ("base.yellow", ansi[3]),
        ("base.yellow.light", ansi[11]),
        ("base.blue", ansi[4]),
        ("base.blue.light", ansi[12]),
        ("base.magenta", ansi[5]),
        ("base.magenta.light", ansi[13]),
        ("base.cyan", ansi[6]),
        ("base.cyan.light", ansi[14]),
    ]
    .into_iter()
    .map(|(key, color)| (key.to_string(), color))
    .collect();
    for (status, color) in [
        ("success", p.success),
        ("warning", p.warning),
        ("danger", p.danger),
        ("info", p.accent_2),
    ] {
        colors.extend([
            (format!("{status}.background"), color),
            (format!("{status}.foreground"), readable_on(color, p)),
            (format!("{status}.hover.background"), hover(color)),
            (format!("{status}.active.background"), active(color)),
            (format!("button.{status}.background"), color.opacity(0.2)),
            (format!("button.{status}.foreground"), color),
            (
                format!("button.{status}.hover.background"),
                color.opacity(0.3),
            ),
            (
                format!("button.{status}.active.background"),
                color.opacity(0.4),
            ),
        ]);
    }
    colors
        .into_iter()
        .map(|(key, color)| (key, json!(color)))
        .collect()
}

fn readable_on(color: Rgba, p: &Palette) -> Rgba {
    if contrast(p.bg, color) >= contrast(p.text_bright, color) {
        p.bg
    } else {
        p.text_bright
    }
}

fn highlight(p: &Palette) -> Map<String, Value> {
    let syntax: Map<String, Value> = [
        ("keyword", p.syntax.keyword),
        ("type", p.syntax.type_),
        ("function", p.syntax.function),
        ("string", p.syntax.string),
        ("number", p.syntax.number),
        ("comment", p.syntax.comment),
        ("attribute", p.text),
        ("boolean", p.text),
        ("constant", p.text),
        ("constructor", p.text),
        ("embedded", p.text),
        ("emphasis", p.text),
        ("enum", p.text),
        ("label", p.text),
        ("link_text", p.text),
        ("link_uri", p.muted),
        ("preproc", p.text),
        ("primary", p.text),
        ("property", p.text),
        ("tag", p.text),
        ("text.literal", p.text),
        ("title", p.text_bright),
        ("variable", p.text),
        ("variant", p.text),
        ("operator", p.muted),
        ("punctuation", p.muted),
        ("hint", p.muted),
        ("predictive", p.muted),
    ]
    .into_iter()
    .map(|(kind, color)| (kind.to_string(), json!({ "color": color })))
    .collect();
    let mut style: Map<String, Value> = [
        ("editor.background", p.bg),
        ("editor.foreground", p.text),
        ("editor.active_line.background", p.panel),
        ("editor.line_number", p.muted),
        ("editor.active_line_number", p.text),
        ("editor.invisible", p.border),
        ("editor.gutter.background", p.bg),
        ("error", p.danger),
        ("error.background", p.diff_remove_bg),
        ("error.border", p.danger),
        ("warning", p.warning),
        ("warning.background", p.bg.blend(p.warning.opacity(0.15))),
        ("warning.border", p.warning),
        ("info", p.accent_2),
        ("info.background", p.bg.blend(p.accent_2.opacity(0.15))),
        ("info.border", p.accent_2),
        ("success", p.success),
        ("success.background", p.diff_add_bg),
        ("success.border", p.success),
        ("hint", p.muted),
        ("hint.background", p.panel),
        ("hint.border", p.border),
        ("created", p.success),
        ("modified", p.warning),
        ("deleted", p.danger),
    ]
    .into_iter()
    .map(|(key, color)| (key.to_string(), json!(color)))
    .collect();
    style.insert("syntax".into(), Value::Object(syntax));
    style
}

#[cfg(test)]
mod tests {
    use gpui_kit::px;

    use super::*;

    const SAND: &str = r##"name = "Sand"
mode = "light"
bg = "#EFE4D2"
panel = "#E6D7BF"
elevated = "#F6EEE1"
border = "#D2BE9E"
text = "#3B2F22"
text_bright = "#241B12"
muted = "#6E5A44"
accent = "#B5541C"
accent_2 = "#2F5E6B"
on_accent = "#FFF8EE"
selection = "#D9C29A"
success = "#5B7A2E"
warning = "#A86B00"
danger = "#A63A2A"
diff_add_bg = "#DCE5C2"
diff_remove_bg = "#EED0C2"

[syntax]
keyword = "#A0441A"
type = "#7A5A1E"
function = "#2F5E6B"
string = "#5B7A2E"
number = "#8C4A2F"
comment = "#8F7A5E"
"##;

    fn builtin(name: &str) -> ThemeEntry {
        builtin_themes()
            .into_iter()
            .find(|entry| entry.name == name)
            .unwrap()
    }

    fn all_palettes() -> Vec<Palette> {
        builtin_themes()
            .into_iter()
            .flat_map(|entry| [Some(entry.light), entry.dark])
            .flatten()
            .collect()
    }

    fn lightness(color: Rgba) -> f32 {
        Hsla::from(color).l
    }

    #[test]
    fn the_only_builtin_theme_is_system() {
        let names: Vec<String> = builtin_themes()
            .into_iter()
            .map(|entry| entry.name)
            .collect();
        assert_eq!(names, [SYSTEM]);
    }

    fn palette(mode: Mode, colors: [&str; 22]) -> Palette {
        let [
            bg,
            panel,
            elevated,
            border,
            text,
            text_bright,
            muted,
            accent,
            accent_2,
            on_accent,
            selection,
            success,
            warning,
            danger,
            diff_add_bg,
            diff_remove_bg,
            keyword,
            type_,
            function,
            string,
            number,
            comment,
        ] = colors.map(|value| Rgba::try_from(value).unwrap());
        Palette {
            mode,
            bg,
            panel,
            elevated,
            border,
            text,
            text_bright,
            muted,
            accent,
            accent_2,
            on_accent,
            selection,
            success,
            warning,
            danger,
            diff_add_bg,
            diff_remove_bg,
            syntax: Syntax {
                keyword,
                type_,
                function,
                string,
                number,
                comment,
            },
        }
    }

    #[test]
    fn system_palettes_use_the_plain_colors() {
        let system = builtin(SYSTEM);
        let light = palette(
            Mode::Light,
            [
                "#FFFFFF", "#F4F4F4", "#FFFFFF", "#808080", "#000080", "#00004D", "#4D4D80",
                "#551A8B", "#0000EE", "#FFFFFF", "#E0E0F0", "#006400", "#8B6508", "#B00000",
                "#E6F4E6", "#F8E6E6", "#551A8B", "#000080", "#0000EE", "#006400", "#8B0000",
                "#808080",
            ],
        );
        let dark = palette(
            Mode::Dark,
            [
                "#000000", "#0F0F0F", "#1A1A1A", "#808080", "#C8C8FF", "#FFFFFF", "#9999B3",
                "#C9A0FF", "#8AB4FF", "#000000", "#2A2A44", "#7CCF7C", "#E0B050", "#FF7070",
                "#0F2A0F", "#2A0F0F", "#C9A0FF", "#C8C8FF", "#8AB4FF", "#7CCF7C", "#FF9A9A",
                "#8A8A8A",
            ],
        );
        assert_eq!((system.light, system.dark), (light, Some(dark)));
    }

    #[test]
    fn system_has_a_light_and_a_dark_palette() {
        let system = builtin(SYSTEM);
        assert_eq!(system.light.mode, Mode::Light);
        assert_eq!(system.dark.map(|dark| dark.mode), Some(Mode::Dark));
    }

    #[test]
    fn a_theme_missing_a_token_names_it() {
        let error = parse_theme(&SAND.replace("panel =", "# ")).unwrap_err();
        assert!(error.to_string().contains("panel"), "{error}");
    }

    #[test]
    fn a_theme_without_mode_is_rejected() {
        let error = parse_theme(&SAND.replace("mode = \"light\"", "")).unwrap_err();
        assert!(error.to_string().contains("mode"), "{error}");
    }

    #[test]
    fn user_themes_load_and_broken_files_become_one_line_notices() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("sand.toml"), SAND).unwrap();
        std::fs::write(
            dir.path().join("broken.toml"),
            SAND.replace("accent_2 =", "# "),
        )
        .unwrap();
        std::fs::write(dir.path().join("notes.txt"), "not a theme").unwrap();

        let (entries, notices) = load_user_themes(dir.path());

        let names: Vec<&str> = entries.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(names, ["Sand"]);
        assert_eq!(notices.len(), 1);
        assert!(notices[0].contains("broken.toml"), "{}", notices[0]);
        assert!(notices[0].contains("accent_2"), "{}", notices[0]);
        assert!(!notices[0].contains('\n'), "{}", notices[0]);
    }

    #[test]
    fn a_user_theme_named_like_a_builtin_is_skipped_with_a_notice() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("mine.toml"),
            include_str!("../../themes/system.toml"),
        )
        .unwrap();

        let (entries, notices) = load_user_themes(dir.path());

        assert!(entries.is_empty());
        assert_eq!(notices.len(), 1);
        assert!(notices[0].contains("mine.toml"), "{}", notices[0]);
        assert!(notices[0].contains("\"System\""), "{}", notices[0]);
    }

    #[test]
    fn a_theme_with_only_one_mode_table_explains_the_flat_layout() {
        let flat = SAND
            .replace("name = \"Sand\"\n", "")
            .replace("mode = \"light\"\n", "");
        for table in ["light", "dark"] {
            let nested = format!(
                "name = \"Sand\"\n[{table}]\n{}",
                flat.replace("[syntax]", &format!("[{table}.syntax]"))
            );

            let error = parse_theme(&nested).unwrap_err();

            assert!(
                error
                    .to_string()
                    .contains("single-mode themes are flat with mode = "),
                "{error}"
            );
        }
    }

    #[test]
    fn a_missing_user_theme_folder_gives_no_themes() {
        let dir = tempfile::tempdir().unwrap();
        let (entries, notices) = load_user_themes(&dir.path().join("missing"));
        assert!(entries.is_empty());
        assert!(notices.is_empty());
    }

    #[test]
    fn an_unknown_theme_name_gives_system_with_a_notice() {
        let entries = builtin_themes();
        let (entry, notice) = find_theme(&entries, Some("Neon"));
        assert_eq!(entry.name, SYSTEM);
        assert!(notice.unwrap().contains("Neon"));
    }

    #[test]
    fn no_choice_gives_system_and_a_known_name_gives_that_theme() {
        let mut entries = builtin_themes();
        entries.push(parse_theme(SAND).unwrap());
        assert_eq!(find_theme(&entries, None), (&entries[0], None));
        assert_eq!(find_theme(&entries, Some("Sand")), (&entries[1], None));
    }

    #[test]
    fn system_follows_the_macos_appearance() {
        let system = builtin(SYSTEM);
        assert_eq!(palette_for(&system, true).mode, Mode::Dark);
        assert_eq!(palette_for(&system, false).mode, Mode::Light);
    }

    #[test]
    fn single_mode_themes_ignore_the_macos_appearance() {
        let sand = parse_theme(SAND).unwrap();
        assert_eq!(palette_for(&sand, true), &sand.light);
        assert_eq!(palette_for(&sand, false), &sand.light);
    }

    #[test]
    fn contrast_of_black_on_white_is_21() {
        let ratio = contrast(
            Rgba::try_from("#000000").unwrap(),
            Rgba::try_from("#FFFFFF").unwrap(),
        );
        assert!((ratio - 21.).abs() < 0.01, "{ratio}");
    }

    #[test]
    fn text_on_a_color_is_black_or_white_whichever_contrasts_more() {
        let black = Rgba::try_from("#000000").unwrap();
        let white = Rgba::try_from("#ffffff").unwrap();
        let text_on = |hex: &str| black_or_white_on(Rgba::try_from(hex).unwrap());
        assert_eq!(text_on("#fbca04"), black);
        assert_eq!(text_on("#a2eeef"), black);
        assert_eq!(text_on("#0052cc"), white);
        assert_eq!(text_on("#dc143c"), white);
    }

    #[test]
    fn text_and_muted_are_readable_on_bg_and_panel() {
        for palette in all_palettes() {
            for text in [palette.text, palette.muted] {
                for surface in [palette.bg, palette.panel] {
                    let ratio = contrast(text, surface);
                    assert!(ratio >= 4.5, "{ratio} for {palette:?}");
                }
            }
        }
    }

    #[test]
    fn on_accent_is_readable_on_accent() {
        for palette in all_palettes() {
            let ratio = contrast(palette.on_accent, palette.accent);
            assert!(ratio >= 4.5, "{ratio} for {palette:?}");
        }
    }

    #[test]
    fn ansi_palette_maps_dark_themes_onto_tokens() {
        let palette = builtin(SYSTEM).dark.unwrap();
        let ansi = ansi_palette(&palette);
        assert_eq!(
            ansi[..8],
            [
                palette.bg,
                palette.danger,
                palette.success,
                palette.warning,
                palette.syntax.function,
                palette.syntax.keyword,
                palette.syntax.type_,
                palette.text,
            ]
        );
    }

    #[test]
    fn ansi_palette_swaps_black_and_white_on_light_themes() {
        let palette = builtin(SYSTEM).light;
        let ansi = ansi_palette(&palette);
        assert_eq!((ansi[0], ansi[7]), (palette.text, palette.bg));
    }

    #[test]
    fn bright_ansi_colors_are_about_15_percent_lighter() {
        let ansi = ansi_palette(&builtin(SYSTEM).dark.unwrap());
        for index in 0..8 {
            let gain = lightness(ansi[index + 8]) - lightness(ansi[index]);
            let expected = 0.15_f32.min(1. - lightness(ansi[index]));
            assert!((gain - expected).abs() < 0.01, "color {index}: {gain}");
        }
    }

    fn gpui_theme(palette: &Palette) -> Theme {
        let mut theme = Theme::default();
        theme.apply_config(&Rc::new(gpui_config("Test", palette)));
        theme
    }

    fn assert_same(actual: Hsla, expected: Rgba) {
        let actual = Rgba::from(actual);
        let close = |a: f32, b: f32| (a - b).abs() < 1. / 255.;
        assert!(
            close(actual.r, expected.r)
                && close(actual.g, expected.g)
                && close(actual.b, expected.b),
            "{actual:?} != {expected:?}"
        );
    }

    #[test]
    fn gpui_theme_colors_come_from_the_palette() {
        for palette in all_palettes() {
            let theme = gpui_theme(&palette);
            assert_same(theme.background, palette.bg);
            assert_same(theme.foreground, palette.text);
            assert_same(theme.muted_foreground, palette.muted);
            assert_same(theme.sidebar, palette.panel);
            assert_same(theme.title_bar, palette.panel);
            assert_same(theme.colors.list, palette.bg);
            assert_same(theme.ring, palette.accent);
            assert_same(theme.primary, palette.accent);
            assert_same(theme.primary_foreground, palette.on_accent);
            assert_same(theme.danger, palette.danger);
            assert_same(theme.red, palette.danger);
            assert_eq!(theme.mode.is_dark(), palette.mode == Mode::Dark);
        }
    }

    #[test]
    fn syntax_colors_come_from_the_palette_and_unlisted_kinds_use_text_or_muted() {
        let palette = builtin(SYSTEM).dark.unwrap();
        let theme = gpui_theme(&palette);
        let color = |kind: &str| theme.highlight_theme.style(kind).unwrap().color.unwrap();
        assert_same(color("keyword"), palette.syntax.keyword);
        assert_same(color("type"), palette.syntax.type_);
        assert_same(color("string.escape"), palette.syntax.string);
        assert_same(color("comment.doc"), palette.syntax.comment);
        assert_same(color("variable"), palette.text);
        assert_same(color("punctuation.bracket"), palette.muted);
    }

    #[test]
    fn gpui_config_uses_arial_for_the_ui_and_keeps_the_mono_font() {
        let config = gpui_config(SYSTEM, &builtin(SYSTEM).light);
        assert_eq!(config.font_family.as_deref(), Some("Arial"));
        assert_eq!(config.mono_font_family, None);
    }

    #[test]
    fn gpui_theme_has_square_corners() {
        let radius = gpui_theme(&builtin(SYSTEM).light).radius_tokens();
        assert_eq!([radius.sm, radius.md, radius.lg, radius.xl], [px(0.); 4]);
    }

    #[test]
    fn gpui_theme_has_no_shadows() {
        let theme = gpui_theme(&builtin(SYSTEM).dark.unwrap());
        let shadow = theme.shadow_tokens();
        assert!(!theme.shadow);
        assert!(shadow.sm.is_empty() && shadow.md.is_empty() && shadow.lg.is_empty());
    }
}
