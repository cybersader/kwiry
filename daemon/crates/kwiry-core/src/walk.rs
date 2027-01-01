use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use ignore::gitignore::Gitignore;
use ignore::{DirEntry, WalkBuilder};

use crate::extract::ExtractionCoverage;
use crate::format::SourceFormat;
use crate::model::{
    DiscoveredFile, IngestWarning, MAX_FILE_BYTES, SourceFormatCounts, VaultRegistration,
};
use crate::reconcile::EnumerationCompleteness;

const SKIPPED_DIRECTORIES: &[&str] = &[
    ".git",
    ".hg",
    ".svn",
    ".obsidian",
    ".trash",
    "node_modules",
    "target",
];

#[derive(Debug)]
pub(crate) struct EnumerationResult {
    pub files: Vec<DiscoveredFile>,
    pub warnings: Vec<IngestWarning>,
    pub completeness: EnumerationCompleteness,
    pub excluded: BTreeSet<String>,
    pub directories: DirectoryEvidence,
    pub skipped_files: usize,
    pub skipped_counts: SourceFormatCounts,
    pub ignore_rules: bool,
}

#[derive(Debug, Default)]
pub(crate) struct DirectoryEvidence {
    pub complete: BTreeSet<String>,
    pub seen_directories: BTreeSet<String>,
    pub unverified_entries: BTreeSet<String>,
}

impl DirectoryEvidence {
    /// The source was not discovered. A completed listing establishes absence
    /// for an unobserved file, or for a missing directory on its path. Names
    /// observed but not classified are not evidence of absence.
    pub(crate) fn proves_absent(&self, source: &str) -> bool {
        let mut child = Path::new(source);
        let mut is_source = true;
        while let Some(parent) = child.parent() {
            let child_path = child.to_str().expect("registered source path is UTF-8");
            let parent_path = parent.to_str().expect("registered source path is UTF-8");
            if self.complete.contains(parent_path)
                && !self.unverified_entries.contains(child_path)
                && (is_source || !self.seen_directories.contains(child_path))
            {
                return true;
            }
            child = parent;
            is_source = false;
        }
        false
    }
}

