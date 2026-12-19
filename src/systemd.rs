// SPDX-License-Identifier: GPL-3.0-only

use std::{
	ffi::OsString,
	os::unix::process::CommandExt,
	path::Path,
	process::{Command, Stdio},
	sync::OnceLock,
};

use zbus::{
	Connection,
	zvariant::{Array, OwnedValue},
};

#[derive(Debug)]
pub struct EnvVar {
	pub key: String,
	pub value: String,
}

impl Into<EnvVar> for (&str, &str) {
	fn into(self) -> EnvVar {
		EnvVar {
			key: self.0.to_owned(),
			value: self.1.to_owned(),
		}
	}
}

#[cfg(feature = "systemd")]
use zbus_systemd::systemd1::ManagerProxy as SystemdManagerProxy;

pub async fn set_systemd_environment(key: &str, value: &str) {
	run_optional_command(
		"systemctl",
		&["--user", "set-environment", &format!("{key}={value}")],
	)
}

pub async fn start_systemd_target() {
	run_optional_command(
		"systemctl",
		&["--user", "start", "--no-block", "cosmic-session.target"],
	)
}

pub fn stop_systemd_target() {
	run_optional_command(
		"systemctl",
		&["--user", "stop", "--no-block", "cosmic-session.target"],
	)
}

/// Determine if systemd is used as the init system. This should work on all
/// linux distributions.
pub fn is_systemd_used() -> &'static bool {
	static IS_SYSTEMD_USED: OnceLock<bool> = OnceLock::new();
	IS_SYSTEMD_USED.get_or_init(|| Path::new("/run/systemd/system").exists())
}

#[cfg(feature = "systemd")]
pub async fn get_systemd_env() -> Result<Vec<EnvVar>, zbus::Error> {
	let connection = Connection::session().await?;
	let systemd_manager = SystemdManagerProxy::new(&connection).await?;
	let systemd_env = systemd_manager.environment().await?;

	let mut out: Vec<EnvVar> = Vec::new();
	for i in systemd_env {
		if let Some(b) = i.split_once("=") {
			out.push(b.into());
		}
	}
	Ok(out)
}

/// The scope a command runs in: its program name without the directory, plus
/// `.scope`. The name has no pid or other variable part, so a unit can be matched by it.
#[cfg(any(feature = "systemd", test))]
pub fn scope_unit_name(command: &str) -> String {
	let program = command.rsplit('/').next().unwrap_or(command);
	format!("{program}.scope")
}

#[cfg(feature = "systemd")]
/// Spawn a systemd scope unit with the given name and PIDs.
pub async fn spawn_scope(command: String, pids: Vec<u32>) -> Result<(), zbus::Error> {
	let connection = Connection::session().await?;
	let systemd_manager = SystemdManagerProxy::new(&connection).await?;
	let pids = OwnedValue::try_from(Array::from(pids)).unwrap();
	let properties: Vec<(String, OwnedValue)> = vec![(String::from("PIDs"), pids)];
	systemd_manager
		.start_transient_unit(
			scope_unit_name(&command),
			String::from("replace"),
			properties,
			Vec::new(),
		)
		.await?;
	Ok(())
}

/// The first argument that makes cosmic-session move itself into `<program>.scope` and then
/// exec `<program> [args...]`, keeping its pid. A program started this way is in its scope
/// before it can fork, so every child it starts is in the scope too.
pub const EXEC_IN_SCOPE: &str = "--exec-in-scope";

/// Runs the `EXEC_IN_SCOPE` mode with the arguments after it. Returns only when the exec fails.
pub async fn exec_in_scope(argv: Vec<OsString>) -> std::io::Error {
	let Some(program) = argv.first() else {
		return std::io::Error::new(std::io::ErrorKind::InvalidInput, "no program to run");
	};
	#[cfg(feature = "systemd")]
	if *is_systemd_used() {
		let scope = scope_unit_name(&program.to_string_lossy());
		if let Err(err) = enter_scope(&scope).await {
			// This goes to the session's log of the program; the program runs unscoped.
			eprintln!(
				"Failed to start {} in {scope}: {err}",
				program.to_string_lossy()
			);
		}
	}
	Command::new(program).args(&argv[1..]).exec()
}

