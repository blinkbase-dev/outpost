use std::cmp::Ordering;
use std::str::CharIndices;
use std::{fmt, iter};

use regex::{Regex, regex};

// the subset of expr-lang that the registry uses, anything else fails
pub(crate) struct AquaExpr {
	source: String,
	node: Node,
}

impl AquaExpr {
	// parsing only reads which names the env has, so its values can be empty
	pub(crate) fn parse(source: &str, env: &AquaExprEnv) -> Result<Self, AquaExprError> {
		let node = Parser::new(source, env.env()).parse().map_err(|message| AquaExprError::Parse {
			expression: source.to_owned(),
			message,
		})?;
		Ok(Self {
			source: source.to_owned(),
			node,
		})
	}

	pub(crate) fn evaluate(&self, env: &AquaExprEnv) -> Result<bool, AquaExprError> {
		Evaluator::new(env)
			.evaluate(&self.node)
			.and_then(Value::into_bool)
			.map_err(|message| AquaExprError::Evaluate {
				expression: self.source.clone(),
				message,
			})
	}
}

// aqua compiles each kind of expression with its own env
pub(crate) enum AquaExprEnv<'a> {
	VersionConstraint { version: &'a str, semver: &'a str },
	VersionFilter { version: &'a str },
}

impl AquaExprEnv<'_> {
	fn env(&self) -> Env {
		let variables: &[&str] = match self {
			Self::VersionConstraint { .. } => &["Version", "SemVer"],
			Self::VersionFilter { .. } => &["Version"],
		};
		Env {
			variables,
			functions: &[("semver", 1), ("semverWithVersion", 2)],
		}
	}
}

impl Input for AquaExprEnv<'_> {
	fn variable(&self, name: &str) -> Value {
		let value = match (self, name) {
			(Self::VersionConstraint { version, .. } | Self::VersionFilter { version }, "Version") => version,
			(Self::VersionConstraint { semver, .. }, "SemVer") => semver,
			_ => unreachable!("the parser only allows names from the env"),
		};
		Value::String((*value).to_owned())
	}

	fn call(&self, name: &str, args: Vec<Value>) -> Result<Value, String> {
		// a filter only knows the version with its prefix, so that is what gets checked
		let semver = match self {
			Self::VersionConstraint { semver, .. } => semver,
			Self::VersionFilter { version } => version,
		};
		let matched = match (name, args.as_slice()) {
			("semver", [Value::String(constraint)]) => _compare(constraint, semver)?,
			("semverWithVersion", [Value::String(constraint), Value::String(version)]) => _compare(constraint, version)?,
			(name, _) => return Err(format!("{name} only takes strings")),
		};
		Ok(Value::Bool(matched))
	}
}

struct Lexer<'a> {
	source: &'a str,
	position: usize,
}

impl<'a> Lexer<'a> {
	fn new(source: &'a str) -> Self {
		Self { source, position: 0 }
	}

	fn lex(&mut self) -> Result<Token, String> {
		self.take_while(char::is_whitespace);
		let mut chars = self.source[self.position..].chars();
		let Some(c) = chars.next() else {
			return Ok(Token::Eof);
		};
		let next = chars.next();
		let token = match c {
			'"' | '\'' => self.lex_string(c)?,
			'`' => self.lex_raw_string()?,
			'#' => self.lex_pointer()?,
			'|' if next == Some('|') => self.symbol(2, Token::Or),
			'(' => self.symbol(1, Token::LeftParen),
			'[' => self.symbol(1, Token::LeftBracket),
			'{' => self.symbol(1, Token::LeftBrace),
			')' => self.symbol(1, Token::RightParen),
			']' => self.symbol(1, Token::RightBracket),
			'}' => self.symbol(1, Token::RightBrace),
			',' => self.symbol(1, Token::Comma),
			';' => self.symbol(1, Token::Semicolon),
			'&' if next == Some('&') => self.symbol(2, Token::And),
			'!' if next == Some('=') => self.symbol(2, Token::NotEqual),
			'!' => self.symbol(1, Token::Bang),
			'=' if next == Some('=') => self.symbol(2, Token::Equal),
			'=' => self.symbol(1, Token::Assign),
			c if c.is_ascii_digit() || (c == '.' && next.is_some_and(|c| c.is_ascii_digit())) => return Err("numbers are not supported".to_owned()),
			c if _is_identifier(c) => self.lex_word()?,
			c => return Err(format!("unexpected '{c}'")),
		};
		Ok(token)
	}