pub(crate) fn discover_vault(vault: &VaultRegistration) -> EnumerationResult {
    let mut files = Vec::new();
    let mut warnings = Vec::new();
    let mut defective = false;
    let mut skipped_files = 0;
    let mut skipped_counts = SourceFormatCounts::default();
    let root = vault.path.clone();
    let enclosing_git_root = root.ancestors().any(|dir| dir.join(".git").exists());
    let mut global_git_ignore: Option<bool> = None;
    let mut ignore_rules =
        detect_ancestor_ignore_rules(&root, enclosing_git_root, &mut global_git_ignore);
    let mut nested_git_roots: Vec<PathBuf> = Vec::new();

    let walker = WalkBuilder::new(&root)
        .hidden(true)
        .follow_links(false)
        .git_ignore(true)
        .git_exclude(true)
        .git_global(true)
        .filter_entry(keep_entry)
        .build();

    for result in walker {
        let entry = match result {
            Ok(entry) => entry,
            Err(error) => {
                defective = true;
                warnings.push(IngestWarning {
                    path: root.clone(),
                    message: error.to_string(),
                });
                continue;
            }
        };

        let Some(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            if !ignore_rules && entry.depth() > 0 {
                let dir = entry.path();
                if file_has_ignore_rules(&dir.join(".ignore")) {
                    ignore_rules = true;
                } else {
                    let has_git = dir.join(".git").exists();
                    let in_git = enclosing_git_root
                        || has_git
                        || nested_git_roots.iter().any(|root| dir.starts_with(root));
                    if has_git {
                        nested_git_roots.push(dir.to_path_buf());
                    }
                    if (in_git && file_has_ignore_rules(&dir.join(".gitignore")))
                        || (has_git
                            && (file_has_ignore_rules(&dir.join(".git/info/exclude"))
                                || global_git_ignore_active(&mut global_git_ignore)))
                    {
                        ignore_rules = true;
                    }
                }
            }
            continue;
        }
        if !file_type.is_file() || file_type.is_symlink() {
            continue;
        }

        let path = entry.into_path();
        let Some(extension) = normalized_extension(&path) else {
            continue;
        };
        let format = SourceFormat::from_extension(&extension)
            .expect("normalized extension belongs to the closed format registry");

        let metadata = match fs::metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) => {
                if let Some(warning) = classify_metadata_error(&path, error) {
                    defective = true;
                    skipped_counts.record(format, ExtractionCoverage::Unreadable);
                    warnings.push(warning);
                }
                continue;
            }
        };

        if metadata.len() > MAX_FILE_BYTES && format != SourceFormat::Html {
            skipped_files += 1;
            skipped_counts.record(format, ExtractionCoverage::Unreadable);
            warnings.push(IngestWarning {
                path: path.clone(),
                message: format!(
                    "skipped file larger than {} bytes ({})",
                    MAX_FILE_BYTES,
                    metadata.len()
                ),
            });
            continue;
        }

        let relative_path = match path.strip_prefix(&root) {
            Ok(relative) => {
                let components: Option<Vec<_>> = relative
                    .components()
                    .map(|component| component.as_os_str().to_str())
                    .collect();
                let Some(components) = components else {
                    skipped_files += 1;
                    skipped_counts.record(format, ExtractionCoverage::Unreadable);
                    warnings.push(IngestWarning {
                        path: path.clone(),
                        message: "skipped path that is not valid UTF-8".to_owned(),
                    });
                    continue;
                };
                components.join("/")
            }
            Err(error) => {
                defective = true;
                warnings.push(IngestWarning {
                    path: path.clone(),
                    message: error.to_string(),
                });
                continue;
            }
        };
        let modified = metadata
            .modified()
            .ok()
            .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok());
        let mtime = modified.as_ref().map_or(0, std::time::Duration::as_secs);
        let mtime_nanos = modified.map_or(0, |duration| duration.as_nanos());

        files.push(DiscoveredFile {
            absolute_path: path,
            relative_path,
            extension,
            byte_length: metadata.len(),
            mtime,
            mtime_nanos,
        });
    }

    files.sort_by(|left, right| left.relative_path.cmp(&right.relative_path));
    let completeness = if defective {
        EnumerationCompleteness::Defective
    } else {
        EnumerationCompleteness::Complete
    };
    EnumerationResult {
        files,
        warnings,
        completeness,
        excluded: BTreeSet::new(),
        directories: DirectoryEvidence::default(),
        skipped_files,
        skipped_counts,
        ignore_rules,
    }
}

fn detect_ancestor_ignore_rules(
    root: &Path,
    enclosing_git_root: bool,
    global_git_ignore: &mut Option<bool>,
) -> bool {
    if root
        .ancestors()
        .any(|dir| file_has_ignore_rules(&dir.join(".ignore")))
    {
        return true;
    }
    if !enclosing_git_root {
        return false;
    }
    for dir in root.ancestors() {
        if file_has_ignore_rules(&dir.join(".gitignore")) {
            return true;
        }
        if dir.join(".git").exists() {
            if file_has_ignore_rules(&dir.join(".git/info/exclude")) {
                return true;
            }
            break;
        }
    }
    global_git_ignore_active(global_git_ignore)
}

fn file_has_ignore_rules(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    let (matcher, _) = Gitignore::new(path);
    matcher.num_ignores() > 0
}

fn global_git_ignore_active(cached: &mut Option<bool>) -> bool {
    *cached.get_or_insert_with(|| {
        let (matcher, _) = Gitignore::global();
        matcher.num_ignores() > 0
    })
}

fn classify_metadata_error(path: &Path, error: std::io::Error) -> Option<IngestWarning> {
    if error.kind() == std::io::ErrorKind::NotFound {
        return None;
    }
    Some(IngestWarning {
        path: path.to_path_buf(),
        message: error.to_string(),
    })
}

fn keep_entry(entry: &DirEntry) -> bool {
    if entry.depth() == 0 {
        return true;
    }

    if !entry.file_type().is_some_and(|kind| kind.is_dir()) {
        return true;
    }

    let name = entry.file_name().to_string_lossy();
    !SKIPPED_DIRECTORIES.contains(&name.as_ref())
}

