use std::collections::BTreeMap;
use std::str::CharIndices;
use std::{fmt, mem};

use regex::{Regex, regex};

// the subset of go text/template and sprig that the registry uses, anything else fails
pub struct AquaTemplate {
	source: String,
	nodes: Vec<Node>,
}

impl AquaTemplate {
	pub fn parse(source: &str) -> Result<Self, AquaTemplateError> {
		let nodes = Parser::new(source).parse().map_err(|message| AquaTemplateError::Parse {
			template: source.to_owned(),
			message,
		})?;
		Ok(Self {
			source: source.to_owned(),
			nodes,
		})
	}

	pub fn render(&self, input: &AquaTemplateInput) -> Result<String, AquaTemplateError> {
		let mut output = String::new();
		for node in &self.nodes {
			node.write(input, &mut output).map_err(|message| AquaTemplateError::Render {
				template: self.source.clone(),
				message,
			})?;
		}
		Ok(output)
	}
}

#[derive(Default)]
pub struct AquaTemplateInput<'a> {
	pub version: Option<&'a str>,
	pub semver: Option<&'a str>,
	pub goos: Option<&'a str>,
	pub goarch: Option<&'a str>,
	pub os: Option<&'a str>,
	pub arch: Option<&'a str>,
	pub format: Option<&'a str>,
	pub file_name: Option<&'a str>,
	pub asset: Option<&'a str>,
	pub asset_without_ext: Option<&'a str>,
	pub asset_url: Option<&'a str>,
	pub vars: Option<&'a BTreeMap<String, String>>,
}

impl<'a> AquaTemplateInput<'a> {
	fn get(&self, key: &str) -> Value<'a> {
		let value = match key {
			"Version" => self.version,
			"SemVer" => self.semver,
			"GOOS" => self.goos,
			"GOARCH" => self.goarch,
			"OS" => self.os,
			"Arch" => self.arch,
			"Format" => self.format,
			"FileName" => self.file_name,
			"Asset" => self.asset,
			"AssetWithoutExt" => self.asset_without_ext,
			"AssetURL" => self.asset_url,
			"Vars" => return self.vars.map_or(Value::Missing, Value::Vars),
			_ => None,
		};
		value.map_or(Value::Missing, |value| Value::String(value.to_owned()))
	}
}

struct Lexer<'a> {
	source: &'a str,
	position: usize,
	in_action: bool,
	trim_right: bool, // the last action closed with -}}, so the whitespace after it is trimmed
}

impl<'a> Lexer<'a> {
	fn new(source: &'a str) -> Self {
		Self {
			source,
			position: 0,
			in_action: false,
			trim_right: false,
		}
	}

	fn lex(&mut self) -> Result<Token, String> {
		// an action is the code between {{ and }}, as trimV .Version in gh_{{trimV .Version}}_{{.OS}}
		if self.in_action {
			return self.lex_action();
		}
		// text is everything outside the actions and is copied as is, as gh_ and _ in gh_{{trimV .Version}}_{{.OS}}
		Ok(Token {
			kind: self.lex_text(),
			spaced: false,
		})
	}

	fn lex_text(&mut self) -> TokenKind {
		let rest = &self.source[self.position..];
		let text_end = rest.find("{{").unwrap_or(rest.len());
		let trim_left = rest[text_end..].strip_prefix("{{-").is_some_and(|after| after.starts_with(SPACES));
		let mut text = &rest[..text_end];
		if mem::take(&mut self.trim_right) {
			text = text.trim_start_matches(SPACES);
		}
		if trim_left {
			text = text.trim_end_matches(SPACES);
		}
		if !text.is_empty() {
			self.position += text_end;
			return TokenKind::Text(text.to_owned());
		}
		if text_end == rest.len() {
			self.position = self.source.len();
			return TokenKind::Eof;
		}
		self.position += text_end + if trim_left { 3 } else { 2 }; // past {{- or {{, the whitespace after is left to lex_action
		self.in_action = true;
		TokenKind::Open
	}