	fn lex_string(&mut self, quote: char) -> Result<Token, String> {
		let mut chars = self.source[self.position + 1..].char_indices();
		let mut value = String::new();
		while let Some((index, c)) = chars.next() {
			match c {
				c if c == quote => {
					self.position += index + 2; // the string plus its two quotes
					return Ok(Token::String(value));
				}
				'\n' => break,
				'\r' => value.push('\n'), // expr turns a carriage return in a string into a newline
				'\\' => value.push(_escape(&mut chars, quote)?),
				c => value.push(c),
			}
		}
		Err("unterminated string".to_owned())
	}

	// a backtick string has no escapes except a backtick, which is escaped with another backtick
	fn lex_raw_string(&mut self) -> Result<Token, String> {
		let mut chars = self.source[self.position + 1..].char_indices().peekable();
		let mut value = String::new();
		while let Some((index, c)) = chars.next() {
			match c {
				'`' if chars.next_if(|&(_, c)| c == '`').is_none() => {
					self.position += index + 2;
					return Ok(Token::String(value));
				}
				c => value.push(c),
			}
		}
		Err("unterminated raw string".to_owned())
	}

	// # is the list item that the condition in braces is checking, named pointers like #index are not supported
	fn lex_pointer(&mut self) -> Result<Token, String> {
		self.position += 1;
		match self.take_while(_is_identifier) {
			"" => Ok(Token::Pointer),
			name => Err(format!("'#{name}' is not supported")),
		}
	}

	fn symbol(&mut self, length: usize, token: Token) -> Token {
		self.position += length;
		token
	}

	fn lex_word(&mut self) -> Result<Token, String> {
		Ok(match self.take_while(_is_identifier) {
			"or" => Token::Or,
			"and" => Token::And,
			"not" => Token::Not,
			"in" => Token::In,
			"matches" => Token::Matches,
			"contains" => Token::Contains,
			"startsWith" => Token::StartsWith,
			"endsWith" => Token::EndsWith,
			"let" => Token::Let,
			"true" => Token::Bool(true),
			"false" => Token::Bool(false),
			keyword @ ("if" | "else" | "nil") => return Err(format!("keyword '{keyword}' is not supported")),
			name => Token::Name(name.to_owned()),
		})
	}

	fn take_while(&mut self, accept: impl Fn(char) -> bool) -> &'a str {
		let rest = &self.source[self.position..];
		let end = rest.find(|c: char| !accept(c)).unwrap_or(rest.len());
		self.position += end;
		&rest[..end]
	}
}

#[derive(Debug, PartialEq)]
enum Token {
	Eof,
	String(String),
	Pointer,
	Or,
	LeftParen,
	LeftBracket,
	LeftBrace,
	RightParen,
	RightBracket,
	RightBrace,
	Comma,
	Semicolon,
	And,
	Bang,
	NotEqual,
	Equal,
	Assign,
	Not,
	In,
	Matches,
	Contains,
	StartsWith,
	EndsWith,
	Let,
	Bool(bool),
	Name(String),
}

struct Parser<'a> {
	lexer: Lexer<'a>,
	lookahead: Option<Token>,
	env: Env,
	variables: Vec<String>, // the let names in scope
	predicates: usize,      // the predicate nesting depth, # is only allowed when it is above zero
}

impl<'a> Parser<'a> {
	fn new(source: &'a str, env: Env) -> Self {
		Self {
			lexer: Lexer::new(source),
			lookahead: None,
			env,
			variables: Vec::new(),
			predicates: 0,
		}
	}

	fn parse(mut self) -> Result<Node, String> {
		let node = self.parse_expression(0)?;
		match self.next()? {
			Token::Eof => Ok(node),
			token => Err(format!("unexpected {token:?}")),
		}
	}

