use std::thread;
use std::time::{Duration, Instant};

use crate::ui::_screen::FakeScreen;
use crate::ui::{progress, progress_list};

pub(crate) fn bar_event(index: usize, stage: progress::Stage, done: u64, total: u64) -> progress::ProgressEvent {
	progress::ProgressEvent {
		index,
		component: None,
		stage,
		subject: String::new(),
		done,
		total,
		unit: progress::Unit::Bytes,
		finished: false,
	}
}

pub(crate) fn bar_finished(index: usize) -> progress::ProgressEvent {
	let mut event = bar_event(index, progress::Stage::Extract, 0, 0);
	event.finished = true;
	event
}

// tickers draw on their own schedule, so poll until the screen matches or a second passes
pub(crate) fn wait_for_screen(screen: &FakeScreen, expected: impl Fn(&[String]) -> bool) {
	let deadline = Instant::now() + Duration::from_secs(1);
	while !expected(&screen.lines()) {
		assert!(Instant::now() < deadline, "screen never matched: {:?}", screen.lines());
		thread::sleep(Duration::from_millis(1));
	}
}

pub(crate) fn list_event(index: usize, done: bool) -> progress_list::ProgressEvent {
	progress_list::ProgressEvent {
		index,
		stage: progress_list::Stage::Resolve,
		done,
	}
}
