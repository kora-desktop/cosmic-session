use color_eyre::{Result, eyre::Context};
use cosmic_notifications_util::{DAEMON_NOTIFICATIONS_FD, PANEL_NOTIFICATIONS_FD};
use launch_pad::{ProcessManager, process::Process};
use rustix::fd::AsRawFd;
use std::{
	os::{fd::OwnedFd, unix::net::UnixStream},
	sync::Arc,
};
use tokio::sync::Mutex;
use tracing::Instrument;

use crate::{
	process::{ENDS_WITHIN, Life, Running},
	scope,
};

fn create_socket() -> Result<(OwnedFd, OwnedFd)> {
	// Create a new pair of unnamed Unix sockets
	let (sock_1, sock_2) = UnixStream::pair().wrap_err("failed to create socket pair")?;

	// Turn the sockets into non-blocking fd, which we can pass to the child
	// process
	sock_1
		.set_nonblocking(true)
		.wrap_err("failed to mark client socket as non-blocking")?;

	sock_2
		.set_nonblocking(true)
		.wrap_err("failed to mark client socket as non-blocking")?;

	Ok((OwnedFd::from(sock_1), OwnedFd::from(sock_2)))
}

/// One of the panel and the notifications daemon, which are started as a pair and restart
/// each other.
#[derive(Clone)]
pub struct Peer {
	span: tracing::Span,
	cmd: &'static str,
	env_vars: Vec<(String, String)>,
	/// Whether the program runs in a systemd scope of its own, `<program>.scope`.
	scoped: bool,
	running: Arc<Mutex<Option<Running>>>,
}

impl Peer {
	pub fn new(
		span: tracing::Span,
		cmd: &'static str,
		env_vars: Vec<(String, String)>,
		scoped: bool,
	) -> Self {
		Self {
			span,
			cmd,
			env_vars,
			scoped,
			running: Arc::default(),
		}
	}

	fn has_socket(&self, name: &str) -> bool {
		self.env_vars.iter().any(|(k, _)| k == name)
	}

	/// Names the socket to the other in the program's environment.
	fn set_socket(&mut self, name: &str, fd: &OwnedFd) {
		self.env_vars.retain(|(k, _)| k != name);
		self.env_vars
			.push((name.to_owned(), fd.as_raw_fd().to_string()));
	}
}

/// Held while one of the two is replaced, so that they never replace each other at once.
type Turn = Arc<Mutex<()>>;

/// Starts the notifications daemon and the panel, joined by a socket.
pub async fn start_pair(pman: &ProcessManager, mut daemon: Peer, mut panel: Peer) -> Result<()> {
	let (panel_fd, daemon_fd) = create_socket()?;
	daemon.set_socket(DAEMON_NOTIFICATIONS_FD, &daemon_fd);
	panel.set_socket(PANEL_NOTIFICATIONS_FD, &panel_fd);

	let turn = Turn::default();
	let _held = turn.lock().await;
	start(pman, daemon.clone(), daemon_fd, panel.clone(), &turn)
		.await
		.wrap_err("failed to start notifications daemon")?;
	start(pman, panel, panel_fd, daemon, &turn)
		.await
		.wrap_err("failed to start panel")
}

async fn start(
	pman: &ProcessManager,
	me: Peer,
	fd: OwnedFd,
	other: Peer,
	turn: &Turn,
) -> launch_pad::error::Result<()> {
	let life = Life::default();
	let running = me.running.clone();
	let process = notifications_process(me, fd, other, turn.clone(), life.clone());
	let key = pman.start(process).await?;
	*running.lock().await = Some(Running { key, life });
	Ok(())
}

