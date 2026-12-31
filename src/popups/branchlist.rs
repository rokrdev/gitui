use crate::components::{
	visibility_blocking, CommandBlocking, CommandInfo, Component,
	DrawableComponent, EventState, FuzzyFinderTarget, VerticalScroll,
};
use crate::{
	app::Environment,
	components::ScrollType,
	keys::{key_match, SharedKeyConfig},
	queue::{
		Action, InternalEvent, NeedsUpdate, Queue, StackablePopupOpen,
	},
	strings::{self, ellipsis_trim_start},
	try_or_popup,
	ui::{self, Size},
};
use anyhow::Result;
use asyncgit::{
	sync::{
		self,
		branch::{
			checkout_remote_branch, BranchDetails, LocalBranch,
			RemoteBranch,
		},
		checkout_branch, get_branches_info, get_worktrees,
		status::StatusType,
		BranchInfo, BranchType, CommitId, RepoPath, RepoPathRef,
		RepoState, WorktreeInfo,
	},
	AsyncGitNotification,
};
use crossterm::event::{Event, KeyEvent};
use ratatui::{
	layout::{
		Alignment, Constraint, Direction, Layout, Margin, Rect,
	},
	text::{Line, Span, Text},
	widgets::{Block, BorderType, Borders, Clear, Paragraph, Tabs},
	Frame,
};
use std::{cell::Cell, path::PathBuf};
use ui::style::SharedTheme;
use unicode_truncate::UnicodeTruncateStr;

use super::InspectCommitOpen;

#[derive(Clone, Copy, PartialEq, Eq)]
enum ListTab {
	Local,
	Remote,
	Worktrees,
}

impl ListTab {
	const fn next(self) -> Self {
		match self {
			Self::Local => Self::Remote,
			Self::Remote => Self::Worktrees,
			Self::Worktrees => Self::Local,
		}
	}
}

///
pub struct BranchListPopup {
	repo: RepoPathRef,
	branches: Vec<BranchInfo>,
	worktrees: Vec<WorktreeInfo>,
	tab: ListTab,
	has_remotes: bool,
	visible: bool,
	selection: u16,
	scroll: VerticalScroll,
	current_height: Cell<u16>,
	queue: Queue,
	theme: SharedTheme,
	key_config: SharedKeyConfig,
}

impl DrawableComponent for BranchListPopup {
	fn draw(&self, f: &mut Frame, rect: Rect) -> Result<()> {
		if self.is_visible() {
			const PERCENT_SIZE: Size = Size::new(80, 50);
			const MIN_SIZE: Size = Size::new(60, 20);

			let area = ui::centered_rect(
				PERCENT_SIZE.width,
				PERCENT_SIZE.height,
				f.area(),
			);
			let area =
				ui::rect_inside(MIN_SIZE, f.area().into(), area);
			let area = area.intersection(rect);

			f.render_widget(Clear, area);

			f.render_widget(
				Block::default()
					.title(strings::title_branches())
					.border_type(BorderType::Thick)
					.borders(Borders::ALL),
				area,
			);

			let area = area.inner(Margin {
				vertical: 1,
				horizontal: 1,
			});

			let chunks = Layout::default()
				.direction(Direction::Vertical)
				.constraints(
					[Constraint::Length(2), Constraint::Min(1)]
						.as_ref(),
				)
				.split(area);

			self.draw_tabs(f, chunks[0]);
			self.draw_list(f, chunks[1])?;
		}

		Ok(())
	}
}

impl Component for BranchListPopup {
	fn commands(
		&self,
		out: &mut Vec<CommandInfo>,
		force_all: bool,
	) -> CommandBlocking {
		if self.visible || force_all {
			if !force_all {
				out.clear();
			}

			self.add_commands_internal(out);
		}
		visibility_blocking(self)
	}