#[cfg(feature = "systemd")]
/// Moves this process into the scope `name`: a new one, or the one an earlier instance left
/// behind while a child of it still runs. Returns once the move is done.
async fn enter_scope(name: &str) -> Result<(), zbus::Error> {
	let pid = std::process::id();
	let connection = Connection::session().await?;
	let systemd_manager = SystemdManagerProxy::new(&connection).await?;
	let properties: Vec<(String, OwnedValue)> = vec![
		(
			String::from("PIDs"),
			OwnedValue::try_from(Array::from(vec![pid])).unwrap(),
		),
		// systemd attaches processes to an existing unit only when it is delegated, so
		// without this a restarted program could not join the scope its children keep.
		(String::from("Delegate"), OwnedValue::from(true)),
	];
	let created = systemd_manager
		.start_transient_unit(
			name.to_string(),
			String::from("replace"),
			properties,
			Vec::new(),
		)
		.await;
	if let Err(err) = created {
		systemd_manager
			.attach_processes_to_unit(name.to_string(), String::new(), vec![pid])
			.await
			.map_err(|attach| zbus::Error::Failure(format!("{err}; joining it: {attach}")))?;
	}
	// The scope's start job moves the pid after the call returns: wait until it has, so the
	// program cannot fork outside the scope.
	let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
	while !in_unit(
		&std::fs::read_to_string("/proc/self/cgroup").unwrap_or_default(),
		name,
	) {
		if tokio::time::Instant::now() > deadline {
			return Err(zbus::Error::Failure(format!(
				"not moved into {name} after 2 s"
			)));
		}
		tokio::time::sleep(std::time::Duration::from_millis(5)).await;
	}
	Ok(())
}

/// Whether a `/proc/<pid>/cgroup` text puts the process in the unit `name`.
#[cfg(any(feature = "systemd", test))]
fn in_unit(cgroup: &str, name: &str) -> bool {
	cgroup
		.lines()
		.filter_map(|line| line.strip_prefix("0::"))
		.any(|path| path.rsplit('/').next() == Some(name))
}

/// run a command, but log errors instead of returning them or panicking
fn run_optional_command(cmd: &str, args: &[&str]) {
	match Command::new(cmd).args(args).stdin(Stdio::null()).status() {
		Ok(status) => {
			if !status.success() {
				match status.code() {
					Some(code) => warn!("{} {}: exit code {}", cmd, args.join(" "), code),
					None => warn!("{} {}: terminated by signal", cmd, args.join(" ")),
				}
			}
		}
		Err(error) => {
			warn!("unable to start {} {}: {}", cmd, args.join(" "), error);
		}
	}
}

#[cfg(test)]
mod tests {
	use super::{in_unit, scope_unit_name};

	#[test]
	fn a_scope_is_named_after_the_program_without_a_variable_part() {
		assert_eq!(scope_unit_name("kora-panel"), "kora-panel.scope");
		assert_eq!(
			scope_unit_name("/run/current-system/sw/bin/kora-panel"),
			"kora-panel.scope"
		);
		assert_eq!(scope_unit_name("cosmic-panel"), "cosmic-panel.scope");
	}

	#[test]
	fn a_process_is_in_a_unit_only_when_its_cgroup_ends_in_it() {
		let base = "0::/user.slice/user-1000.slice/user@1000.service/app.slice";
		assert!(in_unit(
			&format!("{base}/kora-panel.scope\n"),
			"kora-panel.scope"
		));
		assert!(!in_unit(
			&format!("{base}/cosmic-session.service\n"),
			"kora-panel.scope"
		));
		assert!(!in_unit(
			&format!("{base}/old-kora-panel.scope\n"),
			"kora-panel.scope"
		));
		assert!(!in_unit("", "kora-panel.scope"));
	}
}
