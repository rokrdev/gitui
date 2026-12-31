use std::time::Instant;

use anyhow::Result;
use asyncgit::{sync::utils::repo_work_dir, AsyncGitNotification};
use crossbeam_channel::{never, tick, unbounded, Receiver};
use scopetime::scope_time;

#[cfg(test)]
use crossterm::event::{KeyCode, KeyModifiers};

use crate::{
	app::{App, QuitState},
	args::CliArgs,
	draw,
	input::{Input, InputEvent, InputState},
	keys::KeyConfig,
	select_event,
	spinner::Spinner,
	ui::style::Theme,
	watcher::RepoWatcher,
	AsyncAppNotification, AsyncNotification, QueueEvent, Updater,
	SPINNER_INTERVAL, TICK_INTERVAL,
};

pub struct Gitui {
	app: crate::app::App,
	rx_input: Receiver<InputEvent>,
	rx_git: Receiver<AsyncGitNotification>,
	rx_app: Receiver<AsyncAppNotification>,
	rx_ticker: Receiver<Instant>,
	rx_watcher: Receiver<()>,
}

impl Gitui {
	pub(crate) fn new(
		cliargs: CliArgs,
		theme: Theme,
		key_config: &KeyConfig,
		updater: Updater,
	) -> Result<Self, anyhow::Error> {
		let (tx_git, rx_git) = unbounded();
		let (tx_app, rx_app) = unbounded();

		let input = Input::new();

		let (rx_ticker, rx_watcher) = match updater {
			Updater::NotifyWatcher => {
				let repo_watcher = RepoWatcher::new(
					repo_work_dir(&cliargs.repo_path)?.as_str(),
				);

				(never(), repo_watcher.receiver())
			}
			Updater::Ticker => (tick(TICK_INTERVAL), never()),
		};

		let app = App::new(
			cliargs,
			tx_git,
			tx_app,
			input.clone(),
			theme,
			key_config.clone(),
		)?;

		Ok(Self {
			app,
			rx_input: input.receiver(),
			rx_git,
			rx_app,
			rx_ticker,
			rx_watcher,
		})
	}

	pub(crate) fn run_main_loop<B: ratatui::backend::Backend>(
		&mut self,
		terminal: &mut ratatui::Terminal<B>,
	) -> Result<QuitState, anyhow::Error>
	where
		<B as ratatui::backend::Backend>::Error:
			'static + Send + Sync,
	{
		let spinner_ticker = tick(SPINNER_INTERVAL);
		let mut spinner = Spinner::default();
		let mut first_update = true;

		self.app.update()?;

		loop {
			let event = if first_update {
				first_update = false;
				QueueEvent::Notify
			} else {
				select_event(
					&self.rx_input,
					&self.rx_git,
					&self.rx_app,
					&self.rx_ticker,
					&self.rx_watcher,
					&spinner_ticker,
				)?
			};

			{
				if matches!(event, QueueEvent::SpinnerUpdate) {
					spinner.update();
					spinner.draw(terminal)?;
					continue;
				}

				scope_time!("loop");

				match event {
					QueueEvent::InputEvent(ev) => {
						if matches!(
							ev,
							InputEvent::State(InputState::Polling)
						) {
							//Note: external ed closed, we need to re-hide cursor
							terminal.hide_cursor()?;
						}
						self.app.event(ev)?;
					}
					QueueEvent::Tick | QueueEvent::Notify => {
						self.app.update()?;
					}
					QueueEvent::AsyncEvent(ev) => {
						if !matches!(
							ev,
							AsyncNotification::Git(
								AsyncGitNotification::FinishUnchanged
							)
						) {
							self.app.update_async(ev)?;
						}
					}
					QueueEvent::SpinnerUpdate => unreachable!(),
				}

				self.draw(terminal)?;

				spinner.set_state(self.app.any_work_pending());
				spinner.draw(terminal)?;

				if self.app.is_quit() {
					break;
				}
			}
		}

		Ok(self.app.quit_state())
	}

	fn draw<B: ratatui::backend::Backend>(
		&self,
		terminal: &mut ratatui::Terminal<B>,
	) -> Result<(), B::Error> {
		draw(terminal, &self.app)
	}

	#[cfg(test)]
	fn update_async(&mut self, event: crate::AsyncNotification) {
		self.app.update_async(event).unwrap();
	}

	#[cfg(test)]
	fn input_event(
		&mut self,
		code: KeyCode,
		modifiers: KeyModifiers,
	) {
		let event = crossterm::event::KeyEvent::new(code, modifiers);
		self.app
			.event(crate::input::InputEvent::Input(
				crossterm::event::Event::Key(event),
			))
			.unwrap();
	}

	#[cfg(test)]
	fn wait_for_async_git_notification(
		&self,
		expected: AsyncGitNotification,
	) {
		loop {
			let actual = self
				.rx_git
				.recv_timeout(std::time::Duration::from_millis(100))
				.unwrap();

			if actual == expected {
				break;
			}
		}
	}

