use std::collections::HashMap;
use std::ffi::OsStr;
use std::os::unix::net::UnixStream as StdUnixStream;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use anyhow::{Context as _, Result, anyhow, bail};
use serde::de::DeserializeOwned;
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot};

use crate::environment::Environment;
use crate::evaluate::{Evaluation, Options, Outcome};
use crate::project::{self, Project, Record, changed, digests};
use crate::protocol::{Request, Response};
use crate::watcher::{Watcher, modified_since};

const DEBOUNCE: Duration = Duration::from_millis(200);
const NOT_APPROVED: &str = "this shell is not approved, run minihydra-shell allow to review it";

type Notice = Arc<Mutex<Option<String>>>;

enum Action {
	Evaluate(Options),
	Approve(String),
	Revoke,
}

struct Message {
	action: Action,
	reply: oneshot::Sender<Response>,
}

#[derive(Clone)]
struct Handle {
	commands: mpsc::Sender<Message>,
	notice: Notice,
}

pub async fn run() -> Result<()> {
	let path = project::socket()?;
	if StdUnixStream::connect(&path).is_ok() {
		bail!("the daemon is already running");
	}
	let _ = std::fs::remove_file(&path);
	let listener =
		UnixListener::bind(&path).with_context(|| format!("listening on {}", path.display()))?;
	let handles = Arc::new(Mutex::new(HashMap::new()));
	loop {
		let (stream, _) = listener.accept().await?;
		let handles = handles.clone();
		tokio::spawn(async move {
			if let Err(error) = serve(stream, &handles).await {
				eprintln!("{error:#}");
			}
		});
	}
}

async fn serve(stream: UnixStream, handles: &Mutex<HashMap<PathBuf, Handle>>) -> Result<()> {
	let (read, mut write) = stream.into_split();
	let mut line = String::new();
	BufReader::new(read).read_line(&mut line).await?;
	if line.is_empty() {
		return Ok(());
	}
	let response = match respond(serde_json::from_str(&line)?, handles).await {
		Ok(response) => response,
		Err(error) => Response::Error(format!("{error:#}")),
	};
	let mut line = serde_json::to_vec(&response)?;
	line.push(b'\n');
	write.write_all(&line).await?;
	Ok(())
}

async fn respond(request: Request, handles: &Mutex<HashMap<PathBuf, Handle>>) -> Result<Response> {
	let (dir, action) = match request {
		Request::Enter { dir } => {
			let notice = handle(handles, dir)?.notice;
			let notice = notice.lock().unwrap_or_else(PoisonError::into_inner);
			return Ok(Response::Notice(notice.clone()));
		}
		Request::Evaluate { dir, options } => (dir, Action::Evaluate(options)),
		Request::Approve { dir, drv } => (dir, Action::Approve(drv)),
		Request::Revoke { dir } => (dir, Action::Revoke),
	};
	let (reply, response) = oneshot::channel();
	handle(handles, dir)?
		.commands
		.send(Message { action, reply })
		.await
		.map_err(|_| anyhow!("the project task stopped"))?;
	response.await.context("the project task stopped")
}

fn handle(handles: &Mutex<HashMap<PathBuf, Handle>>, dir: PathBuf) -> Result<Handle> {
	let mut handles = handles.lock().unwrap_or_else(PoisonError::into_inner);
	if let Some(handle) = handles.get(&dir)
		&& !handle.commands.is_closed()
	{
		return Ok(handle.clone());
	}
	let project = Project::new(dir.clone())?;
	let record = project.record()?.unwrap_or_default();
	let (commands, inbox) = mpsc::channel(8);
	let (changes_tx, changes) = mpsc::channel(1);
	let notice = Notice::default();
	let actor = Actor {
		project,
		record,
		notice: notice.clone(),
		changes_tx,
		changes,
		watcher: None,
		reviewed: None,
	};
	actor.say(if actor.record.approved.is_empty() {
		NOT_APPROVED
	} else {
		"checking the shell"
	});
	tokio::spawn(actor.run(inbox));
	let handle = Handle { commands, notice };
	handles.insert(dir, handle.clone());
	Ok(handle)
}

