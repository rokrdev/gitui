use super::{
	branch::validate_branch_name, repository::repo,
	utils::bytes2string, CommitId, RepoPath,
};
use crate::error::{Error, Result};
use git2::{
	BranchType, ErrorCode, Repository, StatusOptions, Worktree,
	WorktreeAddOptions, WorktreeLockStatus, WorktreePruneOptions,
};
use scopetime::scope_time;
use std::{
	fs,
	io::ErrorKind,
	path::{Path, PathBuf},
};

/// Directory below the main worktree that new worktrees are added to.
const WORKTREE_DIR: &str = ".worktree";

/// Information about a registered Git worktree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorktreeInfo {
	/// Git's name of a linked worktree, `None` for the main one.
	pub name: Option<String>,
	/// Absolute path to the worktree.
	pub path: PathBuf,
	/// Checked-out branch, or `None` for a detached/unborn HEAD.
	pub branch: Option<String>,
	/// Commit currently checked out in the worktree.
	pub head: Option<CommitId>,
	/// Unix timestamp of the HEAD commit, used to order worktrees by
	/// recency. `None` when there is no checked-out commit.
	pub head_time: Option<i64>,
	/// Whether this is the worktree `GitUI` currently has open.
	pub is_current: bool,
	/// Whether the worktree is locked against pruning.
	pub is_locked: bool,
	/// Whether the worktree metadata and path are valid.
	pub is_valid: bool,
}

/// Return the main worktree followed by every registered linked worktree.
pub fn get_worktrees(
	repo_path: &RepoPath,
) -> Result<Vec<WorktreeInfo>> {
	let current_repo = repo(repo_path)?;
	let current_path = current_repo.workdir().map(Path::to_path_buf);
	let main_repo = Repository::open(current_repo.commondir())?;
	let mut result = Vec::new();

	if let Some(path) = main_repo.workdir() {
		result.push(worktree_info(
			None,
			path.to_path_buf(),
			main_repo.path(),
			false,
			true,
			current_path.as_deref(),
		));
	}

	for name in &main_repo.worktrees()? {
		let Some(name) = name? else {
			continue;
		};
		let linked = main_repo.find_worktree(name)?;
		let is_locked = matches!(
			linked.is_locked()?,
			WorktreeLockStatus::Locked(_)
		);
		// validate() does not notice a removed `.git` file
		let is_valid = linked.validate().is_ok()
			&& linked.path().join(".git").exists();

		result.push(worktree_info(
			Some(name.to_string()),
			linked.path().to_path_buf(),
			&main_repo.path().join("worktrees").join(name),
			is_locked,
			is_valid,
			current_path.as_deref(),
		));
	}

	// Most recently used worktree first: sort by HEAD commit time,
	// descending. Worktrees without a HEAD commit sort last. The sort is
	// stable, so ties keep the main-then-linked registration order.
	result.sort_by(|a, b| {
		let ta = a.head_time.unwrap_or(i64::MIN);
		let tb = b.head_time.unwrap_or(i64::MIN);
		tb.cmp(&ta)
	});

	Ok(result)
}

fn worktree_info(
	name: Option<String>,
	path: PathBuf,
	git_dir: &Path,
	is_locked: bool,
	is_valid: bool,
	current_path: Option<&Path>,
) -> WorktreeInfo {
	// a missing worktree still holds its branch, so read HEAD from the git dir
	let (branch, head, head_time) = Repository::open(git_dir).map_or(
		(None, None, None),
		|repo| {
			repo.head().map_or((None, None, None), |head| {
				let branch = head
					.is_branch()
					.then(|| {
						head.shorthand().ok().map(str::to_string)
					})
					.flatten();
				let commit = head.peel_to_commit().ok();
				let head_time =
					commit.as_ref().map(|c| c.time().seconds());
				let commit = commit.map(|c| CommitId::new(c.id()));

				(branch, commit, head_time)
			})
		},
	);

	WorktreeInfo {
		name,
		is_current: current_path
			.is_some_and(|current| paths_equal(current, &path)),
		path,
		branch,
		head,
		head_time,
		is_locked,
		is_valid,
	}
}

/// Add a worktree for `branch`, creating the branch from HEAD if needed.
///
/// Returns the existing path if the branch is already checked out.
pub fn create_worktree(
	repo_path: &RepoPath,
	branch: &str,
) -> Result<PathBuf> {
	scope_time!("create_worktree");

	if !validate_branch_name(branch)? {
		return Err(Error::Generic(format!(
			"invalid branch name: '{branch}'"
		)));
	}

	let repo = repo(repo_path)?;
	let worktrees = get_worktrees(repo_path)?;

	if let Some(existing) = worktrees
		.iter()
		.find(|w| w.branch.as_deref() == Some(branch))
	{
		if !existing.is_valid {
			return Err(Error::Generic(format!(
				"branch is checked out in a missing worktree: {}",
				existing.path.display()
			)));
		}
		return Ok(existing.path.clone());
	}

	let main_repo = Repository::open(repo.commondir())?;
	let root = if repo.is_worktree() {
		main_repo.workdir()
	} else {
		repo.workdir()
	}
	.ok_or(Error::NoWorkDir)?;
	let target = root.join(WORKTREE_DIR).join(branch);

	let name = branch.replace('/', "-");
	let admin = repo.commondir().join("worktrees").join(&name);
	if admin.symlink_metadata().is_ok() {
		return Err(Error::Generic(format!(
			"a worktree named '{name}' already exists"
		)));
	}

	if let Some(other) = worktrees
		.iter()
		.filter(|w| w.name.is_some())
		.find(|w| target.starts_with(&w.path))
	{
		return Err(Error::Generic(format!(
			"target is inside the registered worktree: {}",
			other.path.display()
		)));
	}

	ensure_vacant(&target)?;

	add_worktree(&repo, &name, branch, &target, &admin)?;

	Ok(target)
}

