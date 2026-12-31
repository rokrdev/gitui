use crate::bug_report;
use anyhow::{anyhow, Context, Result};
use asyncgit::sync::RepoPath;
use clap::{
	builder::ArgPredicate, crate_authors, crate_description,
	crate_name, Arg, Command as ClapApp,
};
use simplelog::{Config, LevelFilter, WriteLogger};
use std::{
	env,
	fs::{self, File},
	path::{Component, Path, PathBuf},
};

const BUG_REPORT_FLAG_ID: &str = "bugreport";
const LOG_FILE_FLAG_ID: &str = "logfile";
const LOGGING_FLAG_ID: &str = "logging";
const THEME_FLAG_ID: &str = "theme";
const WORKDIR_FLAG_ID: &str = "workdir";
const FILE_FLAG_ID: &str = "file";
const GIT_DIR_FLAG_ID: &str = "directory";
const WATCHER_FLAG_ID: &str = "watcher";
const KEY_BINDINGS_FLAG_ID: &str = "key_bindings";
const KEY_SYMBOLS_FLAG_ID: &str = "key_symbols";
const REVISION_ARG_ID: &str = "revision";
const REVISION_FILE_ARG_ID: &str = "revision_file";
const DEFAULT_THEME: &str = "theme.ron";
const DEFAULT_GIT_DIR: &str = ".";

/// `<file>[:<line>]` to select in the commit given by `revision`
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RevisionFile {
	pub path: String,
	pub line: Option<u32>,
}

impl RevisionFile {
	fn parse(arg: &str) -> Self {
		if let Some((path, line)) = arg.rsplit_once(':') {
			if let Ok(line) = line.parse() {
				return Self {
					path: path.to_string(),
					line: Some(line),
				};
			}
		}

		Self {
			path: arg.to_string(),
			line: None,
		}
	}

	/// repo relative paths `path` may stand for, best match first
	pub fn candidates(
		&self,
		workdir: &Path,
		cwd: &Path,
	) -> Vec<String> {
		let path = Path::new(&self.path);
		// `./x` and `../x` explicitly mean the current directory
		let explicit_cwd = matches!(
			path.components().next(),
			Some(Component::CurDir | Component::ParentDir)
		);

		let from_root =
			(!explicit_cwd).then(|| repo_path(path)).flatten();
		let from_cwd = cwd
			.strip_prefix(workdir)
			.ok()
			.and_then(|dir| repo_path(&dir.join(path)))
			.or_else(|| repo_path(path.strip_prefix(workdir).ok()?));

		from_root.into_iter().chain(from_cwd).collect()
	}
}

/// lexical, because the file may not exist in the working directory
fn repo_path(path: &Path) -> Option<String> {
	let mut parts = Vec::new();

	for component in path.components() {
		match component {
			Component::Normal(part) => parts.push(part.to_str()?),
			Component::CurDir => (),
			Component::ParentDir => {
				parts.pop()?;
			}
			Component::RootDir | Component::Prefix(_) => return None,
		}
	}

	(!parts.is_empty()).then(|| parts.join("/"))
}

#[derive(Clone)]
pub struct CliArgs {
	pub theme: PathBuf,
	pub select_file: Option<PathBuf>,
	pub revision: Option<String>,
	pub revision_file: Option<RevisionFile>,
	pub repo_path: RepoPath,
	pub notify_watcher: bool,
	pub key_bindings_path: Option<PathBuf>,
	pub key_symbols_path: Option<PathBuf>,
}

