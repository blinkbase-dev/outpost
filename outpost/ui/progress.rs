use std::collections::BTreeMap;
use std::io::IsTerminal;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use console::Term;

use super::_screen::Screen;

const DRAW_INTERVAL: Duration = Duration::from_millis(100);

pub(crate) struct ProgressBar<S: Screen = Term> {
	screen: Option<S>,
	draw_interval: Duration,
	inner: Mutex<Inner>,
}

struct Inner {
	state: State,
	drawn_lines: usize,
	last_draw: Instant,
}

impl ProgressBar {
	pub(crate) fn new(labels: Vec<String>) -> Self {
		let screen = std::io::stderr().is_terminal().then(Term::stderr);
		Self::with_screen(labels, screen, DRAW_INTERVAL)
	}
}

impl<S: Screen> ProgressBar<S> {
	// skip events without a screen
	fn with_screen(labels: Vec<String>, screen: Option<S>, draw_interval: Duration) -> Self {
		Self {
			screen,
			draw_interval,
			inner: Mutex::new(Inner {
				state: State::new(labels),
				drawn_lines: 0,
				// backdate the last draw so the first record draws
				last_draw: Instant::now().checked_sub(draw_interval).unwrap_or_else(Instant::now),
			}),
		}
	}

	pub(crate) fn record(&self, event: ProgressEvent) {
		let Some(screen) = &self.screen else {
			return;
		};
		let mut inner = self.inner.lock().unwrap();
		// many packages can finish at once before a long wait, so only byte events are throttled
		let throttled = event.unit == Unit::Bytes;
		inner.state.update(event, Instant::now());
		if throttled && inner.last_draw.elapsed() < self.draw_interval {
			return;
		}
		let (height, columns) = screen.size();
		let lines = draw(&inner.state, columns as usize, height as usize);
		inner.drawn_lines = Self::_write(screen, &lines, inner.drawn_lines);
		inner.last_draw = Instant::now();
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
		if let Ok(inner) = self.inner.lock() {
			screen.clear_last_lines(inner.drawn_lines);
			screen.flush();
		}
	}
}

fn draw(state: &State, width: usize, height: usize) -> Vec<String> {
	let mut lines = vec![draw_header(&state.header())];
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
	finished: Vec<bool>,
	done: usize,
}

