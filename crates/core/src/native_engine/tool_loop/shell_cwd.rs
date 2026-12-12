//! The working directory that Bash calls share, and its rollback.
use super::*;

/// The saved foreground-shell working directory of one session, staged for a
/// host-authorized workspace move.
///
/// Candidates are listed and validated before any rename. Only the exact plain
/// session file and the exact WSL-suffixed file that `safe_cwd` creates are
/// staged; stale backups and other sessions are never touched. A staging
/// failure restores every entry staged so far and reports both the original
/// error and any rollback problem. Committing removes the backups; after a
/// committed database move a cleanup failure is reported but never restores a
/// cache that no longer matches the database. This is not a claim of
/// crash-atomicity across the database and filesystem.
pub struct ShellCwdReset {
    backups: Vec<(std::path::PathBuf, std::path::PathBuf)>,
}

/// Filesystem operations used while staging the saved shell state. Tests inject
/// deterministic failures through this seam instead of relying on permissions
/// or timing.
pub(crate) trait ShellCwdFs {
    /// Returns every entry name in `directory`, or `None` when the directory
    /// does not exist. Every entry is read before the caller mutates anything.
    fn list(&self, directory: &std::path::Path) -> Result<Option<Vec<std::ffi::OsString>>>;
    fn rename(&self, from: &std::path::Path, to: &std::path::Path) -> std::io::Result<()>;
    fn link(&self, from: &std::path::Path, to: &std::path::Path) -> std::io::Result<()>;
    fn remove_file(&self, path: &std::path::Path) -> std::io::Result<()>;
    fn exists(&self, path: &std::path::Path) -> bool;
}

#[derive(Default)]
pub(crate) struct RealShellCwdFs;

impl ShellCwdFs for RealShellCwdFs {
    fn list(&self, directory: &std::path::Path) -> Result<Option<Vec<std::ffi::OsString>>> {
        let entries = match std::fs::read_dir(directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "Cannot list the shell state directory {}",
                        directory.display()
                    )
                })
            }
        };
        let mut names = Vec::new();
        for entry in entries {
            names.push(
                entry
                    .with_context(|| {
                        format!("Cannot read a shell state entry in {}", directory.display())
                    })?
                    .file_name(),
            );
        }
        Ok(Some(names))
    }

    fn rename(&self, from: &std::path::Path, to: &std::path::Path) -> std::io::Result<()> {
        std::fs::rename(from, to)
    }

    fn link(&self, from: &std::path::Path, to: &std::path::Path) -> std::io::Result<()> {
        std::fs::hard_link(from, to)
    }

    fn remove_file(&self, path: &std::path::Path) -> std::io::Result<()> {
        std::fs::remove_file(path)
    }

    fn exists(&self, path: &std::path::Path) -> bool {
        // An unreadable destination is treated as present: rolling back must
        // never overwrite state that might have been recreated.
        path.try_exists().unwrap_or(true)
    }
}