pub fn process_cmdline() -> Result<CliArgs> {
	let app = app();

	let arg_matches = app.get_matches();

	if arg_matches.get_flag(BUG_REPORT_FLAG_ID) {
		bug_report::generate_bugreport();
		std::process::exit(0);
	}
	if arg_matches.get_flag(LOGGING_FLAG_ID) {
		let logfile = arg_matches.get_one::<String>(LOG_FILE_FLAG_ID);
		setup_logging(logfile.map(PathBuf::from))?;
	}

	let workdir = arg_matches
		.get_one::<String>(WORKDIR_FLAG_ID)
		.map(PathBuf::from);
	let gitdir =
		arg_matches.get_one::<String>(GIT_DIR_FLAG_ID).map_or_else(
			|| PathBuf::from(DEFAULT_GIT_DIR),
			PathBuf::from,
		);

	let select_file = arg_matches
		.get_one::<String>(FILE_FLAG_ID)
		.map(PathBuf::from);
	let revision =
		arg_matches.get_one::<String>(REVISION_ARG_ID).cloned();
	let revision_file = arg_matches
		.get_one::<String>(REVISION_FILE_ARG_ID)
		.map(|arg| RevisionFile::parse(arg));

	let repo_path = if let Some(w) = workdir {
		RepoPath::Workdir { gitdir, workdir: w }
	} else {
		RepoPath::Path(gitdir)
	};

	let arg_theme = arg_matches
		.get_one::<String>(THEME_FLAG_ID)
		.map_or_else(|| PathBuf::from(DEFAULT_THEME), PathBuf::from);

	let confpath = get_app_config_path()?;
	fs::create_dir_all(&confpath).with_context(|| {
		format!(
			"failed to create config directory: {}",
			confpath.display()
		)
	})?;
	let theme = confpath.join(arg_theme);

	let notify_watcher: bool =
		*arg_matches.get_one(WATCHER_FLAG_ID).unwrap_or(&false);

	let key_bindings_path = arg_matches
		.get_one::<String>(KEY_BINDINGS_FLAG_ID)
		.map(PathBuf::from);

	let key_symbols_path = arg_matches
		.get_one::<String>(KEY_SYMBOLS_FLAG_ID)
		.map(PathBuf::from);

	Ok(CliArgs {
		theme,
		select_file,
		revision,
		revision_file,
		repo_path,
		notify_watcher,
		key_bindings_path,
		key_symbols_path,
	})
}

fn app() -> ClapApp {
	ClapApp::new(crate_name!())
		.author(crate_authors!())
		.version(env!("GITUI_BUILD_NAME"))
		.about(crate_description!())
		.help_template(
			"\
{before-help}gitui {version}
{author}
{about}

{usage-heading} {usage}

{all-args}{after-help}
		",
		)
		.arg(
			Arg::new(REVISION_ARG_ID)
				.help("Open the changes introduced by a commit")
				.value_name("REVISION")
				.index(1)
				.num_args(1),
		)
		.arg(
			Arg::new(REVISION_FILE_ARG_ID)
				.help("Select a file, and optionally a line, of that commit")
				.value_name("FILE[:LINE]")
				.index(2)
				.num_args(1),
		)
		.arg(
			Arg::new(KEY_BINDINGS_FLAG_ID)
				.help("Use a custom keybindings file")
				.short('k')
				.long("key-bindings")
				.value_name("KEY_LIST_FILENAME")
				.num_args(1),
		)
			.arg(
			Arg::new(KEY_SYMBOLS_FLAG_ID)
				.help("Use a custom symbols file")
				.short('s')
				.long("key-symbols")
				.value_name("KEY_SYMBOLS_FILENAME")
				.num_args(1),
		)
		.arg(
			Arg::new(THEME_FLAG_ID)
				.help("Set color theme filename loaded from config directory")
				.short('t')
				.long("theme")
				.value_name("THEME_FILE")
				.default_value(DEFAULT_THEME)
				.num_args(1),
		)
		.arg(
			Arg::new(LOGGING_FLAG_ID)
				.help("Store logging output into a file (in the cache directory by default)")
				.short('l')
				.long("logging")
                .default_value_if("logfile", ArgPredicate::IsPresent, "true")
				.action(clap::ArgAction::SetTrue),
		)
        .arg(Arg::new(LOG_FILE_FLAG_ID)
            .help("Store logging output into the specified file (implies --logging)")
            .long("logfile")
            .value_name("LOG_FILE"))
		.arg(
			Arg::new(WATCHER_FLAG_ID)
				.help("Use notify-based file system watcher instead of tick-based update. This is more performant, but can cause issues on some platforms. See https://github.com/gitui-org/gitui/blob/master/FAQ.md#watcher for details.")
				.long("watcher")
				.action(clap::ArgAction::SetTrue),
		)
		.arg(
			Arg::new(BUG_REPORT_FLAG_ID)
				.help("Generate a bug report")
				.long("bugreport")
				.action(clap::ArgAction::SetTrue),
		)
		.arg(
			Arg::new(FILE_FLAG_ID)
				.help("Select the file in the file tab")
				.short('f')
				.long("file")
				.num_args(1),
		)
		.arg(
			Arg::new(GIT_DIR_FLAG_ID)
				.help("Set the git directory")
				.short('d')
				.long("directory")
				.env("GIT_DIR")
				.num_args(1),
		)
		.arg(
			Arg::new(WORKDIR_FLAG_ID)
				.help("Set the working directory")
				.short('w')
				.long("workdir")
				.env("GIT_WORK_TREE")
				.num_args(1),
		)
}

