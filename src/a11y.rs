use futures_util::StreamExt;
use launch_pad::ProcessManager;
use tokio::sync::mpsc;
use tracing::Instrument;

use crate::process::{ENDS_WITHIN, Life, Running};

const ORCA: Option<&'static str> = option_env!("ORCA");

/// Resolve the screen reader executable.
///
/// Precedence: the `ORCA` environment variable (runtime override), then the
/// `ORCA` value baked in at build time by the packager, then the bare name so
/// that `PATH` resolves it. The bare name is what keeps the same binary working
/// on distributions that do not have an `/usr/bin` at all; on an FHS system
/// `PATH` resolves it to `/usr/bin/orca`, exactly as before.
fn screen_reader_executable(runtime: Option<&str>, build_time: Option<&str>) -> String {
	runtime
		.filter(|value| !value.is_empty())
		.or(build_time.filter(|value| !value.is_empty()))
		.unwrap_or("orca")
		.to_string()
}

pub async fn start_a11y(
	env_vars: Vec<(String, String)>,
	pman: ProcessManager,
) -> color_eyre::Result<()> {
	let (tx, mut rx) = mpsc::unbounded_channel();
	let mut running: Option<Running> = None;
	let conn = zbus::Connection::session().await?;
	// Uncached: a property cache gives up for good if org.a11y.Bus is missing when it starts.
	let proxy = cosmic_dbus_a11y::StatusProxy::builder(&conn)
		.cache_properties(zbus::proxy::CacheProperties::No)
		.build()
		.await?;
	let properties = zbus::fdo::PropertiesProxy::builder(&conn)
		.destination(proxy.inner().destination().to_owned())?
		.path(proxy.inner().path().to_owned())?
		.build()
		.await?;
	// Subscribed before the first read, so nothing between the two is missed. Both follow
	// org.a11y.Bus as it appears, restarts or goes away.
	let mut owner_changes = proxy.inner().receive_owner_changed().await?;
	let mut status_changes = properties
		.receive_properties_changed_with_args(&[(0, "org.a11y.Status")])
		.await?;

	tokio::spawn(async move {
		// Reading also starts the bus when it can be activated.
		_ = tx.send(proxy.screen_reader_enabled().await.unwrap_or(false));
		loop {
			let enabled = tokio::select! {
				Some(owner) = owner_changes.next() => {
					owner.is_some() && proxy.screen_reader_enabled().await.unwrap_or(false)
				}
				Some(_) = status_changes.next() => proxy.screen_reader_enabled().await.unwrap_or(false),
				else => break,
			};
			_ = tx.send(enabled);
		}
	});

	let orca = screen_reader_executable(std::env::var("ORCA").ok().as_deref(), ORCA);

	while let Some(enabled) = rx.recv().await {
		let stdout_span = info_span!(parent: None, "screen-reader");
		let stderr_span = stdout_span.clone();
		if enabled && running.is_none() {
			// spawn orca
			let life = Life::default();
			let ended = life.ended.clone();
			match pman
				.start(
					// A session that began with accessibility off may carry these; they would
					// hide Orca's own windows from it.
					launch_pad::process::Process::new()
						.with_executable("env")
						.with_args(["-u", "NO_AT_BRIDGE", "-u", "GTK_A11Y", &orca])
						.with_env(env_vars.clone())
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
						.with_on_exit(move |_, _, _, will_restart| {
							if !will_restart {
								ended.cancel();
							}
							async {}
						}),
				)
				.await
			{
				Ok(key) => {
					running = Some(Running { key, life });
				}
				Err(err) => {
					tracing::error!("Failed to start screen reader {err:?}");
				}
			}
		} else if !enabled {
			if let Some(old) = running.take() {
				// kill orca
				info!("Stopping screen reader");
				old.stop(&pman).await;
			}
		}
	}
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::screen_reader_executable;

	#[test]
	fn defaults_to_a_path_resolvable_name() {
		// No override anywhere: PATH decides, which resolves to /usr/bin/orca on
		// an FHS distribution and to the store path elsewhere.
		assert_eq!(screen_reader_executable(None, None), "orca");
	}

	#[test]
	fn build_time_value_is_used_when_set() {
		assert_eq!(
			screen_reader_executable(None, Some("/usr/bin/orca")),
			"/usr/bin/orca"
		);
	}

	#[test]
	fn runtime_override_wins_over_build_time_value() {
		assert_eq!(
			screen_reader_executable(
				Some("/nix/store/00000000000000000000000000000000-orca-47.0/bin/orca"),
				Some("/usr/bin/orca"),
			),
			"/nix/store/00000000000000000000000000000000-orca-47.0/bin/orca"
		);
	}

	#[test]
	fn empty_values_are_ignored() {
		assert_eq!(screen_reader_executable(Some(""), Some("")), "orca");
		assert_eq!(screen_reader_executable(Some(""), Some("orca")), "orca");
	}
}