fn notifications_process(me: Peer, fd: OwnedFd, other: Peer, turn: Turn, life: Life) -> Process {
	let Peer {
		span,
		cmd,
		mut env_vars,
		scoped,
		..
	} = me.clone();
	env_vars.retain(|v| &v.0 != "WAYLAND_SOCKET");

	let stdout_span = span.clone();
	let stderr_span = span.clone();
	scope::process(cmd, scoped)
		.with_fds(move || vec![fd])
		.with_on_stdout(move |_, _, line| {
			let stdout_span = stdout_span.clone();
			async move {
				info!("{}", line);
			}
			.instrument(stdout_span)
		})
		.with_on_stderr(move |_, _, line| {
			let stderr_span = stderr_span.clone();
			async move {
				warn!("{}", line);
			}
			.instrument(stderr_span)
		})
		.with_cancel_timeout(ENDS_WITHIN)
		.with_on_exit(move |mut pman, my_key, _, will_restart| {
			let (mut me, mut other) = (me.clone(), other.clone());
			let (turn, life) = (turn.clone(), life.clone());
			async move {
				if !will_restart {
					life.ended.cancel();
					return;
				}
				// force restart of notifications / panel when the other exits
				let held = tokio::select! {
					biased;
					// Both went, and the other was first: this one is being replaced.
					() = life.stopped.cancelled() => return,
					held = turn.clone().lock_owned() => held,
				};

				// also update the environment variables to use the new socket
				let (my_fd, their_fd) =
					create_socket().expect("Failed to create notification socket");
				let (my_name, their_name) = if me.has_socket(PANEL_NOTIFICATIONS_FD) {
					(PANEL_NOTIFICATIONS_FD, DAEMON_NOTIFICATIONS_FD)
				} else {
					(DAEMON_NOTIFICATIONS_FD, PANEL_NOTIFICATIONS_FD)
				};
				me.set_socket(my_name, &my_fd);
				other.set_socket(their_name, &their_fd);
				if let Err(why) = pman.update_process_env(&my_key, me.env_vars.clone()).await {
					error!(?why, "Failed to update environment variables");
				}
				if let Err(why) = pman.update_process_fds(&my_key, move || vec![my_fd]).await {
					error!(?why, "Failed to update fds");
				}

				// This one restarts when this returns, however long the other takes to end.
				tokio::spawn(async move {
					let _held = held;
					if let Some(old) = other.running.lock().await.take() {
						old.stop(&pman).await;
					}
					let cmd = other.cmd;
					if let Err(why) = start(&pman, other, their_fd, me, &turn).await {
						error!("Failed to start {cmd} again: {why}");
					}
				});
			}
		})
		.with_env(env_vars)
}

#[cfg(test)]
mod tests {
	use std::{fs, os::unix::fs::PermissionsExt, path::PathBuf, time::Duration};

	use launch_pad::RestartMode;
	use rustix::process::{Pid, Signal, kill_process, test_kill_process};

	use super::*;

	/// Stand-ins for the two programs. Each writes what it does to a log: the panel runs only
	/// while it holds a lock, as a program that allows one instance does, and sends its pid to
	/// the daemon.
	struct Session {
		dir: PathBuf,
		pman: ProcessManager,
	}

	impl Session {
		/// `on_term` is what the panel does when it is asked to end.
		async fn start(name: &str, on_term: &str) -> Self {
			let dir = std::env::temp_dir().join(format!("pair-{name}-{}", std::process::id()));
			_ = fs::remove_dir_all(&dir);
			fs::create_dir_all(&dir).unwrap();
			let program = |name: &str, body: &str| -> &'static str {
				let path = dir.join(name);
				let log = dir.join("log");
				let text = format!("#!/usr/bin/env bash\nlog={}\n{body}", log.display());
				fs::write(&path, text).unwrap();
				fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
				path.to_str().unwrap().to_owned().leak()
			};
			// What it runs must not keep the lock when it is killed.
			let panel = program(
				"panel",
				&format!(
					r#"exec {{lock}}>"$log.lock"
					flock -n $lock || {{ echo "panel refused" >>"$log"; exit 0; }}
					wait_for() {{ eval "sleep $1 $lock>&-"; }}
					trap '{on_term}' TERM
					echo "panel began $$" >>"$log"
					echo $$ >&"$PANEL_NOTIFICATIONS_FD"
					while :; do wait_for 0.02; done"#
				),
			);
			let daemon = program(
				"daemon",
				r#"echo "daemon began $$" >>"$log"
				while :; do
					read -r -u "$DAEMON_NOTIFICATIONS_FD" pid 2>/dev/null && echo "$$ joined $pid" >>"$log"
					sleep 0.02
				done"#,
			);

