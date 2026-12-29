mod daemon;
mod environment;
mod evaluate;
mod export;
mod project;
mod protocol;
mod watcher;

use std::io::Write as _;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use camino::Utf8PathBuf;
use clap::{Parser, Subcommand, ValueEnum};

use crate::evaluate::{Options, Shell};
use crate::project::Project;
use crate::protocol::{Request, Response, send};

#[derive(Parser)]
#[command(about = "Loads the dev shell of a flake into your shell")]
enum Cli {
	/// Watch projects and evaluate their shells in the background
	Daemon,
	/// Print the hook to source from the shell's configuration
	Hook { shell: ShellKind },
	/// Review the shell of this project and load it
	Allow {
		#[command(flatten)]
		options: Options,
	},
	/// Forget every approval of this project
	Revoke,
	#[command(flatten)]
	Internal(Internal),
}

#[derive(Subcommand)]
enum Internal {
	#[command(hide = true)]
	Export { shell: ShellKind },
	#[command(hide = true)]
	Evaluate {
		dir: PathBuf,
		#[command(flatten)]
		options: Options,
	},
	#[command(hide = true)]
	Build {
		drv: Utf8PathBuf,
		dir: PathBuf,
		root: Utf8PathBuf,
	},
}

#[derive(Clone, Copy, ValueEnum)]
enum ShellKind {
	Fish,
}

fn main() -> Result<()> {
	match Cli::parse() {
		Cli::Daemon => tokio::runtime::Builder::new_current_thread()
			.enable_all()
			.build()?
			.block_on(daemon::run()),
		Cli::Hook {
			shell: ShellKind::Fish,
		} => hook(),
		Cli::Allow { options } => allow(options),
		Cli::Revoke => {
			match send(
				&Request::Revoke {
					dir: project_dir()?,
				},
				None,
			)? {
				Response::Error(error) => bail!(error),
				_ => Ok(()),
			}
		}
		Cli::Internal(Internal::Export {
			shell: ShellKind::Fish,
		}) => export(),
		Cli::Internal(Internal::Evaluate { dir, options }) => {
			println!("{}", serde_json::to_string(&evaluate::run(&dir, options)?)?);
			Ok(())
		}
		Cli::Internal(Internal::Build { drv, dir, root }) => {
			let environment = environment::build(&drv, &dir, &root)?;
			println!("{}", serde_json::to_string(&environment)?);
			Ok(())
		}
	}
}

fn project_dir() -> Result<PathBuf> {
	project::find(&std::env::current_dir()?).context("there is no flake.nix here or above")
}

fn hook() -> Result<()> {
	let exe = std::env::current_exe()?;
	let exe = exe
		.to_str()
		.context("the path of this program is not UTF-8")?;
	let exe = exe.replace('\\', r"\\").replace('\'', r"\'");
	println!(
		"function __minihydra_shell --on-event fish_prompt
	'{exe}' export fish | source
end"
	);
	Ok(())
}

fn export() -> Result<()> {
	let current: std::collections::HashMap<String, String> = std::env::vars_os()
		.filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)))
		.collect();
	let state: export::State = current
		.get(export::STATE)
		.and_then(|state| serde_json::from_str(state).ok())
		.unwrap_or_default();
	let dir = std::env::current_dir()
		.ok()
		.and_then(|dir| project::find(&dir));
	let (environment, notice) = match &dir {
		Some(dir) => {
			let request = Request::Enter { dir: dir.clone() };
			let notice = match send(&request, Some(Duration::from_secs(1))) {
				Ok(Response::Notice(notice)) => notice,
				Ok(Response::Error(error)) => Some(error),
				Ok(Response::Review { .. }) => None,
				Err(error) => Some(format!("{error:#}")),
			};
			(Project::new(dir.clone())?.environment()?, notice)
		}
		None => (None, None),
	};
	let (next, changes) = export::switch(&state, dir, environment, notice, &current)?;
	if next.loaded != state.loaded {
		eprintln!(
			"minihydra-shell: {}",
			if next.loaded.is_some() {
				"shell loaded"
			} else {
				"shell unloaded"
			}
		);
	}
	if next.notice != state.notice
		&& let Some(notice) = &next.notice
	{
		eprintln!("minihydra-shell: {notice}");
	}
	print!("{}", export::fish(&changes));
	Ok(())
}

fn allow(options: Options) -> Result<()> {
	let dir = project_dir()?;
	let request = Request::Evaluate {
		dir: dir.clone(),
		options,
	};
	let (shell, changed) = match send(&request, None)? {
		Response::Review { shell, changed } => (shell, changed),
		Response::Error(error) => bail!(error),
		Response::Notice(_) => bail!("unexpected reply from the daemon"),
	};
	show(&dir, &shell, &changed);
	print!("Load this shell? [y/N] ");
	std::io::stdout().flush()?;
	let mut answer = String::new();
	std::io::stdin().read_line(&mut answer)?;
	if !matches!(answer.trim(), "y" | "Y" | "yes") {
		bail!("not approved");
	}
	let request = Request::Approve {
		dir,
		drv: shell.drv,
	};
	match send(&request, None)? {
		Response::Error(error) => bail!(error),
		_ => Ok(()),
	}
}

fn visible(text: &str) -> String {
	text.chars()
		.flat_map(|char| {
			let plain = char == ' ' || char.is_ascii_graphic() || char.is_alphanumeric();
			let escaped = (!plain).then(|| char.escape_default());
			plain
				.then_some(char)
				.into_iter()
				.chain(escaped.into_iter().flatten())
		})
		.collect()
}

fn show(dir: &std::path::Path, shell: &Shell, changed: &[PathBuf]) {
	println!("Shell of {}", dir.display());
	println!("  {}", shell.drv);
	if !changed.is_empty() {
		println!("Changed since the last approval:");
		for path in changed {
			println!("  {}", visible(&path.to_string_lossy()));
		}
	}
	println!("Packages: {}", shell.packages.join(", "));
	if shell.shell_hook.trim().is_empty() {
		println!("No shell hook.");
	} else {
		println!("Shell hook, run by bash when the shell is built:");
		for line in shell.shell_hook.trim_end().lines() {
			println!("  {}", visible(line));
		}
	}
}