	fn lex_action(&mut self) -> Result<Token, String> {
		let rest = &self.source[self.position..];
		let start = rest.trim_start_matches(SPACES);
		let spaced = rest.len() > start.len();
		self.position += rest.len() - start.len();
		let kind = if spaced && start.starts_with("-}}") {
			self.position += 3;
			self.in_action = false;
			self.trim_right = true;
			TokenKind::Close
		} else if start.starts_with("}}") {
			self.position += 2;
			self.in_action = false;
			TokenKind::Close
		} else {
			match start.chars().next() {
				None => return Err("unclosed action".to_owned()),
				Some('(') => self.symbol(TokenKind::LeftParen),
				Some(')') => self.symbol(TokenKind::RightParen),
				Some('|') => self.symbol(TokenKind::Pipe),
				Some('.') => self.lex_fields()?,
				Some('"') => self.lex_string()?,
				Some('`') => self.lex_raw_string()?,
				Some(c) if c == '-' || c.is_ascii_digit() => self.lex_int()?,
				Some(c) if c == '_' || c.is_ascii_alphabetic() => TokenKind::Identifier(self.take_while(_is_identifier).to_owned()),
				Some(c) => return Err(format!("unexpected '{c}' in action")),
			}
		};
		Ok(Token { kind, spaced })
	}

	fn symbol(&mut self, kind: TokenKind) -> TokenKind {
		self.position += 1;
		kind
	}

	fn lex_fields(&mut self) -> Result<TokenKind, String> {
		let mut fields = Vec::new();
		loop {
			self.position += 1;
			let field = self.take_while(_is_identifier);
			match field.chars().next() {
				// a bare . prints all the template data instead of one value, and the registry never does that
				None if fields.is_empty() => return Err("'.' is not supported".to_owned()),
				None => return Err("missing field name after '.'".to_owned()),
				// a trailing . as in .Vars. and a number as in .5 are rejected here
				Some(c) if c.is_ascii_digit() => return Err(format!("number '.{field}' is not supported")),
				// a chain like .Vars.foo is one token, each pass reads one .name
				Some(_) => fields.push(field.to_owned()),
			}
			if !self.source[self.position..].starts_with('.') {
				return Ok(TokenKind::Field(fields));
			}
		}
	}

	fn lex_string(&mut self) -> Result<TokenKind, String> {
		let mut chars = self.source[self.position + 1..].char_indices();
		let mut value = String::new();
		while let Some((index, c)) = chars.next() {
			match c {
				'"' => {
					self.position += index + 2; // the string plus its two quotes
					return Ok(TokenKind::String(value));
				}
				'\n' => break,
				'\\' => value.push(_escape(&mut chars)?),
				c => value.push(c),
			}
		}
		Err("unterminated string".to_owned())
	}

	fn lex_raw_string(&mut self) -> Result<TokenKind, String> {
		let rest = &self.source[self.position + 1..];
		let end = rest.find('`').ok_or_else(|| "unterminated raw string".to_owned())?;
		self.position += end + 2;
		Ok(TokenKind::String(rest[..end].replace('\r', "")))
	}

	fn lex_int(&mut self) -> Result<TokenKind, String> {
		let start = self.position;
		if self.source[start..].starts_with('-') {
			self.position += 1;
		}
		let digits = self.take_while(|c| c.is_ascii_digit());
		// a - without digits is a trim marker missing its space, as in {{-.OS}} or {{.OS-}}
		if digits.is_empty() {
			return Err("unexpected '-', a trim marker needs a space as in {{- or -}}".to_owned());
		}
		let text = &self.source[start..self.position];
		let next = self.source[self.position..].chars().next();
		// only plain decimal ints, go also reads octal 010, 0x/0o/0b prefixes, 1_000, floats, 'a' and 1i
		// the registry uses none of them, so they fail rather than render a different number than aqua
		if (digits.len() > 1 && digits.starts_with('0')) || next.is_some_and(|c| c == '.' || _is_identifier(c)) {
			return Err(format!("number '{text}' is not supported"));
		}
		text.parse().map(TokenKind::Int).map_err(|_| format!("number '{text}' is out of range"))
	}

