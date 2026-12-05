//! `@` composer file picker (#363, v1: path insert only).
//!
//! Scans the ACTIVE workspace root on the machine octoscode runs on and feeds
//! the searchable `file-picker` menu (see `menu::providers::file_picker_menu`).
//! Selecting a row inserts the file's RELATIVE path at the composer cursor —
//! no file contents are read or embedded, and no protocol traffic is involved.
//!
//! The walk is breadth-first (shallow paths surface first, which is what a
//! picker wants), sorted per directory for deterministic ordering, and bounded
//! by [`FILE_PICKER_MAX_FILES`] / [`FILE_PICKER_MAX_DEPTH`] plus a directory
//! visit budget so a pathological tree can never stall the render loop. `.git`
//! and the ubiquitous dependency/build trees (`target`, `node_modules`) are
//! skipped — with a ~2000-entry cap they would otherwise flood out the source
//! files the picker exists to find. Symlinks are skipped entirely (no cycle
//! chasing, no walking out of the workspace).

use std::path::{Path, PathBuf};

/// Maximum number of files the picker lists (the "~2000 entries" cap).
pub const FILE_PICKER_MAX_FILES: usize = 2000;
/// Maximum directory depth below the workspace root that is walked.
pub const FILE_PICKER_MAX_DEPTH: usize = 16;
/// Budget of directories visited per scan, so a wide tree of empty/filtered
/// directories still terminates promptly even before the file cap is hit.
const FILE_PICKER_MAX_DIRS: usize = 2000;

/// Directory names that are never descended into. `.git` per the picker spec;
/// `target` / `node_modules` because either one routinely holds tens of
/// thousands of generated files that would exhaust the entry cap before the
/// project's real sources are reached.
const SKIPPED_DIRS: [&str; 3] = [".git", "target", "node_modules"];

/// Snapshot of one `@` picker opening: the root that was scanned (display
/// form) and the relative paths found under it. Rebuilt on every open — the
/// picker never serves a stale tree from an earlier `@`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilePickerState {
    /// Display form of the scanned workspace root.
    pub root: String,
    /// Relative paths (always `/`-separated) in breadth-first, per-directory
    /// alphabetical order.
    pub files: Vec<String>,
    /// Whether any cap (files / depth / directory budget) truncated the scan.
    pub truncated: bool,
}

impl FilePickerState {
    /// Scan `root` and build the picker snapshot.
    pub fn scan(root: &Path) -> Self {
        let (files, truncated) = scan_workspace_files(root);
        Self {
            root: root.display().to_string(),
            files,
            truncated,
        }
    }
}