	fn parse_expression(&mut self, precedence: u8) -> Result<Node, String> {
		if precedence == 0 && matches!(self.peek()?, Token::Let) {
			return self.parse_let();
		}
		let mut left = self.parse_primary()?;
		while let Some((operator, negated)) = self.parse_operator(precedence)? {
			let mut right = self.parse_expression(operator.precedence() + 1)?;
			// a literal pattern is compiled once here instead of on every evaluation
			if let (BinaryOperator::Matches, Node::String(pattern)) = (operator, &right) {
				right = Node::Regex(_regex(pattern)?);
			}
			let binary = Node::Binary(operator, Box::new(left), Box::new(right));
			left = if negated { Node::Unary(UnaryOperator::Not, Box::new(binary)) } else { binary };
		}
		Ok(left)
	}

	// returns the next operator and whether it is negated, or none when its precedence is lower than the given one
	fn parse_operator(&mut self, precedence: u8) -> Result<Option<(BinaryOperator, bool)>, String> {
		if matches!(self.peek()?, Token::Not) {
			// not only comes before comparisons, so a == b not in c is (a == b) not in c
			if precedence > COMPARISON_PRECEDENCE {
				return Ok(None);
			}
			self.expect(Token::Not)?;
			let token = self.next()?;
			return match BinaryOperator::parse(&token) {
				Some(operator) if operator.negatable() => Ok(Some((operator, true))),
				_ => Err(format!("unexpected {token:?} after not")),
			};
		}
		match BinaryOperator::parse(self.peek()?) {
			Some(operator) if operator.precedence() >= precedence => {
				self.next()?;
				Ok(Some((operator, false)))
			}
			_ => Ok(None),
		}
	}

	fn parse_let(&mut self) -> Result<Node, String> {
		self.expect(Token::Let)?;
		let name = match self.next()? {
			Token::Name(name) => name,
			token => return Err(format!("unexpected {token:?}, expected a name after let")),
		};
		let declared = self.env.variables.contains(&name.as_str()) || self.env.function(&name).is_some() || Builtin::parse(&name).is_some();
		if declared || self.variables.contains(&name) {
			return Err(format!("cannot redeclare '{name}'"));
		}
		self.expect(Token::Assign)?;
		let value = self.parse_expression(0)?;
		self.expect(Token::Semicolon)?;
		// the name is pushed after its value is parsed so the value can't use it, as let x = x fails in expr
		self.variables.push(name.clone());
		let body = self.parse_expression(0)?;
		self.variables.pop();
		Ok(Node::Let {
			name,
			value: Box::new(value),
			body: Box::new(body),
		})
	}

	fn parse_primary(&mut self) -> Result<Node, String> {
		let token = self.next()?;
		if let Some(operator) = UnaryOperator::parse(&token) {
			let operand = self.parse_expression(operator.precedence())?;
			return Ok(Node::Unary(operator, Box::new(operand)));
		}
		match token {
			Token::Eof => Err("unexpected end of expression".to_owned()),
			Token::String(value) => Ok(Node::String(value)),
			Token::Pointer if self.predicates > 0 => Ok(Node::Pointer),
			Token::Pointer => Err("'#' is only allowed inside a predicate".to_owned()),
			Token::LeftParen => {
				let node = self.parse_expression(0)?;
				self.expect(Token::RightParen)?;
				Ok(node)
			}
			Token::LeftBracket => Ok(Node::List(self.parse_items(Token::RightBracket)?)),
			Token::Bool(value) => Ok(Node::Bool(value)),
			Token::Name(name) if matches!(self.peek()?, Token::LeftParen) => self.parse_call(&name),
			Token::Name(name) => self.parse_identifier(name),
			token => Err(format!("unexpected {token:?}")),
		}
	}

	// the items of a list or the args of a call, a trailing comma is allowed
	fn parse_items(&mut self, close: Token) -> Result<Vec<Node>, String> {
		let mut items = Vec::new();
		while *self.peek()? != close {
			if !items.is_empty() {
				self.expect(Token::Comma)?;
				if *self.peek()? == close {
					break;
				}
			}
			items.push(self.parse_expression(0)?);
		}
		self.expect(close)?;
		Ok(items)
	}