	fn take_while(&mut self, accept: impl Fn(char) -> bool) -> &'a str {
		let rest = &self.source[self.position..];
		let end = rest.find(|c: char| !accept(c)).unwrap_or(rest.len());
		self.position += end;
		&rest[..end]
	}
}

struct Token {
	kind: TokenKind,
	spaced: bool,
}

#[derive(Debug)]
enum TokenKind {
	Text(String),
	Open,
	LeftParen,
	RightParen,
	Pipe,
	Field(Vec<String>),
	String(String),
	Int(i64),
	Identifier(String),
	Close,
	Eof,
}

const SPACES: [char; 4] = [' ', '\t', '\r', '\n'];

struct Parser<'a> {
	lexer: Lexer<'a>,
	lookahead: Option<Token>,
}

impl<'a> Parser<'a> {
	fn new(source: &'a str) -> Self {
		Self {
			lexer: Lexer::new(source),
			lookahead: None,
		}
	}

	fn parse(mut self) -> Result<Vec<Node>, String> {
		match self.parse_nodes()? {
			(nodes, Terminator::Eof) => Ok(nodes),
			(_, Terminator::Else) => Err("unexpected {{else}}".to_owned()),
			(_, Terminator::End) => Err("unexpected {{end}}".to_owned()),
		}
	}

	fn parse_nodes(&mut self) -> Result<(Vec<Node>, Terminator), String> {
		let mut nodes = Vec::new();
		loop {
			match self.next()?.kind {
				TokenKind::Text(text) => nodes.push(Node::Text(text)),
				TokenKind::Open => match self.keyword()? {
					None => nodes.push(Node::Action(self.parse_pipeline(false)?)),
					Some("if") => nodes.push(self.parse_if()?),
					Some("else") => return Ok((nodes, Terminator::Else)),
					Some("end") => return Ok((nodes, Terminator::End)),
					Some("nil") => return Err("unexpected keyword 'nil'".to_owned()),
					Some(keyword) => return Err(format!("keyword '{keyword}' is not supported")),
				},
				TokenKind::Eof => return Ok((nodes, Terminator::Eof)),
				kind => return Err(format!("unexpected {kind:?} outside an action")),
			}
		}
	}

	// a pipeline sits in {{ }} and ends at }}, or in ( ) as an operand and ends at )
	// a pipeline in ( ) can hold another one, as in {{index (splitList "." (trimV .Version)) 0}}
	fn parse_pipeline(&mut self, in_parens: bool) -> Result<Pipeline, String> {
		let mut commands = vec![self.parse_command()?];
		loop {
			match self.next()?.kind {
				TokenKind::Pipe => commands.push(self.parse_command()?),
				TokenKind::Close if !in_parens => return Ok(Pipeline { commands }),
				TokenKind::RightParen if in_parens => return Ok(Pipeline { commands }),
				kind => return Err(format!("unexpected {kind:?} in pipeline")),
			}
		}
	}

	fn parse_if(&mut self) -> Result<Node, String> {
		let mut branches = Vec::new();
		let mut condition = self.parse_pipeline(false)?;
		let otherwise = loop {
			let (body, terminator) = self.parse_nodes()?;
			branches.push((condition, body));
			match terminator {
				Terminator::Else => match self.keyword()? {
					Some("if") => condition = self.parse_pipeline(false)?,
					Some("with") => return Err("'else with' is not supported".to_owned()),
					Some(keyword) => return Err(format!("unexpected keyword '{keyword}' after else")),
					None => {
						self.expect_close()?;
						let (otherwise, Terminator::End) = self.parse_nodes()? else {
							return Err("expected {{end}} after {{else}}".to_owned());
						};
						break otherwise;
					}
				},
				Terminator::End => break Vec::new(),
				Terminator::Eof => return Err("unexpected end of template, expected {{end}}".to_owned()),
			}
		};
		self.expect_close()?;
		Ok(Node::If { branches, otherwise })
	}

