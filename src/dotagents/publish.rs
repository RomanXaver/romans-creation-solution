#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::git::remote_fixture::remote;
    use crate::git::run;

    fn change(path: &str, message: &str) -> Change {
        Change {
            paths: vec![PathBuf::from(path)],
            message: message.to_string(),
        }
    }

    #[test]
    fn only_the_changed_skill_is_pushed_on_a_new_branch() {
        let r = remote();
        r.push_commit("skills/plan/SKILL.md", "old\n");
        run(&r.clone, &["pull", "-q", "--ff-only"]);
        r.write("skills/plan/SKILL.md", "new\n");
        r.write("a.txt", "local edit\n");
        r.write("scratch.txt", "untracked\n");
        let branch = run(&r.clone, &["rev-parse", "--abbrev-ref", "HEAD"]);
        let head = run(&r.clone, &["rev-parse", "HEAD"]);
        let status = r.clone_status();

        let commit = push_change(
            &r.clone,
            &change("skills/plan", "docs(skills): update plan"),
            "rcs/test",
        )
        .unwrap()
        .unwrap();

        assert_eq!(
            run(&r.origin, &["show", "rcs/test:skills/plan/SKILL.md"]),
            "new\n"
        );
        assert_eq!(run(&r.origin, &["show", "rcs/test:a.txt"]), "a\n");
        assert_eq!(
            run(&r.origin, &["show", "--name-only", "--format=", "rcs/test"]),
            "skills/plan/SKILL.md\n"
        );
        assert_eq!(
            run(&r.origin, &["log", "-1", "--format=%s", "rcs/test"]),
            "docs(skills): update plan\n"
        );
        assert_eq!(run(&r.origin, &["rev-parse", "rcs/test"]).trim(), commit);
        assert_eq!(
            run(&r.clone, &["rev-parse", "--abbrev-ref", "HEAD"]),
            branch
        );
        assert_eq!(run(&r.clone, &["rev-parse", "HEAD"]), head);
        assert_eq!(r.clone_status(), status);
    }

    #[test]
    fn nothing_is_pushed_when_the_skill_matches_main() {
        let r = remote();
        r.push_commit("skills/plan/SKILL.md", "same\n");
        run(&r.clone, &["pull", "-q", "--ff-only"]);
        r.write("a.txt", "local edit\n");

        let pushed = push_change(
            &r.clone,
            &change("skills/plan", "docs(skills): update plan"),
            "rcs/test",
        )
        .unwrap();

        assert_eq!(pushed, None);
        assert_eq!(run(&r.origin, &["branch", "--list", "rcs/test"]), "");
    }

    #[test]
    fn a_deleted_skill_folder_is_removed_in_the_commit() {
        let r = remote();
        r.push_commit("skills/old/SKILL.md", "old\n");
        r.push_commit("skills/old/notes.md", "notes\n");
        run(&r.clone, &["pull", "-q", "--ff-only"]);
        std::fs::remove_dir_all(r.clone.join("skills/old")).unwrap();

        push_change(
            &r.clone,
            &change("skills/old", "docs(skills): delete old"),
            "rcs/test",
        )
        .unwrap()
        .unwrap();

        assert_eq!(
            run(&r.origin, &["ls-tree", "-r", "--name-only", "rcs/test"]),
            "a.txt\n"
        );
        assert_eq!(
            run(&r.origin, &["log", "-1", "--format=%s", "rcs/test"]),
            "docs(skills): delete old\n"
        );
    }

    #[test]
    fn is_merged_is_true_once_main_contains_the_commit() {
        let r = remote();
        r.write("skills/plan/SKILL.md", "new\n");
        let commit = push_change(
            &r.clone,
            &change("skills/plan", "docs(skills): add plan"),
            "rcs/test",
        )
        .unwrap()
        .unwrap();

        assert!(!is_merged(&r.clone, &commit).unwrap());

        run(
            &r.clone,
            &["push", "-q", "origin", &format!("{commit}:refs/heads/main")],
        );

        assert!(is_merged(&r.clone, &commit).unwrap());
    }
}
