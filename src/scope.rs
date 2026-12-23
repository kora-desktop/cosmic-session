// SPDX-License-Identifier: GPL-3.0-only
//! Runs a program in a systemd scope named after it, `<program>.scope`, so that others can tell
//! it by its unit. The session moves the program there by its pid and goes on trying for as long
//! as it runs: a busy or absent systemd delays the scope, never the program for long.

use std::{ffi::OsString, os::unix::process::CommandExt, process::Command};

use launch_pad::process::Process;
use rustix::{
	event::{PollFd, PollFlags, Timespec, poll},
	io::retry_on_intr,
};

/// The first argument that makes cosmic-session wait for a byte on stdin and then exec
/// `<program> [args...]`, keeping its pid. The session sends it once the pid is in the scope,
/// so every child the program starts is in the scope too.
pub const EXEC_IN_SCOPE: &str = "--exec-in-scope";

/// How long the program waits when the session never sends the byte.
const LOST_SESSION: Timespec = Timespec {
	tv_sec: 5,
	tv_nsec: 0,
};

/// Runs the `EXEC_IN_SCOPE` mode with the arguments after it. Returns only when the exec fails.
pub fn exec_when_told(argv: &[OsString]) -> std::io::Error {
	let Some(program) = argv.first() else {
		return std::io::Error::new(std::io::ErrorKind::InvalidInput, "no program to run");
	};
	let stdin = std::io::stdin();
	let mut told = [PollFd::new(&stdin, PollFlags::IN)];
	if retry_on_intr(|| poll(&mut told, Some(&LOST_SESSION))).is_ok_and(|ready| ready > 0) {
		// One byte only: what follows is the program's.
		_ = retry_on_intr(|| rustix::io::read(&stdin, &mut [0_u8; 1]));
	}
	Command::new(program).args(&argv[1..]).exec()
}

/// The process of `program`. When `scoped`, it does not begin before it is in its scope, or
/// before that has taken too long.
pub fn process(program: &'static str, scoped: bool) -> Process {
	#[cfg(feature = "systemd")]
	if scoped && *crate::systemd::is_systemd_used() {
		return Process::new()
			.with_executable("/proc/self/exe")
			.with_args([EXEC_IN_SCOPE, program])
			.with_on_start(move |pman, key, _| async move {
				keeper::keep_in_scope(pman, key, program.to_owned(), true);
			});
	}
	#[cfg(not(feature = "systemd"))]
	let _ = scoped;
	Process::new().with_executable(program)
}

#[cfg(feature = "systemd")]
pub use keeper::keep_in_scope;

#[cfg(feature = "systemd")]
mod keeper {
	use std::time::Duration;

	use launch_pad::{ProcessKey, ProcessManager};
	use rustix::process::{Pid, PidfdFlags, pidfd_open};
	use tokio::{
		io::unix::AsyncFd,
		sync::{OnceCell, oneshot},
		time::{Instant, sleep, timeout},
	};
	use zbus::{
		Connection,
		proxy::CacheProperties,
		zvariant::{Array, OwnedValue},
	};
	use zbus_systemd::systemd1::{ManagerProxy, UnitProxy};

	/// How long a program is held back for its scope. A start that is not in trouble takes
	/// milliseconds.
	const HOLD: Duration = Duration::from_secs(2);
	/// How long one attempt may take: more than the 25 s the user's systemd itself waits for the
	/// system's, which moves a process that comes from a login's scope.
	const ATTEMPT: Duration = Duration::from_secs(40);
	const FIRST_PAUSE: Duration = Duration::from_millis(100);
	const LONGEST_PAUSE: Duration = Duration::from_secs(30);
	/// While a program is held back for its scope, so one that is free soon is still in time.
	const LONGEST_PAUSE_HELD: Duration = Duration::from_millis(200);

	/// The scope a command runs in: its program name without the directory, plus `.scope`. The
	/// name has no pid or other variable part, so a unit can be matched by it.
	fn scope_unit_name(command: &str) -> String {
		let program = command.rsplit('/').next().unwrap_or(command);
		format!("{program}.scope")
	}