	fn parse_command(&mut self) -> Result<Command, String> {
		let function = match &self.peek()?.kind {
			TokenKind::Identifier(name) if KEYWORDS.contains(&name.as_str()) => return Err(format!("unexpected keyword '{name}'")),
			TokenKind::Identifier(name) if !matches!(name.as_str(), "true" | "false") => {
				Some(Function::parse(name).ok_or_else(|| format!("function '{name}' is not supported"))?)
			}
			_ => None,
		};
		if function.is_some() {
			self.lookahead = None;
		}
		let mut operands = Vec::new();
		while !matches!(self.peek()?.kind, TokenKind::Pipe | TokenKind::RightParen | TokenKind::Close) {
			operands.push(self.parse_operand()?);
		}
		if let Some(function) = function {
			return Ok(Command::Call(function, operands));
		}
		match operands.len() {
			0 => Err("missing value for command".to_owned()),
			1 => Ok(Command::Operand(operands.remove(0))),
			_ => Err("can't give argument to non-function".to_owned()),
		}
	}

	fn parse_operand(&mut self) -> Result<Operand, String> {
		match self.next()?.kind {
			TokenKind::LeftParen => {
				let pipeline = self.parse_pipeline(true)?;
				Ok(Operand::Pipeline(pipeline, self.chained_fields()?))
			}
			// only the first name is looked up in the input, the rest in the value before them
			TokenKind::Field(mut fields) => {
				let first = fields.remove(0); // the lexer never returns an empty field
				Ok(Operand::Field(first, fields))
			}
			TokenKind::String(value) => Ok(Operand::String(value)),
			TokenKind::Int(value) => Ok(Operand::Int(value)),
			TokenKind::Identifier(name) if name == "true" => Ok(Operand::Bool(true)),
			TokenKind::Identifier(name) if name == "false" => Ok(Operand::Bool(false)),
			TokenKind::Identifier(name) if name == "nil" => Err("keyword 'nil' is not supported".to_owned()),
			TokenKind::Identifier(name) if KEYWORDS.contains(&name.as_str()) => Err(format!("unexpected keyword '{name}'")),
			TokenKind::Identifier(name) => match Function::parse(&name) {
				Some(_) => Err(format!("function '{name}' is only supported at the start of a command, write ({name} …)")),
				None => Err(format!("function '{name}' is not supported")),
			},
			kind => Err(format!("unexpected {kind:?} in command")),
		}
	}

	fn peek(&mut self) -> Result<&mut Token, String> {
		match self.lookahead {
			Some(ref mut token) => Ok(token),
			None => Ok(self.lookahead.insert(self.lexer.lex()?)),
		}
	}

	fn next(&mut self) -> Result<Token, String> {
		match self.lookahead.take() {
			Some(token) => Ok(token),
			None => self.lexer.lex(),
		}
	}

	fn keyword(&mut self) -> Result<Option<&'static str>, String> {
		let keyword = match &self.peek()?.kind {
			TokenKind::Identifier(name) => KEYWORDS.iter().find(|&&keyword| keyword == name.as_str()).copied(),
			_ => None,
		};
		if keyword.is_some() {
			self.lookahead = None;
		}
		Ok(keyword)
	}

	fn expect_close(&mut self) -> Result<(), String> {
		match self.next()?.kind {
			TokenKind::Close => Ok(()),
			kind => Err(format!("unexpected {kind:?}, expected '}}}}'")),
		}
	}

	// a chained field reads from the parenthesized pipeline's result, as .Major in (semver .Version).Major
	fn chained_fields(&mut self) -> Result<Vec<String>, String> {
		match self.peek()? {
			Token {
				kind: TokenKind::Field(fields),
				spaced: false,
			} => {
				let fields = mem::take(fields);
				self.lookahead = None;
				Ok(fields)
			}
			_ => Ok(Vec::new()),
		}
	}
}