	//TODO: cleanup
	#[allow(clippy::cognitive_complexity, clippy::too_many_lines)]
	fn event(&mut self, ev: &Event) -> Result<EventState> {
		if !self.visible {
			return Ok(EventState::NotConsumed);
		}

		if let Event::Key(e) = ev {
			if self.move_event(e)?.is_consumed() {
				return Ok(EventState::Consumed);
			}

			let selection_is_cur_branch =
				self.selection_is_cur_branch();

			if key_match(e, self.key_config.keys.enter) {
				if self.tab == ListTab::Worktrees {
					try_or_popup!(
						self,
						"switch worktree error:",
						self.open_selected_worktree()
					);
				} else {
					try_or_popup!(
						self,
						"switch branch error:",
						self.switch_to_selected_branch()
					);
				}
			} else if key_match(e, self.key_config.keys.create_branch)
				&& self.tab == ListTab::Local
			{
				self.queue.push(InternalEvent::CreateBranch);
			} else if self.tab == ListTab::Worktrees
				&& self.worktree_key_event(e)
			{
			} else if key_match(e, self.key_config.keys.rename_branch)
				&& self.valid_selection()
			{
				self.rename_branch();
			} else if key_match(e, self.key_config.keys.delete_branch)
				&& !selection_is_cur_branch
				&& self.valid_selection()
			{
				self.delete_branch();
			} else if key_match(e, self.key_config.keys.merge_branch)
				&& !selection_is_cur_branch
				&& self.valid_selection()
			{
				try_or_popup!(
					self,
					"merge branch error:",
					self.merge_branch()
				);
			} else if key_match(e, self.key_config.keys.rebase_branch)
				&& !selection_is_cur_branch
				&& self.valid_selection()
			{
				try_or_popup!(
					self,
					"rebase error:",
					self.rebase_branch()
				);
			} else if key_match(e, self.key_config.keys.move_right)
				&& self.valid_selection()
			{
				self.inspect_head_of_branch();
			} else if key_match(
				e,
				self.key_config.keys.compare_commits,
			) && self.valid_selection()
			{
				self.hide();
				if let Some(commit_id) = self.get_selected_commit() {
					self.queue.push(InternalEvent::OpenPopup(
						StackablePopupOpen::CompareCommits(
							InspectCommitOpen::new(commit_id),
						),
					));
				}
			} else if key_match(e, self.key_config.keys.fetch)
				&& self.has_remotes
			{
				self.queue.push(InternalEvent::FetchRemotes);
			} else if key_match(e, self.key_config.keys.view_remotes)
			{
				self.queue.push(InternalEvent::ViewRemotes);
			} else if key_match(e, self.key_config.keys.reset_branch)
			{
				if let Some(commit_id) = self.get_selected_commit() {
					self.queue.push(InternalEvent::OpenResetPopup(
						commit_id,
					));
				}
			} else if key_match(
				e,
				self.key_config.keys.cmd_bar_toggle,
			) {
				//do not consume if its the more key
				return Ok(EventState::NotConsumed);
			} else if key_match(e, self.key_config.keys.branch_find) {
				self.queue.push(InternalEvent::OpenFuzzyFinder(
					self.finder_items(),
					FuzzyFinderTarget::Branches,
				));
			}
		}

		Ok(EventState::Consumed)
	}

	fn is_visible(&self) -> bool {
		self.visible
	}

	fn hide(&mut self) {
		self.visible = false;
	}

	fn show(&mut self) -> Result<()> {
		self.visible = true;

		Ok(())
	}
}

impl BranchListPopup {
	pub fn new(env: &Environment) -> Self {
		Self {
			branches: Vec::new(),
			worktrees: Vec::new(),
			tab: ListTab::Local,
			has_remotes: false,
			visible: false,
			selection: 0,
			scroll: VerticalScroll::new(),
			queue: env.queue.clone(),
			theme: env.theme.clone(),
			key_config: env.key_config.clone(),
			current_height: Cell::new(0),
			repo: env.repo.clone(),
		}
	}

	fn move_event(&mut self, e: &KeyEvent) -> Result<EventState> {
		if key_match(e, self.key_config.keys.exit_popup) {
			self.hide();
		} else if key_match(e, self.key_config.keys.move_down) {
			return self
				.move_selection(ScrollType::Up)
				.map(Into::into);
		} else if key_match(e, self.key_config.keys.move_up) {
			return self
				.move_selection(ScrollType::Down)
				.map(Into::into);
		} else if key_match(e, self.key_config.keys.page_down) {
			return self
				.move_selection(ScrollType::PageDown)
				.map(Into::into);
		} else if key_match(e, self.key_config.keys.page_up) {
			return self
				.move_selection(ScrollType::PageUp)
				.map(Into::into);
		} else if key_match(e, self.key_config.keys.home) {
			return self
				.move_selection(ScrollType::Home)
				.map(Into::into);
		} else if key_match(e, self.key_config.keys.end) {
			return self
				.move_selection(ScrollType::End)
				.map(Into::into);
		} else if key_match(e, self.key_config.keys.tab_toggle) {
			self.tab = self.tab.next();
			self.check_remotes();
			self.update_branches()?;
		}
		Ok(EventState::NotConsumed)
	}

	///
	pub fn open(&mut self) -> Result<()> {
		self.show()?;
		self.update_branches()?;

		Ok(())
	}

	pub fn branch_finder_update(&mut self, idx: usize) -> Result<()> {
		self.set_selection(idx.try_into()?)?;
		Ok(())
	}