struct Actor {
	project: Project,
	record: Record,
	notice: Notice,
	changes_tx: mpsc::Sender<()>,
	changes: mpsc::Receiver<()>,
	watcher: Option<Watcher>,
	reviewed: Option<(Options, Evaluation)>,
}

impl Actor {
	fn say(&self, message: impl Into<Option<&'static str>>) {
		self.set_notice(message.into().map(str::to_owned));
	}

	fn set_notice(&self, message: Option<String>) {
		*self.notice.lock().unwrap_or_else(PoisonError::into_inner) = message;
	}

	async fn run(mut self, mut inbox: mpsc::Receiver<Message>) {
		if !self.record.approved.is_empty() {
			let started = self.start().await;
			self.report(started);
		}
		loop {
			tokio::select! {
				command = inbox.recv() => {
					let Some(Message { action, reply }) = command else {
						return;
					};
					let response = match action {
						Action::Evaluate(options) => self.review(options).await,
						Action::Approve(drv) => self.approve(drv).await,
						Action::Revoke => self.revoke(),
					};
					let _ = reply.send(
						response.unwrap_or_else(|error| Response::Error(format!("{error:#}"))),
					);
				}
				Some(()) = self.changes.recv() => {
					tokio::time::sleep(DEBOUNCE).await;
					let _ = self.changes.try_recv();
					let refreshed = self.refresh().await;
					self.report(refreshed);
				}
			}
		}
	}

	fn report(&self, result: Result<()>) {
		if let Err(error) = result {
			self.set_notice(Some(format!("{error:#}")));
		}
	}

	async fn start(&mut self) -> Result<()> {
		if self.record.options.unattended() {
			return self.refresh().await;
		}
		self.watch(self.record.watch.clone())?;
		if self.project.environment()?.is_none()
			|| digests(&self.record.watch) != self.record.digests
		{
			return self.refresh().await;
		}
		self.say(None);
		Ok(())
	}

	fn watch(&mut self, watch: nix_eval::watch::WatchSet) -> Result<()> {
		self.watcher = Some(Watcher::new(watch, self.changes_tx.clone())?);
		Ok(())
	}

	async fn evaluate(&mut self, options: Options) -> Result<Evaluation> {
		let started = SystemTime::now();
		let mut args = vec![OsStr::new("evaluate"), self.project.dir.as_os_str()];
		if options.impure {
			args.push(OsStr::new("--impure"));
		}
		if options.ifd {
			args.push(OsStr::new("--ifd"));
		}
		let evaluation: Evaluation = child(&args).await?;
		let mut watch = evaluation.watch.clone();
		if let Outcome::Failed { .. } = evaluation.outcome {
			for (path, kind) in &self.record.watch.reads {
				watch.reads.entry(path.clone()).or_insert(*kind);
			}
		}
		self.watch(watch)?;
		if modified_since(&evaluation.watch, started) {
			let _ = self.changes_tx.try_send(());
		}
		Ok(evaluation)
	}

	async fn refresh(&mut self) -> Result<()> {
		self.reviewed = None;
		if self.record.approved.is_empty() {
			self.watcher = None;
			self.say(NOT_APPROVED);
			return Ok(());
		}
		let options = self.record.options;
		if !options.unattended() {
			let now = digests(&self.record.watch);
			self.set_notice(Some(format!(
				"{} changed, run minihydra-shell allow{} to evaluate and review the shell",
				self.names(&changed(&self.record.digests, &now)),
				options.flags(),
			)));
			return Ok(());
		}
		self.say("evaluating the shell");
		let evaluation = self.evaluate(options).await?;
		match &evaluation.outcome {
			Outcome::Shell(shell) if self.record.approved.contains(&shell.drv) => {
				self.load(&shell.drv, &evaluation).await
			}
			Outcome::Shell(_) => {
				let now = digests(&evaluation.watch);
				self.set_notice(Some(format!(
					"the shell changed ({}), run minihydra-shell allow to review it",
					self.names(&changed(&self.record.digests, &now)),
				)));
				Ok(())
			}
			Outcome::Failed { message, needs_ifd } => {
				self.set_notice(Some(failure(message, *needs_ifd)));
				Ok(())
			}
		}
	}