	/// Moves the process `key` runs now into the scope of `program`, in the background, and tries
	/// again until it is there or has ended. A `held` one is told to begin once it is there, or
	/// after [`HOLD`].
	pub fn keep_in_scope(pman: ProcessManager, key: ProcessKey, program: String, held: bool) {
		tokio::spawn(async move {
			let Ok(Some(pid)) = pman.get_pid(key).await else {
				return;
			};
			let Some(process) = Pid::from_raw(pid as i32)
				.and_then(|pid| pidfd_open(pid, PidfdFlags::NONBLOCK).ok())
				.and_then(|pidfd| AsyncFd::new(pidfd).ok())
			else {
				return;
			};
			let (begin, begins) = oneshot::channel();
			tokio::spawn(async move {
				if begins.await.is_ok() && held {
					_ = pman.send_message(key, b"\n".as_slice().into()).await;
				}
			});
			tokio::select! {
				// A pidfd is readable once its process has ended.
				_ = process.readable() => {}
				() = settle(&Systemd, &program, pid, begin) => {}
			}
		});
	}

	#[derive(Clone, Copy, Debug, PartialEq)]
	enum State {
		Running,
		Stopping,
		Failed,
		Gone,
	}

	/// What the user's systemd does with scopes.
	trait Units {
		/// Asks for a new scope with the process in it, which is moved after this returns.
		/// `false` when a unit of that name is there already.
		async fn create(&self, scope: &str, pid: u32) -> Result<bool, String>;
		async fn state(&self, scope: &str) -> Result<State, String>;
		/// Forgets a failed scope, whose name is taken until then.
		async fn reset(&self, scope: &str) -> Result<(), String>;
		/// Moves the process into a running scope.
		async fn join(&self, scope: &str, pid: u32) -> Result<(), String>;
		/// Whether the process is in the scope.
		fn holds(&self, scope: &str, pid: u32) -> bool;
	}

	/// Returns once the process is in its scope. Sends `begin` then, or after [`HOLD`] when the
	/// scope takes longer.
	async fn settle(units: &impl Units, program: &str, pid: u32, begin: oneshot::Sender<()>) {
		let scope = scope_unit_name(program);
		let since = Instant::now();
		let mut pause = Duration::ZERO;
		let mut held = Some(begin);
		let mut why = format!("systemd has not moved it within {HOLD:?}");
		let hold = sleep(HOLD);
		tokio::pin!(hold);
		loop {
			let wait = pause;
			let attempt = async {
				if !wait.is_zero() {
					sleep(wait).await;
				}
				timeout(ATTEMPT, enter(units, &scope, pid)).await
			};
			tokio::pin!(attempt);
			let entered = loop {
				tokio::select! {
					entered = &mut attempt => break entered,
					() = &mut hold, if held.is_some() => {
						warn!("Failed to start {program} in {scope}, trying again: {why}");
						if let Some(begin) = held.take() {
							_ = begin.send(());
						}
					}
				}
			};
			why = match entered {
				Ok(Ok(())) => {
					match held.take() {
						Some(begin) => _ = begin.send(()),
						None => info!("{program} is in {scope} after {:.1?}", since.elapsed()),
					}
					return;
				}
				Ok(Err(why)) => why,
				Err(_) => format!("systemd did not answer within {ATTEMPT:?}"),
			};
			let longest = if held.is_some() {
				LONGEST_PAUSE_HELD
			} else {
				LONGEST_PAUSE
			};
			pause = (pause * 2).clamp(FIRST_PAUSE, longest);
		}
	}

	/// One attempt at having the process in the scope: a new one, or the one an earlier instance
	/// left behind.
	async fn enter(units: &impl Units, scope: &str, pid: u32) -> Result<(), String> {
		// A scope can end between two of these calls, so what is found is looked at again.
		for _ in 0..3 {
			if units.holds(scope, pid) {
				return Ok(());
			}
			if units.create(scope, pid).await? {
				return moved(units, scope, pid).await;
			}
			match units.state(scope).await? {
				// A child of the earlier instance still runs in it.
				State::Running => {
					units.join(scope, pid).await?;
					return moved(units, scope, pid).await;
				}
				State::Failed => units.reset(scope).await?,
				// Joining it now would end the program with the rest of it.
				State::Stopping => return Err("the one before it is still being stopped".into()),
				State::Gone => {}
			}
		}
		Err("others keep taking its name".into())
	}