	fn check_remotes(&mut self) {
		if self.visible {
			self.has_remotes =
				get_branches_info(&self.repo.borrow(), false)
					.is_ok_and(|branches| !branches.is_empty());
		}
	}

	/// fetch list of branches
	pub fn update_branches(&mut self) -> Result<()> {
		if self.is_visible() {
			self.check_remotes();
			// branch actions are guarded by `branches` being non-empty
			self.branches.clear();
			self.worktrees.clear();
			if self.tab == ListTab::Worktrees {
				self.worktrees = get_worktrees(&self.repo.borrow())?;
			} else {
				self.branches = get_branches_info(
					&self.repo.borrow(),
					self.tab == ListTab::Local,
				)?;
			}
			//remove remote branch called `HEAD`
			if self.tab == ListTab::Remote {
				self.branches
					.iter()
					.position(|b| b.name.ends_with("/HEAD"))
					.map(|idx| self.branches.remove(idx));
			}
			self.set_selection(self.selection)?;
		}
		Ok(())
	}

	///
	pub fn update_git(
		&mut self,
		ev: AsyncGitNotification,
	) -> Result<()> {
		if self.is_visible() && ev == AsyncGitNotification::Push {
			self.update_branches()?;
		}

		Ok(())
	}

	const fn valid_selection(&self) -> bool {
		!self.branches.is_empty()
	}

	fn len(&self) -> usize {
		if self.tab == ListTab::Worktrees {
			self.worktrees.len()
		} else {
			self.branches.len()
		}
	}

	fn finder_items(&self) -> Vec<String> {
		if self.tab == ListTab::Worktrees {
			self.worktrees
				.iter()
				.map(|w| {
					format!(
						"{} {}",
						w.branch.as_deref().unwrap_or("(detached)"),
						w.path.display()
					)
				})
				.collect()
		} else {
			self.branches.iter().map(|b| b.name.clone()).collect()
		}
	}

	fn selected_worktree(&self) -> Option<&WorktreeInfo> {
		self.worktrees.get(usize::from(self.selection))
	}

	fn can_open_selected_worktree(&self) -> bool {
		self.selected_worktree()
			.is_some_and(|w| w.is_valid && !w.is_current)
	}

	fn open_selected_worktree(&mut self) -> Result<()> {
		if !self.can_open_selected_worktree() {
			return Ok(());
		}
		let Some(path) =
			self.selected_worktree().map(|w| w.path.clone())
		else {
			return Ok(());
		};
		// it may have been removed since the list was loaded
		if !path.join(".git").exists() {
			self.update_branches()?;
			anyhow::bail!("worktree is missing: {}", path.display());
		}
		self.open_worktree(path);

		Ok(())
	}

	fn worktree_key_event(&self, e: &KeyEvent) -> bool {
		if key_match(e, self.key_config.keys.create_branch) {
			self.queue.push(InternalEvent::CreateWorktree);
		} else if key_match(e, self.key_config.keys.delete_branch) {
			try_or_popup!(
				self,
				"delete worktree error:",
				self.delete_selected_worktree()
			);
		} else {
			return false;
		}

		true
	}

	fn can_delete_selected_worktree(&self) -> bool {
		self.selected_worktree()
			.is_some_and(|w| w.name.is_some() && !w.is_current)
	}

	fn delete_selected_worktree(&self) -> Result<()> {
		let Some(worktree) = self.selected_worktree() else {
			return Ok(());
		};
		let Some(name) = worktree.name.clone() else {
			anyhow::bail!("cannot delete the main worktree");
		};
		if worktree.is_current {
			anyhow::bail!("cannot delete the current worktree");
		}

		self.queue.push(InternalEvent::ConfirmAction(
			Action::DeleteWorktree {
				name,
				path: worktree.path.clone(),
				branch: worktree.branch.clone(),
				is_valid: worktree.is_valid,
			},
		));

		Ok(())
	}

	fn open_worktree(&mut self, path: PathBuf) {
		self.hide();
		self.queue.push(InternalEvent::OpenRepoPath {
			repo: RepoPath::Path(path),
		});
	}

	fn merge_branch(&mut self) -> Result<()> {
		if let Some(branch) =
			self.branches.get(usize::from(self.selection))
		{
			sync::merge_branch(
				&self.repo.borrow(),
				&branch.name,
				self.get_branch_type(),
			)?;

			self.hide_and_switch_tab()?;
		}

		Ok(())
	}

	fn rebase_branch(&mut self) -> Result<()> {
		if let Some(branch) =
			self.branches.get(usize::from(self.selection))
		{
			sync::rebase_branch(
				&self.repo.borrow(),
				&branch.name,
				self.get_branch_type(),
			)?;

			self.hide_and_switch_tab()?;
		}

		Ok(())
	}