	fn parse_call(&mut self, name: &str) -> Result<Node, String> {
		self.expect(Token::LeftParen)?;
		let builtin = Builtin::parse(name);
		let (arity, args) = match builtin {
			// each arg is parsed by its kind, a trailing comma is allowed
			Some(builtin) => {
				let kinds = builtin.args();
				let mut args = Vec::new();
				for (i, kind) in kinds.iter().enumerate() {
					if *self.peek()? == Token::RightParen {
						break;
					}
					if i > 0 {
						self.expect(Token::Comma)?;
					}
					args.push(match kind {
						Arg::Expression => self.parse_expression(0)?,
						Arg::Predicate => self.parse_predicate()?,
					});
				}
				if *self.peek()? == Token::Comma {
					self.next()?;
				}
				self.expect(Token::RightParen)?;
				(kinds.len(), args)
			}
			None => {
				let arity = self.env.function(name).ok_or_else(|| format!("function '{name}' is not supported"))?;
				(arity, self.parse_items(Token::RightParen)?)
			}
		};
		if args.len() != arity {
			return Err(format!("wrong number of args for {name}: want {arity} got {}", args.len()));
		}
		Ok(match builtin {
			Some(builtin) => Node::Builtin(builtin, args),
			None => Node::Call(name.to_owned(), args),
		})
	}

	// expr also takes a predicate without braces, the registry never does that
	fn parse_predicate(&mut self) -> Result<Node, String> {
		self.expect(Token::LeftBrace)?;
		self.predicates += 1;
		let node = self.parse_expression(0)?;
		self.predicates -= 1;
		self.expect(Token::RightBrace)?;
		Ok(Node::Predicate(Box::new(node)))
	}

	// an unknown name fails when parsing
	fn parse_identifier(&self, name: String) -> Result<Node, String> {
		if !self.variables.contains(&name) && !self.env.variables.contains(&name.as_str()) {
			return Err(format!("unknown name '{name}'"));
		}
		Ok(Node::Identifier(name))
	}

	fn peek(&mut self) -> Result<&Token, String> {
		match self.lookahead {
			Some(ref token) => Ok(token),
			None => Ok(self.lookahead.insert(self.lexer.lex()?)),
		}
	}

	fn next(&mut self) -> Result<Token, String> {
		match self.lookahead.take() {
			Some(token) => Ok(token),
			None => self.lexer.lex(),
		}
	}

	fn expect(&mut self, expected: Token) -> Result<(), String> {
		match self.next()? {
			token if token == expected => Ok(()),
			token => Err(format!("unexpected {token:?}, expected {expected:?}")),
		}
	}
}

// the variables and functions the caller provides, an expression can only use these and the builtins
#[derive(Clone, Copy)]
struct Env {
	variables: &'static [&'static str],
	functions: &'static [(&'static str, usize)], // each name with its number of args
}

impl Env {
	fn function(self, name: &str) -> Option<usize> {
		self.functions.iter().find_map(|&(function, arity)| (function == name).then_some(arity))
	}
}

enum Node {
	Identifier(String), // a let variable or a variable from the env
	Bool(bool),
	String(String),
	Regex(Regex), // the pattern after matches when it is a literal string
	Unary(UnaryOperator, Box<Node>),
	Binary(BinaryOperator, Box<Node>, Box<Node>),
	Call(String, Vec<Node>), // a function from the env
	Builtin(Builtin, Vec<Node>),
	Predicate(Box<Node>), // a condition a builtin checks against each element, # is the element
	Pointer,
	Let { name: String, value: Box<Node>, body: Box<Node> },
	List(Vec<Node>),
}

#[derive(Clone, Copy)]
enum UnaryOperator {
	Not, // expr also has - and +, which only apply to numbers
}

impl UnaryOperator {
	fn parse(token: &Token) -> Option<Self> {
		match token {
			Token::Bang | Token::Not => Some(Self::Not),
			_ => None,
		}
	}

	fn precedence(self) -> u8 {
		match self {
			Self::Not => 50,
		}
	}
}

#[derive(Clone, Copy)]
enum BinaryOperator {
	Or,
	And,
	NotEqual,
	Equal,
	In,
	Matches,
	Contains,
	StartsWith,
	EndsWith,
}

impl BinaryOperator {
	fn parse(token: &Token) -> Option<Self> {
		match token {
			Token::Or => Some(Self::Or),
			Token::And => Some(Self::And),
			Token::NotEqual => Some(Self::NotEqual),
			Token::Equal => Some(Self::Equal),
			Token::In => Some(Self::In),
			Token::Matches => Some(Self::Matches),
			Token::Contains => Some(Self::Contains),
			Token::StartsWith => Some(Self::StartsWith),
			Token::EndsWith => Some(Self::EndsWith),
			_ => None,
		}
	}