fn setup_logging(path_override: Option<PathBuf>) -> Result<()> {
	let path = if let Some(path) = path_override {
		path
	} else {
		let mut path = get_app_cache_path()?;
		path.push("gitui.log");
		path
	};

	println!("Logging enabled. Log written to: {}", path.display());

	WriteLogger::init(
		LevelFilter::Trace,
		Config::default(),
		File::create(path)?,
	)?;

	Ok(())
}

fn get_app_cache_path() -> Result<PathBuf> {
	let mut path = dirs::cache_dir()
		.ok_or_else(|| anyhow!("failed to find os cache dir."))?;

	path.push("gitui");
	fs::create_dir_all(&path).with_context(|| {
		format!(
			"failed to create cache directory: {}",
			path.display()
		)
	})?;
	Ok(path)
}

pub fn get_app_config_path() -> Result<PathBuf> {
	let mut path = if cfg!(target_os = "macos") {
		dirs::home_dir().map(|h| h.join(".config"))
	} else {
		dirs::config_dir()
	}
	.ok_or_else(|| anyhow!("failed to find os config dir."))?;

	path.push("gitui");
	Ok(path)
}

#[test]
fn verify_app() {
	app().debug_assert();
}

#[test]
fn accepts_revision_as_positional_argument() {
	let matches = app()
		.try_get_matches_from(["gitui", "abc1234"])
		.expect("revision should parse");

	assert_eq!(
		matches
			.get_one::<String>(REVISION_ARG_ID)
			.map(String::as_str),
		Some("abc1234")
	);
}

#[test]
fn accepts_file_and_line_after_revision() {
	let matches = app()
		.try_get_matches_from(["gitui", "abc1234", "src/a.rs:12"])
		.expect("file should parse");

	assert_eq!(
		matches
			.get_one::<String>(REVISION_FILE_ARG_ID)
			.map(|arg| RevisionFile::parse(arg)),
		Some(RevisionFile {
			path: "src/a.rs".into(),
			line: Some(12)
		})
	);
}

#[test]
fn only_a_numeric_suffix_is_a_line() {
	for arg in ["src/a.rs", "a:b", "a.rs:"] {
		assert_eq!(
			RevisionFile::parse(arg),
			RevisionFile {
				path: arg.into(),
				line: None
			}
		);
	}
}

#[test]
fn file_candidates_prefer_repo_root() {
	let candidates = |path: &str, cwd: &str| {
		RevisionFile::parse(path)
			.candidates(Path::new("/repo"), Path::new(cwd))
	};

	assert_eq!(candidates("a.rs", "/repo/src"), ["a.rs", "src/a.rs"]);
	assert_eq!(candidates("./a.rs", "/repo/src"), ["src/a.rs"]);
	assert_eq!(candidates("../a.rs", "/repo/src"), ["a.rs"]);
	assert_eq!(candidates("/repo/a.rs", "/else"), ["a.rs"]);
	assert_eq!(candidates("a.rs", "/else"), ["a.rs"]);
}