/// Mirrors the production state name: `safe_cwd` uses
/// `Path::with_extension("wsl-<16 lowercase hex>")` only for a plain session
/// id. An id containing a dot would share that WSL name with another session,
/// so only the unambiguous plain form is accepted (conversation ids are UUIDs).
fn shell_state_name_is_ours(session: &str, name: &std::ffi::OsStr) -> bool {
    if name == std::ffi::OsStr::new(session) {
        return true;
    }
    if std::path::Path::new(session).extension().is_some() {
        return false;
    }
    let Some(text) = name.to_str() else {
        return false;
    };
    let Some(hash) = text
        .strip_prefix(session)
        .and_then(|rest| rest.strip_prefix(".wsl-"))
    else {
        return false;
    };
    hash.len() == 16
        && hash
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// Restores one staged file without overwriting an active state that was
/// created again while the move was in flight. A hard link is the no-clobber
/// primitive: it fails atomically if the destination appeared. There is no
/// overwrite-capable fallback; an unavailable filesystem reports an explicit
/// recovery error and keeps the staged copy.
fn restore_shell_state(
    fs: &dyn ShellCwdFs,
    original: &std::path::Path,
    backup: &std::path::Path,
) -> Result<()> {
    let conflict = || {
        anyhow!(
            "the active shell state was created again; refusing to overwrite it (staged copy at {})",
            backup.display()
        )
    };
    if fs.exists(original) {
        return Err(conflict());
    }
    match fs.link(backup, original) {
        Ok(()) => fs.remove_file(backup).with_context(|| {
            format!(
                "the shell state {} was restored but its staged duplicate {} could not be removed",
                original.display(),
                backup.display()
            )
        }),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Err(conflict()),
        Err(link_error) => Err(anyhow!(
            "Cannot restore the shell state {} without replacing it: the filesystem cannot create a no-clobber link ({link_error}); the staged copy remains at {}",
            original.display(),
            backup.display()
        )),
    }
}

impl ShellCwdReset {
    pub fn prepare(data_dir: &std::path::Path, session: &str) -> Result<Self> {
        Self::prepare_with(&RealShellCwdFs, data_dir, session)
    }

    pub(crate) fn prepare_with(
        fs: &dyn ShellCwdFs,
        data_dir: &std::path::Path,
        session: &str,
    ) -> Result<Self> {
        anyhow::ensure!(
            !session.is_empty()
                && session != "."
                && session != ".."
                && !session.contains(['/', '\\']),
            "Invalid session ID for shell state"
        );
        let directory = data_dir.join("state/shell-cwd");
        let Some(names) = fs.list(&directory)? else {
            return Ok(Self {
                backups: Vec::new(),
            });
        };
        let mut candidates: Vec<_> = names
            .into_iter()
            .filter(|name| shell_state_name_is_ours(session, name))
            .map(|name| directory.join(name))
            .collect();
        // A stable order makes which entry fails deterministic; the directory
        // is not read again after the first rename.
        candidates.sort();
        let mut reset = Self {
            backups: Vec::new(),
        };
        for original in candidates {
            let name = original
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            let backup = original.with_file_name(format!("{name}.stale-{}", uuid::Uuid::new_v4()));
            if let Err(error) = fs.rename(&original, &backup) {
                let primary = anyhow::Error::new(error).context(format!(
                    "Cannot stage the shell state {}",
                    original.display()
                ));
                let rollback = reset.rollback(fs);
                return Err(if rollback.is_empty() {
                    primary
                } else {
                    primary.context(format!(
                        "rolling back the staged shell state also failed: {}",
                        rollback.join("; ")
                    ))
                });
            }
            reset.backups.push((original, backup));
        }
        Ok(reset)
    }

    /// Undoes every staged rename, attempting all of them. Failures are
    /// returned as text; each failed backup stays where it is.
    fn rollback(&mut self, fs: &dyn ShellCwdFs) -> Vec<String> {
        let staged = std::mem::take(&mut self.backups);
        let mut failures = Vec::new();
        for (original, backup) in staged {
            if let Err(error) = restore_shell_state(fs, &original, &backup) {
                let kept = if fs.exists(&backup) {
                    format!("; the staged copy remains at {}", backup.display())
                } else {
                    String::new()
                };
                failures.push(format!("{}: {error:#}{kept}", original.display()));
            }
        }
        failures
    }

    /// Puts every staged file back after the database move failed.
    pub fn restore(self) -> Result<()> {
        self.restore_with(&RealShellCwdFs)
    }

    pub(crate) fn restore_with(mut self, fs: &dyn ShellCwdFs) -> Result<()> {
        let failures = self.rollback(fs);
        if failures.is_empty() {
            Ok(())
        } else {
            Err(anyhow!(
                "the shell state could not be fully restored: {}",
                failures.join("; ")
            ))
        }
    }

    /// Drops the staged caches after the database move committed. It never
    /// renames a cache back into place.
    pub fn commit(self) -> Result<()> {
        self.commit_with(&RealShellCwdFs)
    }

    pub(crate) fn commit_with(mut self, fs: &dyn ShellCwdFs) -> Result<()> {
        let staged = std::mem::take(&mut self.backups);
        let mut failures = Vec::new();
        for (_, backup) in staged {
            if let Err(error) = fs.remove_file(&backup) {
                failures.push(format!("{}: {error}", backup.display()));
            }
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(anyhow!(
                "the workspace move was committed, but the staged shell state could not be removed: {}",
                failures.join("; ")
            ))
        }
    }
}

/// Deterministic filesystem failures for the shell-state tests. Production
/// always uses `RealShellCwdFs`.
#[cfg(test)]
pub(crate) mod shell_cwd_faults {
    use super::{RealShellCwdFs, ShellCwdFs};

    #[derive(Default)]
    pub(crate) struct FaultyFs {
        inner: RealShellCwdFs,
        fail_list: bool,
        /// Fails every rename once this many renames have succeeded.
        fail_rename_after: Option<usize>,
        /// Fails links whose destination has one of these file names.
        fail_link_names: Vec<String>,
        /// Written to the destination before an injected link failure, to model
        /// an active state created at exactly that moment.
        link_failure_destination: Option<String>,
        fail_all_removals: bool,
        renames: std::cell::Cell<usize>,
    }

    impl FaultyFs {
        pub(crate) fn failing_list() -> Self {
            Self {
                fail_list: true,
                ..Self::default()
            }
        }

        pub(crate) fn failing_renames_after(limit: usize) -> Self {
            Self {
                fail_rename_after: Some(limit),
                ..Self::default()
            }
        }

        pub(crate) fn failing_links(mut self, names: &[&str]) -> Self {
            self.fail_link_names = names.iter().map(|name| (*name).to_owned()).collect();
            self
        }

        pub(crate) fn failing_links_after_creating_destination(
            mut self,
            names: &[&str],
            content: &str,
        ) -> Self {
            self = self.failing_links(names);
            self.link_failure_destination = Some(content.to_owned());
            self
        }

        pub(crate) fn failing_removals(mut self) -> Self {
            self.fail_all_removals = true;
            self
        }

        fn named(path: &std::path::Path) -> String {
            path.file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default()
        }
    }

    impl ShellCwdFs for FaultyFs {
        fn list(
            &self,
            directory: &std::path::Path,
        ) -> anyhow::Result<Option<Vec<std::ffi::OsString>>> {
            if self.fail_list {
                anyhow::bail!("injected shell state listing failure");
            }
            self.inner.list(directory)
        }

        fn rename(&self, from: &std::path::Path, to: &std::path::Path) -> std::io::Result<()> {
            let count = self.renames.get() + 1;
            self.renames.set(count);
            if self.fail_rename_after.is_some_and(|limit| count > limit) {
                return Err(std::io::Error::other("injected rename failure"));
            }
            self.inner.rename(from, to)
        }

        fn link(&self, from: &std::path::Path, to: &std::path::Path) -> std::io::Result<()> {
            if self
                .fail_link_names
                .iter()
                .any(|name| name == &Self::named(to))
            {
                if let Some(content) = &self.link_failure_destination {
                    if !self.inner.exists(to) {
                        std::fs::write(to, content).map_err(|error| {
                            std::io::Error::other(format!(
                                "injected destination write failure: {error}"
                            ))
                        })?;
                    }
                }
                return Err(std::io::Error::other("injected link failure"));
            }
            self.inner.link(from, to)
        }

        fn remove_file(&self, path: &std::path::Path) -> std::io::Result<()> {
            if self.fail_all_removals {
                return Err(std::io::Error::other("injected removal failure"));
            }
            self.inner.remove_file(path)
        }

        fn exists(&self, path: &std::path::Path) -> bool {
            self.inner.exists(path)
        }
    }
}

/// Bash keeps its working directory per session in a file the tool reads and
/// updates, and gets the sandbox policy when settings enable one. Added only
/// at execution, so the model never sees these fields.
pub(super) fn shell_state_input(
    name: &str,
    input: &Value,
    cwd: &str,
    search_config_path: Option<&std::path::Path>,
    conv_id: Option<&str>,
    mode: crate::permissions::PermissionMode,
) -> Value {
    let mut input = input.clone();
    // Monitor runs through the same shell path and Python has its own
    // interpreter, so both get the same sandbox policy. Python ignores the
    // shell cwd state below.
    if matches!(name, "Bash" | "Monitor" | "Python") {
        if let (Some(root), Some(session)) = (
            search_config_path.and_then(crate::data_layout::data_root_of),
            conv_id,
        ) {
            input["__cwd_state"] =
                json!(root.join("state/shell-cwd").join(session).to_string_lossy());
            let _ = std::fs::create_dir_all(root.join("state/shell-cwd"));
            let settings = crate::tools::sandbox::settings(root, std::path::Path::new(cwd));
            if let Some(policy) = crate::tools::sandbox::effective_policy(
                &settings,
                std::path::Path::new(cwd),
                root,
                &[root.join("state/shell-cwd")],
                mode,
            ) {
                input["__sandbox"] = policy;
            }
        }
    }
    input
}

pub(super) struct AddedDirectory {
    path: std::path::PathBuf,
    notified: bool,
}

impl AddedDirectory {
    fn removed(&self) -> Result<bool> {
        match self.path.symlink_metadata() {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(true),
            Err(e) => Err(e).with_context(|| format!("Cannot inspect {}", self.path.display())),
            Ok(meta) if meta.is_symlink() => Ok(true),
            Ok(_) => {
                // A parent may have been redirected. Compare in the same
                // canonical display form used at admission (including UNC).
                let saved = [self.path.to_string_lossy().into_owned()];
                Ok(crate::db::project_repo::normalize_folders(&saved)? != saved)
            }
        }
    }
}

impl ToolLoopExecutor {
    /// Called between provider steps, never to admit a new turn.
    pub(super) fn recover_removed_workspace(&mut self, iteration: usize) -> Result<Vec<String>> {
        if iteration == 0 {
            return Ok(Vec::new());
        }
        let mut notices = Vec::new();
        if let Some(notice) = self.recover_primary_workspace() {
            notices.push(notice);
        }
        let mut removed = Vec::new();
        if self.fallback_cwd.is_some() {
            removed.push(std::path::PathBuf::from(&self.workspace_cwd));
        }
        // The first project root is the primary (or its bound worktree).
        // Never substitute a parent or follow a replacement for an added root.
        if self.added_directories.is_empty() && self.allowed_directories.len() > 1 {
            self.added_directories = self
                .allowed_directories
                .drain(1..)
                .map(|path| AddedDirectory {
                    path,
                    notified: false,
                })
                .collect();
        }
        self.allowed_directories.truncate(1);
        for added in &mut self.added_directories {
            if !added.removed()? {
                self.allowed_directories.push(added.path.clone());
                continue;
            }
            removed.push(added.path.clone());
            if !added.notified {
                notices.push(format!("<system-reminder>\nThe additional directory was removed: {}. It is no longer available to tools. Other directory permissions are unchanged.\n</system-reminder>", added.path.display()));
                added.notified = true;
            }
        }
        if let Some(memory) = &mut self.file_memory {
            memory.suspend_removed_workspace(removed);
        }
        Ok(notices)
    }

    /// Do not treat a permission error, a replaced primary folder, or a
    /// dangling link as removal.
    fn recover_primary_workspace(&mut self) -> Option<String> {
        use std::path::Path;
        let workspace = Path::new(&self.workspace_cwd);
        if !workspace.is_absolute()
            || !std::fs::symlink_metadata(self.get_workspace_cwd())
                .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
        {
            return None;
        }
        let next = saved_shell_directory(self.shell_cwd_state_path().as_deref()).or_else(|| {
            workspace
                .ancestors()
                .skip(1)
                .find(|p| p.is_dir())?
                .to_str()
                .map(str::to_owned)
        })?;
        if self.fallback_cwd.is_some() {
            self.fallback_cwd = Some(next);
            return None;
        }
        let notice = format!("<system-reminder>\nThe workspace was removed: {}. Tools now use {next} as their default directory for this turn. Directory permissions are unchanged.\n</system-reminder>", workspace.display());
        self.fallback_cwd = Some(next);
        Some(notice)
    }

    fn shell_cwd_state_path(&self) -> Option<std::path::PathBuf> {
        let root = self
            .search_config_path
            .as_deref()
            .and_then(crate::data_layout::data_root_of)?;
        let session = self.conv_id.as_deref()?;
        Some(root.join("state/shell-cwd").join(session))
    }

    pub(super) fn shell_result_cwd(&self) -> String {
        self.shell_cwd_batch
            .lock()
            .ok()
            .and_then(|guard| guard.as_ref().map(|batch| batch.start_cwd.clone()))
            .unwrap_or_else(|| {
                read_shell_cwd_snapshot(
                    self.shell_cwd_state_path().as_deref(),
                    self.get_workspace_cwd(),
                )
            })
    }

    pub(super) fn begin_turn_shell_cwd_batch(&self, calls: &[PendingToolCall]) -> Option<TurnShellCwdGuard> {
        if count_foreground_bash_calls(calls) < 2 {
            return None;
        }
        let start_cwd = read_shell_cwd_snapshot(
            self.shell_cwd_state_path().as_deref(),
            self.get_workspace_cwd(),
        );
        TurnShellCwdGuard::begin(&self.shell_cwd_batch, start_cwd, calls)
    }
}

#[cfg(test)]
mod shell_cwd_tests {
    use super::shell_cwd_faults::FaultyFs;
    use super::ShellCwdReset;

    fn names(directory: &std::path::Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    fn stale_names(directory: &std::path::Path) -> Vec<String> {
        names(directory)
            .into_iter()
            .filter(|name| name.contains(".stale-"))
            .collect()
    }

    fn read(directory: &std::path::Path, name: &str) -> String {
        std::fs::read_to_string(directory.join(name)).unwrap()
    }

    fn write(directory: &std::path::Path, name: &str, content: &str) {
        std::fs::write(directory.join(name), content).unwrap();
    }

    #[cfg(not(windows))]
    #[test]
    fn an_authorized_move_stages_only_that_sessions_shell_cwd() {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().join("state/shell-cwd");
        std::fs::create_dir_all(&directory).unwrap();
        write(&directory, "session-a", "/old/review-1");
        write(&directory, "session-a.wsl-0123456789abcdef", "/old/wsl");
        let untouched = [
            ("session-a.stale-6f1c2d3e", "/old/stale"),
            ("session-a.wsl-0123456789ABCDEF", "/upper"),
            ("session-a.wsl-0123456789abcde", "/short"),
            ("session-a.wsl-0123456789abcdef0", "/long"),
            ("session-a.wsl-0123456789abcdeg", "/non-hex"),
            ("session-b", "/other/workspace"),
            ("session-b.wsl-0123456789abcdef", "/other/wsl"),
        ];
        for (name, content) in untouched {
            write(&directory, name, content);
        }

        let reset = ShellCwdReset::prepare(temp.path(), "session-a").unwrap();
        assert!(!directory.join("session-a").exists());
        assert!(!directory.join("session-a.wsl-0123456789abcdef").exists());
        for (name, content) in untouched {
            assert_eq!(read(&directory, name), content, "{name} must not be staged");
        }
        reset.commit().unwrap();
        let mut expected: Vec<String> =
            untouched.iter().map(|(name, _)| name.to_string()).collect();
        expected.sort();
        assert_eq!(names(&directory), expected);

        // A missing state directory means "no state", not an error.
        ShellCwdReset::prepare(&temp.path().join("missing"), "session-a")
            .unwrap()
            .commit()
            .unwrap();
        assert!(ShellCwdReset::prepare(temp.path(), "../escape").is_err());
        assert!(ShellCwdReset::prepare(temp.path(), "").is_err());
    }

    #[test]
    fn a_failed_move_restores_the_exact_shell_state() {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().join("state/shell-cwd");
        std::fs::create_dir_all(&directory).unwrap();
        write(&directory, "session-a", "/old/review-1");
        write(&directory, "session-a.wsl-0123456789abcdef", "/old/wsl");
        write(&directory, "session-b", "/other/workspace");

        let reset = ShellCwdReset::prepare(temp.path(), "session-a").unwrap();
        reset.restore().unwrap();

        assert_eq!(read(&directory, "session-a"), "/old/review-1");
        assert_eq!(
            read(&directory, "session-a.wsl-0123456789abcdef"),
            "/old/wsl"
        );
        assert_eq!(read(&directory, "session-b"), "/other/workspace");
        assert!(
            stale_names(&directory).is_empty(),
            "staged files left behind: {:?}",
            stale_names(&directory)
        );
    }

    #[test]
    fn a_second_staging_failure_restores_every_staged_entry() {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().join("state/shell-cwd");
        std::fs::create_dir_all(&directory).unwrap();
        write(&directory, "session-a", "/old/review-1");
        write(&directory, "session-a.wsl-0123456789abcdef", "/old/wsl");
        write(&directory, "session-b", "/other/workspace");

        // The first (plain) rename succeeds; the WSL rename fails.
        let fs = FaultyFs::failing_renames_after(1);
        let error = ShellCwdReset::prepare_with(&fs, temp.path(), "session-a")
            .err()
            .expect("the second staging rename must fail");
        let text = format!("{error:#}");
        assert!(text.contains("Cannot stage the shell state"), "{text}");

        assert_eq!(read(&directory, "session-a"), "/old/review-1");
        assert_eq!(
            read(&directory, "session-a.wsl-0123456789abcdef"),
            "/old/wsl"
        );
        assert_eq!(read(&directory, "session-b"), "/other/workspace");
        assert!(
            stale_names(&directory).is_empty(),
            "the first staged entry was not rolled back: {:?}",
            stale_names(&directory)
        );
    }

    #[test]
    fn a_staging_failure_reports_rollback_failures_and_keeps_the_backup() {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().join("state/shell-cwd");
        std::fs::create_dir_all(&directory).unwrap();
        write(&directory, "session-a", "/old/review-1");
        write(&directory, "session-a.wsl-0123456789abcdef", "/old/wsl");
        write(&directory, "session-b", "/other/workspace");

        // The plain rename succeeds, the WSL rename fails, and restoring the
        // plain entry fails too (link and rename both injected).
        let fs = FaultyFs::failing_renames_after(1).failing_links(&["session-a"]);
        let error = ShellCwdReset::prepare_with(&fs, temp.path(), "session-a")
            .err()
            .expect("the second staging rename must fail");
        let text = format!("{error:#}");
        assert!(text.contains("Cannot stage the shell state"), "{text}");
        assert!(
            text.contains("rolling back the staged shell state also failed"),
            "{text}"
        );
        assert!(text.contains("the staged copy remains at"), "{text}");

        assert!(!directory.join("session-a").exists());
        let stale = stale_names(&directory);
        assert_eq!(stale.len(), 1, "remaining backups: {stale:?}");
        assert_eq!(read(&directory, &stale[0]), "/old/review-1");
        assert_eq!(
            read(&directory, "session-a.wsl-0123456789abcdef"),
            "/old/wsl"
        );
        assert_eq!(read(&directory, "session-b"), "/other/workspace");
    }

    #[test]
    fn a_listing_failure_leaves_every_shell_state_untouched() {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().join("state/shell-cwd");
        std::fs::create_dir_all(&directory).unwrap();
        write(&directory, "session-a", "/old/review-1");
        write(&directory, "session-a.wsl-0123456789abcdef", "/old/wsl");
        write(&directory, "session-b", "/other/workspace");

        let fs = FaultyFs::failing_list();
        let error = ShellCwdReset::prepare_with(&fs, temp.path(), "session-a")
            .err()
            .expect("a listing failure must abort preparation");
        assert!(
            format!("{error:#}").contains("injected shell state listing failure"),
            "{error:#}"
        );
        assert_eq!(read(&directory, "session-a"), "/old/review-1");
        assert_eq!(
            read(&directory, "session-a.wsl-0123456789abcdef"),
            "/old/wsl"
        );
        assert_eq!(read(&directory, "session-b"), "/other/workspace");
        assert!(stale_names(&directory).is_empty());
    }

    #[test]
    fn one_failed_restore_still_attempts_the_remaining_entries() {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().join("state/shell-cwd");
        std::fs::create_dir_all(&directory).unwrap();
        write(&directory, "session-a", "/old/review-1");
        write(&directory, "session-a.wsl-0123456789abcdef", "/old/wsl");

        let reset = ShellCwdReset::prepare(temp.path(), "session-a").unwrap();
        let fs = FaultyFs::default().failing_links(&["session-a"]);
        let error = reset
            .restore_with(&fs)
            .err()
            .expect("the plain entry cannot be restored");
        let text = format!("{error:#}");
        assert!(text.contains("could not be fully restored"), "{text}");

        assert!(!directory.join("session-a").exists());
        let stale = stale_names(&directory);
        assert_eq!(stale.len(), 1, "remaining backups: {stale:?}");
        assert_eq!(read(&directory, &stale[0]), "/old/review-1");
        assert_eq!(
            read(&directory, "session-a.wsl-0123456789abcdef"),
            "/old/wsl",
            "the independent WSL state is still restored"
        );
    }

    #[test]
    fn a_recreated_active_state_is_not_overwritten_by_restore() {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().join("state/shell-cwd");
        std::fs::create_dir_all(&directory).unwrap();
        write(&directory, "session-a", "/old/review-1");
        write(&directory, "session-a.wsl-0123456789abcdef", "/old/wsl");

        let reset = ShellCwdReset::prepare(temp.path(), "session-a").unwrap();
        write(&directory, "session-a", "/new/review-2");
        let error = reset
            .restore()
            .err()
            .expect("an active state created again must not be overwritten");
        let text = format!("{error:#}");
        assert!(text.contains("created again"), "{text}");
        assert!(text.contains("refusing to overwrite"), "{text}");

        assert_eq!(
            read(&directory, "session-a"),
            "/new/review-2",
            "the recreated active state survives"
        );
        let stale = stale_names(&directory);
        assert_eq!(stale.len(), 1, "the exact previous bytes stay recoverable");
        assert_eq!(read(&directory, &stale[0]), "/old/review-1");
        assert_eq!(
            read(&directory, "session-a.wsl-0123456789abcdef"),
            "/old/wsl"
        );
    }

    #[test]
    fn a_link_failure_never_replaces_a_state_created_at_that_moment() {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().join("state/shell-cwd");
        std::fs::create_dir_all(&directory).unwrap();
        write(&directory, "session-a", "/old/review-1");
        write(&directory, "session-a.wsl-0123456789abcdef", "/old/wsl");

        let reset = ShellCwdReset::prepare(temp.path(), "session-a").unwrap();
        // The no-clobber link fails, and a new active state appears at exactly
        // that moment. There is no overwrite-capable fallback to reach.
        let fs = FaultyFs::default()
            .failing_links_after_creating_destination(&["session-a"], "/new/review-2");
        let error = reset
            .restore_with(&fs)
            .err()
            .expect("a failed no-clobber link must be reported");
        let text = format!("{error:#}");
        assert!(text.contains("cannot create a no-clobber link"), "{text}");

        assert_eq!(
            read(&directory, "session-a"),
            "/new/review-2",
            "the state created at that moment is never replaced"
        );
        let stale = stale_names(&directory);
        assert_eq!(stale.len(), 1, "the exact previous bytes stay recoverable");
        assert_eq!(read(&directory, &stale[0]), "/old/review-1");
        assert_eq!(
            read(&directory, "session-a.wsl-0123456789abcdef"),
            "/old/wsl",
            "the independent WSL state is still restored"
        );
    }

    #[test]
    fn a_commit_cleanup_failure_never_restores_the_cache() {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().join("state/shell-cwd");
        std::fs::create_dir_all(&directory).unwrap();
        write(&directory, "session-a", "/old/review-1");
        write(&directory, "session-a.wsl-0123456789abcdef", "/old/wsl");
        write(&directory, "session-b", "/other/workspace");

        let reset = ShellCwdReset::prepare(temp.path(), "session-a").unwrap();
        let fs = FaultyFs::default().failing_removals();
        let error = reset
            .commit_with(&fs)
            .err()
            .expect("the staged caches cannot be removed");
        let text = format!("{error:#}");
        assert!(text.contains("workspace move was committed"), "{text}");

        let stale = stale_names(&directory);
        assert_eq!(stale.len(), 2, "both removals were attempted: {stale:?}");
        for name in &stale {
            assert!(text.contains(name), "{name} is not reported: {text}");
        }
        assert!(!directory.join("session-a").exists());
        assert!(!directory.join("session-a.wsl-0123456789abcdef").exists());
        let mut contents: Vec<String> = stale.iter().map(|name| read(&directory, name)).collect();
        contents.sort();
        assert_eq!(contents, vec!["/old/review-1", "/old/wsl"]);
        assert_eq!(read(&directory, "session-b"), "/other/workspace");
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ShellCwdCommitOutcome {
    pub(super) state_path: std::path::PathBuf,
    pub(super) cwd: Option<String>,
    pub(super) reset: bool,
    pub(super) changed: bool,
    pub(super) success: bool,
}

#[derive(Debug)]
pub(super) struct TurnShellCwdBatch {
    pub(super) start_cwd: String,
    call_order: Vec<String>,
    pub(super) outcomes: HashMap<String, ShellCwdCommitOutcome>,
}

fn saved_shell_directory(state_path: Option<&std::path::Path>) -> Option<String> {
    let text = std::fs::read_to_string(state_path?).ok()?;
    let saved = text.trim_start_matches('\u{feff}').trim();
    let path = std::path::Path::new(saved);
    (path.is_absolute() && path.is_dir()).then(|| saved.to_owned())
}

fn read_shell_cwd_snapshot(state_path: Option<&std::path::Path>, workspace_cwd: &str) -> String {
    saved_shell_directory(state_path)
        .filter(|saved| {
            crate::tools::is_shell_cwd_allowed(std::path::Path::new(saved), workspace_cwd)
        })
        .unwrap_or_else(|| workspace_cwd.to_owned())
}

impl TurnShellCwdBatch {
    pub(super) fn new(start_cwd: String, calls: &[PendingToolCall]) -> Self {
        Self {
            start_cwd,
            call_order: calls.iter().map(|call| call.id.clone()).collect(),
            outcomes: HashMap::new(),
        }
    }

    pub(super) fn record_from_value(&mut self, tool_use_id: &str, commit: &Value) {
        let Some(state) = commit["state"].as_str().filter(|s| !s.is_empty()) else {
            return;
        };
        let outcome = ShellCwdCommitOutcome {
            state_path: std::path::PathBuf::from(state),
            cwd: commit["cwd"].as_str().map(str::to_owned),
            reset: commit["reset"].as_bool().unwrap_or(false),
            changed: commit["changed"].as_bool().unwrap_or(false),
            success: commit["success"].as_bool().unwrap_or(false),
        };
        self.outcomes.insert(tool_use_id.to_owned(), outcome);
    }

    fn resolve_commits(&self) -> Vec<ShellCwdCommitOutcome> {
        let mut by_state: Vec<std::path::PathBuf> = Vec::new();
        for id in &self.call_order {
            if let Some(outcome) = self.outcomes.get(id) {
                if !by_state.iter().any(|path| path == &outcome.state_path) {
                    by_state.push(outcome.state_path.clone());
                }
            }
        }
        let mut resolved = Vec::new();
        for state_path in by_state {
            let ordered: Vec<&ShellCwdCommitOutcome> = self
                .call_order
                .iter()
                .filter_map(|id| self.outcomes.get(id))
                .filter(|outcome| outcome.state_path == state_path)
                .collect();
            let chosen = ordered
                .iter()
                .rev()
                .find(|o| (o.changed || o.reset) && o.success)
                .or_else(|| ordered.iter().rev().find(|o| o.changed || o.reset))
                .or_else(|| {
                    (!state_path.exists())
                        .then(|| ordered.iter().rev().find(|o| o.cwd.is_some()))
                        .flatten()
                });
            if let Some(outcome) = chosen {
                resolved.push((*outcome).clone());
            }
        }
        resolved
    }

    pub(super) fn commit(self) {
        for outcome in self.resolve_commits() {
            if outcome.reset {
                let _ = std::fs::remove_file(&outcome.state_path);
            } else if let Some(dir) = outcome.cwd {
                if let Some(parent) = outcome.state_path.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                let name = outcome
                    .state_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("shell-cwd");
                let tmp = outcome
                    .state_path
                    .with_file_name(format!(".{name}.tmp.{}", uuid::Uuid::new_v4()));
                if std::fs::write(&tmp, format!("{dir}\n")).is_ok() {
                    if std::fs::rename(&tmp, &outcome.state_path).is_err() {
                        let _ = std::fs::remove_file(&tmp);
                        let _ = std::fs::write(&outcome.state_path, format!("{dir}\n"));
                    }
                } else {
                    let _ = std::fs::write(&outcome.state_path, format!("{dir}\n"));
                }
            }
        }
    }
}

pub(super) struct TurnShellCwdGuard {
    pub(super) slot: Arc<std::sync::Mutex<Option<TurnShellCwdBatch>>>,
    pub(super) active: bool,
}

impl TurnShellCwdGuard {
    pub(super) fn begin(
        slot: &Arc<std::sync::Mutex<Option<TurnShellCwdBatch>>>,
        start_cwd: String,
        calls: &[PendingToolCall],
    ) -> Option<Self> {
        if count_foreground_bash_calls(calls) < 2 {
            return None;
        }
        let mut guard = slot.lock().ok()?;
        if guard.is_some() {
            return None;
        }
        *guard = Some(TurnShellCwdBatch::new(start_cwd, calls));
        Some(Self {
            slot: Arc::clone(slot),
            active: true,
        })
    }

    pub(super) fn commit(mut self) {
        self.active = false;
        let batch = self.slot.lock().ok().and_then(|mut guard| guard.take());
        if let Some(batch) = batch {
            batch.commit();
        }
    }
}

impl Drop for TurnShellCwdGuard {
    fn drop(&mut self) {
        if self.active {
            if let Ok(mut guard) = self.slot.lock() {
                *guard = None;
            }
        }
    }
}

#[cfg(test)]
mod shell_state_input_tests {
    use super::{
        count_foreground_bash_calls, read_shell_cwd_snapshot, shell_state_input, PendingToolCall,
        TurnShellCwdBatch, TurnShellCwdGuard,
    };
    use crate::permissions::PermissionMode;
    use serde_json::json;
    use std::sync::{Arc, Mutex};

    #[test]
    fn shell_cwd_batch_snapshot_isolates_mid_turn_cd_and_commits_last_success() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().canonicalize().unwrap();
        let sub_a = workspace.join("HuLa");
        let sub_b = workspace.join("Other");
        std::fs::create_dir_all(&sub_a).unwrap();
        std::fs::create_dir_all(&sub_b).unwrap();
        let workspace_str = workspace.to_str().unwrap();
        let sub_a_str = sub_a.to_str().unwrap();
        let sub_b_str = sub_b.to_str().unwrap();
        let state = workspace.join("state/shell-cwd/session-1");

        // Snapshot falls back to workspace cwd before any state file exists.
        assert_eq!(
            read_shell_cwd_snapshot(Some(&state), workspace_str),
            workspace_str
        );

        let mk_bash = |id: &str, cmd: &str| PendingToolCall {
            id: id.to_owned(),
            provider_id: id.to_owned(),
            name: "Bash".to_owned(),
            input: json!({ "command": cmd }),
            concurrent: false,
        };

        // Single-Bash turn does not activate batch isolation (behaves identically to before).
        let slot: Arc<Mutex<Option<TurnShellCwdBatch>>> = Arc::new(Mutex::new(None));
        let single = vec![mk_bash("c1", "cd HuLa && pwd")];
        assert!(TurnShellCwdGuard::begin(&slot, workspace_str.to_owned(), &single).is_none());

        // Multi-Bash turn freezes batch_start_cwd and commits only after the turn finishes.
        let calls = vec![
            mk_bash("c1", "cd HuLa && cmd1"),
            mk_bash("c2", "cd HuLa && cmd2"),
        ];
        let guard = TurnShellCwdGuard::begin(&slot, workspace_str.to_owned(), &calls).unwrap();
        assert_eq!(
            slot.lock().unwrap().as_ref().unwrap().start_cwd,
            workspace_str
        );
        // Nested batch guard cannot clobber the active turn-level guard.
        assert!(TurnShellCwdGuard::begin(&slot, sub_a_str.to_owned(), &calls).is_none());

        // Record out-of-order completions (c2 before c1): state file stays untouched mid-turn.
        slot.lock().unwrap().as_mut().unwrap().record_from_value(
            "c2",
            &json!({
                "state": state.to_string_lossy(),
                "cwd": sub_b_str,
                "reset": false,
                "changed": true,
                "success": true
            }),
        );
        slot.lock().unwrap().as_mut().unwrap().record_from_value(
            "c1",
            &json!({
                "state": state.to_string_lossy(),
                "cwd": sub_a_str,
                "reset": false,
                "changed": true,
                "success": true
            }),
        );
        assert!(
            !state.exists(),
            "mid-turn cd must not write shell-cwd before commit"
        );
        guard.commit();
        // c2 is last in call_order and succeeded in changing cwd.
        assert_eq!(std::fs::read_to_string(&state).unwrap().trim(), sub_b_str);
        assert_eq!(
            read_shell_cwd_snapshot(Some(&state), workspace_str),
            sub_b_str
        );

        // Next turn: c1 changes cwd (succeeds), c2 stays in batch_start_cwd (changed=false).
        // Unchanged c2 must not overwrite c1's cwd change.
        let guard = TurnShellCwdGuard::begin(&slot, sub_b_str.to_owned(), &calls).unwrap();
        slot.lock().unwrap().as_mut().unwrap().record_from_value(
            "c1",
            &json!({
                "state": state.to_string_lossy(),
                "cwd": sub_a_str,
                "reset": false,
                "changed": true,
                "success": true
            }),
        );
        slot.lock().unwrap().as_mut().unwrap().record_from_value(
            "c2",
            &json!({
                "state": state.to_string_lossy(),
                "cwd": sub_b_str,
                "reset": false,
                "changed": false,
                "success": true
            }),
        );
        guard.commit();
        assert_eq!(std::fs::read_to_string(&state).unwrap().trim(), sub_a_str);

        // Prefer the last call that SUCCEEDED in changing cwd over a later failing call.
        let guard = TurnShellCwdGuard::begin(&slot, sub_a_str.to_owned(), &calls).unwrap();
        slot.lock().unwrap().as_mut().unwrap().record_from_value(
            "c1",
            &json!({
                "state": state.to_string_lossy(),
                "cwd": sub_b_str,
                "reset": false,
                "changed": true,
                "success": true
            }),
        );
        slot.lock().unwrap().as_mut().unwrap().record_from_value(
            "c2",
            &json!({
                "state": state.to_string_lossy(),
                "cwd": workspace_str,
                "reset": false,
                "changed": true,
                "success": false
            }),
        );
        guard.commit();
        assert_eq!(std::fs::read_to_string(&state).unwrap().trim(), sub_b_str);

        // Dropping the guard without commit clears the slot without modifying disk.
        {
            let _aborted = TurnShellCwdGuard::begin(&slot, sub_b_str.to_owned(), &calls).unwrap();
            slot.lock().unwrap().as_mut().unwrap().record_from_value(
                "c1",
                &json!({
                    "state": state.to_string_lossy(),
                    "cwd": sub_a_str,
                    "reset": false,
                    "changed": true,
                    "success": true
                }),
            );
        }
        assert!(slot.lock().unwrap().is_none());
        assert_eq!(std::fs::read_to_string(&state).unwrap().trim(), sub_b_str);
    }

    #[test]
    fn foreground_bash_batch_counter_excludes_background_and_other_tools() {
        let call = |name: &str, input: serde_json::Value| PendingToolCall {
            provider_id: "p".into(),
            id: "i".into(),
            name: name.into(),
            input,
            concurrent: true,
        };
        let calls = vec![
            call("Read", json!({"file_path": "a.rs"})),
            call("Bash", json!({"command": "ls src"})),
            call(
                "Bash",
                json!({"command": "sleep 5", "run_in_background": true}),
            ),
            call("Bash", json!({"command": "server", "detach": true})),
            call("Bash", json!({"command": "grep foo a.rs"})),
        ];
        assert_eq!(count_foreground_bash_calls(&calls), 2);
        assert_eq!(count_foreground_bash_calls(&calls[..2]), 1);
    }

    #[test]
    fn python_gets_the_sandbox_policy_like_bash() {
        let root = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        crate::data_layout::write_config_file(
            crate::data_layout::DataLayout::from_root(&root.path()).config_file("settings.json"),
            json!({"sandbox": {"enabled": true}}).to_string(),
        )
        .unwrap();
        let search =
            crate::data_layout::DataLayout::from_root(&root.path()).config_file("config.json");
        let cwd = workspace.path().to_str().unwrap();
        let input = |name: &str| {
            shell_state_input(
                name,
                &json!({"code": "print(1)", "command": "echo ok"}),
                cwd,
                Some(&search),
                Some("session"),
                PermissionMode::AskPermissions,
            )
        };
        for name in ["Bash", "Python"] {
            let value = input(name);
            assert!(value["__sandbox"].is_object(), "{name}");
        }
        assert!(input("Read").get("__sandbox").is_none());
    }
}
