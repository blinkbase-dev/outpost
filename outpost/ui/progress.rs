use std::collections::{BTreeMap, VecDeque};
use std::io::IsTerminal;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use console::Term;

use super::_screen::Screen;

// the ticker refreshes speeds before each draw, so they also fall while no bytes arrive
const TICK_INTERVAL: Duration = Duration::from_millis(250);
const RATE_WINDOW: Duration = Duration::from_secs(5);

pub(crate) struct ProgressBar<S: Screen = Term> {
	screen: Option<S>,
	inner: Arc<Mutex<Inner>>,
	ticker: Option<JoinHandle<()>>,
}

struct Inner {
	state: State,
	drawn_lines: usize,
	stopped: bool,
}

impl ProgressBar {
	pub(crate) fn new(labels: Vec<String>) -> Self {
		let screen = std::io::stderr().is_terminal().then(Term::stderr);
		Self::with_screen(labels, screen, TICK_INTERVAL)
	}
}

impl<S: Screen + Clone + 'static> ProgressBar<S> {
	// skip the ticker and events without a screen
	fn with_screen(labels: Vec<String>, screen: Option<S>, tick_interval: Duration) -> Self {
		let inner = Arc::new(Mutex::new(Inner {
			state: State::new(labels),
			drawn_lines: 0,
			stopped: false,
		}));
		let ticker = screen.clone().map(|screen| {
			let inner = Arc::clone(&inner);
			thread::spawn(move || Self::_tick(&screen, &inner, tick_interval))
		});
		Self { screen, inner, ticker }
	}
}

impl<S: Screen> ProgressBar<S> {
	pub(crate) fn record(&self, event: ProgressEvent) {
		if self.screen.is_none() {
			return;
		}
		self.inner.lock().unwrap().state.update(event, Instant::now());
	}

	fn _tick(screen: &S, inner: &Mutex<Inner>, tick_interval: Duration) {
		loop {
			thread::park_timeout(tick_interval);
			let Ok(mut inner) = inner.lock() else {
				return;
			};
			// stop once drop has cleared the lines
			if inner.stopped {
				return;
			}
			// draw nothing before the first record
			if inner.state.rows.is_empty() && inner.state.finished_count == 0 {
				continue;
			}
			inner.state.tick(Instant::now());
			let (height, columns) = screen.size();
			let lines = draw(&inner.state, columns as usize, height as usize);
			inner.drawn_lines = Self::_write(screen, &lines, inner.drawn_lines);
		}
	}

	fn _write(screen: &S, lines: &[String], drawn_lines: usize) -> usize {
		screen.clear_last_lines(drawn_lines);
		for line in lines {
			screen.write_line(line);
		}
		screen.flush();
		lines.len()
	}
}

impl<S: Screen> Drop for ProgressBar<S> {
	fn drop(&mut self) {
		let Some(screen) = &self.screen else {
			return;
		};
		if let Ok(mut inner) = self.inner.lock() {
			inner.stopped = true;
			screen.clear_last_lines(inner.drawn_lines);
			screen.flush();
		}
		if let Some(ticker) = self.ticker.take() {
			// wake the ticker so it sees stopped without waiting out the interval
			ticker.thread().unpark();
			let _ = ticker.join();
		}
	}
}

fn draw(state: &State, width: usize, height: usize) -> Vec<String> {
	let mut lines = vec![draw_header(state)];
	for (index, row) in &state.rows {
		lines.push(draw_row(row, width));
		if let Some(components) = state.components.get(index) {
			lines.extend(components.values().filter(|row| !row.finished).map(|row| draw_row(row, width)));
		}
	}
	// reserve one line so the final newline does not scroll the frame
	let budget = height.saturating_sub(1);
	if lines.len() > budget {
		// reserve one line for the hidden row count
		let visible = budget.saturating_sub(1);
		// exclude the header line
		let hidden = lines.len() - 1 - visible.saturating_sub(1);
		lines.truncate(visible);
		lines.push(format!("+{hidden} more"));
	}
	lines
}