fn ensure_vacant(target: &Path) -> Result<()> {
	match target.symlink_metadata() {
		Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
		Err(e) => Err(e.into()),
		Ok(meta)
			if meta.is_dir()
				&& fs::read_dir(target)?.next().is_none() =>
		{
			Ok(())
		}
		Ok(_) => Err(Error::Generic(format!(
			"'{}' already exists and is not an empty directory",
			target.display()
		))),
	}
}

// libgit2 leaves partial state behind, so undo everything on failure
fn add_worktree(
	repo: &Repository,
	name: &str,
	branch_name: &str,
	target: &Path,
	admin: &Path,
) -> Result<()> {
	let (branch, created_branch) =
		match repo.find_branch(branch_name, BranchType::Local) {
			Ok(branch) => (branch, false),
			Err(e) if e.code() == ErrorCode::NotFound => {
				let head = repo.head()?.peel_to_commit()?;
				(repo.branch(branch_name, &head, false)?, true)
			}
			Err(e) => return Err(e.into()),
		};
	let reference = branch.into_reference();

	// deepest first
	let missing_parents: Vec<&Path> = target
		.ancestors()
		.skip(1)
		.take_while(|dir| !dir.exists())
		.collect();
	// libgit2 refuses even an empty target directory
	let had_target = target.exists();

	let add = || -> Result<()> {
		if let Some(parent) = target.parent() {
			fs::create_dir_all(parent)?;
		}
		if had_target {
			fs::remove_dir(target)?;
		}

		let mut options = WorktreeAddOptions::new();
		options.reference(Some(&reference));

		if let Err(e) = repo.worktree(name, target, Some(&options)) {
			// with these libgit2 created nothing, so it isn't ours
			if e.code() == ErrorCode::Exists
				|| e.message().ends_with("is already checked out")
			{
				let _ = fs::remove_dir(admin);
				let _ = fs::remove_dir(target);
			} else {
				let _ = fs::remove_dir_all(admin);
				let _ = fs::remove_dir_all(target);
			}
			return Err(e.into());
		}

		Ok(())
	};

	let result = add();

	if result.is_err() {
		for dir in missing_parents {
			let _ = fs::remove_dir(dir);
		}
		if had_target {
			let _ = fs::create_dir(target);
		}
		if created_branch {
			// best effort, the original error matters more
			let _ = repo
				.find_branch(branch_name, BranchType::Local)
				.and_then(|mut branch| branch.delete());
		}
	}

	result
}

/// Reasons that deleting a worktree can lose something.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct WorktreeRisks {
	/// Has uncommitted or untracked changes, or can't be read.
	pub dirty: bool,
	/// Is locked.
	pub locked: bool,
	/// Has submodules, whose unpushed commits would be lost.
	pub submodules: bool,
}

impl WorktreeRisks {
	const fn covers(self, other: Self) -> bool {
		(self.dirty || !other.dirty)
			&& (self.locked || !other.locked)
			&& (self.submodules || !other.submodules)
	}
}

/// Outcome of [`remove_worktree`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorktreeRemoval {
	/// The worktree is gone, its branch is kept.
	Removed,
	/// Nothing was touched, the caller has to accept these risks.
	NeedsForce(WorktreeRisks),
}

/// What the `.git` file at a worktree's path says about its ownership.
#[derive(Clone, Copy, PartialEq, Eq)]
enum GitLink {
	Owned,
	Stale,
	Unreadable,
}