impl State {
	fn new(labels: Vec<String>) -> Self {
		let finished = vec![false; labels.len()];
		Self {
			labels,
			rows: BTreeMap::new(),
			components: BTreeMap::new(),
			finished,
			done: 0,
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
					row.rate = 0.0;
					row.finished = true;
				}
				self._sum_components(event.index);
				return;
			}
			// tools that failed before reporting have no row but still count
			self.rows.remove(&event.index);
			self.components.remove(&event.index);
			self.finished[event.index] = true;
			self.done += 1;
			return;
		}
		let new_row = |label| Row {
			label,
			stage: event.stage,
			subject: String::new(),
			done: 0,
			total: event.total,
			unit: event.unit,
			rate: 0.0,
			last_update: now,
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
		if row.stage != event.stage || (event.total > 0 && event.done >= event.total) {
			row.rate = 0.0;
		} else {
			// compute the rate as an exponential moving average of the bytes per second between events
			let elapsed = now.saturating_duration_since(row.last_update).as_secs_f64();
			if elapsed > 0.0 {
				let instant = event.done.saturating_sub(row.done) as f64 / elapsed;
				row.rate = if row.rate == 0.0 { instant } else { row.rate * 0.7 + instant * 0.3 };
			}
		}
		row.stage = event.stage;
		row.subject = event.subject;
		row.done = event.done;
		row.total = event.total;
		row.last_update = now;
		self._sum_components(event.index);
	}

	// overwrite the tool row with the combined stage, bytes and rate of its components
	fn _sum_components(&mut self, index: usize) {
		let Some(components) = self.components.get(&index) else {
			return;
		};
		let Some(tool) = self.rows.get_mut(&index) else {
			debug_assert!(false, "components without a tool row at index {index}");
			return;
		};
		// show the earliest stage of the unfinished components
		tool.stage = components.values().filter(|row| !row.finished).map(|row| row.stage).min().unwrap_or(tool.stage);
		tool.done = 0;
		tool.total = 0;
		tool.rate = 0.0;
		// count components finished or past that stage as done
		for component in components.values() {
			tool.total += component.total;
			if component.stage == tool.stage && !component.finished {
				tool.done += component.done;
				tool.rate += component.rate;
			} else {
				tool.done += component.total;
			}
		}
	}

	fn header(&self) -> Header {
		let mut download_rate = 0.0;
		let mut extract_rate = 0.0;
		// sum component rates instead of the tool row since components can be in different stages
		let rows = self.rows.iter().flat_map(|(index, tool)| match self.components.get(index) {
			Some(components) => components.values().collect(),
			None => vec![tool],
		});
		for row in rows {
			match row.stage {
				Stage::Download => download_rate += row.rate,
				Stage::Extract => extract_rate += row.rate,
				Stage::Install => {}
			}
		}
		Header {
			done: self.done,
			total: self.labels.len(),
			download_rate,
			extract_rate,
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
fn draw_header(header: &Header) -> String {
	let mut line = format!("{}/{}", header.done, header.total);
	if header.download_rate > 0.0 {
		line.push_str(&format!("  dl {}/s", _format_bytes(header.download_rate)));
	}
	if header.extract_rate > 0.0 {
		line.push_str(&format!("  ex {}/s", _format_bytes(header.extract_rate)));
	}
	line
}

struct Header {
	done: usize,
	total: usize,
	download_rate: f64,
	extract_rate: f64,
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
	let stage = match row.stage {
		Stage::Download if row.total > 0 && row.done >= row.total => "queued",
		Stage::Download => "downloading",
		Stage::Extract => "extracting",
		Stage::Install => "installing",
	};
	if row.done == 0 && row.total == 0 {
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
	let speed = format!("{}/s", _format_bytes(row.rate));
	let (amount, speed) = match row.unit {
		Unit::Bytes if row.total == 0 => (_format_bytes(row.done as f64), speed),
		Unit::Bytes => (format!("{}/{}", _format_bytes(row.done as f64), _format_bytes(row.total as f64)), speed),
		Unit::Packages => (format!("{}/{}", row.done, row.total), String::new()),
	};
	// rows with an unknown total or a package count display the subject instead of a bar
	if row.total == 0 || row.unit == Unit::Packages {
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
	let ratio = row.done.min(row.total) as f64 / row.total as f64;
	let filled = (ratio * bar_cells as f64).round() as usize;
	let bar = format!("[{}{}]", "#".repeat(filled), "-".repeat(bar_cells - filled));
	let eta = _format_eta(row.total.saturating_sub(row.done) as f64 / row.rate);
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
	done: u64,
	total: u64,
	unit: Unit,
	rate: f64,
	last_update: Instant,
	finished: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Stage {
	Download,
	Extract,
	Install,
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
	use crate::ui::_fixtures::{bar_event, bar_finished};
	use crate::ui::_screen::FakeScreen;

	fn _assert_downloading(line: &str, label: &str) {
		assert!(line.starts_with(label), "expected {label}, got {line:?}");
		assert!(line.contains("downloading"), "expected downloading, got {line:?}");
	}

	#[test]
	fn redraws_each_record_in_place() {
		let screen = FakeScreen::new(24, 80);
		let labels = vec!["github:owner/zero@v1".to_owned(), "github:owner/one@v1".to_owned()];
		let bar = ProgressBar::with_screen(labels, Some(screen.clone()), Duration::ZERO);
		let total = 1000;
		// start both downloads and finish extracting tool 0
		bar.record(bar_event(0, Stage::Download, 0, total));
		bar.record(bar_event(1, Stage::Download, 0, total));
		bar.record(bar_finished(0));
		let frames = screen.frames();
		assert_eq!(frames.len(), 3);
		// starting tool 0 draws the header and its row
		assert_eq!(frames[0].len(), 2);
		assert_eq!(frames[0][0], "0/2");
		_assert_downloading(&frames[0][1], "github:owner/zero@v1");
		// starting tool 1 adds its row below tool 0
		assert_eq!(frames[1].len(), 3);
		assert_eq!(frames[1][0], "0/2");
		_assert_downloading(&frames[1][1], "github:owner/zero@v1");
		_assert_downloading(&frames[1][2], "github:owner/one@v1");
		// finishing tool 0 shrinks the frame so a stale row means the clear count was wrong
		assert_eq!(frames[2].len(), 2);
		assert_eq!(frames[2][0], "1/2");
		_assert_downloading(&frames[2][1], "github:owner/one@v1");
		// drop clears the last frame
		drop(bar);
		assert!(screen.lines().is_empty(), "screen not cleared: {:?}", screen.lines());
		assert_eq!(screen.frames().last(), Some(&Vec::new()));
	}

	#[test]
	fn throttles_only_byte_records() {
		let screen = FakeScreen::new(24, 80);
		let labels = vec!["github:owner/zero@v1".to_owned(), "npm:eslint@9.39.3".to_owned()];
		let bar = ProgressBar::with_screen(labels, Some(screen.clone()), Duration::MAX);
		let total = 1000;
		// carry tool 0 through both stages
		bar.record(bar_event(0, Stage::Download, 0, total));
		bar.record(bar_event(0, Stage::Download, total, total));
		bar.record(bar_finished(0));
		assert!(screen.frames().is_empty(), "drew {:?}", screen.frames());
		// install two packages of tool 1
		for done in [1, 2] {
			let mut event = bar_event(1, Stage::Install, done, 86);
			event.unit = Unit::Packages;
			bar.record(event);
		}
		let frames = screen.frames();
		assert_eq!(frames.len(), 2);
		// the skipped records still counted tool 0 as done
		assert_eq!(frames[0][0], "1/2");
		assert!(frames[0][1].contains(" 1/86"), "expected 1/86, got {:?}", frames[0][1]);
		assert!(frames[1][1].contains(" 2/86"), "expected 2/86, got {:?}", frames[1][1]);
	}
}

#[cfg(test)]
mod draw_tests {
	use std::time::{Duration, Instant};

	use indoc::indoc;

	use super::*;
	use crate::ui::_fixtures::{bar_event, bar_finished};

	fn _row() -> Row {
		Row {
			label: "github:owner/repo@v1.2.3".to_owned(),
			stage: Stage::Download,
			subject: String::new(),
			done: 1024 * 1024,
			total: 2 * 1024 * 1024,
			unit: Unit::Bytes,
			rate: 6.0 * 1024.0 * 1024.0,
			last_update: Instant::now(),
			finished: false,
		}
	}

	#[test]
	fn draws_at_exact_width_boundaries() {
		let mut subject_row = _row();
		subject_row.subject = "subject".to_owned();
		subject_row.total = 0;
		let mut package_row = _row();
		package_row.stage = Stage::Install;
		package_row.subject = "@eslint/js".to_owned();
		package_row.done = 42;
		package_row.total = 86;
		package_row.unit = Unit::Packages;
		let mut sizeless_row = _row();
		sizeless_row.subject = "subject".to_owned();
		sizeless_row.done = 0;
		sizeless_row.total = 0;
		let rows = [_row(), subject_row, package_row, sizeless_row];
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
	fn draws_header_first_and_index_order() {
		let mut state = State::new(vec![
			"github:owner/zero@v1".to_owned(),
			"github:owner/one@v1".to_owned(),
			"github:owner/two@v1".to_owned(),
		]);
		let total = 1000;
		let t0 = Instant::now();
		// start tools 0 and 2 and leave tool 1 inactive
		state.update(bar_event(0, Stage::Download, 0, total), t0);
		state.update(bar_event(2, Stage::Download, 0, total), t0);
		let lines = draw(&state, 80, 24);
		assert_eq!(lines.len(), 3);
		assert_eq!(lines[0], "0/3");
		assert!(lines[1].starts_with("github:owner/zero@v1"));
		assert!(lines[2].starts_with("github:owner/two@v1"));
		assert!(lines.iter().all(|line| !line.contains("github:owner/one@v1")));
		// finishing tool 0 removes it and increments done
		state.update(bar_finished(0), t0 + Duration::from_secs(1));
		let lines = draw(&state, 80, 24);
		assert_eq!(lines.len(), 2);
		assert_eq!(lines[0], "1/3");
		assert!(lines[1].starts_with("github:owner/two@v1"));
		assert!(lines.iter().all(|line| !line.contains("github:owner/zero@v1")));
		// finishing tool 1 without a row still counts it
		state.update(bar_finished(1), t0 + Duration::from_secs(2));
		let lines = draw(&state, 80, 24);
		assert_eq!(lines.len(), 2);
		assert_eq!(lines[0], "2/3");
		assert!(lines[1].starts_with("github:owner/two@v1"));
	}

	#[test]
	fn draws_capped_rows_and_hidden_count() {
		let mut state = State::new((0..5).map(|index| format!("github:owner/{index}@v1")).collect());
		let total = 1000;
		let t0 = Instant::now();
		// start all five tools
		for index in 0..5 {
			state.update(bar_event(index, Stage::Download, 0, total), t0);
		}
		// a height of five draws four lines: the header, two rows, and the count
		let lines = draw(&state, 80, 5);
		assert_eq!(lines.len(), 4);
		assert_eq!(lines[0], "0/5");
		assert!(lines[1].starts_with("github:owner/0@v1"));
		assert!(lines[2].starts_with("github:owner/1@v1"));
		assert_eq!(lines[3], "+3 more");
		// three lines fit only the header and the hidden row count
		assert_eq!(draw(&state, 80, 3), ["0/5", "+5 more"]);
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

	#[test]
	fn tracks_one_tool_through_both_stages() {
		let mut state = State::new(vec!["github:owner/repo@v1.2.3".to_owned()]);
		let total = 2000;
		let t0 = Instant::now();
		// create the download row
		state.update(bar_event(0, Stage::Download, 0, total), t0);
		let row = &state.rows[&0];
		assert_eq!(row.label, "github:owner/repo@v1.2.3");
		assert_eq!(row.stage, Stage::Download);
		assert_eq!(row.done, 0);
		assert_eq!(row.total, total);
		_assert_rate(row.rate, 0.0);
		// samples are one second apart, so each rate is a byte delta
		state.update(bar_event(0, Stage::Download, 500, total), t0 + Duration::from_secs(1));
		let row = &state.rows[&0];
		assert_eq!(row.done, 500);
		_assert_rate(row.rate, 500.0);
		// the exponential average smooths the next sample
		state.update(bar_event(0, Stage::Download, 1500, total), t0 + Duration::from_secs(2));
		let row = &state.rows[&0];
		assert_eq!(row.done, 1500);
		_assert_rate(row.rate, 650.0);
		// a completed download has no rate
		state.update(bar_event(0, Stage::Download, total, total), t0 + Duration::from_secs(3));
		let row = &state.rows[&0];
		assert_eq!(row.stage, Stage::Download);
		assert_eq!(row.done, total);
		_assert_rate(row.rate, 0.0);
		// the stage change resets the row
		state.update(bar_event(0, Stage::Extract, 0, total), t0 + Duration::from_secs(4));
		let row = &state.rows[&0];
		assert_eq!(row.stage, Stage::Extract);
		assert_eq!(row.done, 0);
		assert_eq!(row.total, total);
		_assert_rate(row.rate, 0.0);
		// the extraction rate is the byte delta
		state.update(bar_event(0, Stage::Extract, 500, total), t0 + Duration::from_secs(5));
		let row = &state.rows[&0];
		assert_eq!(row.done, 500);
		_assert_rate(row.rate, 500.0);
		// finishing removes the row
		state.update(bar_finished(0), t0 + Duration::from_secs(6));
		assert!(state.rows.is_empty());
		let header = state.header();
		assert_eq!(header.done, 1);
		assert_eq!(header.total, 1);
		assert_eq!(header.download_rate, 0.0);
		assert_eq!(header.extract_rate, 0.0);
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
		let header = state.header();
		assert_eq!(header.done, 0);
		assert_eq!(header.total, 2);
		_assert_rate(header.download_rate, 500.0);
		_assert_rate(header.extract_rate, 300.0);
		assert_eq!(state.rows.len(), 2);
		// tool 1 completes and leaves the extraction rate empty
		state.update(bar_finished(1), t0 + Duration::from_secs(2));
		let header = state.header();
		assert_eq!(header.done, 1);
		assert_eq!(header.total, 2);
		_assert_rate(header.download_rate, 500.0);
		_assert_rate(header.extract_rate, 0.0);
		assert_eq!(state.rows.len(), 1);
	}
}