struct State {
	labels: Vec<String>,
	rows: BTreeMap<usize, Row>,
	components: BTreeMap<usize, BTreeMap<String, Row>>,
	download_rate: f64,
	extract_rate: f64,
	finished: Vec<bool>,
	finished_count: usize,
}

impl State {
	fn new(labels: Vec<String>) -> Self {
		let finished = vec![false; labels.len()];
		Self {
			labels,
			rows: BTreeMap::new(),
			components: BTreeMap::new(),
			download_rate: 0.0,
			extract_rate: 0.0,
			finished,
			finished_count: 0,
		}
	}

	fn update(&mut self, event: ProgressEvent, now: Instant) {
		// bad events are bugs so debug builds fail and release builds skip them
		let Some(&finished) = self.finished.get(event.index) else {
			debug_assert!(false, "progress index {} out of range", event.index);
			return;
		};
		// events after finished would count the tool twice or bring its row back
		if finished {
			debug_assert!(false, "progress event for finished index {}", event.index);
			return;
		}
		if event.finished {
			// a finished component leaves the screen but its tool row keeps counting its bytes as done
			if let Some(component) = &event.component {
				if let Some(row) = self.components.get_mut(&event.index).and_then(|rows| rows.get_mut(component)) {
					row.finished = true;
					if let Some(metrics) = row.metrics.get_mut(&row.stage) {
						metrics.end();
					}
				}
				self._aggregate_progress(event.index);
				return;
			}
			// tools that failed before reporting have no row but still count
			self.rows.remove(&event.index);
			self.components.remove(&event.index);
			self.finished[event.index] = true;
			self.finished_count += 1;
			return;
		}
		let new_row = |label| Row {
			label,
			stage: event.stage,
			subject: String::new(),
			unit: event.unit,
			metrics: BTreeMap::new(),
			finished: false,
		};
		let tool = self.rows.entry(event.index).or_insert_with(|| new_row(self.labels[event.index].clone()));
		let row = match event.component {
			// subrows indent their label under the tool row
			Some(component) => self
				.components
				.entry(event.index)
				.or_default()
				.entry(component.clone())
				.or_insert_with(|| new_row(format!("  {component}"))),
			None => tool,
		};
		let moved = row.stage != event.stage;
		if moved && let Some(metrics) = row.metrics.get_mut(&row.stage) {
			metrics.end();
		}
		row.stage = event.stage;
		row.subject = event.subject;
		let metrics = row.metrics.entry(event.stage).or_insert_with(|| Metrics {
			done: 0,
			total: 0,
			rate: 0.0,
			started_at: now,
			ended: false,
			samples: VecDeque::new(),
		});
		// the speed counts from the stage start, or from the last event before bytes arrived
		if event.done == 0 {
			metrics.started_at = now;
			metrics.samples.clear();
		}
		metrics.done = event.done;
		metrics.total = event.total;
		self._aggregate_progress(event.index);
	}

	// overwrite the tool row with the combined stage and metrics of its components
	fn _aggregate_progress(&mut self, index: usize) {
		let Some(components) = self.components.get(&index) else {
			return;
		};
		let Some(tool) = self.rows.get_mut(&index) else {
			debug_assert!(false, "components without a tool row at index {index}");
			return;
		};
		// show the earliest stage among unfinished components that are not queued
		tool.stage = components
			.values()
			.filter(|row| !row.finished)
			.min_by_key(|row| {
				let metrics = &row.metrics[&row.stage];
				let queued = row.stage == Stage::Download && metrics.total > 0 && metrics.done >= metrics.total;
				(queued, row.stage)
			})
			.map_or(tool.stage, |row| row.stage);
		// rebuild the tool's metrics from the components, retaining the previous samples
		let mut previous = std::mem::take(&mut tool.metrics);
		for (stage, metrics) in components.values().flat_map(|row| &row.metrics) {
			let combined = tool.metrics.entry(*stage).or_insert_with(|| Metrics {
				done: 0,
				total: 0,
				rate: 0.0,
				started_at: metrics.started_at,
				ended: true,
				samples: previous.remove(stage).map(|metrics| metrics.samples).unwrap_or_default(),
			});
			combined.done += metrics.done;
			combined.total += metrics.total;
			combined.started_at = combined.started_at.min(metrics.started_at);
			combined.ended &= metrics.ended;
		}
	}