			let pman = ProcessManager::new().await;
			pman.set_max_restarts(usize::MAX).await;
			pman.set_restart_mode(RestartMode::ExponentialBackoff(Duration::from_millis(10)))
				.await;
			let peer = |cmd| Peer::new(tracing::Span::none(), cmd, Vec::new(), false);
			start_pair(&pman, peer(daemon), peer(panel)).await.unwrap();
			let session = Self { dir, pman };
			session.joined(&[]).await;
			session
		}

		fn log(&self) -> String {
			fs::read_to_string(self.dir.join("log")).unwrap_or_default()
		}

		/// The pid in the last line of the log that begins with `what`.
		fn last(&self, what: &str) -> Option<Pid> {
			let log = self.log();
			let line = log.lines().rfind(|line| line.starts_with(what))?;
			Pid::from_raw(line.rsplit(' ').next()?.parse().ok()?)
		}

		/// Waits until a daemon and a panel other than the `before` run and are joined, and
		/// returns them.
		async fn joined(&self, before: &[Pid]) -> [Pid; 2] {
			let runs = |pid: &Pid| !before.contains(pid) && test_kill_process(*pid).is_ok();
			for _ in 0..500 {
				tokio::time::sleep(Duration::from_millis(20)).await;
				let (Some(daemon), Some(panel)) =
					(self.last("daemon began"), self.last("panel began"))
				else {
					continue;
				};
				let line = format!("{} joined {}", pid(daemon), pid(panel));
				if runs(&daemon) && runs(&panel) && self.log().lines().any(|l| l == line) {
					return [daemon, panel];
				}
			}
			panic!("no new pair came up:\n{}", self.log());
		}

		/// Kills these, and returns the pair that runs then.
		async fn after_the_end_of(&self, killed: &[Pid], before: [Pid; 2]) -> [Pid; 2] {
			for pid in killed {
				kill_process(*pid, Signal::KILL).unwrap();
			}
			let after = self.joined(&before).await;
			// Nothing is still on its way.
			tokio::time::sleep(Duration::from_millis(500)).await;
			assert_eq!(self.joined(&before).await, after, "{}", self.log());
			assert!(!self.log().contains("refused"), "{}", self.log());
			for old in before {
				assert!(test_kill_process(old).is_err(), "{old:?} still runs");
			}
			after
		}
	}

	impl Drop for Session {
		fn drop(&mut self) {
			self.pman.stop();
			_ = fs::remove_dir_all(&self.dir);
		}
	}

	fn pid(pid: Pid) -> i32 {
		pid.as_raw_nonzero().get()
	}

	#[tokio::test]
	async fn a_panel_that_ends_slowly_is_gone_before_the_next_one_starts() {
		let session = Session::start("slow", "wait_for 0.5; exit 0").await;
		let mut pair = session.joined(&[]).await;
		for _ in 0..2 {
			pair = session.after_the_end_of(&pair[..1], pair).await;
		}
	}

	#[tokio::test]
	async fn a_panel_that_will_not_end_is_killed() {
		let session = Session::start("stuck", "").await;
		let pair = session.joined(&[]).await;
		session.after_the_end_of(&pair[..1], pair).await;
	}

	#[tokio::test]
	async fn a_panel_that_crashes_comes_back_with_a_new_daemon() {
		let session = Session::start("crash", "exit 0").await;
		let pair = session.joined(&[]).await;
		session.after_the_end_of(&pair[1..], pair).await;
	}

	#[tokio::test]
	async fn two_that_crash_together_come_back_as_one_pair() {
		let session = Session::start("both", "wait_for 0.2; exit 0").await;
		let mut pair = session.joined(&[]).await;
		for turn in 0..4 {
			let mut killed = pair;
			if turn % 2 == 1 {
				killed.reverse();
			}
			pair = session.after_the_end_of(&killed, pair).await;
		}
	}
}