	fn precedence(self) -> u8 {
		match self {
			Self::Or => 10,
			Self::And => 15,
			_ => COMPARISON_PRECEDENCE,
		}
	}

	fn negatable(self) -> bool {
		matches!(self, Self::In | Self::Matches | Self::Contains | Self::StartsWith | Self::EndsWith)
	}
}

const COMPARISON_PRECEDENCE: u8 = 20;

#[derive(Clone, Copy)]
enum Builtin {
	TrimPrefix, // expr also takes one arg to trim a space, the registry never does that
	Any,
}

impl Builtin {
	fn parse(name: &str) -> Option<Self> {
		match name {
			"trimPrefix" => Some(Self::TrimPrefix),
			"any" => Some(Self::Any),
			_ => None,
		}
	}

	fn args(self) -> &'static [Arg] {
		match self {
			Self::TrimPrefix => &[Arg::Expression, Arg::Expression],
			Self::Any => &[Arg::Expression, Arg::Predicate],
		}
	}
}

#[derive(Clone, Copy)]
enum Arg {
	Expression,
	Predicate,
}

struct Evaluator<'a> {
	input: &'a dyn Input,
	variables: Vec<(&'a str, Value)>, // the let values in scope
	elements: Vec<Value>,             // the element each enclosing predicate is checking, # is the last one
}

impl<'a> Evaluator<'a> {
	fn new(input: &'a dyn Input) -> Self {
		Self {
			input,
			variables: Vec::new(),
			elements: Vec::new(),
		}
	}

	fn evaluate(&mut self, node: &'a Node) -> Result<Value, String> {
		match node {
			Node::Identifier(name) => Ok(self.variable(name)),
			Node::Bool(value) => Ok(Value::Bool(*value)),
			Node::String(value) => Ok(Value::String(value.clone())),
			Node::Regex(_) => unreachable!("matches reads its regex without evaluating it"),
			Node::Unary(UnaryOperator::Not, operand) => Ok(Value::Bool(!self.evaluate(operand)?.into_bool()?)),
			Node::Binary(operator, left, right) => self.evaluate_binary(*operator, left, right).map(Value::Bool),
			Node::Call(name, args) => {
				let args = args.iter().map(|arg| self.evaluate(arg)).collect::<Result<_, _>>()?;
				self.input.call(name, args)
			}
			Node::Builtin(builtin, args) => self.evaluate_builtin(*builtin, args),
			Node::Predicate(_) => unreachable!("a builtin unwraps its predicate and evaluates the condition for each element"),
			Node::Pointer => Ok(self.elements.last().expect("the parser only allows # inside a predicate").clone()),
			Node::Let { name, value, body } => {
				let value = self.evaluate(value)?;
				self.variables.push((name, value));
				let body = self.evaluate(body);
				self.variables.pop();
				body
			}
			Node::List(items) => items.iter().map(|item| self.evaluate(item)).collect::<Result<_, _>>().map(Value::List),
		}
	}

	fn evaluate_binary(&mut self, operator: BinaryOperator, left: &'a Node, right: &'a Node) -> Result<bool, String> {
		let left = self.evaluate(left)?;
		match operator {
			// or stops at a true left side and and stops at a false one
			BinaryOperator::Or | BinaryOperator::And => {
				let left = left.into_bool()?;
				if left == matches!(operator, BinaryOperator::Or) {
					return Ok(left);
				}
				self.evaluate(right)?.into_bool()
			}
			// values of different types are unequal
			BinaryOperator::NotEqual => Ok(left != self.evaluate(right)?),
			BinaryOperator::Equal => Ok(left == self.evaluate(right)?),
			BinaryOperator::In => Ok(self.evaluate(right)?.into_list()?.contains(&left)),
			BinaryOperator::Matches if let Node::Regex(regex) = right => {
				let value = left.into_string()?;
				Ok(regex.is_match(&value))
			}
			BinaryOperator::Matches => {
				let value = left.into_string()?;
				let pattern = self.evaluate(right)?.into_string()?;
				Ok(_regex(&pattern)?.is_match(&value))
			}
			BinaryOperator::Contains => Ok(left.into_string()?.contains(&self.evaluate(right)?.into_string()?)),
			BinaryOperator::StartsWith => Ok(left.into_string()?.starts_with(&self.evaluate(right)?.into_string()?)),
			BinaryOperator::EndsWith => Ok(left.into_string()?.ends_with(&self.evaluate(right)?.into_string()?)),
		}
	}