	fn tick(&mut self, now: Instant) {
		// bytes per second over the last window, or since the stage started within it
		for row in self.rows.values_mut().chain(self.components.values_mut().flat_map(BTreeMap::values_mut)) {
			for metrics in row.metrics.values_mut() {
				metrics.samples.push_back((now, metrics.done));
				// keep the newest sample at least a window old as the reference
				while metrics.samples.get(1).is_some_and(|&(at, _)| now.saturating_duration_since(at) >= RATE_WINDOW) {
					metrics.samples.pop_front();
				}
				let (ref_at, ref_done) = match metrics.samples.front() {
					Some(&(at, done)) if now.saturating_duration_since(at) >= RATE_WINDOW => (at, done),
					_ => (metrics.started_at, 0),
				};
				let elapsed = now.saturating_duration_since(ref_at).as_secs_f64();
				// ended and queued stages have no speed
				let idle = metrics.ended || (metrics.total > 0 && metrics.done >= metrics.total) || elapsed == 0.0;
				metrics.rate = if idle { 0.0 } else { metrics.done.saturating_sub(ref_done) as f64 / elapsed };
			}
		}
		// tool rows already combine their components
		self.download_rate = 0.0;
		self.extract_rate = 0.0;
		for (stage, metrics) in self.rows.values().flat_map(|row| &row.metrics) {
			match stage {
				Stage::Download => self.download_rate += metrics.rate,
				Stage::Extract => self.extract_rate += metrics.rate,
				Stage::Install => {}
			}
		}
	}
}

pub(crate) struct ProgressEvent {
	pub(crate) index: usize,
	pub(crate) component: Option<String>,
	pub(crate) stage: Stage,
	pub(crate) subject: String,
	pub(crate) done: u64,
	pub(crate) total: u64,
	pub(crate) unit: Unit,
	pub(crate) finished: bool,
}

// 3/12  dl 8.1 MiB/s  ex 4.2 MiB/s
fn draw_header(state: &State) -> String {
	let mut line = format!("{}/{}", state.finished_count, state.labels.len());
	if state.download_rate > 0.0 {
		line.push_str(&format!("  dl {}/s", _format_bytes(state.download_rate)));
	}
	if state.extract_rate > 0.0 {
		line.push_str(&format!("  ex {}/s", _format_bytes(state.extract_rate)));
	}
	line
}