/// Remove the linked worktree `name` at `path`, keeping its branch.
///
/// `path` is what the user confirmed. Files are only deleted if the
/// directory still belongs to this entry, otherwise it is just pruned.
/// `entry_only` means the user was told no files would be touched.
pub fn remove_worktree(
	repo_path: &RepoPath,
	name: &str,
	path: &Path,
	entry_only: bool,
	accepted: WorktreeRisks,
) -> Result<WorktreeRemoval> {
	scope_time!("remove_worktree");

	let repo = repo(repo_path)?;
	let worktree = repo.find_worktree(name)?;
	let admin = repo.commondir().join("worktrees").join(name);

	if worktree.path() != path {
		return Err(Error::Generic(format!(
			"worktree '{name}' is now at '{}', nothing was deleted",
			worktree.path().display()
		)));
	}

	if paths_equal(repo.path(), &admin)
		|| repo
			.workdir()
			.is_some_and(|current| paths_equal(current, path))
	{
		return Err(Error::Generic(
			"cannot delete the current worktree".to_string(),
		));
	}

	let link = git_link(path, &admin);

	if entry_only && link == GitLink::Owned {
		return Err(Error::Generic(
			"worktree is back, nothing was deleted".to_string(),
		));
	}

	if link == GitLink::Owned {
		if is_inside(repo.commondir(), path) {
			return Err(Error::Generic(
				"the repository itself is inside this worktree"
					.to_string(),
			));
		}

		if let Some(nested) =
			get_worktrees(repo_path)?.into_iter().find(|w| {
				w.name.as_deref() != Some(name)
					&& is_inside(&w.path, path)
			}) {
			return Err(Error::Generic(format!(
				"another worktree is inside this one: {}",
				nested.path.display()
			)));
		}
	}

	let risks = worktree_risks(&worktree, link, &admin)?;

	if !accepted.covers(risks) {
		return Ok(WorktreeRemoval::NeedsForce(risks));
	}

	// files first: a failure keeps the entry around to retry
	if link == GitLink::Owned {
		delete_worktree_dir(path)?;
	}

	let mut options = WorktreePruneOptions::new();
	options.valid(true).locked(accepted.locked);
	worktree.prune(Some(&mut options))?;

	Ok(WorktreeRemoval::Removed)
}

fn worktree_risks(
	worktree: &Worktree,
	link: GitLink,
	admin: &Path,
) -> Result<WorktreeRisks> {
	let locked = matches!(
		worktree.is_locked()?,
		WorktreeLockStatus::Locked(_)
	);
	let path = worktree.path();
	let dirty = match link {
		GitLink::Owned => {
			has_hidden_content(path, true)
				|| has_changes(path).unwrap_or(true)
		}
		GitLink::Stale => false,
		GitLink::Unreadable => true,
	};
	// pruning deletes the submodule repos kept in the admin dir
	let submodules = has_entries(&admin.join("modules"))
		|| (link == GitLink::Owned
			&& has_checked_out_submodule(path).unwrap_or(true));

	Ok(WorktreeRisks {
		dirty,
		locked,
		submodules,
	})
}

fn has_entries(dir: &Path) -> bool {
	match fs::read_dir(dir) {
		Ok(mut entries) => entries.next().is_some(),
		Err(e) => e.kind() != ErrorKind::NotFound,
	}
}

fn has_checked_out_submodule(path: &Path) -> Result<bool> {
	let repo = Repository::open(path)?;
	let index = repo.index()?;

	for entry in index.iter() {
		if entry.mode == u32::from(git2::FileMode::Commit) {
			let submodule = path.join(bytes2string(&entry.path)?);
			if submodule.join(".git").exists() {
				return Ok(true);
			}
		}
	}

	Ok(false)
}

// libgit2 skips unreadable directories and repos without any files
fn has_hidden_content(dir: &Path, is_root: bool) -> bool {
	let Ok(entries) = fs::read_dir(dir).and_then(|entries| {
		entries.collect::<std::io::Result<Vec<_>>>()
	}) else {
		return true;
	};

	if !is_root
		&& matches!(entries.as_slice(), [only] if only.file_name() == ".git")
	{
		return true;
	}

	entries.iter().any(|entry| {
		entry.file_type().map_or(true, |kind| {
			kind.is_dir() && has_hidden_content(&entry.path(), false)
		})
	})
}

// `.git` goes last so a partial delete is still recognized as ours
fn delete_worktree_dir(path: &Path) -> Result<()> {
	if path.symlink_metadata()?.is_symlink() {
		fs::remove_file(path)?;
		return Ok(());
	}

	for entry in fs::read_dir(path)? {
		let entry = entry?;
		if entry.file_name() == ".git" {
			continue;
		}
		// neither call follows symlinks
		if entry.file_type()?.is_dir() {
			fs::remove_dir_all(entry.path())?;
		} else {
			fs::remove_file(entry.path())?;
		}
	}

	fs::remove_file(path.join(".git"))?;
	fs::remove_dir(path)?;

	Ok(())
}

// a path can be reused after its worktree went missing
fn git_link(path: &Path, admin: &Path) -> GitLink {
	let dot_git = path.join(".git");
	// a directory means some other repo lives here now
	if dot_git.is_dir() {
		return GitLink::Stale;
	}

	match fs::read_to_string(dot_git) {
		Ok(content) => content
			.strip_prefix("gitdir:")
			.filter(|dir| paths_equal(&path.join(dir.trim()), admin))
			.map_or(GitLink::Stale, |_| GitLink::Owned),
		Err(e) if e.kind() == ErrorKind::NotFound => GitLink::Stale,
		Err(_) => GitLink::Unreadable,
	}
}