/// Walk `root` breadth-first and return `(relative_paths, truncated)`.
///
/// Paths are `/`-joined relative to `root` regardless of platform so the
/// inserted prompt text is stable. Entries within each directory are sorted by
/// name; directories in [`SKIPPED_DIRS`] and all symlinks are skipped.
pub fn scan_workspace_files(root: &Path) -> (Vec<String>, bool) {
    use ignore::gitignore::{Gitignore, GitignoreBuilder};
    use std::collections::VecDeque;

    if !root.is_dir() {
        return (Vec::new(), false);
    }

    fn load_gitignore(dir: &Path, file_name: &str) -> Option<Gitignore> {
        let candidate = dir.join(file_name);
        if !candidate.is_file() {
            return None;
        }
        let mut builder = GitignoreBuilder::new(dir);
        let _ = builder.add(&candidate);
        builder.build().ok()
    }

    let mut root_matchers: Vec<Gitignore> = Vec::new();
    let exclude = root.join(".git").join("info").join("exclude");
    if exclude.is_file() {
        let mut builder = GitignoreBuilder::new(root);
        let _ = builder.add(&exclude);
        if let Ok(gi) = builder.build() {
            root_matchers.push(gi);
        }
    }
    if let Some(gi) = load_gitignore(root, ".gitignore") {
        root_matchers.push(gi);
    }
    if let Some(gi) = load_gitignore(root, ".ignore") {
        root_matchers.push(gi);
    }

    let is_ignored = |matchers: &[Gitignore], path: &Path, is_dir: bool| -> bool {
        let mut ignored = false;
        for matcher in matchers {
            match matcher.matched(path, is_dir) {
                ignore::Match::Ignore(_) => ignored = true,
                ignore::Match::Whitelist(_) => ignored = false,
                ignore::Match::None => {}
            }
        }
        ignored
    };

    // True breadth-first traversal: guarantees shallow root/sibling files are
    // ALWAYS visited before a deep subtree can exhaust `FILE_PICKER_MAX_FILES`
    // or `FILE_PICKER_MAX_DIRS`, while honoring `.gitignore` / `.ignore`.
    let mut queue: VecDeque<(PathBuf, usize, Vec<Gitignore>)> = VecDeque::new();
    queue.push_back((root.to_path_buf(), 0, root_matchers));

    let mut files: Vec<String> = Vec::new();
    let mut truncated = false;
    let mut dirs_visited = 0usize;

    while let Some((dir, depth, matchers)) = queue.pop_front() {
        if depth >= FILE_PICKER_MAX_DEPTH {
            continue;
        }
        dirs_visited += 1;
        if dirs_visited > FILE_PICKER_MAX_DIRS {
            truncated = true;
            break;
        }
        let Ok(read_dir) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut child_files: Vec<(String, PathBuf)> = Vec::new();
        let mut child_dirs: Vec<(String, PathBuf)> = Vec::new();

        for entry in read_dir.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = entry.path();
            if ft.is_dir() {
                if SKIPPED_DIRS.contains(&name.as_str()) {
                    continue;
                }
                if is_ignored(&matchers, &path, true) {
                    continue;
                }
                child_dirs.push((name, path));
            } else if ft.is_file() {
                if is_ignored(&matchers, &path, false) {
                    continue;
                }
                child_files.push((name, path));
            }
        }

        child_files.sort_by(|a, b| a.0.cmp(&b.0));
        child_dirs.sort_by(|a, b| a.0.cmp(&b.0));

        for (_, path) in child_files {
            if files.len() >= FILE_PICKER_MAX_FILES {
                truncated = true;
                break;
            }
            let Ok(rel_path) = path.strip_prefix(root) else {
                continue;
            };
            let rel = rel_path
                .components()
                .map(|c| c.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");
            if !rel.is_empty() {
                files.push(rel);
            }
        }
        if truncated {
            break;
        }

        for (_, subdir) in child_dirs {
            let mut sub_matchers = matchers.clone();
            if let Some(gi) = load_gitignore(&subdir, ".gitignore") {
                sub_matchers.push(gi);
            }
            if let Some(gi) = load_gitignore(&subdir, ".ignore") {
                sub_matchers.push(gi);
            }
            queue.push_back((subdir, depth + 1, sub_matchers));
        }
    }

    (files, truncated)
}

/// Split an `@file#L10-20` mention query into `(path_query, optional_line_range)`.
pub fn parse_file_mention_query(raw: &str) -> (&str, Option<&str>) {
    if let Some((path, range)) = raw.split_once('#')
        && !range.is_empty()
    {
        return (path, Some(range));
    }
    (raw, None)
}