// github:a/b@v1.2.3  downloading  [##########----------]       2.6 MiB/5.2 MiB     6.1 MiB/s  00:03
// core:rust@1.100.1  downloading  [#################---]     38.2 MiB/45.0 MiB     4.2 MiB/s  00:02
//   cargo            downloading  [###########---------]      8.2 MiB/15.0 MiB     4.2 MiB/s  00:02
//   rust-std         extracting   [#######-------------]     10.5 MiB/30.0 MiB     8.1 MiB/s  00:03
// github:c/d@v2.0.0  downloading  d.tar.gz                             1.3 MiB     3.0 MiB/s
// github:e/f@v0.4.1  installing   f
// npm:eslint@9.39.3  installing   @eslint/js                             42/86
//
// 108+ columns: label, stage, 20 cell bar, done/total, speed, eta, 80 fixed cells
//  96+ columns: label, stage, 10 cell bar, done/total, speed, eta, 70 fixed cells
//  80+ columns: label, stage, done/total, speed, eta, 57 fixed cells
//  60+ columns: label, stage, done/total, 36 fixed cells
//  60< columns: label, stage, 13 fixed cells
//
// rows with bytes done but an unknown total
// 108+ columns: label, stage, 22 cell subject, done, speed, blank eta, 80 fixed cells
//  96+ columns: label, stage, 12 cell subject, done, speed, blank eta, 70 fixed cells
//  80+ columns: label, stage, done, speed, blank eta, 57 fixed cells
//  60+ columns: label, stage, done, 36 fixed cells
//  60< columns: label, stage, 13 fixed cells
//
// rows that count packages use the same layout with done/total and a blank speed
//
// rows without bytes done or a total
// label, stage, subject filling the fixed cells of the base breakpoints
fn draw_row(row: &Row, width: usize) -> String {
	let metrics = &row.metrics[&row.stage];
	let stage = match row.stage {
		Stage::Download if metrics.total > 0 && metrics.done >= metrics.total => "queued",
		Stage::Download => "downloading",
		Stage::Extract => "extracting",
		Stage::Install => "installing",
	};
	if metrics.done == 0 && metrics.total == 0 {
		// the tail takes the fixed cells of each breakpoint so the label lines up with the other rows
		let tail_width = if width >= 108 {
			80
		} else if width >= 96 {
			70
		} else if width >= 80 {
			57
		} else if width >= 60 {
			36
		} else {
			13
		};
		let subject = _truncate(&row.subject, usize::saturating_sub(tail_width, 15));
		let tail = format!("  {stage:<11}  {subject}");
		let label_width = width.saturating_sub(tail_width);
		let label = _truncate(&row.label, label_width);
		return format!("{label:<label_width$}{tail}").trim_end().to_owned();
	}
	let bar_cells = if width >= 108 { 20 } else { 10 };
	let speed = format!("{}/s", _format_bytes(metrics.rate));
	let (amount, speed) = match row.unit {
		Unit::Bytes if metrics.total == 0 => (_format_bytes(metrics.done as f64), speed),
		Unit::Bytes => (format!("{}/{}", _format_bytes(metrics.done as f64), _format_bytes(metrics.total as f64)), speed),
		Unit::Packages => (format!("{}/{}", metrics.done, metrics.total), String::new()),
	};
	// rows with an unknown total or a package count display the subject instead of a bar
	if metrics.total == 0 || row.unit == Unit::Packages {
		let subject_width = bar_cells + 2;
		let subject = _truncate(&row.subject, subject_width);
		let tail = if width >= 96 {
			format!("  {stage:<11}  {subject:<subject_width$} {amount:>21}  {speed:>12}  {:>5}", "")
		} else if width >= 80 {
			format!("  {stage:<11}  {amount:>21}  {speed:>12}  {:>5}", "")
		} else if width >= 60 {
			format!("  {stage:<11}  {amount:>21}")
		} else {
			format!("  {stage:<11}")
		};
		let label_width = width.saturating_sub(tail.chars().count());
		let label = _truncate(&row.label, label_width);
		return format!("{label:<label_width$}{tail}").trim_end().to_owned();
	}
	let ratio = metrics.done.min(metrics.total) as f64 / metrics.total as f64;
	let filled = (ratio * bar_cells as f64).round() as usize;
	let bar = format!("[{}{}]", "#".repeat(filled), "-".repeat(bar_cells - filled));
	let eta = _format_eta(metrics.total.saturating_sub(metrics.done) as f64 / metrics.rate);
	let tail = if width >= 96 {
		format!("  {stage:<11}  {bar} {amount:>21}  {speed:>12}  {eta:>5}")
	} else if width >= 80 {
		format!("  {stage:<11}  {amount:>21}  {speed:>12}  {eta:>5}")
	} else if width >= 60 {
		format!("  {stage:<11}  {amount:>21}")
	} else {
		format!("  {stage:<11}")
	};
	let label_width = width.saturating_sub(tail.len());
	let label = _truncate(&row.label, label_width);
	format!("{label:<label_width$}{tail}")
}

