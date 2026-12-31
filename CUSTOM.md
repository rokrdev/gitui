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