	fn inspect_head_of_branch(&mut self) {
		if let Some(commit_id) = self.get_selected_commit() {
			self.hide();
			self.queue.push(InternalEvent::OpenPopup(
				StackablePopupOpen::InspectCommit(
					InspectCommitOpen::new(commit_id),
				),
			));
		}
	}

	fn get_branch_type(&self) -> BranchType {
		if self.tab == ListTab::Remote {
			BranchType::Remote
		} else {
			BranchType::Local
		}
	}

	fn hide_and_switch_tab(&mut self) -> Result<()> {
		self.hide();
		self.queue.push(InternalEvent::Update(NeedsUpdate::ALL));

		if sync::repo_state(&self.repo.borrow())? != RepoState::Clean
		{
			self.queue.push(InternalEvent::TabSwitchStatus);
		}

		Ok(())
	}

	fn selection_is_cur_branch(&self) -> bool {
		self.branches
			.iter()
			.enumerate()
			.filter(|(index, b)| {
				b.local_details().is_some_and(|details| {
					details.is_head
						&& *index == self.selection as usize
				})
			})
			.count() > 0
	}

	// top commit of selected branch
	fn get_selected_commit(&self) -> Option<CommitId> {
		self.branches
			.get(usize::from(self.selection))
			.map(|b| b.top_commit)
	}

	///
	fn move_selection(&mut self, scroll: ScrollType) -> Result<bool> {
		let new_selection = match scroll {
			ScrollType::Up => self.selection.saturating_add(1),
			ScrollType::Down => self.selection.saturating_sub(1),
			ScrollType::PageDown => self
				.selection
				.saturating_add(self.current_height.get()),
			ScrollType::PageUp => self
				.selection
				.saturating_sub(self.current_height.get()),
			ScrollType::Home => 0,
			ScrollType::End => {
				let num_entries: u16 = self.len().try_into()?;
				num_entries.saturating_sub(1)
			}
		};

		self.set_selection(new_selection)?;

		Ok(true)
	}

	fn set_selection(&mut self, selection: u16) -> Result<()> {
		let num_entries: u16 = self.len().try_into()?;
		let num_entries = num_entries.saturating_sub(1);

		let selection = if selection > num_entries {
			num_entries
		} else {
			selection
		};

		self.selection = selection;

		Ok(())
	}

	/// Get branches to display
	fn get_text(
		&self,
		theme: &SharedTheme,
		width_available: u16,
		height: usize,
	) -> Text<'_> {
		const UPSTREAM_SYMBOL: char = '\u{2191}';
		const TRACKING_SYMBOL: char = '\u{2193}';
		const HEAD_SYMBOL: char = '*';
		const EMPTY_SYMBOL: char = ' ';
		const THREE_DOTS: &str = "...";
		const THREE_DOTS_LENGTH: usize = THREE_DOTS.len(); // "..."
		const COMMIT_HASH_LENGTH: usize = 8;
		const IS_HEAD_STAR_LENGTH: usize = 3; // "*  "

		let branch_name_length: usize =
			width_available as usize * 40 / 100;
		// commit message takes up the remaining width
		let commit_message_length: usize = (width_available as usize)
			.saturating_sub(COMMIT_HASH_LENGTH)
			.saturating_sub(branch_name_length)
			.saturating_sub(IS_HEAD_STAR_LENGTH)
			.saturating_sub(THREE_DOTS_LENGTH);
		let mut txt = Vec::new();

		for (i, displaybranch) in self
			.branches
			.iter()
			.skip(self.scroll.get_top())
			.take(height)
			.enumerate()
		{
			let mut commit_message =
				displaybranch.top_commit_message.clone();
			if commit_message.len() > commit_message_length {
				commit_message.unicode_truncate(
					commit_message_length
						.saturating_sub(THREE_DOTS_LENGTH),
				);
				commit_message += THREE_DOTS;
			}

			let mut branch_name = displaybranch.name.clone();
			if branch_name.len()
				> branch_name_length.saturating_sub(THREE_DOTS_LENGTH)
			{
				branch_name = branch_name
					.unicode_truncate(
						branch_name_length
							.saturating_sub(THREE_DOTS_LENGTH),
					)
					.0
					.to_string();
				branch_name += THREE_DOTS;
			}

			let selected = (self.selection as usize
				- self.scroll.get_top())
				== i;

			let is_head = displaybranch
				.local_details()
				.is_some_and(|details| details.is_head);
			let is_head_str =
				if is_head { HEAD_SYMBOL } else { EMPTY_SYMBOL };
			let upstream_tracking_str = match displaybranch.details {
				BranchDetails::Local(LocalBranch {
					has_upstream,
					..
				}) if has_upstream => UPSTREAM_SYMBOL,
				BranchDetails::Remote(RemoteBranch {
					has_tracking,
					..
				}) if has_tracking => TRACKING_SYMBOL,
				_ => EMPTY_SYMBOL,
			};

			let span_prefix = Span::styled(
				format!("{is_head_str}{upstream_tracking_str} "),
				theme.commit_author(selected),
			);
			let span_hash = Span::styled(
				format!(
					"{} ",
					displaybranch.top_commit.get_short_string()
				),
				theme.commit_hash(selected),
			);
			let span_msg = Span::styled(
				commit_message.clone(),
				theme.text(true, selected),
			);
			let span_name = Span::styled(
				format!("{branch_name:branch_name_length$} "),
				theme.branch(selected, is_head),
			);

			txt.push(Line::from(vec![
				span_prefix,
				span_name,
				span_hash,
				span_msg,
			]));
		}