	#[cfg(test)]
	fn drain_pending_git(&mut self) {
		while self.app.any_work_pending() {
			let event = self
				.rx_git
				.recv_timeout(std::time::Duration::from_secs(1))
				.unwrap();
			self.update_async(crate::AsyncNotification::Git(event));
		}
	}

	#[cfg(test)]
	fn update(&mut self) {
		self.app.update().unwrap();
	}
}

#[cfg(test)]
mod tests {
	use std::path::PathBuf;

	use asyncgit::{sync::RepoPath, AsyncGitNotification};
	use crossterm::event::{KeyCode, KeyModifiers};
	use git2_testing::repo_init_suffix;
	use insta::assert_snapshot;
	use ratatui::{backend::TestBackend, Terminal};

	use crate::{
		args::{CliArgs, RevisionFile},
		gitui::Gitui,
		keys::KeyConfig,
		ui::style::Theme,
		AsyncNotification, Updater,
	};

	// Macro adapted from: https://insta.rs/docs/cmd/
	macro_rules! apply_common_filters {
		{} => {
			let mut settings = insta::Settings::clone_current();
			// Windows and MacOS
			// We don't match on the full path, but on the suffix we pass to `repo_init_suffix` below.
			settings.add_filter(r" *\[…\]\S+-insta/?", "[TEMP_FILE]");
			// Linux Temp Folder
			settings.add_filter(r" */tmp/\.tmp\S+-insta/", "[TEMP_FILE]");
			// Short commit ids are nondeterministic in temporary repositories.
			settings.add_filter(r"[a-f0-9]{7}", "[AAAAA]");
			let _bound = settings.bind_to_scope();
		}
	}

	#[test]
	fn gitui_starts() {
		apply_common_filters!();

		let (temp_dir, _repo) = repo_init_suffix(Some("-insta"));
		let path: RepoPath = temp_dir.path().to_str().unwrap().into();
		let cliargs = CliArgs {
			theme: PathBuf::from("theme.ron"),
			select_file: None,
			revision: None,
			revision_file: None,
			repo_path: path,
			notify_watcher: false,
			key_bindings_path: None,
			key_symbols_path: None,
		};

		let theme = Theme::init(&PathBuf::new());
		let key_config = KeyConfig::default();

		let mut gitui =
			Gitui::new(cliargs, theme, &key_config, Updater::Ticker)
				.unwrap();

		let mut terminal =
			Terminal::new(TestBackend::new(90, 12)).unwrap();

		gitui.draw(&mut terminal).unwrap();

		assert_snapshot!("app_loading", terminal.backend());

		let event =
			AsyncNotification::Git(AsyncGitNotification::Status);
		gitui.update_async(event);

		gitui.draw(&mut terminal).unwrap();

		assert_snapshot!("app_loading_finished", terminal.backend());

		gitui.input_event(KeyCode::Char('2'), KeyModifiers::empty());
		gitui.input_event(
			key_config.keys.tab_log.code,
			key_config.keys.tab_log.modifiers,
		);

		gitui.wait_for_async_git_notification(
			AsyncGitNotification::Log,
		);

		gitui.update();

		gitui.draw(&mut terminal).unwrap();

		assert_snapshot!(
			"app_log_tab_showing_one_commit",
			terminal.backend()
		);

		gitui.input_event(
			key_config.keys.tab_status.code,
			key_config.keys.tab_status.modifiers,
		);
		assert_eq!(gitui.app.current_tab(), 0);
		gitui.drain_pending_git();
	}

	#[test]
	fn gitui_falls_back_to_status_on_unknown_saved_tab(
	) -> anyhow::Result<()> {
		let (temp_dir, _repo) = repo_init_suffix(Some("-saved-tab"));
		std::fs::write(
			temp_dir.path().join(".git/gitui"),
			"(tab: 5, diff: (ignore_whitespace: false, context: 3, \
			 interhunk_lines: 0), status_show_untracked: None, \
			 commit_msgs: [])",
		)?;
		let cliargs = CliArgs {
			theme: PathBuf::from("theme.ron"),
			select_file: None,
			revision: None,
			revision_file: None,
			repo_path: RepoPath::Path(temp_dir.path().to_path_buf()),
			notify_watcher: false,
			key_bindings_path: None,
			key_symbols_path: None,
		};

		let theme = Theme::init(&PathBuf::new());
		let key_config = KeyConfig::default();
		let mut gitui =
			Gitui::new(cliargs, theme, &key_config, Updater::Ticker)?;
		let mut terminal = Terminal::new(TestBackend::new(90, 12))?;

		gitui.draw(&mut terminal)?;

		assert_eq!(gitui.app.current_tab(), 0);
		gitui.drain_pending_git();

		Ok(())
	}