	/// Returns once systemd has moved the process, or has given up on it.
	async fn moved(units: &impl Units, scope: &str, pid: u32) -> Result<(), String> {
		let since = Instant::now();
		let mut pause = Duration::from_millis(1);
		while !units.holds(scope, pid) {
			if since.elapsed() > Duration::from_secs(1)
				&& units.state(scope).await? != State::Running
				&& !units.holds(scope, pid)
			{
				return Err("systemd could not move it there".into());
			}
			sleep(pause).await;
			pause = (pause * 2).min(Duration::from_millis(250));
		}
		Ok(())
	}

	/// The user's systemd, over the session bus.
	struct Systemd;

	impl Systemd {
		async fn bus() -> zbus::Result<&'static Connection> {
			static BUS: OnceCell<Connection> = OnceCell::const_new();
			BUS.get_or_try_init(Connection::session).await
		}

		async fn manager() -> zbus::Result<ManagerProxy<'static>> {
			ManagerProxy::builder(Self::bus().await?)
				.cache_properties(CacheProperties::No)
				.build()
				.await
		}

		async fn active_state(scope: &str) -> zbus::Result<String> {
			let unit = Self::manager().await?.get_unit(scope.to_owned()).await?;
			UnitProxy::builder(Self::bus().await?)
				.path(unit)?
				.cache_properties(CacheProperties::No)
				.build()
				.await?
				.active_state()
				.await
		}
	}

	fn is_error(err: &zbus::Error, name: &str) -> bool {
		matches!(err, zbus::Error::MethodError(found, ..) if found.as_str() == name)
	}

	impl Units for Systemd {
		async fn create(&self, scope: &str, pid: u32) -> Result<bool, String> {
			let properties = vec![
				(
					String::from("PIDs"),
					OwnedValue::try_from(Array::from(vec![pid])).map_err(|e| e.to_string())?,
				),
				// systemd moves processes into an existing unit only when it is delegated, so
				// without this a restarted program could not join the scope its children keep.
				(String::from("Delegate"), OwnedValue::from(true)),
				// A failed scope would keep its name taken.
				(
					String::from("CollectMode"),
					OwnedValue::from(zbus::zvariant::Str::from_static("inactive-or-failed")),
				),
			];
			let created = async {
				Self::manager()
					.await?
					.start_transient_unit(
						scope.to_owned(),
						String::from("replace"),
						properties,
						Vec::new(),
					)
					.await
			};
			match created.await {
				Ok(_) => Ok(true),
				Err(err) if is_error(&err, "org.freedesktop.systemd1.UnitExists") => Ok(false),
				Err(err) => Err(err.to_string()),
			}
		}

		async fn state(&self, scope: &str) -> Result<State, String> {
			match Self::active_state(scope).await {
				Ok(state) => Ok(match state.as_str() {
					"failed" => State::Failed,
					"inactive" => State::Gone,
					"deactivating" => State::Stopping,
					_ => State::Running,
				}),
				// The second when it ended between finding it and asking it.
				Err(err)
					if is_error(&err, "org.freedesktop.systemd1.NoSuchUnit")
						|| is_error(&err, "org.freedesktop.DBus.Error.UnknownObject") =>
				{
					Ok(State::Gone)
				}
				Err(err) => Err(err.to_string()),
			}
		}

		async fn reset(&self, scope: &str) -> Result<(), String> {
			let reset = async {
				Self::manager()
					.await?
					.reset_failed_unit(scope.to_owned())
					.await
			};
			match reset.await {
				Err(err) if !is_error(&err, "org.freedesktop.systemd1.NoSuchUnit") => {
					Err(err.to_string())
				}
				_ => Ok(()),
			}
		}

		async fn join(&self, scope: &str, pid: u32) -> Result<(), String> {
			let joined = async {
				Self::manager()
					.await?
					.attach_processes_to_unit(scope.to_owned(), String::new(), vec![pid])
					.await
			};
			joined.await.map_err(|err| err.to_string())
		}

		fn holds(&self, scope: &str, pid: u32) -> bool {
			std::fs::read_to_string(format!("/proc/{pid}/cgroup"))
				.is_ok_and(|cgroup| in_unit(&cgroup, scope))
		}
	}

	/// Whether a `/proc/<pid>/cgroup` text puts the process in the unit `name`.
	fn in_unit(cgroup: &str, name: &str) -> bool {
		cgroup
			.lines()
			.filter_map(|line| line.strip_prefix("0::"))
			.any(|path| path.rsplit('/').next() == Some(name))
	}

	#[cfg(test)]
	mod tests;
}