	fn evaluate_builtin(&mut self, builtin: Builtin, args: &'a [Node]) -> Result<Value, String> {
		match (builtin, args) {
			(Builtin::TrimPrefix, [value, prefix]) => {
				let value = self.evaluate(value)?.into_string()?;
				let prefix = self.evaluate(prefix)?.into_string()?;
				Ok(Value::String(value.strip_prefix(prefix.as_str()).unwrap_or(&value).to_owned()))
			}
			// any stops at the first element that matches
			(Builtin::Any, [list, Node::Predicate(condition)]) => {
				for element in self.evaluate(list)?.into_list()? {
					self.elements.push(element);
					let matched = self.evaluate(condition).and_then(Value::into_bool);
					self.elements.pop();
					if matched? {
						return Ok(Value::Bool(true));
					}
				}
				Ok(Value::Bool(false))
			}
			_ => unreachable!("the parser checks the args of each builtin"),
		}
	}

	// a let variable comes before the env, the parser stops a let from reusing an env name anyway
	fn variable(&self, name: &str) -> Value {
		match self.variables.iter().rev().find(|(variable, _)| *variable == name) {
			Some((_, value)) => value.clone(),
			None => self.input.variable(name),
		}
	}
}

// the values the caller gives the env variables and functions when evaluating
trait Input {
	fn variable(&self, name: &str) -> Value;
	fn call(&self, name: &str, args: Vec<Value>) -> Result<Value, String>;
}

#[derive(Clone, PartialEq)]
enum Value {
	Bool(bool),
	String(String),
	List(Vec<Value>),
}

impl Value {
	fn into_bool(self) -> Result<bool, String> {
		match self {
			Self::Bool(value) => Ok(value),
			value => Err(format!("expected a bool, got {}", value._kind())),
		}
	}

	fn into_string(self) -> Result<String, String> {
		match self {
			Self::String(value) => Ok(value),
			value => Err(format!("expected a string, got {}", value._kind())),
		}
	}

	fn into_list(self) -> Result<Vec<Self>, String> {
		match self {
			Self::List(values) => Ok(values),
			value => Err(format!("expected a list, got {}", value._kind())),
		}
	}

	fn _kind(&self) -> &'static str {
		match self {
			Self::Bool(_) => "bool",
			Self::String(_) => "string",
			Self::List(_) => "list",
		}
	}
}

fn _is_identifier(c: char) -> bool {
	c == '_' || c == '$' || c.is_alphanumeric()
}

fn _escape(chars: &mut CharIndices, quote: char) -> Result<char, String> {
	match chars.next().map(|(_, c)| c) {
		Some('\\') => Ok('\\'),
		Some(c) if c == quote => Ok(c),
		Some('n') => Ok('\n'),
		Some('r') => Ok('\r'),
		Some('t') => Ok('\t'),
		Some(c) => Err(format!("escape '\\{c}' is not supported")),
		None => Err("unterminated string".to_owned()),
	}
}

fn _regex(pattern: &str) -> Result<Regex, String> {
	Regex::new(pattern).map_err(|error| format!("invalid regex '{pattern}':\n{error}"))
}

// every comma separated part of the constraint must match
fn _compare(constraint: &str, version: &str) -> Result<bool, String> {
	// a longer operator comes first so >= is not read as > with =1.0
	const OPERATORS: [&str; 6] = [">=", "<=", "!=", ">", "<", "="];
	// aqua never matches a commit hash
	if version.len() == 40 && version.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
		return Ok(false);
	}
	let Some(version) = GoVersion::parse(version) else {
		return Ok(false);
	};
	for part in constraint.trim().split(',').map(str::trim) {
		let Some((operator, operand)) = OPERATORS.into_iter().find_map(|operator| Some((operator, part.strip_prefix(operator)?))) else {
			return Err(format!("'{part}' has no operator, use one of >=, <=, !=, >, <, ="));
		};
		let Some(operand) = GoVersion::parse(operand.trim()) else {
			return Ok(false);
		};
		let ordering = version.compare(&operand);
		let matched = match operator {
			">=" => ordering.is_ge(),
			"<=" => ordering.is_le(),
			"!=" => ordering.is_ne(),
			">" => ordering.is_gt(),
			"<" => ordering.is_lt(),
			_ => ordering.is_eq(),
		};
		if !matched {
			return Ok(false);
		}
	}
	Ok(true)
}

