// SPDX-License-Identifier: GPL-3.0-only
use std::{os::unix::prelude::*, time::Duration};

use color_eyre::eyre::{Result, WrapErr};
use launch_pad::{ProcessKey, ProcessManager};
use rustix::io::FdFlags;
use tokio_util::sync::CancellationToken;

/// How long a program that is asked to end may take before it is killed.
pub const ENDS_WITHIN: Duration = Duration::from_secs(2);

pub(crate) fn mark_as_not_cloexec(file: &impl AsFd) -> Result<()> {
	let flags = rustix::io::fcntl_getfd(file).wrap_err("failed to get GETFD value of stream")?;
	rustix::io::fcntl_setfd(file, flags.difference(FdFlags::CLOEXEC))
		.wrap_err("failed to unset CLOEXEC on file")
}

/// What is known of a program from its start to its end, its restarts included.
#[derive(Clone, Default)]
pub struct Life {
	/// It was asked to end for good.
	pub stopped: CancellationToken,
	/// It has ended and is not restarted. Its `on_exit` has to say so.
	pub ended: CancellationToken,
}

pub struct Running {
	pub key: ProcessKey,
	pub life: Life,
}

impl Running {
	/// Ends the program, and returns once it is gone: one that starts in its place may need
	/// what only one can hold, such as a lock or a bus name.
	pub async fn stop(self, pman: &ProcessManager) {
		self.life.stopped.cancel();
		if let Err(why) = pman.stop_process(self.key).await {
			error!("Failed to stop {:?}: {why}", self.key);
			return;
		}
		// The process manager kills it in time, unless it was just waiting to restart it.
		let limit = ENDS_WITHIN + Duration::from_secs(1);
		if tokio::time::timeout(limit, self.life.ended.cancelled())
			.await
			.is_err()
		{
			warn!("{:?} has not ended within {limit:?}", self.key);
		}
	}
}