	async fn review(&mut self, options: Options) -> Result<Response> {
		let evaluation = self.evaluate(options).await?;
		let response = match &evaluation.outcome {
			Outcome::Shell(shell) => {
				let paths = if self.record.approved.is_empty() {
					Vec::new()
				} else {
					changed(&self.record.digests, &digests(&evaluation.watch))
				};
				Response::Review {
					shell: shell.clone(),
					changed: paths.into_iter().map(|path| self.relative(path)).collect(),
				}
			}
			Outcome::Failed { message, needs_ifd } => Response::Error(failure(message, *needs_ifd)),
		};
		self.reviewed = Some((options, evaluation));
		Ok(response)
	}

	async fn approve(&mut self, drv: String) -> Result<Response> {
		let Some((options, evaluation)) = self.reviewed.take() else {
			bail!("the files changed during the review, run minihydra-shell allow again");
		};
		match &evaluation.outcome {
			Outcome::Shell(shell) if shell.drv == drv => {}
			_ => bail!("{drv} is not the shell under review"),
		}
		self.record.approved.insert(drv.clone());
		self.record.options = options;
		if let Err(error) = self.load(&drv, &evaluation).await {
			self.set_notice(Some(format!("{error:#}")));
			return Err(error);
		}
		Ok(Response::Notice(None))
	}

	async fn load(&mut self, drv: &str, evaluation: &Evaluation) -> Result<()> {
		self.record.watch = evaluation.watch.clone();
		self.record.digests = digests(&evaluation.watch);
		self.project.save_record(&self.record)?;
		let loaded = self.project.environment()?;
		if loaded.is_none_or(|environment| environment.drv != drv) {
			self.say("building the shell");
			let root = self.project.root();
			let environment: Environment = child(&[
				OsStr::new("build"),
				OsStr::new(drv),
				self.project.dir.as_os_str(),
				root.as_os_str(),
			])
			.await?;
			self.project.save_environment(&environment)?;
		}
		self.say(None);
		Ok(())
	}

	fn revoke(&mut self) -> Result<Response> {
		self.project.forget()?;
		self.record = Record::default();
		self.reviewed = None;
		self.watcher = None;
		self.say(NOT_APPROVED);
		Ok(Response::Notice(None))
	}

	fn relative(&self, path: PathBuf) -> PathBuf {
		path.strip_prefix(&self.project.dir)
			.map(ToOwned::to_owned)
			.unwrap_or(path)
	}

	fn names(&self, paths: &[PathBuf]) -> String {
		if paths.is_empty() {
			return "its sources".to_owned();
		}
		let mut names: Vec<_> = paths
			.iter()
			.take(5)
			.map(|path| self.relative(path.clone()).display().to_string())
			.collect();
		if paths.len() > names.len() {
			names.push(format!("{} more", paths.len() - names.len()));
		}
		names.join(", ")
	}
}

fn failure(message: &str, needs_ifd: bool) -> String {
	if needs_ifd {
		"the shell imports from a derivation, run minihydra-shell allow --ifd to let its evaluation build"
			.to_owned()
	} else {
		format!("the shell does not evaluate: {}", plain(message))
	}
}

fn plain(message: &str) -> String {
	let mut out = String::new();
	let mut chars = message.chars();
	while let Some(char) = chars.next() {
		if char == '\x1b' {
			chars.by_ref().find(char::is_ascii_alphabetic);
		} else if char == '\n' || !char.is_control() {
			out.push(char);
		}
	}
	out
}

async fn child<T: DeserializeOwned>(args: &[&OsStr]) -> Result<T> {
	let out = Command::new(std::env::current_exe()?)
		.args(args)
		.stdin(Stdio::null())
		.stderr(Stdio::piped())
		.kill_on_drop(true)
		.output()
		.await?;
	if !out.status.success() {
		bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
	}
	Ok(serde_json::from_slice(&out.stdout)?)
}
