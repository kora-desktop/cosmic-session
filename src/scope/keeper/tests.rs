// SPDX-License-Identifier: GPL-3.0-only
//! The keeper against a stand-in for the user's systemd, on tokio's paused clock. The stand-in
//! answers as systemd 257 did in a container.

use std::cell::{Cell, RefCell};

use super::*;

const PANEL: u32 = 10;
const SCOPE: &str = "kora-panel.scope";

#[derive(Default)]
struct Fake {
	/// The scope's state, whether it is delegated, and who is in it. `None` when there is none.
	scope: RefCell<Option<(State, bool, Vec<u32>)>>,
	/// Nothing is answered before this.
	busy_until: Cell<Option<Instant>>,
	/// How long a move takes once it is asked for.
	move_takes: Cell<Duration>,
	/// How many new scopes fail because the process cannot be moved.
	moves_fail: Cell<u32>,
	absent: Cell<bool>,
	calls: Cell<u32>,
	moving: RefCell<Option<(Instant, u32)>>,
}

impl Fake {
	fn with(state: State, delegated: bool, pids: &[u32]) -> Self {
		let fake = Self::default();
		*fake.scope.borrow_mut() = Some((state, delegated, pids.to_vec()));
		fake
	}

	async fn answer(&self) -> Result<(), String> {
		self.calls.set(self.calls.get() + 1);
		if self.absent.get() {
			return Err("no systemd on the bus".into());
		}
		if let Some(until) = self.busy_until.get() {
			tokio::time::sleep_until(until).await;
		}
		Ok(())
	}

	fn ends(&self) {
		*self.scope.borrow_mut() = None;
	}

	fn members(&self) -> Vec<u32> {
		self.scope.borrow().as_ref().map_or(vec![], |s| s.2.clone())
	}
}

impl Units for Fake {
	async fn create(&self, _: &str, pid: u32) -> Result<bool, String> {
		self.answer().await?;
		if self.scope.borrow().is_some() {
			return Ok(false);
		}
		if self.moves_fail.get() > 0 {
			self.moves_fail.set(self.moves_fail.get() - 1);
			*self.scope.borrow_mut() = Some((State::Failed, true, vec![]));
			return Ok(true);
		}
		*self.scope.borrow_mut() = Some((State::Running, true, vec![]));
		*self.moving.borrow_mut() = Some((Instant::now() + self.move_takes.get(), pid));
		Ok(true)
	}

	async fn state(&self, _: &str) -> Result<State, String> {
		self.answer().await?;
		Ok(self.scope.borrow().as_ref().map_or(State::Gone, |s| s.0))
	}

	async fn reset(&self, _: &str) -> Result<(), String> {
		self.answer().await?;
		self.scope
			.borrow_mut()
			.take_if(|scope| scope.0 == State::Failed);
		Ok(())
	}

	async fn join(&self, _: &str, pid: u32) -> Result<(), String> {
		self.answer().await?;
		match self.scope.borrow_mut().as_mut() {
			Some((State::Running, true, pids)) => {
				pids.push(pid);
				Ok(())
			}
			Some((State::Running, false, _)) => Err("not a delegated unit".into()),
			_ => Err("Unit is not active, refusing.".into()),
		}
	}

	fn holds(&self, _: &str, pid: u32) -> bool {
		let moved = self.moving.borrow_mut().take_if(|m| Instant::now() >= m.0);
		if let (Some((_, moved)), Some(scope)) = (moved, self.scope.borrow_mut().as_mut()) {
			scope.2.push(moved);
		}
		self.members().contains(&pid)
	}
}

/// How long the program waited to begin, whether it was in its scope then, and how long it took
/// until it was.
async fn settled(units: &Fake) -> (Duration, bool, Duration) {
	let since = Instant::now();
	let (begin, begins) = oneshot::channel();
	let begun = async {
		begins.await.expect("it is told to begin");
		(since.elapsed(), units.holds(SCOPE, PANEL))
	};
	let ((waited, in_scope), ()) = tokio::join!(begun, settle(units, "kora-panel", PANEL, begin));
	assert!(units.holds(SCOPE, PANEL));
	(waited, in_scope, since.elapsed())
}

const SOON: Duration = Duration::from_millis(20);