		Text::from(txt)
	}

	fn get_worktree_text(
		&self,
		theme: &SharedTheme,
		width_available: u16,
		height: usize,
	) -> Text<'_> {
		let branch_length = usize::from(width_available) * 30 / 100;
		// marker, hash, state and separators
		let path_length = usize::from(width_available)
			.saturating_sub(branch_length + 20);

		let lines = self
			.worktrees
			.iter()
			.enumerate()
			.skip(self.scroll.get_top())
			.take(height)
			.map(|(i, worktree)| {
				let selected = usize::from(self.selection) == i;
				let marker =
					if worktree.is_current { '*' } else { ' ' };
				let branch = ellipsis_trim_start(
					worktree
						.branch
						.as_deref()
						.unwrap_or("(detached)"),
					branch_length,
				);
				let head = worktree.head.as_ref().map_or_else(
					|| "-------".to_string(),
					CommitId::get_short_string,
				);
				let state = if !worktree.is_valid {
					"missing"
				} else if worktree.is_locked {
					"locked"
				} else if worktree.is_current {
					"current"
				} else {
					""
				};
				let path = worktree.path.to_string_lossy();

				Line::from(vec![
					Span::styled(
						format!("{marker} "),
						theme.commit_author(selected),
					),
					Span::styled(
						format!("{branch:branch_length$} "),
						theme.branch(selected, worktree.is_current),
					),
					Span::styled(
						format!("{head:7} "),
						theme.commit_hash(selected),
					),
					Span::styled(
						format!("{state:7} "),
						theme.text(false, selected),
					),
					Span::styled(
						ellipsis_trim_start(&path, path_length)
							.into_owned(),
						theme.text(true, selected),
					),
				])
			})
			.collect::<Vec<_>>();

		Text::from(lines)
	}

	// a branch can only be checked out in one worktree at a time
	fn other_worktree_of_selected_branch(
		&self,
	) -> Result<Option<WorktreeInfo>> {
		if self.tab != ListTab::Local
			|| self.selection_is_cur_branch()
		{
			return Ok(None);
		}

		let name = &self.branches[usize::from(self.selection)].name;

		Ok(get_worktrees(&self.repo.borrow())?.into_iter().find(
			|w| !w.is_current && w.branch.as_ref() == Some(name),
		))
	}

	///
	fn switch_to_selected_branch(&mut self) -> Result<()> {
		if !self.valid_selection() {
			anyhow::bail!("no valid branch selected");
		}

		if let Some(worktree) =
			self.other_worktree_of_selected_branch()?
		{
			if !worktree.is_valid {
				anyhow::bail!(
					"branch is checked out in a missing worktree: {}",
					worktree.path.display()
				);
			}
			self.open_worktree(worktree.path);
			return Ok(());
		}

		let status = sync::status::get_status(
			&self.repo.borrow(),
			StatusType::WorkingDir,
			None,
		)
		.expect("Could not get status");

		let selected_branch = &self.branches[self.selection as usize];
		if status.is_empty() {
			if self.tab == ListTab::Local {
				checkout_branch(
					&self.repo.borrow(),
					&selected_branch.name,
				)?;
				self.hide();
			} else {
				checkout_remote_branch(
					&self.repo.borrow(),
					selected_branch,
				)?;
				self.tab = ListTab::Local;
				self.update_branches()?;
			}
			self.queue.push(InternalEvent::Update(NeedsUpdate::ALL));
		} else {
			self.queue.push(InternalEvent::CheckoutOption(
				selected_branch.clone(),
			));
		}

		Ok(())
	}

	fn draw_tabs(&self, f: &mut Frame, r: Rect) {
		let tabs: Vec<Line> = ["Local", "Remote", "Worktrees"]
			.into_iter()
			.map(Line::from)
			.collect();

		f.render_widget(
			Tabs::new(tabs)
				.block(
					Block::default()
						.borders(Borders::BOTTOM)
						.border_style(self.theme.block(false)),
				)
				.style(self.theme.tab(false))
				.highlight_style(self.theme.tab(true))
				.divider(strings::tab_divider(&self.key_config))
				.select(match self.tab {
					ListTab::Local => 0,
					ListTab::Remote => 1,
					ListTab::Worktrees => 2,
				}),
			r,
		);
	}

	fn draw_list(&self, f: &mut Frame, r: Rect) -> Result<()> {
		let height_in_lines = r.height as usize;
		self.current_height.set(height_in_lines.try_into()?);

		self.scroll.update(
			self.selection as usize,
			self.len(),
			height_in_lines,
		);

		let text = if self.tab == ListTab::Worktrees {
			self.get_worktree_text(
				&self.theme,
				r.width,
				height_in_lines,
			)
		} else {
			self.get_text(&self.theme, r.width, height_in_lines)
		};

		f.render_widget(
			Paragraph::new(text).alignment(Alignment::Left),
			r,
		);

		let mut r = r;
		r.width += 1;
		r.height += 2;
		r.y = r.y.saturating_sub(1);

		self.scroll.draw(f, r, &self.theme);

		Ok(())
	}

	fn rename_branch(&self) {
		let cur_branch = &self.branches[self.selection as usize];
		self.queue.push(InternalEvent::RenameBranch(
			cur_branch.reference.clone(),
			cur_branch.name.clone(),
		));
	}

	fn delete_branch(&self) {
		let reference =
			self.branches[self.selection as usize].reference.clone();

		self.queue.push(InternalEvent::ConfirmAction(
			if self.tab == ListTab::Local {
				Action::DeleteLocalBranch(reference)
			} else {
				Action::DeleteRemoteBranch(reference)
			},
		));
	}

	fn add_worktree_commands(&self, out: &mut Vec<CommandInfo>) {
		let is_worktrees = self.tab == ListTab::Worktrees;

		out.push(CommandInfo::new(
			strings::commands::open_worktree(&self.key_config),
			self.can_open_selected_worktree(),
			is_worktrees,
		));

		out.push(CommandInfo::new(
			strings::commands::create_worktree(&self.key_config),
			true,
			is_worktrees,
		));

		out.push(CommandInfo::new(
			strings::commands::delete_worktree(&self.key_config),
			self.can_delete_selected_worktree(),
			is_worktrees,
		));
	}

	fn add_commands_internal(&self, out: &mut Vec<CommandInfo>) {
		let selection_is_cur_branch = self.selection_is_cur_branch();
		let is_local = self.tab == ListTab::Local;
		let is_branches = self.tab != ListTab::Worktrees;

		out.push(CommandInfo::new(
			strings::commands::scroll(&self.key_config),
			true,
			true,
		));

		out.push(CommandInfo::new(
			strings::commands::close_popup(&self.key_config),
			true,
			true,
		));

		out.push(CommandInfo::new(
			strings::commands::commit_details_open(&self.key_config),
			is_branches,
			is_branches,
		));

		out.push(CommandInfo::new(
			strings::commands::compare_with_head(&self.key_config),
			!selection_is_cur_branch && is_branches,
			is_branches,
		));

		out.push(CommandInfo::new(
			strings::commands::toggle_branch_popup(
				&self.key_config,
				match self.tab.next() {
					ListTab::Local => "Local",
					ListTab::Remote => "Remote",
					ListTab::Worktrees => "Worktrees",
				},
			),
			true,
			true,
		));

		out.push(CommandInfo::new(
			strings::commands::select_branch_popup(&self.key_config),
			!selection_is_cur_branch && self.valid_selection(),
			is_branches,
		));

		self.add_worktree_commands(out);

		out.push(CommandInfo::new(
			strings::commands::open_branch_create_popup(
				&self.key_config,
			),
			true,
			is_local,
		));

		out.push(CommandInfo::new(
			strings::commands::delete_branch_popup(&self.key_config),
			!selection_is_cur_branch && is_branches,
			is_branches,
		));

		out.push(CommandInfo::new(
			strings::commands::merge_branch_popup(&self.key_config),
			!selection_is_cur_branch && is_branches,
			is_branches,
		));

		out.push(CommandInfo::new(
			strings::commands::branch_popup_rebase(&self.key_config),
			!selection_is_cur_branch && is_branches,
			is_branches,
		));

		out.push(CommandInfo::new(
			strings::commands::rename_branch_popup(&self.key_config),
			true,
			is_local,
		));

		out.push(CommandInfo::new(
			strings::commands::fetch_remotes(&self.key_config),
			self.has_remotes,
			true,
		));

		out.push(CommandInfo::new(
			strings::commands::find_branch(&self.key_config),
			true,
			true,
		));

		out.push(CommandInfo::new(
			strings::commands::reset_branch(&self.key_config),
			self.valid_selection(),
			is_branches,
		));

		out.push(CommandInfo::new(
			strings::commands::view_remotes(&self.key_config),
			true,
			self.has_remotes,
		));
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use asyncgit::sync::{commit, stage_add_file};
	use crossterm::event::{KeyCode, KeyModifiers};
	use git2_testing::repo_init;
	use std::{fs, path::Path};
	use tempfile::TempDir;

	fn popup_on_linked_branch(
		main: &Path,
		linked: &Path,
	) -> Result<(BranchListPopup, Queue)> {
		let env = Environment::test_env();
		*env.repo.borrow_mut() = RepoPath::Path(main.to_path_buf());
		let mut popup = BranchListPopup::new(&env);
		popup.open()?;
		let idx = popup
			.branches
			.iter()
			.position(|b| b.name == "linked")
			.expect("linked branch listed");
		popup.set_selection(idx.try_into()?)?;
		assert!(popup
			.other_worktree_of_selected_branch()?
			.is_some_and(|w| w.path.canonicalize().ok()
				== linked.canonicalize().ok()));

		Ok((popup, env.queue))
	}

	#[test]
	fn enter_on_branch_of_other_worktree_switches_to_it() -> Result<()>
	{
		let (main_dir, repo) = repo_init();
		let parent = TempDir::new()?;
		let linked = parent.path().join("linked");
		repo.worktree("linked", &linked, None)?;

		// make the trees differ so a checkout would be visible
		let linked_repo = RepoPath::Path(linked.clone());
		fs::write(linked.join("only-linked"), "x")?;
		stage_add_file(&linked_repo, Path::new("only-linked"))?;
		commit(&linked_repo, "linked")?;
		let (mut popup, queue) =
			popup_on_linked_branch(main_dir.path(), &linked)?;
		let expect_switch = |popup: &mut BranchListPopup| {
			popup.open()?;
			popup.switch_to_selected_branch()?;
			let Some(InternalEvent::OpenRepoPath {
				repo: RepoPath::Path(path),
			}) = queue.pop()
			else {
				anyhow::bail!("expected worktree to be queued");
			};
			assert_eq!(path.canonicalize()?, linked.canonicalize()?);
			anyhow::Ok(())
		};

		expect_switch(&mut popup)?;
		assert!(!main_dir.path().join("only-linked").exists());

		// a dirty tree must not divert to the checkout options
		fs::write(main_dir.path().join("untracked"), "x")?;
		expect_switch(&mut popup)?;

		// a missing worktree is blocked without touching the tree
		fs::remove_file(main_dir.path().join("untracked"))?;
		popup.open()?;
		fs::remove_dir_all(&linked)?;
		assert!(popup.switch_to_selected_branch().is_err());
		assert!(queue.pop().is_none());
		assert!(!main_dir.path().join("only-linked").exists());

		Ok(())
	}

	fn press(
		popup: &mut BranchListPopup,
		code: KeyCode,
		modifiers: KeyModifiers,
	) -> Result<()> {
		popup.event(&Event::Key(KeyEvent::new(code, modifiers)))?;
		Ok(())
	}

	#[test]
	fn invalid_worktree_row_ignores_all_actions() -> Result<()> {
		let (main_dir, repo) = repo_init();
		let parent = TempDir::new()?;
		let linked = parent.path().join("linked");
		repo.worktree("linked", &linked, None)?;
		// stale remote branches would be actionable if not cleared
		let head = repo.head()?.target().expect("head commit");
		repo.reference("refs/remotes/origin/other", head, false, "")?;

		let env = Environment::test_env();
		*env.repo.borrow_mut() =
			RepoPath::Path(main_dir.path().to_path_buf());
		let mut popup = BranchListPopup::new(&env);
		popup.open()?;

		press(&mut popup, KeyCode::Tab, KeyModifiers::empty())?;
		assert!(popup.tab == ListTab::Remote);
		press(&mut popup, KeyCode::Tab, KeyModifiers::empty())?;
		assert!(popup.tab == ListTab::Worktrees);

		let idx = popup
			.worktrees
			.iter()
			.position(|w| !w.is_current)
			.expect("linked worktree listed");
		popup.set_selection(idx.try_into()?)?;
		// the path still exists, so only the flag can block it
		popup.worktrees[idx].is_valid = false;

		let keys = &env.key_config.keys;
		for key in [
			keys.enter,
			keys.merge_branch,
			keys.rebase_branch,
			keys.rename_branch,
			keys.reset_branch,
		] {
			press(&mut popup, key.code, key.modifiers)?;
			assert!(env.queue.pop().is_none(), "{key:?} acted");
		}

		press(&mut popup, KeyCode::Tab, KeyModifiers::empty())?;
		assert!(popup.tab == ListTab::Local);

		Ok(())
	}

	#[test]
	fn worktree_removed_after_loading_is_not_opened() -> Result<()> {
		let (main_dir, repo) = repo_init();
		let parent = TempDir::new()?;
		let linked = parent.path().join("linked");
		repo.worktree("linked", &linked, None)?;

		for remove_dir in [false, true] {
			let env = Environment::test_env();
			*env.repo.borrow_mut() =
				RepoPath::Path(main_dir.path().to_path_buf());
			let mut popup = BranchListPopup::new(&env);
			popup.tab = ListTab::Worktrees;
			popup.open()?;
			let idx = popup
				.worktrees
				.iter()
				.position(|w| !w.is_current)
				.expect("linked worktree listed");
			popup.set_selection(idx.try_into()?)?;
			popup.worktrees[idx].is_valid = true;

			if remove_dir {
				fs::remove_dir_all(&linked)?;
			} else {
				fs::remove_file(linked.join(".git"))?;
			}

			assert!(popup.open_selected_worktree().is_err());
			assert!(env.queue.pop().is_none());
			assert!(!popup.worktrees[idx].is_valid);
		}

		Ok(())
	}

	#[test]
	fn create_and_delete_keys_on_worktrees_tab() -> Result<()> {
		let (_main_dir, repo) = repo_init();
		let parent = TempDir::new()?;
		let current = parent.path().join("current");
		repo.worktree("current", &current, None)?;
		repo.worktree("other", &parent.path().join("other"), None)?;
		let gone = parent.path().join("gone");
		repo.worktree("gone", &gone, None)?;
		fs::remove_dir_all(gone)?;

		// from a linked worktree, so main and current differ
		let env = Environment::test_env();
		*env.repo.borrow_mut() = RepoPath::Path(current);
		let mut popup = BranchListPopup::new(&env);
		popup.tab = ListTab::Worktrees;
		popup.open()?;
		let keys = &env.key_config.keys;

		let create = keys.create_branch;
		press(&mut popup, create.code, create.modifiers)?;
		assert!(matches!(
			env.queue.pop(),
			Some(InternalEvent::CreateWorktree)
		));

		assert_eq!(popup.worktrees.len(), 4);
		for (idx, worktree) in
			popup.worktrees.clone().iter().enumerate()
		{
			popup.set_selection(idx.try_into()?)?;
			let delete = keys.delete_branch;
			press(&mut popup, delete.code, delete.modifiers)?;
			let event = env.queue.pop();

			let expected = match worktree.name.as_deref() {
				Some(linked @ ("other" | "gone")) => {
					assert!(matches!(
						event,
						Some(InternalEvent::ConfirmAction(
							Action::DeleteWorktree {
								name,
								path,
								is_valid,
								..
							},
						)) if name == linked
							&& path == worktree.path
							&& is_valid == (linked == "other")
					));
					continue;
				}
				None => "main worktree",
				Some(_) => "current worktree",
			};
			assert!(matches!(
				event,
				Some(InternalEvent::ShowErrorMsg(msg))
					if msg.contains(expected)
			));
		}

		Ok(())
	}

	#[test]
	fn opening_a_linked_worktree_queues_its_repository_path(
	) -> Result<()> {
		let env = Environment::test_env();
		let queue = env.queue.clone();
		let mut popup = BranchListPopup::new(&env);
		let linked = TempDir::new()?;
		fs::write(linked.path().join(".git"), "")?;
		let linked_path = linked.path().to_path_buf();
		popup.tab = ListTab::Worktrees;
		popup.worktrees.push(WorktreeInfo {
			name: Some("linked".to_string()),
			path: linked_path.clone(),
			branch: Some("feature".to_string()),
			head: None,
			head_time: None,
			is_current: false,
			is_locked: false,
			is_valid: true,
		});

		popup.open_selected_worktree()?;

		let Some(InternalEvent::OpenRepoPath {
			repo: RepoPath::Path(path),
		}) = queue.pop()
		else {
			anyhow::bail!("expected selected worktree to be queued");
		};
		assert_eq!(path, linked_path);

		Ok(())
	}
}
