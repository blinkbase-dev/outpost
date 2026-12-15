use std::fmt::Display;
use std::str::FromStr;

use serde::de::Error;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use toml_edit::visit_mut::{self, VisitMut};
use toml_edit::{Array, Item, KeyMut, Table, Value};

pub(crate) fn to_toml_string<T: Serialize>(value: &T) -> Result<String, toml_edit::ser::Error> {
	let mut document = toml_edit::ser::to_document(value)?;
	PrettyLayout::default().visit_document_mut(&mut document);
	Ok(document.to_string())
}

// toml has no null so an empty string stands for none
pub(crate) mod empty_as_none {
	use super::*;

	pub(crate) fn serialize<S, T>(value: &Option<T>, serializer: S) -> Result<S::Ok, S::Error>
	where
		S: Serializer,
		T: Display,
	{
		match value {
			Some(value) => serializer.collect_str(value),
			None => serializer.serialize_str(""),
		}
	}

	pub(crate) fn deserialize<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
	where
		D: Deserializer<'de>,
		T: FromStr<Err: Display>,
	{
		let text = String::deserialize(deserializer)?;
		if text.trim().is_empty() {
			return Ok(None);
		}
		text.parse().map(Some).map_err(D::Error::custom)
	}
}

// npm keeps os, cpu and libc as written in package.json, either a string or a list
pub(crate) fn string_or_list<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<String>, D::Error> {
	#[derive(Deserialize)]
	#[serde(untagged)]
	enum StringOrList {
		String(String),
		List(Vec<String>),
	}
	Ok(match StringOrList::deserialize(deserializer)? {
		StringOrList::String(value) => vec![value],
		StringOrList::List(values) => values,
	})
}

#[derive(Default)]
struct PrettyLayout {
	in_packages: bool,
	in_value: bool,
	array_depth: usize,
}

impl VisitMut for PrettyLayout {
	fn visit_table_mut(&mut self, node: &mut Table) {
		// reset the spacing around the header
		node.decor_mut().clear();
		// skip the header when the table only holds other tables, but keep it on empty tables
		if !node.is_empty() {
			node.set_implicit(true);
		}
		visit_mut::visit_table_mut(self, node);
	}

	fn visit_table_like_kv_mut(&mut self, key: KeyMut<'_>, node: &mut Item) {
		if !matches!(key.get(), "npm_packages" | "pypi_packages") {
			return visit_mut::visit_table_like_kv_mut(self, key, node);
		}
		// npm and pypi tools lock many packages so each one stays on a single line
		let item = std::mem::take(node);
		*node = item.into_table().map(Item::Table).unwrap_or_else(|item| item);
		self.in_packages = true;
		visit_mut::visit_table_like_kv_mut(self, key, node);
		self.in_packages = false;
	}

	fn visit_item_mut(&mut self, node: &mut Item) {
		// write inline tables and arrays of inline tables as sections unless inside a value
		if !self.in_value && !self.in_packages {
			let item = std::mem::take(node);
			let item = item.into_table().map(Item::Table).unwrap_or_else(|item| item);
			*node = item.into_array_of_tables().map(Item::ArrayOfTables).unwrap_or_else(|item| item);
		}
		visit_mut::visit_item_mut(self, node);
	}

	fn visit_value_mut(&mut self, node: &mut Value) {
		node.decor_mut().clear();
		let in_value = std::mem::replace(&mut self.in_value, true);
		visit_mut::visit_value_mut(self, node);
		self.in_value = in_value;
	}

	fn visit_array_mut(&mut self, node: &mut Array) {
		// visit the items first since visiting clears the indent set below
		self.array_depth += 1;
		visit_mut::visit_array_mut(self, node);
		self.array_depth -= 1;
		if node.len() < 2 || self.in_packages {
			node.set_trailing("");
			node.set_trailing_comma(false);
		} else {
			// items of nested arrays are indented one more space per level
			let indent = " ".repeat(self.array_depth);
			for item in node.iter_mut() {
				item.decor_mut().set_prefix(format!("\n{indent} "));
			}
			node.set_trailing(format!("\n{indent}"));
			node.set_trailing_comma(true);
		}
	}
}

#[cfg(test)]
mod unit_tests {
	use indexmap::IndexMap;
	use indoc::indoc;
	use serde::Deserialize;

	use super::*;

	fn _document() -> Document {
		Document {
			text: "a".to_owned(),
			empty: Vec::new(),
			single: vec!["a".to_owned()],
			multiple: vec!["a".to_owned(), "b".to_owned()],
			tables: IndexMap::from([("github_a_b/1.0.0".to_owned(), Entry {
				version: "1.0.0".to_owned(),
				binaries: vec!["bin/a".to_owned(), "bin/b".to_owned()],
			})]),
			empty_table: IndexMap::new(),
			entries: vec![
				Entry {
					version: "1.0.0".to_owned(),
					binaries: vec!["a".to_owned()],
				},
				Entry {
					version: "2.0.0".to_owned(),
					binaries: vec!["a".to_owned(), "b".to_owned()],
				},
			],
		}
	}

	fn _grid() -> Grid {
		Grid {
			rows: vec![vec![Point { x: 0, y: 0 }, Point { x: 1, y: 0 }], vec![Point { x: 0, y: 1 }]],
		}
	}

	#[derive(Debug, PartialEq, Serialize, Deserialize)]
	struct Document {
		text: String,
		empty: Vec<String>,
		single: Vec<String>,
		multiple: Vec<String>,
		tables: IndexMap<String, Entry>,
		empty_table: IndexMap<String, String>,
		entries: Vec<Entry>,
	}

	#[derive(Debug, PartialEq, Serialize, Deserialize)]
	struct Entry {
		version: String,
		binaries: Vec<String>,
	}

	#[derive(Debug, PartialEq, Serialize, Deserialize)]
	struct Grid {
		rows: Vec<Vec<Point>>,
	}

	#[derive(Debug, PartialEq, Serialize, Deserialize)]
	struct Point {
		x: i64,
		y: i64,
	}

	#[test]
	fn round_trips_through_toml() {
		// a multiline string keeps its leading spaces
		let mut document = _document();
		document.text = "a\n    b".to_owned();
		let text = to_toml_string(&document).unwrap();
		assert_eq!(::toml::from_str::<Document>(&text).unwrap(), document, "{text}");

		let grid = _grid();
		let text = to_toml_string(&grid).unwrap();
		assert_eq!(::toml::from_str::<Grid>(&text).unwrap(), grid, "{text}");
	}

	#[test]
	fn writes_tables_as_sections_and_arrays_one_item_per_line() {
		// the parent of tables skips its header and an empty table keeps it
		let expected = indoc! {r#"
		text = "a"
		empty = []
		single = ["a"]
		multiple = [
		 "a",
		 "b",
		]

		[tables."github_a_b/1.0.0"]
		version = "1.0.0"
		binaries = [
		 "bin/a",
		 "bin/b",
		]

		[empty_table]

		[[entries]]
		version = "1.0.0"
		binaries = ["a"]

		[[entries]]
		version = "2.0.0"
		binaries = [
		 "a",
		 "b",
		]
		"#};
		assert_eq!(to_toml_string(&_document()).unwrap(), expected);
	}

	#[test]
	fn writes_tables_inside_arrays_inline() {
		// tables nested in arrays cannot be sections and nested arrays keep their indent
		let expected = indoc! {"
		rows = [
		 [
		  { x = 0, y = 0 },
		  { x = 1, y = 0 },
		 ],
		 [{ x = 0, y = 1 }],
		]
		"};
		assert_eq!(to_toml_string(&_grid()).unwrap(), expected);
	}
}
