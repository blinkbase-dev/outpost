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

pub(crate) fn list_event(index: usize, done: bool) -> progress_list::ProgressEvent {
	progress_list::ProgressEvent {
		index,
		stage: progress_list::Stage::Resolve,
		done,
	}
}