#[tokio::test(start_paused = true)]
async fn a_normal_start_waits_for_the_move_only() {
	let units = Fake::default();
	units.move_takes.set(Duration::from_millis(5));
	let (begun, in_scope, _) = settled(&units).await;
	assert!(in_scope && begun < SOON, "{begun:?}");
	assert_eq!(units.calls.get(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_systemd_busy_for_5_s_delays_the_panel_by_2_and_still_moves_it() {
	let units = Fake::default();
	units
		.busy_until
		.set(Some(Instant::now() + Duration::from_secs(5)));
	let (begun, in_scope, took) = settled(&units).await;
	assert!(!in_scope);
	assert_eq!(begun, HOLD);
	assert!(took < Duration::from_millis(5_100), "{took:?}");
}

#[tokio::test(start_paused = true)]
async fn a_move_that_takes_5_s_delays_the_panel_by_2_and_still_happens() {
	let units = Fake::default();
	units.move_takes.set(Duration::from_secs(5));
	let (begun, in_scope, took) = settled(&units).await;
	assert!(!in_scope);
	assert_eq!(begun, HOLD);
	assert!(took < Duration::from_millis(5_500), "{took:?}");
}

#[tokio::test(start_paused = true)]
async fn a_move_systemd_gives_up_on_is_asked_for_again() {
	let units = Fake::default();
	units.moves_fail.set(2);
	let (_, _, took) = settled(&units).await;
	assert!(took < Duration::from_secs(5), "{took:?}");
}

#[tokio::test(start_paused = true)]
async fn without_a_systemd_the_panel_begins_after_2_s_and_is_moved_when_one_comes() {
	let units = Fake::default();
	units.absent.set(true);
	let comes = async {
		tokio::time::sleep(Duration::from_secs(600)).await;
		assert!(units.calls.get() < 45, "{} calls", units.calls.get());
		units.absent.set(false);
	};
	let ((begun, in_scope, took), ()) = tokio::join!(settled(&units), comes);
	assert!(!in_scope);
	assert_eq!(begun, HOLD);
	assert!(took <= Duration::from_secs(600) + LONGEST_PAUSE, "{took:?}");
}

#[tokio::test(start_paused = true)]
async fn a_failed_scope_left_over_is_replaced_before_the_panel_begins() {
	let units = Fake::with(State::Failed, true, &[]);
	let (begun, in_scope, _) = settled(&units).await;
	assert!(in_scope && begun < SOON, "{begun:?}");
}

#[tokio::test(start_paused = true)]
async fn a_panel_never_joins_a_scope_that_is_being_stopped() {
	let units = Fake::with(State::Stopping, true, &[7]);
	let ends = async {
		tokio::time::sleep(Duration::from_secs(4)).await;
		assert_eq!(units.members(), [7]);
		units.ends();
	};
	let ((begun, in_scope, took), ()) = tokio::join!(settled(&units), ends);
	assert!(!in_scope);
	assert_eq!(begun, HOLD);
	assert!(took < Duration::from_secs(8), "{took:?}");
}

#[tokio::test(start_paused = true)]
async fn a_scope_that_is_free_within_2_s_still_gets_the_panel_before_it_begins() {
	for (state, delegated) in [(State::Stopping, true), (State::Running, false)] {
		let units = Fake::with(state, delegated, &[7]);
		let ends = async {
			tokio::time::sleep(Duration::from_millis(1_500)).await;
			units.ends();
		};
		let ((begun, in_scope, _), ()) = tokio::join!(settled(&units), ends);
		assert!(in_scope, "{state:?}");
		assert!(begun < HOLD, "{begun:?}");
	}
}

#[tokio::test(start_paused = true)]
async fn after_a_crash_the_next_one_joins_the_scope_its_children_keep() {
	let units = Fake::with(State::Running, true, &[7]);
	let (begun, in_scope, _) = settled(&units).await;
	assert!(in_scope && begun < SOON, "{begun:?}");
	assert_eq!(units.members(), [7, PANEL]);
}

#[tokio::test(start_paused = true)]
async fn a_scope_that_cannot_be_joined_is_taken_over_once_it_is_free() {
	let units = Fake::with(State::Running, false, &[7]);
	let ends = async {
		tokio::time::sleep(Duration::from_secs(20)).await;
		units.ends();
	};
	let ((begun, in_scope, took), ()) = tokio::join!(settled(&units), ends);
	assert!(!in_scope);
	assert_eq!(begun, HOLD);
	assert!(took < Duration::from_secs(20) + LONGEST_PAUSE, "{took:?}");
}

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