fn has_changes(path: &Path) -> Result<bool> {
	let repo = Repository::open(path)?;
	// ignores `status.showUntrackedFiles`, deleting loses them anyway
	let mut options = StatusOptions::new();
	options.include_untracked(true);
	let statuses = repo.statuses(Some(&mut options))?;

	Ok(!statuses.is_empty())
}

fn is_inside(path: &Path, parent: &Path) -> bool {
	match (path.canonicalize(), parent.canonicalize()) {
		(Ok(path), Ok(parent)) => path.starts_with(parent),
		_ => false,
	}
}

fn paths_equal(left: &Path, right: &Path) -> bool {
	let left =
		left.canonicalize().unwrap_or_else(|_| left.to_path_buf());
	let right =
		right.canonicalize().unwrap_or_else(|_| right.to_path_buf());

	left == right
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::sync::{commit, stage_add_file, tests::repo_init};
	use tempfile::TempDir;

	#[test]
	fn lists_main_and_linked_worktrees_from_either_checkout(
	) -> Result<()> {
		let (main_dir, repo) = repo_init()?;
		let linked_parent = TempDir::new()?;
		let linked_path = linked_parent.path().join("linked");
		repo.worktree("linked", &linked_path, None)?;

		let main_repo_path =
			RepoPath::Path(main_dir.path().to_path_buf());
		let from_main = get_worktrees(&main_repo_path)?;

		assert_eq!(from_main.len(), 2);
		assert!(from_main[0].is_current);
		assert!(!from_main[1].is_current);
		assert!(paths_equal(&from_main[1].path, &linked_path));
		assert_eq!(from_main[1].branch.as_deref(), Some("linked"));
		assert!(from_main.iter().all(|worktree| worktree.is_valid));

		let linked_repo_path = RepoPath::Path(linked_path);
		let from_linked = get_worktrees(&linked_repo_path)?;

		assert_eq!(from_linked.len(), 2);
		assert!(!from_linked[0].is_current);
		assert!(from_linked[1].is_current);

		std::fs::remove_file(
			linked_parent.path().join("linked/.git"),
		)?;
		assert!(!get_worktrees(&main_repo_path)?[1].is_valid);

		std::fs::remove_dir_all(linked_parent.path())?;
		let missing = get_worktrees(&main_repo_path)?;

		assert!(!missing[1].is_valid);
		assert_eq!(missing[1].branch.as_deref(), Some("linked"));

		Ok(())
	}

	fn main_path(dir: &TempDir) -> RepoPath {
		RepoPath::Path(dir.path().to_path_buf())
	}

	fn find(repo_path: &RepoPath, branch: &str) -> WorktreeInfo {
		get_worktrees(repo_path)
			.unwrap()
			.into_iter()
			.find(|w| w.branch.as_deref() == Some(branch))
			.unwrap()
	}

	fn has_branch(repo: &Repository, name: &str) -> bool {
		repo.find_branch(name, BranchType::Local).is_ok()
	}

	#[test]
	fn creates_below_main_root_from_main_and_linked() -> Result<()> {
		let (dir, repo) = repo_init()?;
		let main = main_path(&dir);

		let first = create_worktree(&main, "feature/login")?;
		let expected =
			dir.path().join(".worktree").join("feature/login");

		assert!(paths_equal(&first, &expected));
		assert!(first.join(".git").is_file());
		let info = find(&main, "feature/login");
		assert_eq!(info.name.as_deref(), Some("feature-login"));
		assert!(info.is_valid);

		let second =
			create_worktree(&RepoPath::Path(first.clone()), "other")?;

		assert!(paths_equal(
			&second,
			&dir.path().join(".worktree/other")
		));
		assert!(has_branch(&repo, "other"));
		assert!(!dir.path().join(".gitignore").exists());

		Ok(())
	}

	#[test]
	fn create_checks_out_existing_branch_or_reuses_worktree(
	) -> Result<()> {
		let (dir, repo) = repo_init()?;
		let main = main_path(&dir);
		let head = repo.head()?.peel_to_commit()?;
		repo.branch("existing", &head, false)?;
		// an empty directory is not a clash
		fs::create_dir_all(dir.path().join(".worktree/existing"))?;

		let created = create_worktree(&main, "existing")?;
		let again = create_worktree(&main, "existing")?;

		assert!(paths_equal(&created, &again));
		assert_eq!(get_worktrees(&main)?.len(), 2);

		let current = repo.head()?.shorthand()?.to_string();
		assert!(paths_equal(
			&create_worktree(&main, &current)?,
			dir.path()
		));

		Ok(())
	}

	#[test]
	fn create_clashes_leave_nothing_behind() -> Result<()> {
		let (dir, repo) = repo_init()?;
		let main = main_path(&dir);

		let taken = dir.path().join(".worktree/taken");
		fs::create_dir_all(&taken)?;
		fs::write(taken.join("file"), "x")?;
		assert!(create_worktree(&main, "taken").is_err());
		assert!(!has_branch(&repo, "taken"));
		assert!(taken.join("file").exists());

		create_worktree(&main, "a/b")?;
		assert!(create_worktree(&main, "a-b").is_err());
		assert!(!has_branch(&repo, "a-b"));
		assert!(!dir.path().join(".worktree/a-b").exists());

		// git can't have both `a/b` and `a/b/c`
		assert!(create_worktree(&main, "a/b/c").is_err());
		assert!(create_worktree(&main, "../escape").is_err());
		assert_eq!(get_worktrees(&main)?.len(), 2);

		Ok(())
	}

	#[test]
	fn failed_add_is_rolled_back() -> Result<()> {
		let (dir, repo) = repo_init()?;
		// makes libgit2 fail after the branch exists
		fs::write(repo.path().join("worktrees"), "")?;

		let main = main_path(&dir);
		assert!(create_worktree(&main, "deep/branch").is_err());

		assert!(!has_branch(&repo, "deep/branch"));
		assert!(!dir.path().join(".worktree").exists());

		Ok(())
	}

	const NONE: WorktreeRisks = WorktreeRisks {
		dirty: false,
		locked: false,
		submodules: false,
	};
	const ALL: WorktreeRisks = WorktreeRisks {
		dirty: true,
		locked: true,
		submodules: true,
	};
	const DIRTY: WorktreeRisks = WorktreeRisks {
		dirty: true,
		..NONE
	};
	const LOCKED: WorktreeRisks = WorktreeRisks {
		locked: true,
		..NONE
	};
	const SUBMODULES: WorktreeRisks = WorktreeRisks {
		submodules: true,
		..NONE
	};

	fn remove(
		repo_path: &RepoPath,
		name: &str,
		accepted: WorktreeRisks,
	) -> Result<WorktreeRemoval> {
		let path = get_worktrees(repo_path)?
			.into_iter()
			.find(|w| w.name.as_deref() == Some(name))
			.map(|w| w.path)
			.unwrap();
		remove_worktree(repo_path, name, &path, false, accepted)
	}

	fn assert_error(
		result: Result<impl std::fmt::Debug>,
		part: &str,
	) {
		let error = result.unwrap_err().to_string();
		assert!(error.contains(part), "{error}");
	}

	#[test]
	fn create_refuses_invalid_and_occupied_targets() -> Result<()> {
		let (dir, repo) = repo_init()?;
		let main = main_path(&dir);

		assert_error(
			create_worktree(&main, "../escape"),
			"invalid branch name",
		);

		let taken = dir.path().join(".worktree/taken");
		fs::create_dir_all(&taken)?;
		fs::write(taken.join("file"), "x")?;
		assert_error(
			create_worktree(&main, "taken"),
			"not an empty directory",
		);

		create_worktree(&main, "a/b")?;
		assert_error(
			create_worktree(&main, "a-b"),
			"named 'a-b' already exists",
		);

		let outer = dir.path().join(".worktree/outer");
		repo.worktree("unrelated", &outer, None)?;
		assert_error(
			create_worktree(&main, "outer/inner"),
			"inside the registered worktree",
		);
		assert!(!has_branch(&repo, "outer/inner"));

		fs::remove_dir_all(outer)?;
		assert_error(
			create_worktree(&main, "unrelated"),
			"missing worktree",
		);

		Ok(())
	}

	fn add(
		repo: &Repository,
		name: &str,
		branch: &str,
		target: &Path,
	) -> Result<()> {
		let admin = repo.path().join("worktrees").join(name);
		add_worktree(repo, name, branch, target, &admin)
	}

	#[test]
	fn rollback_keeps_directories_it_did_not_create() -> Result<()> {
		let (dir, repo) = repo_init()?;
		let admin = repo.path().join("worktrees/other");
		fs::create_dir_all(&admin)?;
		fs::write(admin.join("keep"), "x")?;
		let target = dir.path().join("target");

		let error = add(&repo, "other", "new", &target).unwrap_err();
		assert!(matches!(
			error,
			Error::Git(e) if e.code() == ErrorCode::Exists
		));
		assert!(admin.join("keep").exists());
		assert!(!target.exists());
		assert!(!has_branch(&repo, "new"));

		// fails before libgit2 creates anything
		let current = repo.head()?.shorthand()?.to_string();
		assert!(add(&repo, "other", &current, &target).is_err());
		assert!(admin.join("keep").exists());

		Ok(())
	}

	#[test]
	fn rollback_after_failed_checkout() -> Result<()> {
		let (dir, repo) = repo_init()?;
		fs::write(dir.path().join("file"), "content")?;
		let main = main_path(&dir);
		stage_add_file(&main, Path::new("file"))?;
		commit(&main, "file")?;
		let blob = repo
			.head()?
			.peel_to_tree()?
			.get_name("file")
			.unwrap()
			.id()
			.to_string();
		let object = repo
			.path()
			.join("objects")
			.join(&blob[..2])
			.join(&blob[2..]);
		fs::remove_file(object)?;

		assert!(create_worktree(&main, "deep/branch").is_err());

		assert!(!has_branch(&repo, "deep/branch"));
		assert!(!dir.path().join(".worktree").exists());
		assert!(!repo.path().join("worktrees/deep-branch").exists());

		Ok(())
	}

	#[test]
	fn rollback_restores_an_empty_target() -> Result<()> {
		let (dir, repo) = repo_init()?;
		fs::write(repo.path().join("worktrees"), "")?;
		let target = dir.path().join(".worktree/empty");
		fs::create_dir_all(&target)?;

		assert!(create_worktree(&main_path(&dir), "empty").is_err());

		assert!(target.is_dir());
		assert_eq!(fs::read_dir(target)?.count(), 0);

		Ok(())
	}

	#[test]
	fn removes_clean_worktree_and_keeps_branch() -> Result<()> {
		let (dir, repo) = repo_init()?;
		let main = main_path(&dir);
		let path = create_worktree(&main, "gone")?;

		assert_eq!(
			remove(&main, "gone", NONE)?,
			WorktreeRemoval::Removed
		);

		assert!(!path.exists());
		assert_eq!(get_worktrees(&main)?.len(), 1);
		assert!(has_branch(&repo, "gone"));

		Ok(())
	}

	#[test]
	fn refuses_current_and_containing_worktrees() -> Result<()> {
		let (dir, repo) = repo_init()?;
		let main = main_path(&dir);
		let path = create_worktree(&main, "outer")?;

		let linked = RepoPath::Path(path.clone());
		assert_error(
			remove(&linked, "outer", ALL),
			"current worktree",
		);

		// either half alone marks a worktree as current
		let elsewhere = TempDir::new()?;
		for current in [
			RepoPath::Workdir {
				gitdir: repo.path().join("worktrees/outer"),
				workdir: elsewhere.path().to_path_buf(),
			},
			RepoPath::Workdir {
				gitdir: repo.path().to_path_buf(),
				workdir: path.clone(),
			},
		] {
			assert_error(
				remove(&current, "outer", ALL),
				"current worktree",
			);
		}

		repo.worktree("inner", &path.join("inner"), None)?;
		assert_error(remove(&main, "outer", ALL), "is inside");
		assert!(path.join("inner/.git").exists());

		Ok(())
	}

	#[test]
	fn refuses_a_name_that_moved_since_confirming() -> Result<()> {
		let (dir, repo) = repo_init()?;
		let main = main_path(&dir);
		create_worktree(&main, "moved")?;
		let old = find(&main, "moved").path;
		remove(&main, "moved", NONE)?;
		let parent = TempDir::new()?;
		let new = parent.path().join("new");
		let head = repo.head()?.peel_to_commit()?;
		let branch = repo.branch("again", &head, false)?;
		let reference = branch.into_reference();
		let mut options = WorktreeAddOptions::new();
		options.reference(Some(&reference));
		repo.worktree("moved", &new, Some(&options))?;

		for accepted in [NONE, ALL] {
			assert_error(
				remove_worktree(
					&main, "moved", &old, false, accepted,
				),
				"is now at",
			);
		}
		assert!(new.join(".git").exists());

		Ok(())
	}

	#[test]
	fn dirty_and_locked_need_acceptance() -> Result<()> {
		let (dir, repo) = repo_init()?;
		let main = main_path(&dir);
		repo.config()?.set_str("status.showUntrackedFiles", "no")?;

		let untracked = create_worktree(&main, "untracked")?;
		fs::write(untracked.join("new"), "x")?;

		let staged = create_worktree(&main, "staged")?;
		fs::write(staged.join("new"), "x")?;
		let staged_repo = Repository::open(&staged)?;
		let mut index = staged_repo.index()?;
		index.add_path(Path::new("new"))?;
		index.write()?;

		let broken = create_worktree(&main, "broken")?;
		fs::write(
			repo.path().join("worktrees/broken/index"),
			"garbage",
		)?;

		let locked = create_worktree(&main, "locked")?;
		repo.find_worktree("locked")?.lock(None)?;

		for (name, path, risks) in [
			("untracked", untracked, DIRTY),
			("staged", staged, DIRTY),
			(
				"broken",
				broken,
				WorktreeRisks {
					submodules: true,
					..DIRTY
				},
			),
			("locked", locked, LOCKED),
		] {
			assert_eq!(
				remove(&main, name, NONE)?,
				WorktreeRemoval::NeedsForce(risks),
				"{name}"
			);
			assert!(path.exists());
			assert_eq!(
				remove(&main, name, risks)?,
				WorktreeRemoval::Removed
			);
			assert!(!path.exists());
		}

		Ok(())
	}

	#[test]
	fn new_risks_are_not_covered_by_old_acceptance() -> Result<()> {
		let (dir, repo) = repo_init()?;
		let main = main_path(&dir);
		let path = create_worktree(&main, "later")?;
		repo.find_worktree("later")?.lock(None)?;
		assert_eq!(
			remove(&main, "later", NONE)?,
			WorktreeRemoval::NeedsForce(LOCKED)
		);

		fs::write(path.join("new"), "x")?;

		assert_eq!(
			remove(&main, "later", LOCKED)?,
			WorktreeRemoval::NeedsForce(WorktreeRisks {
				dirty: true,
				..LOCKED
			})
		);
		// accepting changes does not accept the lock
		assert_eq!(
			remove(&main, "later", DIRTY)?,
			WorktreeRemoval::NeedsForce(WorktreeRisks {
				dirty: true,
				..LOCKED
			})
		);
		assert!(path.join("new").exists());

		Ok(())
	}

	#[test]
	fn entry_only_never_deletes_a_returned_worktree() -> Result<()> {
		let (dir, repo) = repo_init()?;
		let main = main_path(&dir);
		let path = create_worktree(&main, "back")?;

		for accepted in [NONE, ALL] {
			assert_error(
				remove_worktree(&main, "back", &path, true, accepted),
				"worktree is back",
			);
		}
		assert!(path.join(".git").exists());
		assert!(repo.find_worktree("back").is_ok());

		Ok(())
	}

	#[test]
	fn nested_repo_without_files_is_dirty() -> Result<()> {
		let (dir, _repo) = repo_init()?;
		let main = main_path(&dir);
		let path = create_worktree(&main, "nesting")?;
		Repository::init(path.join("nested"))?;

		assert_eq!(
			remove(&main, "nesting", NONE)?,
			WorktreeRemoval::NeedsForce(DIRTY)
		);

		Ok(())
	}

	#[test]
	fn refuses_to_delete_the_repository_itself() -> Result<()> {
		let (dir, repo) = repo_init()?;
		let main = main_path(&dir);
		let path = create_worktree(&main, "holder")?;
		let git_dir = repo.path().to_path_buf();
		repo.config()?.set_bool("core.bare", true)?;
		drop(repo);

		let store = path.join("store");
		fs::rename(git_dir, &store)?;
		let admin = store.join("worktrees/holder");
		fs::write(
			admin.join("commondir"),
			format!("{}\n", store.display()),
		)?;
		fs::write(
			path.join(".git"),
			format!("gitdir: {}\n", admin.display()),
		)?;

		assert_error(
			remove(&RepoPath::Path(store.clone()), "holder", ALL),
			"repository itself",
		);
		assert!(store.join("HEAD").exists());

		Ok(())
	}

	#[test]
	fn stale_entry_around_the_repository_is_pruned() -> Result<()> {
		let (dir, repo) = repo_init()?;
		let main = main_path(&dir);
		let path = create_worktree(&main, "holder")?;
		let git_dir = repo.path().to_path_buf();
		repo.config()?.set_bool("core.bare", true)?;
		drop(repo);

		let store = path.join("store");
		fs::rename(git_dir, &store)?;
		fs::write(
			store.join("worktrees/holder/commondir"),
			format!("{}\n", store.display()),
		)?;
		fs::remove_file(path.join(".git"))?;
		let store_path = RepoPath::Path(store.clone());

		assert_eq!(
			remove(&store_path, "holder", NONE)?,
			WorktreeRemoval::Removed
		);

		let repo = Repository::open(&store)?;
		assert!(repo.find_worktree("holder").is_err());
		assert!(has_branch(&repo, "holder"));

		Ok(())
	}

	#[test]
	fn submodule_repos_need_acceptance() -> Result<()> {
		let (dir, repo) = repo_init()?;
		let main = main_path(&dir);
		let path = create_worktree(&main, "modules")?;
		let module =
			repo.path().join("worktrees/modules/modules/sub");
		fs::create_dir_all(&module)?;

		assert_eq!(
			remove(&main, "modules", NONE)?,
			WorktreeRemoval::NeedsForce(SUBMODULES)
		);
		assert!(path.exists() && module.exists());

		// still lost when only the entry gets pruned
		fs::remove_dir_all(&path)?;
		assert_eq!(
			remove(&main, "modules", NONE)?,
			WorktreeRemoval::NeedsForce(SUBMODULES)
		);
		assert!(module.exists());

		Ok(())
	}

	#[test]
	fn embedded_submodule_needs_acceptance() -> Result<()> {
		let (dir, repo) = repo_init()?;
		let main = main_path(&dir);
		let path = create_worktree(&main, "embedded")?;
		let linked = RepoPath::Path(path.clone());

		let sub = Repository::init(path.join("sub"))?;
		let mut config = sub.config()?;
		config.set_str("user.name", "name")?;
		config.set_str("user.email", "email")?;
		fs::write(path.join("sub/file"), "x")?;
		let mut sub_index = sub.index()?;
		sub_index.add_path(Path::new("file"))?;
		sub_index.write()?;
		let tree = sub.find_tree(sub_index.write_tree()?)?;
		let author = sub.signature()?;
		sub.commit(
			Some("HEAD"),
			&author,
			&author,
			"sub",
			&tree,
			&[],
		)?;

		let worktree = Repository::open(&path)?;
		let mut index = worktree.index()?;
		index.add_path(Path::new("sub"))?;
		index.write()?;
		commit(&linked, "add sub")?;
		assert!(repo
			.find_branch("embedded", BranchType::Local)
			.is_ok());

		assert_eq!(
			remove(&main, "embedded", NONE)?,
			WorktreeRemoval::NeedsForce(SUBMODULES)
		);

		Ok(())
	}

	#[cfg(unix)]
	fn chmod(path: &Path, mode: u32) -> Result<()> {
		use std::os::unix::fs::PermissionsExt;
		fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
		Ok(())
	}

	#[cfg(unix)]
	#[test]
	fn unreadable_directory_is_dirty_and_delete_can_be_retried(
	) -> Result<()> {
		let (dir, repo) = repo_init()?;
		let main = main_path(&dir);
		let path = create_worktree(&main, "sealed")?;
		let sealed = path.join("sealed");
		fs::create_dir(&sealed)?;
		fs::write(sealed.join("file"), "x")?;
		chmod(&sealed, 0o000)?;

		let first = remove(&main, "sealed", NONE);
		let forced = remove(&main, "sealed", DIRTY);
		let listed = repo.find_worktree("sealed").is_ok();
		let linked = path.join(".git").exists();
		chmod(&sealed, 0o755)?;

		assert_eq!(first?, WorktreeRemoval::NeedsForce(DIRTY));
		assert!(forced.is_err());
		assert!(listed && linked);
		assert_eq!(
			remove(&main, "sealed", DIRTY)?,
			WorktreeRemoval::Removed
		);
		assert!(!path.exists());

		Ok(())
	}

	#[cfg(unix)]
	#[test]
	fn unreadable_git_file_keeps_the_files() -> Result<()> {
		let (dir, _repo) = repo_init()?;
		let main = main_path(&dir);
		let path = create_worktree(&main, "opaque")?;
		chmod(&path.join(".git"), 0o000)?;

		let first = remove(&main, "opaque", NONE);
		let forced = remove(&main, "opaque", DIRTY);
		chmod(&path.join(".git"), 0o644)?;

		assert_eq!(first?, WorktreeRemoval::NeedsForce(DIRTY));
		assert_eq!(forced?, WorktreeRemoval::Removed);
		assert!(path.join(".git").exists());

		Ok(())
	}

	#[cfg(unix)]
	#[test]
	fn removal_does_not_follow_symlinks() -> Result<()> {
		let (dir, _repo) = repo_init()?;
		let main = main_path(&dir);
		let outside = TempDir::new()?;
		fs::write(outside.path().join("keep"), "x")?;
		let path = create_worktree(&main, "linky")?;
		std::os::unix::fs::symlink(
			outside.path(),
			path.join("link"),
		)?;

		remove(&main, "linky", ALL)?;

		assert!(!path.exists());
		assert!(outside.path().join("keep").exists());

		// the worktree directory itself being a symlink
		let path = create_worktree(&main, "swapped")?;
		let moved = outside.path().join("moved");
		fs::rename(&path, &moved)?;
		std::os::unix::fs::symlink(&moved, &path)?;

		remove(&main, "swapped", ALL)?;

		assert!(path.symlink_metadata().is_err());
		assert!(moved.join(".git").exists());

		Ok(())
	}

	#[test]
	fn reused_path_is_pruned_without_touching_files() -> Result<()> {
		let (dir, repo) = repo_init()?;
		let main = main_path(&dir);
		let path = create_worktree(&main, "reused")?;
		fs::remove_dir_all(&path)?;
		Repository::init(&path)?;
		fs::write(path.join("keep"), "x")?;

		// `.git` pointing at some other repo
		let other = create_worktree(&main, "repointed")?;
		let elsewhere = TempDir::new()?;
		fs::write(
			other.join(".git"),
			format!("gitdir: {}\n", elsewhere.path().display()),
		)?;

		for name in ["reused", "repointed"] {
			assert_eq!(
				remove(&main, name, NONE)?,
				WorktreeRemoval::Removed
			);
			assert!(repo.find_worktree(name).is_err());
		}
		assert!(path.join("keep").exists());
		assert!(other.join(".git").exists());

		Ok(())
	}

	#[test]
	fn missing_entry_is_pruned_without_touching_files() -> Result<()>
	{
		let (dir, repo) = repo_init()?;
		let main = main_path(&dir);
		let missing = create_worktree(&main, "missing")?;
		let unlinked = create_worktree(&main, "unlinked")?;
		let other = create_worktree(&main, "other")?;
		fs::remove_dir_all(&missing)?;
		fs::remove_dir_all(other)?;
		fs::remove_file(unlinked.join(".git"))?;
		fs::write(unlinked.join("keep"), "x")?;

		for name in ["missing", "unlinked"] {
			assert_eq!(
				remove(&main, name, NONE)?,
				WorktreeRemoval::Removed
			);
		}

		assert!(unlinked.join("keep").exists());
		assert!(has_branch(&repo, "missing"));
		// only the selected entry is pruned
		assert!(repo.find_worktree("other").is_ok());

		Ok(())
	}
}