// a version that parses and compares the same way as hashicorp go-version
struct GoVersion {
	segments: Vec<i64>,
	prerelease: String,
}

impl GoVersion {
	fn parse(version: &str) -> Option<Self> {
		let captures = regex!(
			r"(?x)
			^v?(?<segments>[0-9]+(?:\.[0-9]+)*?)
			(?:-(?<digit_prerelease>[0-9]+[0-9A-Za-z\-~]*(?:\.[0-9A-Za-z\-~]+)*)|-?(?<letter_prerelease>[A-Za-z\-~]+[0-9A-Za-z\-~]*(?:\.[0-9A-Za-z\-~]+)*))?
			(?:\+[0-9A-Za-z\-~]+(?:\.[0-9A-Za-z\-~]+)*)??$"
		)
		.captures(version)?;
		let mut segments = captures["segments"]
			.split('.')
			.map(|segment| segment.parse().ok())
			.collect::<Option<Vec<i64>>>()?;
		if segments.len() < 3 {
			segments.resize(3, 0);
		}
		let prerelease = captures
			.name("letter_prerelease")
			.or(captures.name("digit_prerelease"))
			.map_or("", |prerelease| prerelease.as_str());
		Some(Self {
			segments,
			prerelease: prerelease.to_owned(),
		})
	}

	fn compare(&self, other: &Self) -> Ordering {
		// the prerelease only counts when the segments match exactly, so 1.0.0.0-beta equals 1.0.0
		if self.segments == other.segments {
			return match (self.prerelease.is_empty(), other.prerelease.is_empty()) {
				(true, true) => Ordering::Equal,
				(true, false) => Ordering::Greater,
				(false, true) => Ordering::Less,
				(false, false) => Self::_compare_prereleases(&self.prerelease, &other.prerelease),
			};
		}
		// a missing segment counts as zero
		let length = self.segments.len().max(other.segments.len());
		let left = self.segments.iter().chain(iter::repeat(&0)).take(length);
		let right = other.segments.iter().chain(iter::repeat(&0)).take(length);
		left.cmp(right)
	}

	fn _compare_prereleases(left: &str, right: &str) -> Ordering {
		let (mut left, mut right) = (left.split('.'), right.split('.'));
		loop {
			let (left, right) = match (left.next(), right.next()) {
				(None, None) => return Ordering::Equal,
				(left, right) => (left.unwrap_or_default(), right.unwrap_or_default()),
			};
			let ordering = Self::_compare_part(left, right);
			if ordering.is_ne() {
				return ordering;
			}
		}
	}

	fn _compare_part(left: &str, right: &str) -> Ordering {
		if left == right {
			return Ordering::Equal;
		}
		let (left_number, right_number) = (left.parse::<i64>().ok(), right.parse::<i64>().ok());
		// a missing part is less than a number and greater than text
		if left.is_empty() {
			return if right_number.is_some() { Ordering::Less } else { Ordering::Greater };
		}
		if right.is_empty() {
			return if left_number.is_some() { Ordering::Greater } else { Ordering::Less };
		}
		// a number is less than text
		// 01 and 1 are never equal, whichever one comes first is less
		match (left_number, right_number) {
			(Some(_), None) => Ordering::Less,
			(None, Some(_)) => Ordering::Greater,
			(None, None) if left > right => Ordering::Greater,
			(Some(left), Some(right)) if left > right => Ordering::Greater,
			_ => Ordering::Less,
		}
	}
}

#[derive(Debug)]
pub(crate) enum AquaExprError {
	Parse { expression: String, message: String },
	Evaluate { expression: String, message: String },
}

impl fmt::Display for AquaExprError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Parse { expression, message } => write!(f, "invalid aqua expression '{expression}':\n{message}"),
			Self::Evaluate { expression, message } => write!(f, "aqua expression '{expression}' evaluation failed:\n{message}"),
		}
	}
}

impl std::error::Error for AquaExprError {}