enum Terminator {
	Eof,
	Else,
	End,
}

const KEYWORDS: [&str; 11] = ["block", "break", "continue", "define", "else", "end", "if", "nil", "range", "template", "with"];

enum Node {
	Text(String),
	Action(Pipeline),
	If {
		branches: Vec<(Pipeline, Vec<Node>)>,
		otherwise: Vec<Node>,
	},
}

impl Node {
	fn write(&self, input: &AquaTemplateInput, output: &mut String) -> Result<(), String> {
		match self {
			Self::Text(text) => output.push_str(text),
			Self::Action(pipeline) => output.push_str(&pipeline.eval(input)?.to_string()),
			Self::If { branches, otherwise } => {
				let mut body = otherwise;
				for (condition, branch) in branches {
					if condition.eval(input)?.truth() {
						body = branch;
						break;
					}
				}
				for node in body {
					node.write(input, output)?;
				}
			}
		}
		Ok(())
	}
}

struct Pipeline {
	commands: Vec<Command>,
}

impl Pipeline {
	fn eval<'a>(&self, input: &AquaTemplateInput<'a>) -> Result<Value<'a>, String> {
		let mut piped = None;
		for command in &self.commands {
			piped = Some(command.eval(input, piped)?);
		}
		Ok(piped.unwrap_or(Value::Missing))
	}
}

enum Command {
	Call(Function, Vec<Operand>),
	Operand(Operand),
}

impl Command {
	// a piped value is the last argument of the next function
	fn eval<'a>(&self, input: &AquaTemplateInput<'a>, piped: Option<Value<'a>>) -> Result<Value<'a>, String> {
		match self {
			Self::Call(function @ (Function::And | Function::Or), operands) => {
				// and stops at the first false value, or at the first true one
				let stop_on = *function == Function::Or;
				let mut args = operands.iter().map(|operand| operand.eval(input)).chain(piped.map(Ok));
				let mut value = args
					.next()
					.ok_or_else(|| format!("wrong number of args for {}: want at least 1 got 0", function._name()))??;
				while value.truth() != stop_on {
					let Some(arg) = args.next() else {
						break;
					};
					value = arg?;
				}
				Ok(value)
			}
			Self::Call(function, operands) => {
				let args = operands.iter().map(|operand| operand.eval(input)).chain(piped.map(Ok));
				function.call(args.collect::<Result<_, _>>()?)
			}
			Self::Operand(_) if piped.is_some() => Err("can't give argument to non-function".to_owned()),
			Self::Operand(operand) => operand.eval(input),
		}
	}
}

#[derive(Clone, Copy, PartialEq)]
enum Function {
	And,
	Eq,
	Index,
	Ne,
	Not,
	Or,
	RegexFind,
	Replace,
	Semver,
	SplitList,
	Title,
	TrimPrefix,
	TrimSuffix,
	TrimV,
}

const FUNCTIONS: [(&str, Function); 14] = [
	("and", Function::And),
	("eq", Function::Eq),
	("index", Function::Index),
	("ne", Function::Ne),
	("not", Function::Not),
	("or", Function::Or),
	("regexFind", Function::RegexFind),
	("replace", Function::Replace),
	("semver", Function::Semver),
	("splitList", Function::SplitList),
	("title", Function::Title),
	("trimPrefix", Function::TrimPrefix),
	("trimSuffix", Function::TrimSuffix),
	("trimV", Function::TrimV),
];

impl Function {
	fn parse(name: &str) -> Option<Self> {
		FUNCTIONS
			.iter()
			.find_map(|&(function_name, function)| (function_name == name).then_some(function))
	}

