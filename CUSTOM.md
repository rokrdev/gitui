# GitUI fork custom features

This fork follows the same branch convention as the personal Helix fork:

- `master` mirrors upstream GitUI.
- `custom` contains personal features and is the branch to build/install.

## Switching worktrees

Press `b` to open the branch popup and `Tab` to cycle to **Worktrees**. It
lists the main checkout and every registered linked worktree with its branch,
HEAD, state, and path. Press `f` to fuzzy-filter and `Enter` to switch. GitUI
reopens the repository at that path so status and staging use the selected
worktree's own index. Missing worktrees cannot be opened.

## Creating and deleting worktrees

On the **Worktrees** tab press the create-branch key (`c`) and type a branch
name. The branch is created from HEAD if it doesn't exist, the worktree is added
at `<main worktree>/.worktree/<branch>` and GitUI switches to it. A branch that
is already checked out just switches to its worktree. GitUI does not edit any
ignore file, so keep `.worktree/` in your global gitignore.

The delete-branch key (`D`) deletes the selected worktree after a confirmation
and keeps its branch. Uncommitted or untracked changes, a lock, or unreadable
state need a second confirmation. Ignored files are deleted without one. The
main and current worktree, and one that contains another worktree, are refused.
For a missing worktree only its entry is pruned and no files are touched.
Submodules also need the second confirmation, unpushed submodule commits are
lost.

Worktrees created here run no post-checkout hooks or filters such as LFS.

Pressing `Enter` on a local branch that is checked out in another worktree
switches to that worktree instead of checking the branch out.

## Open a commit from the command line

Pass a commit hash or other commit revision as the positional argument:

```sh
gitui d34db33
gitui HEAD~2
```

GitUI starts with its existing commit-inspection view open, showing the commit
metadata, changed files, and diff. An invalid revision exits with an error.

Add a file, and optionally a line, to jump straight to it:

```sh
gitui d34db33 src/app.rs
gitui d34db33 src/app.rs:120
```

The file is selected in the changed files tree. With `:<line>` the diff is
focused and that line is selected. The number is the line in the file as of that
commit, as `git blame --porcelain` reports it. A line outside the diff goes to
the nearest diff line. The path is relative to the repository root, or to the
current directory if that doesn't match. Start it with `./` to force the latter.
A file the commit didn't change shows an error. Pressing a key while the commit
is still loading cancels the jump.
