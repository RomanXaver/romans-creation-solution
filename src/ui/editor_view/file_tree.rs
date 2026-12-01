use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use gpui_kit::SharedString;
use gpui_kit::component::tree::TreeItem;

#[derive(Default)]
struct Folder {
    folders: BTreeMap<String, Folder>,
    files: Vec<String>,
}

pub fn tree_items(files: &[PathBuf], expanded: &HashSet<SharedString>) -> Vec<TreeItem> {
    let mut root = Folder::default();
    for file in files {
        let mut parts: Vec<String> = file
            .iter()
            .map(|part| part.to_string_lossy().into_owned())
            .collect();
        let Some(name) = parts.pop() else {
            continue;
        };
        let folder = parts.into_iter().fold(&mut root, |folder, part| {
            folder.folders.entry(part).or_default()
        });
        folder.files.push(name);
    }
    folder_items(root, Path::new(""), expanded)
}

fn folder_items(folder: Folder, prefix: &Path, expanded: &HashSet<SharedString>) -> Vec<TreeItem> {
    let mut items = Vec::new();
    for (name, child) in folder.folders {
        let path = prefix.join(&name);
        let id = SharedString::from(path.to_string_lossy().into_owned());
        let children = folder_items(child, &path, expanded);
        items.push(
            TreeItem::new(id.clone(), name)
                .expanded(expanded.contains(&id))
                .children(children),
        );
    }
    let mut files = folder.files;
    files.sort();
    for name in files {
        let id = prefix.join(&name).to_string_lossy().into_owned();
        items.push(TreeItem::new(id, name));
    }
    items
}

#[cfg(test)]
mod tests {
    use super::*;

    fn describe(items: &[TreeItem], depth: usize, out: &mut Vec<String>) {
        for item in items {
            let marker = if item.is_expanded() { "+" } else { "" };
            out.push(format!(
                "{}{}{} [{}]",
                "  ".repeat(depth),
                item.label,
                marker,
                item.id
            ));
            describe(&item.children, depth + 1, out);
        }
    }

    #[test]
    fn folders_come_before_files_and_keep_their_expanded_state() {
        let files = [
            "README.md",
            "src/main.rs",
            "src/ui/view.rs",
            "Cargo.toml",
            "src/lib.rs",
        ]
        .map(PathBuf::from);
        let expanded = HashSet::from([SharedString::from("src")]);

        let items = tree_items(&files, &expanded);

        let mut lines = Vec::new();
        describe(&items, 0, &mut lines);
        assert_eq!(
            lines,
            vec![
                "src+ [src]",
                "  ui [src/ui]",
                "    view.rs [src/ui/view.rs]",
                "  lib.rs [src/lib.rs]",
                "  main.rs [src/main.rs]",
                "Cargo.toml [Cargo.toml]",
                "README.md [README.md]",
            ]
        );
    }
}