	// the args come first and the value being worked on comes last so a pipe can pass it in
	fn call<'a>(self, args: Vec<Value<'a>>) -> Result<Value<'a>, String> {
		match self {
			Self::And | Self::Or => unreachable!("command eval handles and and or"),
			Self::Eq => {
				let (first, rest) = self._varargs(args)?;
				if rest.as_slice().is_empty() {
					return Err("missing argument for comparison".to_owned());
				}
				for other in rest {
					if first.equals(&other)? {
						return Ok(Value::Bool(true));
					}
				}
				Ok(Value::Bool(false))
			}
			Self::Index => {
				let (first, rest) = self._varargs(args)?;
				rest.into_iter().try_fold(first, Value::index)
			}
			Self::Ne => {
				let [left, right] = self._args(args)?;
				Ok(Value::Bool(!left.equals(&right)?))
			}
			Self::Not => {
				let [value] = self._args(args)?;
				Ok(Value::Bool(!value.truth()))
			}
			Self::RegexFind => {
				let [pattern, value] = self._string_args(args)?;
				let regex = Regex::new(&pattern).map_err(|error| format!("invalid regex '{pattern}':\n{error}"))?;
				Ok(Value::String(regex.find(&value).map_or("", |found| found.as_str()).to_owned()))
			}
			Self::Replace => {
				let [old, new, value] = self._string_args(args)?;
				Ok(Value::String(value.replace(&old, &new)))
			}
			Self::Semver => {
				let [value] = self._string_args(args)?;
				SemVer::parse(&value)
					.map(Value::SemVer)
					.ok_or_else(|| format!("invalid semantic version '{value}'"))
			}
			Self::SplitList => {
				let [separator, value] = self._string_args(args)?;
				Ok(Value::List(match separator.as_str() {
					"" => value.chars().map(String::from).collect(),
					separator => value.split(separator).map(str::to_owned).collect(),
				}))
			}
			// uppercases every letter that follows a separator
			Self::Title => {
				let [value] = self._string_args(args)?;
				let mut previous = ' ';
				let title = value.chars().map(|c| {
					let upper = _is_separator(previous);
					previous = c;
					let mut uppercase = c.to_uppercase();
					// a letter whose uppercase is more than one char is kept, as ß would become SS
					match (upper, uppercase.next(), uppercase.next()) {
						(true, Some(uppercase), None) => uppercase,
						_ => c,
					}
				});
				Ok(Value::String(title.collect()))
			}
			Self::TrimPrefix => {
				let [prefix, value] = self._string_args(args)?;
				Ok(Value::String(value.strip_prefix(prefix.as_str()).unwrap_or(&value).to_owned()))
			}
			Self::TrimSuffix => {
				let [suffix, value] = self._string_args(args)?;
				Ok(Value::String(value.strip_suffix(suffix.as_str()).unwrap_or(&value).to_owned()))
			}
			Self::TrimV => {
				let [value] = self._string_args(args)?;
				Ok(Value::String(value.strip_prefix('v').unwrap_or(&value).to_owned()))
			}
		}
	}

	fn _args<'a, const N: usize>(self, args: Vec<Value<'a>>) -> Result<[Value<'a>; N], String> {
		let count = args.len();
		args
			.try_into()
			.map_err(|_| format!("wrong number of args for {}: want {N} got {count}", self._name()))
	}

	fn _varargs<'a>(self, args: Vec<Value<'a>>) -> Result<(Value<'a>, std::vec::IntoIter<Value<'a>>), String> {
		let mut args = args.into_iter();
		let first = args
			.next()
			.ok_or_else(|| format!("wrong number of args for {}: want at least 1 got 0", self._name()))?;
		Ok((first, args))
	}

	fn _string_args<const N: usize>(self, args: Vec<Value>) -> Result<[String; N], String> {
		let mut strings = [const { String::new() }; N];
		for (index, arg) in self._args::<N>(args)?.into_iter().enumerate() {
			strings[index] = arg.into_string()?;
		}
		Ok(strings)
	}

	fn _name(self) -> &'static str {
		FUNCTIONS
			.iter()
			.find_map(|&(name, function)| (function == self).then_some(name))
			.unwrap_or_default()
	}
}