	#[test]
	fn gitui_starts_with_revision_open() {
		let (temp_dir, _repo) = repo_init_suffix(Some("-revision"));
		let repo_path: RepoPath =
			temp_dir.path().to_str().unwrap().into();
		let revision =
			asyncgit::sync::get_head(&repo_path).unwrap().to_string();
		let cliargs = CliArgs {
			theme: PathBuf::from("theme.ron"),
			select_file: None,
			revision: Some(revision),
			revision_file: None,
			repo_path,
			notify_watcher: false,
			key_bindings_path: None,
			key_symbols_path: None,
		};

		let theme = Theme::init(&PathBuf::new());
		let key_config = KeyConfig::default();
		let mut gitui =
			Gitui::new(cliargs, theme, &key_config, Updater::Ticker)
				.unwrap();

		assert!(gitui.app.is_inspecting_commit());
		gitui.drain_pending_git();
	}

	/// commit changing lines 2 and 20 of `dir/b`, plus file `a`
	fn open_at(
		path: &str,
		line: Option<u32>,
	) -> anyhow::Result<(tempfile::TempDir, Gitui)> {
		let (temp_dir, _repo) = repo_init_suffix(Some("-jump"));
		let repo_path: RepoPath =
			temp_dir.path().to_str().unwrap().into();
		let commit = |changed: bool| -> anyhow::Result<String> {
			let content: String = (1..=30)
				.map(|i| {
					if changed && (i == 2 || i == 20) {
						format!("changed {i}\n")
					} else {
						format!("{i}\n")
					}
				})
				.collect();
			std::fs::create_dir_all(temp_dir.path().join("dir"))?;
			std::fs::write(temp_dir.path().join("dir/b"), content)?;
			if changed {
				std::fs::write(temp_dir.path().join("a"), "a\n")?;
			}
			for file in ["a", "dir/b"] {
				if temp_dir.path().join(file).exists() {
					asyncgit::sync::stage_add_file(
						&repo_path,
						std::path::Path::new(file),
					)?;
				}
			}
			Ok(asyncgit::sync::commit(&repo_path, "c")?.to_string())
		};
		commit(false)?;
		let revision = commit(true)?;

		let cliargs = CliArgs {
			theme: PathBuf::from("theme.ron"),
			select_file: None,
			revision: Some(revision),
			revision_file: Some(RevisionFile {
				path: path.into(),
				line,
			}),
			repo_path,
			notify_watcher: false,
			key_bindings_path: None,
			key_symbols_path: None,
		};

		let gitui = Gitui::new(
			cliargs,
			Theme::init(&PathBuf::new()),
			&KeyConfig::default(),
			Updater::Ticker,
		)?;

		Ok((temp_dir, gitui))
	}

	fn load(gitui: &mut Gitui) {
		// pending counters drop before the notification is sent
		while let Ok(event) = gitui
			.rx_git
			.recv_timeout(std::time::Duration::from_millis(500))
		{
			gitui.update_async(AsyncNotification::Git(event));
		}
	}

	#[test]
	fn gitui_selects_revision_file_and_line() -> anyhow::Result<()> {
		for (line, expected) in [
			(None, None),
			(Some(20), Some(20)),
			// between the hunks ending at 5 and starting at 17
			(Some(8), Some(5)),
			(Some(999), Some(23)),
		] {
			let (_temp_dir, mut gitui) = open_at("dir/b", line)?;
			load(&mut gitui);

			assert_eq!(
				gitui.app.inspected_position(),
				(Some("dir/b".into()), expected)
			);
			assert!(!gitui.app.is_showing_msg());
		}

		Ok(())
	}

	#[test]
	fn gitui_reports_file_missing_from_revision() -> anyhow::Result<()>
	{
		let (_temp_dir, mut gitui) = open_at("nope", Some(3))?;
		load(&mut gitui);

		assert!(gitui.app.is_inspecting_commit());
		assert!(gitui.app.is_showing_msg());

		Ok(())
	}

	#[test]
	fn gitui_keeps_user_navigation_while_loading(
	) -> anyhow::Result<()> {
		let (_temp_dir, mut gitui) = open_at("dir/b", Some(20))?;
		gitui.input_event(KeyCode::Down, KeyModifiers::empty());
		load(&mut gitui);

		assert_eq!(
			gitui.app.inspected_position(),
			(Some("a".into()), None)
		);

		Ok(())
	}

	#[test]
	fn gitui_keeps_user_navigation_while_diff_loads(
	) -> anyhow::Result<()> {
		let (_temp_dir, mut gitui) = open_at("dir/b", Some(20))?;
		loop {
			let event = gitui
				.rx_git
				.recv_timeout(std::time::Duration::from_secs(5))?;
			gitui.update_async(AsyncNotification::Git(event));
			if event == AsyncGitNotification::CommitFiles {
				break;
			}
		}
		gitui.input_event(KeyCode::Down, KeyModifiers::empty());
		load(&mut gitui);

		assert_eq!(
			gitui.app.inspected_position(),
			(Some("dir/b".into()), None)
		);

		Ok(())
	}
}