#[derive(Clone)]
struct Row {
	label: String,
	stage: Stage,
	subject: String,
	unit: Unit,
	metrics: BTreeMap<Stage, Metrics>,
	finished: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Stage {
	Download,
	Extract,
	Install,
}

#[derive(Clone)]
struct Metrics {
	done: u64,
	total: u64,
	rate: f64,
	started_at: Instant,
	ended: bool,
	samples: VecDeque<(Instant, u64)>,
}

impl Metrics {
	// a stage the row moved past is complete and has no speed
	fn end(&mut self) {
		self.done = self.done.max(self.total);
		self.ended = true;
	}
}

// the unit of measurement for done and total
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Unit {
	Bytes,
	Packages,
}

fn _format_bytes(value: f64) -> String {
	const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
	let mut value = value.max(0.0);
	let mut unit = 0;
	while value >= 1024.0 && unit + 1 < UNITS.len() {
		value /= 1024.0;
		unit += 1;
	}
	if unit == 0 {
		format!("{value:.0} {}", UNITS[unit])
	} else {
		format!("{value:.1} {}", UNITS[unit])
	}
}

fn _format_eta(seconds: f64) -> String {
	if !seconds.is_finite() || seconds <= 0.0 {
		return "--".to_owned();
	}
	let seconds = (seconds.ceil() as u64).min(3599);
	format!("{:02}:{:02}", seconds / 60, seconds % 60)
}

pub(super) fn _truncate(value: &str, width: usize) -> String {
	if value.chars().count() <= width {
		return value.to_owned();
	}
	if width == 0 {
		return String::new();
	}
	let mut text: String = value.chars().take(width - 1).collect();
	text.push('…');
	text
}

#[cfg(test)]
mod screen_tests {
	use std::time::Duration;

	use super::*;
	use crate::ui::_fixtures::{bar_event, bar_finished, wait_for_screen};
	use crate::ui::_screen::FakeScreen;

	#[test]
	fn redraws_each_tick_in_place() {
		let screen = FakeScreen::new(24, 80);
		let labels = vec!["github:owner/zero@v1".to_owned(), "github:owner/one@v1".to_owned()];
		let bar = ProgressBar::with_screen(labels, Some(screen.clone()), Duration::from_millis(1));
		let total = 1000;
		// start both downloads
		bar.record(bar_event(0, Stage::Download, 0, total));
		bar.record(bar_event(1, Stage::Download, 0, total));
		wait_for_screen(&screen, |lines| {
			lines.len() == 3 && lines[0] == "0/2" && lines[1].starts_with("github:owner/zero@v1") && lines[2].starts_with("github:owner/one@v1")
		});
		// finishing tool 0 shrinks the frame so a stale row means the clear count was wrong
		bar.record(bar_finished(0));
		wait_for_screen(&screen, |lines| {
			lines.len() == 2 && lines[0] == "1/2" && lines[1].starts_with("github:owner/one@v1")
		});
		// drop clears the last frame
		drop(bar);
		assert!(screen.lines().is_empty(), "screen not cleared: {:?}", screen.lines());
		assert_eq!(screen.frames().last(), Some(&Vec::new()));
	}
}

#[cfg(test)]
mod draw_tests {
	use std::time::Instant;

	use indoc::indoc;

	use super::*;
	use crate::ui::_fixtures::{bar_event, bar_finished};

	fn _row(stage: Stage, done: u64, total: u64) -> Row {
		let metrics = Metrics {
			done,
			total,
			rate: 6.0 * 1024.0 * 1024.0,
			started_at: Instant::now(),
			ended: false,
			samples: VecDeque::new(),
		};
		Row {
			label: "github:owner/repo@v1.2.3".to_owned(),
			stage,
			subject: String::new(),
			unit: Unit::Bytes,
			metrics: BTreeMap::from([(stage, metrics)]),
			finished: false,
		}
	}