enum Operand {
	Pipeline(Pipeline, Vec<String>),
	Field(String, Vec<String>),
	String(String),
	Int(i64),
	Bool(bool),
}

impl Operand {
	fn eval<'a>(&self, input: &AquaTemplateInput<'a>) -> Result<Value<'a>, String> {
		match self {
			Self::Pipeline(pipeline, fields) => fields.iter().try_fold(pipeline.eval(input)?, |value, field| value.field(field)),
			Self::Field(first, rest) => rest.iter().try_fold(input.get(first), |value, field| value.field(field)),
			Self::String(value) => Ok(Value::String(value.clone())),
			Self::Int(value) => Ok(Value::Int(*value)),
			Self::Bool(value) => Ok(Value::Bool(*value)),
		}
	}
}

enum Value<'a> {
	Missing, // a key the input or vars don't have, go prints it as <no value>
	Bool(bool),
	Int(i64),
	Uint(u64),
	Vars(&'a BTreeMap<String, String>),
	SemVer(SemVer),
	List(Vec<String>),
	String(String),
}

impl<'a> Value<'a> {
	fn field(self, name: &str) -> Result<Self, String> {
		match (self, name) {
			(Self::Missing, _) => Ok(Self::Missing),
			(Self::Vars(vars), name) => Ok(vars.get(name).map_or(Self::Missing, |value| Self::String(value.clone()))),
			(Self::SemVer(version), "Major") => Ok(Self::Uint(version.major)),
			(Self::SemVer(version), "Minor") => Ok(Self::Uint(version.minor)),
			(Self::SemVer(version), "Patch") => Ok(Self::Uint(version.patch)),
			(value, name) => Err(format!("can't evaluate field {name} in type {}", value._kind())),
		}
	}

	fn index(self, index: Self) -> Result<Self, String> {
		match (self, index) {
			(Self::Vars(vars), Self::String(key)) => Ok(vars.get(&key).map_or(Self::Missing, |value| Self::String(value.clone()))),
			(Self::Vars(_), index) => Err(format!("expected a string key, got {}", index._kind())),
			(Self::List(mut values), index) if let Some(position) = index._integer() => match usize::try_from(position) {
				Ok(position) if position < values.len() => Ok(Self::String(values.swap_remove(position))),
				_ => Err(format!("index out of range: {position}")),
			},
			(item, index) => Err(format!("can't index item of type {} with {}", item._kind(), index._kind())),
		}
	}

	fn equals(&self, other: &Self) -> Result<bool, String> {
		match (self, other) {
			(Self::Missing, Self::Missing) => Ok(true),
			(Self::Missing, _) | (_, Self::Missing) => Ok(false),
			(Self::Bool(left), Self::Bool(right)) => Ok(left == right),
			(Self::String(left), Self::String(right)) => Ok(left == right),
			(left, right) => match (left._integer(), right._integer()) {
				(Some(left), Some(right)) => Ok(left == right),
				_ => Err(format!("can't compare {} with {}", left._kind(), right._kind())),
			},
		}
	}

	fn truth(&self) -> bool {
		match self {
			Self::Missing => false,
			Self::Bool(value) => *value,
			Self::Int(value) => *value != 0,
			Self::Uint(value) => *value != 0,
			Self::Vars(vars) => !vars.is_empty(),
			Self::SemVer(_) => true,
			Self::List(values) => !values.is_empty(),
			Self::String(value) => !value.is_empty(),
		}
	}

	fn into_string(self) -> Result<String, String> {
		match self {
			Self::String(value) => Ok(value),
			value => Err(format!("expected a string, got {}", value._kind())),
		}
	}

	fn _integer(&self) -> Option<i128> {
		match self {
			Self::Int(value) => Some(i128::from(*value)),
			Self::Uint(value) => Some(i128::from(*value)),
			_ => None,
		}
	}