fn normalized_extension(path: &Path) -> Option<String> {
    SourceFormat::from_extractable_path(path)?;
    Some(path.extension()?.to_str()?.to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::tempdir;

    use super::*;

    #[test]
    fn discovery_is_sorted_and_skips_hidden_and_unsupported_files() {
        let temporary = tempdir().unwrap();
        fs::write(temporary.path().join("z.md"), "z").unwrap();
        fs::write(temporary.path().join("a.TXT"), "a").unwrap();
        fs::write(temporary.path().join("dashboard.base"), "views: []").unwrap();
        fs::write(temporary.path().join("board.canvas"), "{}").unwrap();
        fs::write(temporary.path().join("report.docx"), "docx").unwrap();
        fs::write(temporary.path().join("paper.PDF"), "pdf").unwrap();
        fs::write(temporary.path().join("image.png"), "png").unwrap();
        fs::create_dir(temporary.path().join(".hidden")).unwrap();
        fs::write(temporary.path().join(".hidden/secret.md"), "secret").unwrap();
        let vault = VaultRegistration {
            snapshot_id: None,
            id: "fixture".into(),
            path: temporary.path().to_path_buf(),
            room: None,
        };

        let result = discover_vault(&vault);
        let paths: Vec<_> = result
            .files
            .iter()
            .map(|file| file.relative_path.as_str())
            .collect();
        assert_eq!(
            paths,
            [
                "a.TXT",
                "board.canvas",
                "dashboard.base",
                // PDF is admitted, so an uppercase extension is discovered the
                // same way `a.TXT` is; only `image.png` stays unsupported.
                "paper.PDF",
                "report.docx",
                "z.md"
            ]
        );
        assert!(result.warnings.is_empty());
        assert_eq!(result.completeness, EnumerationCompleteness::Complete);
    }

    #[test]
    fn oversized_and_non_utf8_files_warn_without_marking_walk_defective() {
        let temporary = tempdir().unwrap();
        fs::File::create(temporary.path().join("oversized.md"))
            .unwrap()
            .set_len(MAX_FILE_BYTES + 1)
            .unwrap();
        fs::File::create(temporary.path().join("oversized.html"))
            .unwrap()
            .set_len(MAX_FILE_BYTES + 1)
            .unwrap();
        #[cfg(unix)]
        {
            use std::ffi::OsStr;
            use std::os::unix::ffi::OsStrExt;

            let non_utf8 = temporary.path().join(OsStr::from_bytes(b"bad-\xff.md"));
            fs::write(non_utf8, "non utf8 path").unwrap();
        }
        let vault = VaultRegistration {
            snapshot_id: None,
            id: "fixture".into(),
            path: temporary.path().to_path_buf(),
            room: None,
        };

        let result = discover_vault(&vault);

        assert_eq!(
            result
                .files
                .iter()
                .map(|file| file.relative_path.as_str())
                .collect::<Vec<_>>(),
            ["oversized.html"]
        );
        let expected_warnings = if cfg!(unix) { 2 } else { 1 };
        assert_eq!(result.warnings.len(), expected_warnings);
        assert_eq!(result.skipped_files, expected_warnings);
        assert_eq!(result.completeness, EnumerationCompleteness::Complete);
    }

    #[test]
    fn vanished_file_metadata_error_is_treated_as_absent() {
        let missing = std::io::Error::from(std::io::ErrorKind::NotFound);
        assert!(classify_metadata_error(Path::new("gone.md"), missing).is_none());

        let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        assert!(classify_metadata_error(Path::new("locked.md"), denied).is_some());
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_subdirectory_marks_enumeration_defective() {
        use std::os::unix::fs::PermissionsExt;

        if unsafe { libc::geteuid() == 0 } {
            return;
        }
        let temporary = tempdir().unwrap();
        let blocked = temporary.path().join("blocked");
        fs::create_dir(&blocked).unwrap();
        fs::write(blocked.join("inside.md"), "inside").unwrap();
        struct RestoreMode(std::path::PathBuf, u32);
        impl Drop for RestoreMode {
            fn drop(&mut self) {
                let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(self.1));
            }
        }
        let _restore = RestoreMode(blocked.clone(), 0o755);
        fs::set_permissions(&blocked, fs::Permissions::from_mode(0o000)).unwrap();

        let vault = VaultRegistration {
            snapshot_id: None,
            id: "fixture".into(),
            path: temporary.path().to_path_buf(),
            room: None,
        };
        let result = discover_vault(&vault);

        assert!(!result.warnings.is_empty());
        assert_eq!(result.completeness, EnumerationCompleteness::Defective);
    }

    fn discover_paths_and_ignore_flag(root: &Path) -> (Vec<String>, bool) {
        let vault = VaultRegistration {
            snapshot_id: None,
            id: "fixture".into(),
            path: root.to_path_buf(),
            room: None,
        };
        let result = discover_vault(&vault);
        let paths = result
            .files
            .into_iter()
            .map(|file| file.relative_path)
            .collect();
        (paths, result.ignore_rules)
    }

    #[test]
    fn gitignore_in_vault_and_parent_applies_inside_git_repo_and_stops_at_git_root() {
        let temporary = tempdir().unwrap();
        let outer = temporary.path();
        let repo = outer.join("repo");
        let vault = repo.join("vault");
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::create_dir_all(&vault).unwrap();
        fs::write(outer.join(".gitignore"), "above_root.md\n").unwrap();
        fs::write(repo.join(".gitignore"), "from_parent.md\n").unwrap();
        fs::write(vault.join(".gitignore"), "from_vault.md\n").unwrap();
        for name in [
            "keep.md",
            "from_vault.md",
            "from_parent.md",
            "above_root.md",
        ] {
            fs::write(vault.join(name), name).unwrap();
        }

        let (paths, ignore_rules) = discover_paths_and_ignore_flag(&vault);
        assert_eq!(paths, ["above_root.md", "keep.md"]);
        assert!(ignore_rules);
    }

    #[test]
    fn git_info_exclude_applies_inside_git_repo() {
        let temporary = tempdir().unwrap();
        let repo = temporary.path().join("repo");
        let vault = repo.join("vault");
        fs::create_dir_all(repo.join(".git/info")).unwrap();
        fs::create_dir_all(&vault).unwrap();
        fs::write(repo.join(".git/info/exclude"), "excluded.md\n").unwrap();
        fs::write(vault.join("excluded.md"), "excluded").unwrap();
        fs::write(vault.join("keep.md"), "keep").unwrap();

        let (paths, ignore_rules) = discover_paths_and_ignore_flag(&vault);
        assert_eq!(paths, ["keep.md"]);
        assert!(ignore_rules);
    }

    #[test]
    fn gitignore_does_not_apply_outside_git_repository() {
        let temporary = tempdir().unwrap();
        assert!(
            !temporary
                .path()
                .ancestors()
                .any(|dir| dir.join(".git").exists() || dir.join(".jj").exists()),
            "tempdir must sit outside any git repository for this proof"
        );
        let vault = temporary.path().join("vault");
        fs::create_dir(&vault).unwrap();
        fs::write(vault.join(".gitignore"), "ignored.md\n").unwrap();
        fs::write(vault.join("ignored.md"), "ignored").unwrap();
        fs::write(vault.join("keep.md"), "keep").unwrap();

        let (paths, ignore_rules) = discover_paths_and_ignore_flag(&vault);
        assert_eq!(paths, ["ignored.md", "keep.md"]);
        assert!(!ignore_rules);
    }

    #[test]
    fn dot_ignore_applies_outside_git_repository_and_in_parent() {
        let temporary = tempdir().unwrap();
        let outer = temporary.path();
        let vault = outer.join("vault");
        fs::create_dir(&vault).unwrap();
        fs::write(outer.join(".ignore"), "from_parent_ignore.md\n").unwrap();
        fs::write(vault.join(".ignore"), "from_vault_ignore.md\n").unwrap();
        for name in ["keep.md", "from_parent_ignore.md", "from_vault_ignore.md"] {
            fs::write(vault.join(name), name).unwrap();
        }

        let (paths, ignore_rules) = discover_paths_and_ignore_flag(&vault);
        assert_eq!(paths, ["keep.md"]);
        assert!(ignore_rules);
    }

    #[test]
    fn comment_only_ignore_file_does_not_report_active_ignore_rules() {
        let temporary = tempdir().unwrap();
        let vault = temporary.path().join("vault");
        fs::create_dir(&vault).unwrap();
        fs::write(vault.join(".ignore"), "# comment only\n\n!keep.md\n").unwrap();
        fs::write(vault.join("keep.md"), "keep").unwrap();

        let (paths, ignore_rules) = discover_paths_and_ignore_flag(&vault);
        assert_eq!(paths, ["keep.md"]);
        assert!(!ignore_rules);
    }
}