	#[test]
	fn draws_at_exact_width_boundaries() {
		let bar_row = _row(Stage::Download, 1024 * 1024, 2 * 1024 * 1024);
		let mut subject_row = _row(Stage::Download, 1024 * 1024, 0);
		subject_row.subject = "subject".to_owned();
		let mut package_row = _row(Stage::Install, 42, 86);
		package_row.subject = "@eslint/js".to_owned();
		package_row.unit = Unit::Packages;
		let mut sizeless_row = _row(Stage::Download, 0, 0);
		sizeless_row.subject = "subject".to_owned();
		let rows = [bar_row, subject_row, package_row, sizeless_row];
		let columns_108 = indoc! {r#"
		downloading  [##########----------]       1.0 MiB/2.0 MiB     6.0 MiB/s  00:01
		downloading  subject                              1.0 MiB     6.0 MiB/s
		installing   @eslint/js                             42/86
		downloading  subject
		"#};
		let columns_96 = indoc! {r#"
		downloading  [#####-----]       1.0 MiB/2.0 MiB     6.0 MiB/s  00:01
		downloading  subject                    1.0 MiB     6.0 MiB/s
		installing   @eslint/js                   42/86
		downloading  subject
		"#};
		let columns_80 = indoc! {r#"
		downloading        1.0 MiB/2.0 MiB     6.0 MiB/s  00:01
		downloading                1.0 MiB     6.0 MiB/s
		installing                   42/86
		downloading  subject
		"#};
		let columns_60 = indoc! {r#"
		downloading        1.0 MiB/2.0 MiB
		downloading                1.0 MiB
		installing                   42/86
		downloading  subject
		"#};
		let columns_narrow = indoc! {r#"
		downloading
		downloading
		installing
		downloading
		"#};
		let cases = [
			(108, "github:owner/repo@v1.2.3", columns_108),
			(107, "github:owner/repo@v1.2.3", columns_96),
			(96, "github:owner/repo@v1.2.3", columns_96),
			(95, "github:owner/repo@v1.2.3", columns_80),
			(80, "github:owner/repo@v1.2…", columns_80),
			(79, "github:owner/repo@v1.2.3", columns_60),
			(60, "github:owner/repo@v1.2.3", columns_60),
			(59, "github:owner/repo@v1.2.3", columns_narrow),
			(36, "github:owner/repo@v1.2…", columns_narrow),
		];
		for (width, label, tails) in cases {
			let tails = tails.lines().collect::<Vec<_>>();
			// every row shares the label width of the first row
			let label_width = width - tails[0].len() - 2;
			for (row, tail) in rows.iter().zip(tails) {
				let line = draw_row(row, width);
				assert_eq!(line, format!("{label:<label_width$}  {tail}"), "width {width}");
			}
		}
	}

	#[test]
	fn draws_rows_in_index_order_within_height() {
		let mut state = State::new((0..6).map(|index| format!("github:owner/{index}@v1")).collect());
		let t0 = Instant::now();
		// start every tool but 1
		for index in [0, 2, 3, 4, 5] {
			state.update(bar_event(index, Stage::Download, 0, 1000), t0);
		}
		// tool 0 finishes with a row and tool 1 without one, both leave no row and count as done
		state.update(bar_finished(0), t0);
		state.update(bar_finished(1), t0);
		#[rustfmt::skip]
		let cases = [
			(24, vec!["2/6", "github:owner/2@v1", "github:owner/3@v1", "github:owner/4@v1", "github:owner/5@v1"]),
			(5, vec!["2/6", "github:owner/2@v1", "github:owner/3@v1", "+2 more"]), // the header, two rows, and the count
			(3, vec!["2/6", "+4 more"]), // only the header and the count fit
		];
		for (height, starts) in cases {
			let lines = draw(&state, 80, height);
			let matches = lines.len() == starts.len() && lines.iter().zip(&starts).all(|(line, start)| line.starts_with(start));
			assert!(matches, "expected lines starting with {starts:?}, got {lines:?}");
		}
	}
}

#[cfg(test)]
mod state_tests {
	use std::time::{Duration, Instant};

	use super::*;
	use crate::ui::_fixtures::{bar_event, bar_finished};

	fn _assert_rate(rate: f64, expected: f64) {
		assert!((rate - expected).abs() < 1e-6, "expected {expected} B/s, got {rate}");
	}

	fn _component(name: &str, stage: Stage, done: u64, total: u64) -> ProgressEvent {
		let mut event = bar_event(0, stage, done, total);
		event.component = Some(name.to_owned());
		event
	}

	#[test]
	fn tracks_one_tool_through_both_stages() {
		let mut state = State::new(vec!["github:owner/repo@v1.2.3".to_owned()]);
		let total = 2000;
		let t0 = Instant::now();
		// create the download row
		state.update(bar_event(0, Stage::Download, 0, total), t0);
		state.tick(t0);
		let row = &state.rows[&0];
		assert_eq!(row.label, "github:owner/repo@v1.2.3");
		assert_eq!(row.stage, Stage::Download);
		let download = &row.metrics[&Stage::Download];
		assert_eq!((download.done, download.total), (0, total));
		_assert_rate(download.rate, 0.0);
		// a later event without bytes restarts the clock
		state.update(bar_event(0, Stage::Download, 0, total), t0 + Duration::from_secs(1));
		// the rate is the average since the last event without bytes
		state.update(bar_event(0, Stage::Download, 500, total), t0 + Duration::from_secs(2));
		state.tick(t0 + Duration::from_secs(2));
		let download = &state.rows[&0].metrics[&Stage::Download];
		assert_eq!(download.done, 500);
		_assert_rate(download.rate, 500.0);
		state.update(bar_event(0, Stage::Download, 1500, total), t0 + Duration::from_secs(3));
		state.tick(t0 + Duration::from_secs(3));
		let download = &state.rows[&0].metrics[&Stage::Download];
		assert_eq!(download.done, 1500);
		_assert_rate(download.rate, 750.0);
		// a completed download has no rate
		state.update(bar_event(0, Stage::Download, total, total), t0 + Duration::from_secs(4));
		state.tick(t0 + Duration::from_secs(4));
		let download = &state.rows[&0].metrics[&Stage::Download];
		assert_eq!(download.done, total);
		_assert_rate(download.rate, 0.0);
		// the stage change ends the download and starts new metrics
		state.update(bar_event(0, Stage::Extract, 0, total), t0 + Duration::from_secs(5));
		state.tick(t0 + Duration::from_secs(5));
		let row = &state.rows[&0];
		assert_eq!(row.stage, Stage::Extract);
		assert!(row.metrics[&Stage::Download].ended);
		let extract = &row.metrics[&Stage::Extract];
		assert_eq!((extract.done, extract.total), (0, total));
		_assert_rate(extract.rate, 0.0);
		// the extraction rate counts from the stage change
		state.update(bar_event(0, Stage::Extract, 500, total), t0 + Duration::from_secs(6));
		state.tick(t0 + Duration::from_secs(6));
		let extract = &state.rows[&0].metrics[&Stage::Extract];
		assert_eq!(extract.done, 500);
		_assert_rate(extract.rate, 500.0);
		// finishing removes the row
		state.update(bar_finished(0), t0 + Duration::from_secs(7));
		state.tick(t0 + Duration::from_secs(7));
		assert!(state.rows.is_empty());
		assert_eq!(state.finished_count, 1);
		assert_eq!(state.download_rate, 0.0);
		assert_eq!(state.extract_rate, 0.0);
	}

	#[test]
	fn measures_rate_over_sliding_window() {
		let mut state = State::new(vec!["github:owner/repo@v1.2.3".to_owned()]);
		let total = 10000;
		let t0 = Instant::now();
		state.update(bar_event(0, Stage::Download, 0, total), t0);
		state.tick(t0);
		let cases = [
			(5, 1000, 200.0),   // a full window since the start
			(10, 6000, 1000.0), // only the last window, where the average since the start is 600
		];
		for (seconds, done, rate) in cases {
			let now = t0 + Duration::from_secs(seconds);
			state.update(bar_event(0, Stage::Download, done, total), now);
			state.tick(now);
			_assert_rate(state.rows[&0].metrics[&Stage::Download].rate, rate);
		}
	}

	#[test]
	fn splits_header_rates_by_stage() {
		let mut state = State::new(vec!["github:owner/download@v1".to_owned(), "github:owner/extract@v1".to_owned()]);
		let total = 2000;
		let t0 = Instant::now();
		// tool 0 downloads and tool 1 extracts
		state.update(bar_event(0, Stage::Download, 0, total), t0);
		state.update(bar_event(0, Stage::Download, 500, total), t0 + Duration::from_secs(1));
		state.update(bar_event(1, Stage::Extract, 0, total), t0);
		state.update(bar_event(1, Stage::Extract, 300, total), t0 + Duration::from_secs(1));
		state.tick(t0 + Duration::from_secs(1));
		assert_eq!(state.finished_count, 0);
		_assert_rate(state.download_rate, 500.0);
		_assert_rate(state.extract_rate, 300.0);
		assert_eq!(state.rows.len(), 2);
		// tool 1 completes and leaves the extraction rate empty, tool 0 averages over two seconds
		state.update(bar_finished(1), t0 + Duration::from_secs(2));
		state.tick(t0 + Duration::from_secs(2));
		assert_eq!(state.finished_count, 1);
		_assert_rate(state.download_rate, 250.0);
		_assert_rate(state.extract_rate, 0.0);
		assert_eq!(state.rows.len(), 1);
	}

	#[test]
	fn combines_component_metrics_by_stage() {
		let mut state = State::new(vec!["core:rust@1.100.1".to_owned()]);
		let total = 1000;
		let t0 = Instant::now();
		// the tool's own event at 0s does not start its download clock, cargo's start at 1s does
		state.update(bar_event(0, Stage::Download, 0, 0), t0);
		state.update(_component("cargo", Stage::Download, 0, total), t0 + Duration::from_secs(1));
		state.update(_component("rustc", Stage::Download, 0, total), t0 + Duration::from_secs(2));
		// cargo moves on to extracting while rustc still downloads
		state.update(_component("cargo", Stage::Extract, 0, total), t0 + Duration::from_secs(3));
		state.update(_component("rustc", Stage::Download, 500, total), t0 + Duration::from_secs(3));
		state.tick(t0 + Duration::from_secs(3));
		let tool = &state.rows[&0];
		assert_eq!(tool.stage, Stage::Download);
		// the download counts from cargo's start and includes its completed bytes
		let download = &tool.metrics[&Stage::Download];
		assert_eq!((download.done, download.total), (1500, 2000));
		_assert_rate(download.rate, 750.0);
		_assert_rate(state.download_rate, 750.0);
		// the tool shows the extract stage of cargo because rustc is queued
		state.update(_component("cargo", Stage::Extract, 600, total), t0 + Duration::from_secs(4));
		state.update(_component("rustc", Stage::Download, total, total), t0 + Duration::from_secs(4));
		assert_eq!(state.rows[&0].stage, Stage::Extract);
		// when rustc starts extracting, the tool's extract rate still counts from cargo's start
		state.update(_component("rustc", Stage::Extract, 0, total), t0 + Duration::from_secs(5));
		state.tick(t0 + Duration::from_secs(5));
		let tool = &state.rows[&0];
		assert_eq!(tool.stage, Stage::Extract);
		let extract = &tool.metrics[&Stage::Extract];
		assert_eq!((extract.done, extract.total), (600, 2000));
		_assert_rate(extract.rate, 300.0);
		_assert_rate(state.download_rate, 0.0);
		_assert_rate(state.extract_rate, 300.0);
	}
}