	fn _kind(&self) -> &'static str {
		match self {
			Self::Missing => "missing",
			Self::Bool(_) => "bool",
			Self::Int(_) => "int",
			Self::Uint(_) => "uint",
			Self::Vars(_) => "vars",
			Self::SemVer(_) => "semver",
			Self::List(_) => "list",
			Self::String(_) => "string",
		}
	}
}

impl fmt::Display for Value<'_> {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Missing => f.write_str("<no value>"),
			Self::Bool(value) => write!(f, "{value}"),
			Self::Int(value) => write!(f, "{value}"),
			Self::Uint(value) => write!(f, "{value}"),
			Self::Vars(vars) => {
				f.write_str("map[")?;
				for (index, (key, value)) in vars.iter().enumerate() {
					if index > 0 {
						f.write_str(" ")?;
					}
					write!(f, "{key}:{value}")?;
				}
				f.write_str("]")
			}
			Self::SemVer(version) => write!(f, "{version}"),
			Self::List(values) => write!(f, "[{}]", values.join(" ")),
			Self::String(value) => f.write_str(value),
		}
	}
}

// the version that masterminds semver returns
struct SemVer {
	major: u64,
	minor: u64,
	patch: u64,
	prerelease: String,
	metadata: String,
}

impl SemVer {
	// looser than semver.org: a v prefix, a missing minor or patch and leading zeros in them all pass
	fn parse(value: &str) -> Option<Self> {
		let captures = regex!(
			r"(?x)
			^v?
			([0-9]+)
			(?:\.([0-9]+))?
			(?:\.([0-9]+))?
			(?:-([0-9A-Za-z\-]+(?:\.[0-9A-Za-z\-]+)*))?
			(?:\+([0-9A-Za-z\-]+(?:\.[0-9A-Za-z\-]+)*))?
			$"
		)
		.captures(value)?;
		let number = |index| captures.get(index).map_or(Some(0), |number| number.as_str().parse().ok());
		let text = |index| captures.get(index).map_or("", |text| text.as_str()).to_owned();
		let prerelease = text(4);
		// a numeric prerelease part can't start with 0
		if regex!(r"(?:^|\.)0[0-9]+(?:\.|$)").is_match(&prerelease) {
			return None;
		}
		Some(Self {
			major: number(1)?,
			minor: number(2)?,
			patch: number(3)?,
			prerelease,
			metadata: text(5),
		})
	}
}

impl fmt::Display for SemVer {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(f, "{}.{}.{}", self.major, self.minor, self.patch)?;
		if !self.prerelease.is_empty() {
			write!(f, "-{}", self.prerelease)?;
		}
		if !self.metadata.is_empty() {
			write!(f, "+{}", self.metadata)?;
		}
		Ok(())
	}
}

fn _is_identifier(c: char) -> bool {
	c == '_' || c.is_ascii_alphanumeric()
}

fn _escape(chars: &mut CharIndices) -> Result<char, String> {
	match chars.next().map(|(_, c)| c) {
		Some('\\') => Ok('\\'),
		Some('"') => Ok('"'),
		Some('n') => Ok('\n'),
		Some('r') => Ok('\r'),
		Some('t') => Ok('\t'),
		Some(c) => Err(format!("escape '\\{c}' is not supported")),
		None => Err("unterminated string".to_owned()),
	}
}

fn _is_separator(c: char) -> bool {
	if c.is_ascii() { !_is_identifier(c) } else { c.is_whitespace() }
}

#[derive(Debug)]
pub enum AquaTemplateError {
	Parse { template: String, message: String },
	Render { template: String, message: String },
}

impl fmt::Display for AquaTemplateError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Parse { template, message } => write!(f, "invalid aqua template '{template}':\n{message}"),
			Self::Render { template, message } => write!(f, "aqua template '{template}' render failed:\n{message}"),
		}
	}
}

impl std::error::Error for AquaTemplateError {}