/// Rank candidate paths against `query` using `crate::fuzzy::fuzzy_match`.
pub fn rank_files_fuzzy(files: &[String], query: &str) -> Vec<(usize, crate::fuzzy::FuzzyMatch)> {
    let (path_query, _) = parse_file_mention_query(query);
    let mut ranked: Vec<(usize, crate::fuzzy::FuzzyMatch)> = files
        .iter()
        .enumerate()
        .filter_map(|(idx, path)| crate::fuzzy::fuzzy_match(path_query, path).map(|m| (idx, m)))
        .collect();
    ranked.sort_by(|a, b| b.1.score.cmp(&a.1.score).then_with(|| a.0.cmp(&b.0)));
    ranked
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    /// Minimal self-cleaning temp dir (repo convention — no tempfile dep).
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let mut dir = std::env::temp_dir();
            dir.push(format!(
                "octoscode-file-picker-{tag}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .expect("clock after epoch")
                    .as_nanos()
            ));
            fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn touch(root: &Path, rel: &str) {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create parent dirs");
        }
        fs::write(&path, b"x").expect("write file");
    }

    #[test]
    fn scan_lists_relative_paths_breadth_first_and_sorted() {
        let dir = TempDir::new("order");
        touch(dir.path(), "b.rs");
        touch(dir.path(), "a.rs");
        touch(dir.path(), "sub/inner.rs");

        let (files, truncated) = scan_workspace_files(dir.path());

        assert_eq!(files, vec!["a.rs", "b.rs", "sub/inner.rs"]);
        assert!(!truncated);
    }

    #[test]
    fn scan_skips_git_target_and_node_modules() {
        let dir = TempDir::new("skips");
        touch(dir.path(), "keep.rs");
        touch(dir.path(), ".git/config");
        touch(dir.path(), "target/debug/artifact");
        touch(dir.path(), "node_modules/pkg/index.js");
        // A nested `.git` (submodule/worktree layout) is skipped too.
        touch(dir.path(), "sub/.git/HEAD");
        touch(dir.path(), "sub/kept.txt");

        let (files, _) = scan_workspace_files(dir.path());

        assert_eq!(files, vec!["keep.rs", "sub/kept.txt"]);
    }

    #[test]
    fn scan_includes_dotfiles_but_not_symlinks() {
        let dir = TempDir::new("dotfiles");
        touch(dir.path(), ".gitignore");
        #[cfg(unix)]
        {
            touch(dir.path(), "real.txt");
            std::os::unix::fs::symlink(dir.path().join("real.txt"), dir.path().join("link.txt"))
                .expect("create symlink");
        }

        let (files, _) = scan_workspace_files(dir.path());

        assert!(files.contains(&".gitignore".to_string()));
        #[cfg(unix)]
        {
            assert!(files.contains(&"real.txt".to_string()));
            assert!(!files.contains(&"link.txt".to_string()));
        }
    }

    #[test]
    fn scan_truncates_at_file_cap() {
        let dir = TempDir::new("cap");
        for i in 0..(FILE_PICKER_MAX_FILES + 5) {
            touch(dir.path(), &format!("f{i:05}.txt"));
        }

        let (files, truncated) = scan_workspace_files(dir.path());

        assert_eq!(files.len(), FILE_PICKER_MAX_FILES);
        assert!(truncated);
    }

    #[test]
    fn scan_missing_root_is_empty_not_error() {
        let dir = TempDir::new("gone");
        let missing = dir.path().join("does-not-exist");

        let (files, truncated) = scan_workspace_files(&missing);

        assert!(files.is_empty());
        assert!(!truncated);
    }

    #[test]
    fn state_scan_records_display_root() {
        let dir = TempDir::new("state");
        touch(dir.path(), "x.txt");

        let state = FilePickerState::scan(dir.path());

        assert_eq!(state.root, dir.path().display().to_string());
        assert_eq!(state.files, vec!["x.txt"]);
        assert!(!state.truncated);
    }

    #[test]
    fn scan_respects_gitignore_and_ranks_fuzzy_queries() {
        let dir = TempDir::new("gitignore");
        std::fs::write(
            dir.path().join(".gitignore"),
            "ignored_dir/
*.log
",
        )
        .expect("write");
        touch(dir.path(), "src/event_loop.rs");
        touch(dir.path(), "ignored_dir/secret.txt");
        touch(dir.path(), "debug.log");

        let (files, _) = scan_workspace_files(dir.path());
        assert!(files.contains(&"src/event_loop.rs".to_string()));
        assert!(!files.contains(&"ignored_dir/secret.txt".to_string()));
        assert!(!files.contains(&"debug.log".to_string()));

        let (q, range) = parse_file_mention_query("evlp#L10-20");
        assert_eq!(q, "evlp");
        assert_eq!(range, Some("L10-20"));
        let ranked = rank_files_fuzzy(&files, "evlp#L10-20");
        assert_eq!(files[ranked[0].0], "src/event_loop.rs");
    }

    #[test]
    fn scan_preserves_shallow_root_files_even_with_huge_sibling_subtree() {
        let dir = tempfile::tempdir().unwrap();
        let deep = dir.path().join("a_deep_subtree");
        std::fs::create_dir_all(&deep).unwrap();
        for i in 0..(FILE_PICKER_MAX_FILES + 50) {
            std::fs::write(deep.join(format!("f_{i:04}.txt")), "x").unwrap();
        }
        std::fs::write(dir.path().join("zzz_root.rs"), "fn main() {}").unwrap();

        let (files, truncated) = scan_workspace_files(dir.path());
        assert!(truncated);
        assert!(
            files.iter().any(|f| f == "zzz_root.rs"),
            "root file zzz_root.rs must survive BFS cap before deep subtree fills it"
        );
    }
}
