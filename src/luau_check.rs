//! Offline Luau syntax pre-validator.
//!
//! Runs before changes are pushed to Roblox Studio so broken scripts never wipe
//! working code or spam syntax errors inside Studio. Designed for modern Luau:
//! supports type annotations, string interpolation, long brackets, if-then-else
//! expressions, generalized iteration, attributes (`@native`), and compound
//! operators with zero false positives.

use serde::{Deserialize, Serialize};
use std::{fs, path::Path};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyntaxIssue {
	#[serde(skip_serializing_if = "Option::is_none")]
	pub file: Option<String>,
	pub line: usize,
	pub column: usize,
	pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LintWarning {
	#[serde(skip_serializing_if = "Option::is_none")]
	pub file: Option<String>,
	pub line: usize,
	pub rule: String,
	pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StaticRequire {
	pub line: usize,
	pub root_is_script: bool,
	pub segments: Vec<String>,
	pub raw: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TokenKind {
	Ident(String),
	Symbol(String),
	LParen,
	RParen,
	LBracket,
	RBracket,
	LBrace,
	RBrace,
	StringLit,
	NumberLit,
	InvalidOp(String),
}

#[derive(Debug, Clone)]
struct Token {
	kind: TokenKind,
	line: usize,
	col: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BlockKind {
	Function,
	If,
	IfExpr,
	For,
	While,
	Do,
	Repeat,
}

#[derive(Debug, Clone, Copy)]
struct OpenBlock {
	kind: BlockKind,
	line: usize,
	col: usize,
	has_then_or_do: bool,
	has_else: bool,
}

/// Validates a Luau source string and returns any syntax issues found.
pub fn validate_luau(source: &str, file: Option<&str>) -> Vec<SyntaxIssue> {
	let mut issues = Vec::new();
	let tokens = tokenize(source, file, &mut issues);

	if !issues.is_empty() {
		return issues;
	}

	check_structure(&tokens, file, &mut issues);
	if issues.is_empty() {
		check_local_register_limit(&tokens, file, &mut issues);
	}
	issues
}

/// Validates a Luau file on disk.
pub fn validate_luau_file(path: &Path) -> Vec<SyntaxIssue> {
	let file = path.to_string_lossy().to_string();
	match fs::read_to_string(path) {
		Ok(source) => validate_luau(&source, Some(&file)),
		Err(err) => vec![SyntaxIssue {
			file: Some(file),
			line: 1,
			column: 1,
			message: format!("Failed to read file: {err}"),
		}],
	}
}

fn push_issue(
	issues: &mut Vec<SyntaxIssue>,
	file: Option<&str>,
	line: usize,
	column: usize,
	message: impl Into<String>,
) {
	issues.push(SyntaxIssue {
		file: file.map(str::to_owned),
		line,
		column,
		message: message.into(),
	});
}

fn long_bracket_level(bytes: &[u8], start: usize) -> Option<usize> {
	if bytes.get(start) != Some(&b'[') {
		return None;
	}
	let mut i = start + 1;
	while i < bytes.len() && bytes[i] == b'=' {
		i += 1;
	}
	if bytes.get(i) == Some(&b'[') {
		Some(i - start - 1)
	} else {
		None
	}
}

fn skip_long_bracket(bytes: &[u8], start: usize, level: usize, line: &mut usize, col: &mut usize) -> Option<usize> {
	let mut i = start + 2 + level;
	*col += 2 + level;

	while i < bytes.len() {
		if bytes[i] == b'\n' {
			*line += 1;
			*col = 1;
			i += 1;
			continue;
		}
		if bytes[i] == b']' {
			let mut j = i + 1;
			let mut eq = 0;
			while j < bytes.len() && bytes[j] == b'=' && eq < level {
				j += 1;
				eq += 1;
			}
			if eq == level && bytes.get(j) == Some(&b']') {
				*col += 2 + level;
				return Some(j + 1);
			}
		}
		*col += 1;
		i += 1;
	}

	None
}

fn tokenize(source: &str, file: Option<&str>, issues: &mut Vec<SyntaxIssue>) -> Vec<Token> {
	let bytes = source.as_bytes();
	let mut tokens = Vec::new();
	let mut i = 0;
	let mut line = 1usize;
	let mut col = 1usize;

	// Track nested interpolated string brace depths: each entry is the remaining
	// brace nesting inside an active `` `...{expr}...` `` interpolation segment.
	let mut interp_brace_stack: Vec<usize> = Vec::new();

	while i < bytes.len() {
		let b = bytes[i];

		// Resume an interpolated string when the closing `}` of `{expr}` is reached
		if b == b'}' {
			if let Some(depth) = interp_brace_stack.last_mut() {
				if *depth == 0 {
					interp_brace_stack.pop();
					let start_line = line;
					let start_col = col;
					tokens.push(Token {
						kind: TokenKind::RBrace,
						line: start_line,
						col: start_col,
					});
					i += 1;
					col += 1;
					if let Some(next_i) = scan_interp_tail(
						bytes,
						i,
						start_line,
						start_col,
						&mut line,
						&mut col,
						&mut interp_brace_stack,
						&mut tokens,
						file,
						issues,
					) {
						i = next_i;
						continue;
					} else {
						break;
					}
				} else {
					*depth -= 1;
				}
			}
		} else if b == b'{' {
			if let Some(depth) = interp_brace_stack.last_mut() {
				*depth += 1;
			}
		}

		// Whitespace
		if b == b'\n' {
			line += 1;
			col = 1;
			i += 1;
			continue;
		}
		if b == b' ' || b == b'\t' || b == b'\r' || b == 0x0b || b == 0x0c {
			col += 1;
			i += 1;
			continue;
		}

		// Comments
		if b == b'-' && bytes.get(i + 1) == Some(&b'-') {
			let start_line = line;
			let start_col = col;
			i += 2;
			col += 2;

			if let Some(level) = long_bracket_level(bytes, i) {
				match skip_long_bracket(bytes, i, level, &mut line, &mut col) {
					Some(next_i) => i = next_i,
					None => {
						push_issue(issues, file, start_line, start_col, "Unterminated multiline comment");
						break;
					}
				}
			} else {
				while i < bytes.len() && bytes[i] != b'\n' {
					i += 1;
					col += 1;
				}
			}
			continue;
		}

		// Long string literal
		if b == b'[' {
			if let Some(level) = long_bracket_level(bytes, i) {
				let start_line = line;
				let start_col = col;
				match skip_long_bracket(bytes, i, level, &mut line, &mut col) {
					Some(next_i) => {
						tokens.push(Token {
							kind: TokenKind::StringLit,
							line: start_line,
							col: start_col,
						});
						i = next_i;
						continue;
					}
					None => {
						push_issue(issues, file, start_line, start_col, "Unterminated multiline string");
						break;
					}
				}
			}
		}

		// Quoted string literals
		if b == b'"' || b == b'\'' {
			let quote = b;
			let start_line = line;
			let start_col = col;
			i += 1;
			col += 1;
			let mut closed = false;

			while i < bytes.len() {
				let c = bytes[i];
				if c == b'\\' {
					i += 1;
					col += 1;
					if i < bytes.len() {
						if bytes[i] == b'\n' {
							line += 1;
							col = 1;
						} else if bytes[i] == b'\r' && bytes.get(i + 1) == Some(&b'\n') {
							i += 1;
							line += 1;
							col = 1;
						} else {
							col += 1;
						}
						i += 1;
					}
					continue;
				}
				if c == b'\n' {
					break;
				}
				if c == quote {
					closed = true;
					i += 1;
					col += 1;
					break;
				}
				i += 1;
				col += 1;
			}

			if !closed {
				push_issue(issues, file, start_line, start_col, "Unterminated string literal");
				break;
			}

			tokens.push(Token {
				kind: TokenKind::StringLit,
				line: start_line,
				col: start_col,
			});
			continue;
		}

		// Interpolated string literal: `hello {expr}!`
		if b == b'`' {
			let start_line = line;
			let start_col = col;
			i += 1;
			col += 1;
			tokens.push(Token {
				kind: TokenKind::StringLit,
				line: start_line,
				col: start_col,
			});
			if let Some(next_i) = scan_interp_tail(
				bytes,
				i,
				start_line,
				start_col,
				&mut line,
				&mut col,
				&mut interp_brace_stack,
				&mut tokens,
				file,
				issues,
			) {
				i = next_i;
				continue;
			} else {
				break;
			}
		}

		// Numbers
		if b.is_ascii_digit() || (b == b'.' && bytes.get(i + 1).is_some_and(u8::is_ascii_digit)) {
			let start_line = line;
			let start_col = col;
			while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'.') {
				if (bytes[i] == b'e' || bytes[i] == b'E') && bytes.get(i + 1).is_some_and(|c| *c == b'+' || *c == b'-')
				{
					i += 2;
					col += 2;
					continue;
				}
				i += 1;
				col += 1;
			}
			tokens.push(Token {
				kind: TokenKind::NumberLit,
				line: start_line,
				col: start_col,
			});
			continue;
		}

		// Identifiers / keywords
		if b.is_ascii_alphabetic() || b == b'_' {
			let start = i;
			let start_line = line;
			let start_col = col;
			while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
				i += 1;
				col += 1;
			}
			let ident = String::from_utf8_lossy(&bytes[start..i]).into_owned();
			tokens.push(Token {
				kind: TokenKind::Ident(ident),
				line: start_line,
				col: start_col,
			});
			continue;
		}

		// Delimiters
		let tok_line = line;
		let tok_col = col;
		match b {
			b'(' => {
				tokens.push(Token {
					kind: TokenKind::LParen,
					line: tok_line,
					col: tok_col,
				});
				i += 1;
				col += 1;
				continue;
			}
			b')' => {
				tokens.push(Token {
					kind: TokenKind::RParen,
					line: tok_line,
					col: tok_col,
				});
				i += 1;
				col += 1;
				continue;
			}
			b'[' => {
				tokens.push(Token {
					kind: TokenKind::LBracket,
					line: tok_line,
					col: tok_col,
				});
				i += 1;
				col += 1;
				continue;
			}
			b']' => {
				tokens.push(Token {
					kind: TokenKind::RBracket,
					line: tok_line,
					col: tok_col,
				});
				i += 1;
				col += 1;
				continue;
			}
			b'{' => {
				tokens.push(Token {
					kind: TokenKind::LBrace,
					line: tok_line,
					col: tok_col,
				});
				i += 1;
				col += 1;
				continue;
			}
			b'}' => {
				tokens.push(Token {
					kind: TokenKind::RBrace,
					line: tok_line,
					col: tok_col,
				});
				i += 1;
				col += 1;
				continue;
			}
			_ => {}
		}

		// Detect common non-Luau operators from JS/TS/C
		if b == b'!' && bytes.get(i + 1) == Some(&b'=') {
			tokens.push(Token {
				kind: TokenKind::InvalidOp(String::from("!=")),
				line: tok_line,
				col: tok_col,
			});
			i += 2;
			col += 2;
			continue;
		}
		if b == b'&' && bytes.get(i + 1) == Some(&b'&') {
			tokens.push(Token {
				kind: TokenKind::InvalidOp(String::from("&&")),
				line: tok_line,
				col: tok_col,
			});
			i += 2;
			col += 2;
			continue;
		}
		if b == b'|' && bytes.get(i + 1) == Some(&b'|') {
			tokens.push(Token {
				kind: TokenKind::InvalidOp(String::from("||")),
				line: tok_line,
				col: tok_col,
			});
			i += 2;
			col += 2;
			continue;
		}
		if b == b'=' && bytes.get(i + 1) == Some(&b'=') && bytes.get(i + 2) == Some(&b'=') {
			tokens.push(Token {
				kind: TokenKind::InvalidOp(String::from("===")),
				line: tok_line,
				col: tok_col,
			});
			i += 3;
			col += 3;
			continue;
		}

		// Multi-char Luau operators
		let two = bytes.get(i + 1).copied();
		let three = bytes.get(i + 2).copied();
		if b == b'.' && two == Some(b'.') && three == Some(b'.') {
			tokens.push(Token {
				kind: TokenKind::Symbol(String::from("...")),
				line: tok_line,
				col: tok_col,
			});
			i += 3;
			col += 3;
			continue;
		}
		if b == b'.' && two == Some(b'.') && three == Some(b'=') {
			tokens.push(Token {
				kind: TokenKind::Symbol(String::from("..=")),
				line: tok_line,
				col: tok_col,
			});
			i += 3;
			col += 3;
			continue;
		}
		if b == b'/' && two == Some(b'/') && three == Some(b'=') {
			tokens.push(Token {
				kind: TokenKind::Symbol(String::from("//=")),
				line: tok_line,
				col: tok_col,
			});
			i += 3;
			col += 3;
			continue;
		}

		let two_str = match (b, two) {
			(b':', Some(b':')) => Some("::"),
			(b'.', Some(b'.')) => Some(".."),
			(b'=', Some(b'=')) => Some("=="),
			(b'~', Some(b'=')) => Some("~="),
			(b'<', Some(b'=')) => Some("<="),
			(b'>', Some(b'=')) => Some(">="),
			(b'-', Some(b'>')) => Some("->"),
			(b'+', Some(b'=')) => Some("+="),
			(b'-', Some(b'=')) => Some("-="),
			(b'*', Some(b'=')) => Some("*="),
			(b'/', Some(b'=')) => Some("/="),
			(b'%', Some(b'=')) => Some("%="),
			(b'^', Some(b'=')) => Some("^="),
			(b'/', Some(b'/')) => Some("//"),
			_ => None,
		};

		if let Some(sym) = two_str {
			tokens.push(Token {
				kind: TokenKind::Symbol(sym.to_owned()),
				line: tok_line,
				col: tok_col,
			});
			i += 2;
			col += 2;
			continue;
		}

		// Single-char symbol
		let ch = bytes[i] as char;
		tokens.push(Token {
			kind: TokenKind::Symbol(ch.to_string()),
			line: tok_line,
			col: tok_col,
		});
		i += 1;
		col += 1;
	}

	if !interp_brace_stack.is_empty() && issues.is_empty() {
		push_issue(issues, file, line, col, "Unterminated string interpolation");
	}

	tokens
}

#[allow(clippy::too_many_arguments)]
fn scan_interp_tail(
	bytes: &[u8],
	mut i: usize,
	start_line: usize,
	start_col: usize,
	line: &mut usize,
	col: &mut usize,
	interp_brace_stack: &mut Vec<usize>,
	tokens: &mut Vec<Token>,
	file: Option<&str>,
	issues: &mut Vec<SyntaxIssue>,
) -> Option<usize> {
	while i < bytes.len() {
		let c = bytes[i];
		if c == b'\\' {
			i += 1;
			*col += 1;
			if i < bytes.len() {
				if bytes[i] == b'\n' {
					*line += 1;
					*col = 1;
				} else {
					*col += 1;
				}
				i += 1;
			}
			continue;
		}
		if c == b'\n' {
			push_issue(issues, file, start_line, start_col, "Unterminated interpolated string");
			return None;
		}
		if c == b'`' {
			i += 1;
			*col += 1;
			return Some(i);
		}
		if c == b'{' {
			tokens.push(Token {
				kind: TokenKind::LBrace,
				line: *line,
				col: *col,
			});
			interp_brace_stack.push(0);
			i += 1;
			*col += 1;
			return Some(i);
		}
		i += 1;
		*col += 1;
	}

	push_issue(issues, file, start_line, start_col, "Unterminated interpolated string");
	None
}

fn is_field_access_prev(prev: Option<&Token>) -> bool {
	matches!(
		prev.map(|t| &t.kind),
		Some(TokenKind::Symbol(s)) if s == "." || s == ":"
	)
}

fn is_value_or_expr_start_prev(prev: Option<&Token>, in_if_expr: bool) -> bool {
	match prev.map(|t| &t.kind) {
		Some(TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace) => true,
		Some(TokenKind::Symbol(s))
			if matches!(
				s.as_str(),
				"=" | ","
					| "=="
					| "~="
					| "<"
					| ">"
					| "<="
					| ">="
					| "+"
					| "-"
					| "*"
					| "/"
					| "//"
					| "%"
					| "^"
					| ".."
					| "+="
					| "-="
					| "*="
					| "/="
					| "..="
					| "//="
					| "%="
					| "^="
					| "#"
			) =>
		{
			true
		}
		Some(TokenKind::Ident(word)) if matches!(word.as_str(), "return" | "and" | "or" | "not" | "elseif") => true,
		Some(TokenKind::Ident(word)) if in_if_expr && matches!(word.as_str(), "then" | "else") => true,
		_ => false,
	}
}

fn check_structure(tokens: &[Token], file: Option<&str>, issues: &mut Vec<SyntaxIssue>) {
	let mut delims: Vec<(char, usize, usize)> = Vec::new();
	let mut blocks: Vec<OpenBlock> = Vec::new();

	// Track whether we are inside a `type X = ...` declaration where keywords
	// like `function` or `end` may appear as property names in type tables.
	let mut i = 0;

	while i < tokens.len() {
		let tok = &tokens[i];
		let prev = if i > 0 { Some(&tokens[i - 1]) } else { None };
		let next = tokens.get(i + 1);

		match &tok.kind {
			TokenKind::InvalidOp(op) => {
				let hint = match op.as_str() {
					"!=" => "use '~=' instead of '!=' in Luau",
					"&&" => "use 'and' instead of '&&' in Luau",
					"||" => "use 'or' instead of '||' in Luau",
					"===" => "use '==' instead of '===' in Luau",
					_ => "invalid operator in Luau",
				};
				push_issue(
					issues,
					file,
					tok.line,
					tok.col,
					format!("Invalid operator '{op}': {hint}"),
				);
			}
			TokenKind::LParen => delims.push(('(', tok.line, tok.col)),
			TokenKind::LBracket => delims.push(('[', tok.line, tok.col)),
			TokenKind::LBrace => delims.push(('{', tok.line, tok.col)),
			TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
				// Any completed if-expression inside delimiters terminates before the closer
				while matches!(
					blocks.last(),
					Some(OpenBlock {
						kind: BlockKind::IfExpr,
						has_else: true,
						..
					})
				) {
					blocks.pop();
				}
				let (expected, found) = match tok.kind {
					TokenKind::RParen => ('(', ')'),
					TokenKind::RBracket => ('[', ']'),
					TokenKind::RBrace => ('{', '}'),
					_ => unreachable!(),
				};
				match delims.pop() {
					Some((open, _, _)) if open == expected => {}
					Some((open, open_line, open_col)) => {
						push_issue(
							issues,
							file,
							tok.line,
							tok.col,
							format!("Mismatched delimiter '{found}' (opened '{open}' at line {open_line}:{open_col})"),
						);
						return;
					}
					None => {
						push_issue(issues, file, tok.line, tok.col, format!("Unexpected closing '{found}'"));
						return;
					}
				}
			}
			TokenKind::Ident(word) => {
				// Ignore property access (obj.end, obj:function) and table field keys (`{ end = 1 }`)
				let is_table_key = matches!(delims.last(), Some(('{', _, _)))
					&& matches!(next.map(|t| &t.kind), Some(TokenKind::Symbol(s)) if s == "=" || s == ":");

				if is_field_access_prev(prev) || is_table_key {
					i += 1;
					continue;
				}

				match word.as_str() {
					"function" => {
						blocks.push(OpenBlock {
							kind: BlockKind::Function,
							line: tok.line,
							col: tok.col,
							has_then_or_do: true,
							has_else: false,
						});
					}
					"if" => {
						let in_if_expr = matches!(blocks.last().map(|b| b.kind), Some(BlockKind::IfExpr));
						let is_expr = is_value_or_expr_start_prev(prev, in_if_expr);
						blocks.push(OpenBlock {
							kind: if is_expr { BlockKind::IfExpr } else { BlockKind::If },
							line: tok.line,
							col: tok.col,
							has_then_or_do: false,
							has_else: false,
						});
					}
					"then" => {
						if let Some(top) = blocks.last_mut() {
							if matches!(top.kind, BlockKind::If | BlockKind::IfExpr) {
								top.has_then_or_do = true;
							} else {
								push_issue(
									issues,
									file,
									tok.line,
									tok.col,
									"Unexpected 'then' outside of an 'if' block",
								);
							}
						} else {
							push_issue(
								issues,
								file,
								tok.line,
								tok.col,
								"Unexpected 'then' without matching 'if'",
							);
						}
					}
					"elseif" => {
						// Pop any completed inner if-exprs
						while matches!(
							blocks.last(),
							Some(OpenBlock {
								kind: BlockKind::IfExpr,
								has_else: true,
								..
							})
						) {
							blocks.pop();
						}
						if let Some(top) = blocks.last_mut() {
							if matches!(top.kind, BlockKind::If | BlockKind::IfExpr) && !top.has_else {
								top.has_then_or_do = false;
							} else {
								push_issue(
									issues,
									file,
									tok.line,
									tok.col,
									"Unexpected 'elseif' outside of an 'if' block",
								);
							}
						} else {
							push_issue(
								issues,
								file,
								tok.line,
								tok.col,
								"Unexpected 'elseif' without matching 'if'",
							);
						}
					}
					"else" => {
						// If we are finishing a nested if-expression inside another if-expression,
						// pop completed inner if-expressions first.
						while blocks.len() >= 2
							&& matches!(
								blocks.last(),
								Some(OpenBlock {
									kind: BlockKind::IfExpr,
									has_else: true,
									..
								})
							) {
							blocks.pop();
						}
						if let Some(top) = blocks.last_mut() {
							if matches!(top.kind, BlockKind::If | BlockKind::IfExpr) {
								if !top.has_then_or_do {
									push_issue(issues, file, tok.line, tok.col, "Expected 'then' before 'else'");
								}
								if top.has_else {
									push_issue(
										issues,
										file,
										tok.line,
										tok.col,
										"Duplicate 'else' in the same 'if' block",
									);
								}
								top.has_else = true;
							} else {
								push_issue(
									issues,
									file,
									tok.line,
									tok.col,
									"Unexpected 'else' outside of an 'if' block",
								);
							}
						} else {
							push_issue(
								issues,
								file,
								tok.line,
								tok.col,
								"Unexpected 'else' without matching 'if'",
							);
						}
					}
					"for" => {
						blocks.push(OpenBlock {
							kind: BlockKind::For,
							line: tok.line,
							col: tok.col,
							has_then_or_do: false,
							has_else: false,
						});
					}
					"while" => {
						blocks.push(OpenBlock {
							kind: BlockKind::While,
							line: tok.line,
							col: tok.col,
							has_then_or_do: false,
							has_else: false,
						});
					}
					"do" => {
						// Close any finished if-expr in loop condition
						while matches!(
							blocks.last(),
							Some(OpenBlock {
								kind: BlockKind::IfExpr,
								has_else: true,
								..
							})
						) {
							blocks.pop();
						}
						if let Some(top) = blocks.last_mut() {
							if matches!(top.kind, BlockKind::For | BlockKind::While) && !top.has_then_or_do {
								top.has_then_or_do = true;
							} else {
								blocks.push(OpenBlock {
									kind: BlockKind::Do,
									line: tok.line,
									col: tok.col,
									has_then_or_do: true,
									has_else: false,
								});
							}
						} else {
							blocks.push(OpenBlock {
								kind: BlockKind::Do,
								line: tok.line,
								col: tok.col,
								has_then_or_do: true,
								has_else: false,
							});
						}
					}
					"repeat" => {
						blocks.push(OpenBlock {
							kind: BlockKind::Repeat,
							line: tok.line,
							col: tok.col,
							has_then_or_do: true,
							has_else: false,
						});
					}
					"until" => {
						while matches!(
							blocks.last(),
							Some(OpenBlock {
								kind: BlockKind::IfExpr,
								has_else: true,
								..
							})
						) {
							blocks.pop();
						}
						match blocks.pop() {
							Some(OpenBlock {
								kind: BlockKind::Repeat,
								..
							}) => {}
							Some(other) => {
								push_issue(
									issues,
									file,
									tok.line,
									tok.col,
									format!(
										"Unexpected 'until' (expected 'end' to close {:?} opened at line {}:{})",
										other.kind, other.line, other.col
									),
								);
								return;
							}
							None => {
								push_issue(
									issues,
									file,
									tok.line,
									tok.col,
									"Unexpected 'until' without matching 'repeat'",
								);
								return;
							}
						}
					}
					"end" => {
						// Pop completed `if ... then ... else ...` expressions that don't take `end`
						while matches!(
							blocks.last(),
							Some(OpenBlock {
								kind: BlockKind::IfExpr,
								has_else: true,
								..
							})
						) {
							blocks.pop();
						}

						match blocks.pop() {
							Some(open) => {
								if open.kind == BlockKind::Repeat {
									push_issue(
										issues,
										file,
										tok.line,
										tok.col,
										format!(
											"Unexpected 'end' for 'repeat' opened at line {}:{} (expected 'until')",
											open.line, open.col
										),
									);
									return;
								}
								if !open.has_then_or_do {
									let expected = match open.kind {
										BlockKind::If | BlockKind::IfExpr => "then",
										BlockKind::For | BlockKind::While => "do",
										_ => "",
									};
									if !expected.is_empty() {
										push_issue(
											issues,
											file,
											open.line,
											open.col,
											format!(
												"Missing '{expected}' for block opened at line {}:{}",
												open.line, open.col
											),
										);
									}
								}
							}
							None => {
								push_issue(
									issues,
									file,
									tok.line,
									tok.col,
									"Unexpected 'end' without matching block",
								);
								return;
							}
						}
					}
					_ => {}
				}
			}
			_ => {}
		}

		i += 1;
	}

	// Drain completed if-expressions at EOF (they have `else` and require no `end`)
	while matches!(
		blocks.last(),
		Some(OpenBlock {
			kind: BlockKind::IfExpr,
			has_else: true,
			..
		})
	) {
		blocks.pop();
	}

	for (open, open_line, open_col) in delims {
		let closer = match open {
			'(' => ')',
			'[' => ']',
			'{' => '}',
			_ => ')',
		};
		push_issue(
			issues,
			file,
			open_line,
			open_col,
			format!("Unclosed '{open}' (missing '{closer}')"),
		);
	}

	for block in blocks {
		let (name, closer) = match block.kind {
			BlockKind::Function => ("function", "end"),
			BlockKind::If => ("if", "end"),
			BlockKind::IfExpr => ("if expression", "else"),
			BlockKind::For => ("for", "end"),
			BlockKind::While => ("while", "end"),
			BlockKind::Do => ("do", "end"),
			BlockKind::Repeat => ("repeat", "until"),
		};
		push_issue(
			issues,
			file,
			block.line,
			block.col,
			format!("Unclosed '{name}' block (missing '{closer}')"),
		);
	}
}

/// Checks Roblox Luau's hard bytecode limit of 200 simultaneous local registers per function scope.
fn check_local_register_limit(tokens: &[Token], file: Option<&str>, issues: &mut Vec<SyntaxIssue>) {
	struct FuncScope {
		active_locals: usize,
		blocks: Vec<usize>,
		reported: bool,
	}

	const MAX_LOCALS: usize = 200;

	let mut funcs = vec![FuncScope {
		active_locals: 0,
		blocks: Vec::new(),
		reported: false,
	}];

	let mut i = 0;
	let len = tokens.len();

	while i < len {
		let tok = &tokens[i];
		let prev = if i > 0 { Some(&tokens[i - 1]) } else { None };

		if is_field_access_prev(prev) {
			i += 1;
			continue;
		}

		if let TokenKind::Ident(ref kw) = tok.kind {
			match kw.as_str() {
				"function" => {
					let mut params = 0usize;
					// Skip optional function name / method name until '('
					let mut j = i + 1;
					while j < len && !matches!(tokens[j].kind, TokenKind::LParen) {
						if matches!(tokens[j].kind, TokenKind::Ident(ref s) if s == "end") {
							break;
						}
						if matches!(tokens[j].kind, TokenKind::Symbol(ref s) if s == ":") {
							// Method definition `function Foo:bar(...)` has implicit `self` local
							params += 1;
						}
						j += 1;
					}
					if j < len && matches!(tokens[j].kind, TokenKind::LParen) {
						let mut depth = 1usize;
						j += 1;
						let mut expect_param = true;
						while j < len && depth > 0 {
							match &tokens[j].kind {
								TokenKind::LParen => depth += 1,
								TokenKind::RParen => depth -= 1,
								TokenKind::Symbol(s) if s == "," && depth == 1 => {
									expect_param = true;
								}
								TokenKind::Ident(_) if depth == 1 && expect_param => {
									params += 1;
									expect_param = false;
								}
								_ => {}
							}
							j += 1;
						}
					}
					funcs.push(FuncScope {
						active_locals: params,
						blocks: Vec::new(),
						reported: false,
					});
					i += 1;
					continue;
				}
				"local" => {
					if let Some(next) = tokens.get(i + 1) {
						let added = if matches!(&next.kind, TokenKind::Ident(s) if s == "function") {
							1
						} else {
							let mut count = 0usize;
							let mut j = i + 1;
							let mut expect_name = true;
							let mut paren_depth = 0usize;
							let mut brace_depth = 0usize;
							while j < len {
								match &tokens[j].kind {
									TokenKind::Symbol(s) if s == "=" && paren_depth == 0 && brace_depth == 0 => break,
									TokenKind::LParen => paren_depth += 1,
									TokenKind::RParen => paren_depth = paren_depth.saturating_sub(1),
									TokenKind::LBrace => brace_depth += 1,
									TokenKind::RBrace => brace_depth = brace_depth.saturating_sub(1),
									TokenKind::Symbol(s) if s == "," && paren_depth == 0 && brace_depth == 0 => {
										expect_name = true;
									}
									TokenKind::Ident(name) if paren_depth == 0 && brace_depth == 0 && expect_name => {
										// Stop if a new statement keyword started on a later line
										if count > 0
											&& matches!(
												name.as_str(),
												"local"
													| "if"
													| "for"
													| "while"
													| "repeat"
													| "return"
													| "end"
													| "function"
													| "do"
											) {
											break;
										}
										count += 1;
										expect_name = false;
									}
									_ => {
										// End of bare `local x` declaration if a new line starts without ',' or ':'
										if count > 0 && paren_depth == 0 && brace_depth == 0 && !expect_name {
											if let Some(prev_tok) = tokens.get(j - 1) {
												if tokens[j].line > prev_tok.line
													&& !matches!(&tokens[j].kind, TokenKind::Symbol(s) if s == "=" || s == "," || s == ":")
												{
													break;
												}
											}
										}
									}
								}
								j += 1;
							}
							count.max(1)
						};
						if let Some(scope) = funcs.last_mut() {
							scope.active_locals += added;
							if scope.active_locals > MAX_LOCALS && !scope.reported {
								scope.reported = true;
								push_issue(
									issues,
									file,
									tok.line,
									tok.col,
									format!(
										"Function exceeds Roblox Luau limit of {MAX_LOCALS} local registers ({} active locals)",
										scope.active_locals
									),
								);
							}
						}
					}
				}
				"if" => {
					if !is_value_or_expr_start_prev(prev, false) {
						if let Some(scope) = funcs.last_mut() {
							scope.blocks.push(scope.active_locals);
						}
					}
				}
				"for" => {
					if let Some(scope) = funcs.last_mut() {
						scope.blocks.push(scope.active_locals);
						// Count loop variables before `=` or `in`
						let mut vars = 0usize;
						let mut j = i + 1;
						let mut expect_name = true;
						while j < len {
							match &tokens[j].kind {
								TokenKind::Symbol(s) if s == "=" => break,
								TokenKind::Ident(s) if s == "in" || s == "do" => break,
								TokenKind::Symbol(s) if s == "," => expect_name = true,
								TokenKind::Ident(_) if expect_name => {
									vars += 1;
									expect_name = false;
								}
								_ => {}
							}
							j += 1;
						}
						scope.active_locals += vars.max(1);
					}
				}
				"while" | "repeat" => {
					if let Some(scope) = funcs.last_mut() {
						scope.blocks.push(scope.active_locals);
					}
				}
				"do" => {
					// Bare `do ... end` block (not `for/while ... do`)
					// Only push when `do` opens a standalone block (prev is statement boundary/newline)
					let is_standalone_do = prev.is_none()
						|| prev.is_some_and(|p| {
							p.line < tok.line
								|| matches!(
									&p.kind,
									TokenKind::Symbol(s) if s == ";"
								)
								|| matches!(
									&p.kind,
									TokenKind::Ident(s) if matches!(s.as_str(), "then" | "else" | "do" | "repeat")
								)
						});
					if is_standalone_do {
						if let Some(scope) = funcs.last_mut() {
							scope.blocks.push(scope.active_locals);
						}
					}
				}
				"end" | "until" => {
					if let Some(scope) = funcs.last_mut() {
						if let Some(saved) = scope.blocks.pop() {
							scope.active_locals = saved;
						} else if kw == "end" && funcs.len() > 1 {
							funcs.pop();
						}
					}
				}
				_ => {}
			}
		}

		i += 1;
	}
}

/// Runs fast offline Roblox-specific lint checks (non-blocking warnings):
/// - Client scripts (`*.client.luau` / `LocalScript`) referencing `ServerStorage` or `ServerScriptService`.
/// - Server scripts (`*.server.luau` / `Script`) referencing `LocalPlayer`, `UserInputService`, `ContextActionService`, or `RenderStepped`.
/// - Deprecated legacy APIs (`wait(`, `spawn(`, `delay(`, `BodyVelocity`/`BodyPosition`/`BodyGyro`).
/// - Unbounded `while true do` loops missing `wait`/`break`/`return`/`yield`.
pub fn lint_luau_source(source: &str, file: Option<&str>, is_client: bool) -> Vec<LintWarning> {
	let is_server = file.is_some_and(|f| {
		let lower = f.to_ascii_lowercase();
		lower.ends_with(".server.luau") || lower.ends_with(".server.lua")
	});
	lint_luau_source_with_role(source, file, is_client, is_server)
}

fn has_bare_call(line: &str, name: &str) -> bool {
	let needle = format!("{name}(");
	let mut from = 0usize;
	while let Some(rel) = line[from..].find(&needle) {
		let pos = from + rel;
		if pos == 0 {
			return true;
		}
		let prev = line.as_bytes()[pos - 1];
		if !(prev.is_ascii_alphanumeric() || prev == b'_' || prev == b'.' || prev == b':') {
			return true;
		}
		from = pos + needle.len();
	}
	false
}

pub fn lint_luau_source_with_role(
	source: &str,
	file: Option<&str>,
	is_client: bool,
	is_server: bool,
) -> Vec<LintWarning> {
	let mut warnings = Vec::new();
	let is_client_file = is_client
		|| file.is_some_and(|f| {
			let lower = f.to_ascii_lowercase();
			lower.ends_with(".client.luau") || lower.ends_with(".client.lua")
		});
	let is_server_file = is_server
		|| file.is_some_and(|f| {
			let lower = f.to_ascii_lowercase();
			lower.ends_with(".server.luau") || lower.ends_with(".server.lua")
		});

	let mut clean_lines: Vec<(usize, String)> = Vec::new();
	let mut in_block_comment = false;
	let mut deprecated_reported = 0usize;

	for (idx, raw_line) in source.lines().enumerate() {
		let line_no = idx + 1;
		let line = if in_block_comment {
			if let Some(pos) = raw_line.find("]]") {
				in_block_comment = false;
				&raw_line[pos + 2..]
			} else {
				continue;
			}
		} else {
			raw_line
		};

		let trimmed = line.trim_start();
		if trimmed.starts_with("--[[") {
			if !trimmed.contains("]]") {
				in_block_comment = true;
			}
			continue;
		}
		// Strip single-line comment outside strings (approximate, fast)
		let code_part = line.split("--").next().unwrap_or(line);
		if code_part.trim().is_empty() {
			continue;
		}
		clean_lines.push((line_no, code_part.to_owned()));

		if is_client_file {
			for service in ["ServerStorage", "ServerScriptService"] {
				let has_get_service = code_part.contains(&format!("GetService(\"{service}\")"))
					|| code_part.contains(&format!("GetService('{service}')"));
				let has_dot_access = code_part.contains(&format!("game.{service}"));
				if has_get_service || has_dot_access {
					warnings.push(LintWarning {
						file: file.map(str::to_owned),
						line: line_no,
						rule: String::from("client-server-service"),
						message: format!(
							"Client script references server-only service '{service}' (not replicated to clients)"
						),
					});
				}
			}
		}

		if is_server_file {
			for (pattern, desc) in [
				("LocalPlayer", "Players.LocalPlayer is always nil on the server"),
				("UserInputService", "UserInputService only works on the client"),
				("ContextActionService", "ContextActionService only works on the client"),
				(
					"RenderStepped",
					"RunService.RenderStepped only fires on the client (use Heartbeat)",
				),
			] {
				if code_part.contains(pattern) {
					warnings.push(LintWarning {
						file: file.map(str::to_owned),
						line: line_no,
						rule: String::from("server-client-only"),
						message: format!("Server script uses '{pattern}': {desc}"),
					});
				}
			}
		}

		if deprecated_reported < 5 {
			for (legacy, modern) in [("wait", "task.wait"), ("spawn", "task.spawn"), ("delay", "task.delay")] {
				if has_bare_call(code_part, legacy) {
					deprecated_reported += 1;
					warnings.push(LintWarning {
						file: file.map(str::to_owned),
						line: line_no,
						rule: String::from("deprecated-api"),
						message: format!("Legacy '{legacy}()' is deprecated; prefer '{modern}()'"),
					});
					break;
				}
			}
			for legacy_mover in [
				"\"BodyVelocity\"",
				"'BodyVelocity'",
				"\"BodyPosition\"",
				"'BodyPosition'",
				"\"BodyGyro\"",
				"'BodyGyro'",
			] {
				if code_part.contains(legacy_mover) {
					deprecated_reported += 1;
					warnings.push(LintWarning {
						file: file.map(str::to_owned),
						line: line_no,
						rule: String::from("deprecated-api"),
						message: format!(
							"Legacy BodyMover {legacy_mover} is deprecated; prefer LinearVelocity/AlignPosition/AlignOrientation"
						),
					});
					break;
				}
			}
		}
	}

	// Detect `while true do` loops with no yield or exit inside their body
	let mut i = 0usize;
	while i < clean_lines.len() {
		let (loop_line, ref text) = clean_lines[i];
		let compact: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
		if compact.contains("while true do") {
			let mut depth = 1i32;
			let mut has_escape_or_yield = false;
			let mut j = i + 1;
			while j < clean_lines.len() && depth > 0 {
				let body_line = &clean_lines[j].1;
				if body_line.contains("wait")
					|| body_line.contains("Wait(")
					|| body_line.contains("break")
					|| body_line.contains("return")
					|| body_line.contains("yield")
				{
					has_escape_or_yield = true;
				}
				for tok in body_line.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')) {
					match tok {
						"do" | "then" | "function" => depth += 1,
						"end" => depth -= 1,
						_ => {}
					}
				}
				j += 1;
			}
			if depth <= 0 && !has_escape_or_yield {
				warnings.push(LintWarning {
					file: file.map(str::to_owned),
					line: loop_line,
					rule: String::from("unbounded-loop"),
					message: String::from(
						"`while true do` loop has no task.wait()/Wait()/break/return and will freeze Studio",
					),
				});
			}
		}
		i += 1;
	}

	// Include high-signal Roblox runtime traps (excluding legacy wait/spawn/delay already reported above)
	for trap in lint_roblox_traps(source, file) {
		if trap.rule != "trap-legacy-scheduler" {
			warnings.push(trap);
		}
	}

	let ignores = PolarisIgnoreSet::parse(source);
	warnings.retain(|w| !ignores.is_ignored(w.line, &w.rule));

	warnings
}

#[derive(Default)]
struct PolarisIgnoreSet {
	file_all: bool,
	file_rules: std::collections::HashSet<String>,
	line_all: std::collections::HashSet<usize>,
	line_rules: std::collections::HashMap<usize, std::collections::HashSet<String>>,
}

impl PolarisIgnoreSet {
	fn parse(source: &str) -> Self {
		let mut set = Self::default();
		for (idx, raw_line) in source.lines().enumerate() {
			let line_no = idx + 1;
			let Some(comment_pos) = find_line_comment_start(raw_line) else {
				continue;
			};
			let code_before = raw_line[..comment_pos].trim();
			let comment_body = raw_line[comment_pos + 2..].trim();
			let low = comment_body.to_ascii_lowercase();

			let (mode, rest) = if let Some(after) = low.strip_prefix("polaris-ignore-file") {
				("file", &comment_body[comment_body.len() - after.len()..])
			} else if let Some(after) = low.strip_prefix("polaris-ignore-next-line") {
				("next", &comment_body[comment_body.len() - after.len()..])
			} else if let Some(after) = low.strip_prefix("polaris-ignore") {
				if code_before.is_empty() {
					("next", &comment_body[comment_body.len() - after.len()..])
				} else {
					("current", &comment_body[comment_body.len() - after.len()..])
				}
			} else {
				continue;
			};

			// Ensure the directive ends at whitespace, `:`, `=`, or end-of-comment
			if let Some(first_ch) = rest.chars().next() {
				if first_ch.is_ascii_alphanumeric() || first_ch == '-' || first_ch == '_' {
					continue;
				}
			}

			// Strip optional trailing explanation after `--` or `(`
			let rules_part = rest
				.split("--")
				.next()
				.unwrap_or(rest)
				.split('(')
				.next()
				.unwrap_or(rest);
			let rules: Vec<String> = rules_part
				.split(|c: char| c.is_ascii_whitespace() || c == ',' || c == ';' || c == ':' || c == '=')
				.map(str::trim)
				.filter(|s| !s.is_empty())
				.map(|s| s.to_ascii_lowercase())
				.collect();
			let is_all = rules.is_empty() || rules.iter().any(|r| r == "all" || r == "*");

			match mode {
				"file" => {
					if is_all {
						set.file_all = true;
					} else {
						set.file_rules.extend(rules);
					}
				}
				"next" => {
					let target = line_no + 1;
					if is_all {
						set.line_all.insert(target);
					} else {
						set.line_rules.entry(target).or_default().extend(rules);
					}
				}
				_ => {
					if is_all {
						set.line_all.insert(line_no);
					} else {
						set.line_rules.entry(line_no).or_default().extend(rules);
					}
				}
			}
		}
		set
	}

	fn is_ignored(&self, line: usize, rule: &str) -> bool {
		let rule_low = rule.to_ascii_lowercase();
		self.file_all
			|| self.file_rules.contains(&rule_low)
			|| self.line_all.contains(&line)
			|| self.line_rules.get(&line).is_some_and(|s| s.contains(&rule_low))
	}

	fn is_ignored_any(&self, lines: &[usize], rule: &str) -> bool {
		lines.iter().any(|&ln| self.is_ignored(ln, rule))
	}
}

fn find_line_comment_start(line: &str) -> Option<usize> {
	let bytes = line.as_bytes();
	let mut i = 0;
	let mut quote: Option<u8> = None;
	while i < bytes.len() {
		let b = bytes[i];
		if let Some(q) = quote {
			if b == b'\\' {
				i += 2;
				continue;
			}
			if b == q {
				quote = None;
			}
			i += 1;
			continue;
		}
		if b == b'"' || b == b'\'' || b == b'`' {
			quote = Some(b);
			i += 1;
			continue;
		}
		if b == b'-' && i + 1 < bytes.len() && bytes[i + 1] == b'-' {
			return Some(i);
		}
		i += 1;
	}
	None
}

fn contains_ident_word(low: &str, word: &str) -> bool {
	low.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
		.any(|w| w == word)
}

fn is_npc_entity_expr(expr: &str) -> bool {
	let low = expr.to_ascii_lowercase();
	if low.contains("npc")
		|| low.contains("enemy")
		|| low.contains("mob")
		|| low.contains("boss")
		|| low.contains("shopkeeper")
		|| low.contains("questgiver")
		|| low.contains("humanoid")
	{
		return true;
	}
	// Anatomical rig attachment expressions like `rig.Head`, `character:FindFirstChild("Head")`
	let has_rig_owner =
		contains_ident_word(&low, "rig") || contains_ident_word(&low, "character") || contains_ident_word(&low, "char");
	let has_body_part = low.contains(".head")
		|| low.contains("\"head\"")
		|| low.contains("'head'")
		|| low.contains("uppertorso")
		|| low.contains("torso");
	has_rig_owner && has_body_part
}

fn is_explicit_npc_word(expr: &str) -> bool {
	let low = expr.to_ascii_lowercase();
	low.contains("npc")
		|| low.contains("enemy")
		|| low.contains("mob")
		|| low.contains("boss")
		|| low.contains("shopkeeper")
		|| low.contains("questgiver")
}

fn is_non_npc_billboard_name(ident_or_expr: &str) -> bool {
	let low = ident_or_expr.to_ascii_lowercase();
	low.contains("prompt")
		|| low.contains("waypoint")
		|| low.contains("district")
		|| low.contains("marker")
		|| low.contains("beacon")
		|| low.contains("aimdistance")
		|| low.contains("hpbar")
		|| low.contains("healthbar")
		|| low.contains("damagepopup")
		|| low.contains("dmgpopup")
		|| low.contains("popup")
		|| low.contains("toast")
		|| low.contains("vfx")
		|| low.contains("floating")
		|| low.contains("float")
		|| low.contains("splash")
		|| low.contains("loot")
		|| low.contains("reward")
		|| low.contains("bait")
}

fn is_npc_billboard_target(
	target_expr: &str,
	npc_vars: &std::collections::HashSet<String>,
	is_npc_file: bool,
	is_vfx_file: bool,
) -> bool {
	let trimmed = target_expr.trim().trim_end_matches(';').trim();
	if trimmed.is_empty() || trimmed == "nil" || is_non_npc_billboard_name(trimmed) {
		return false;
	}
	if is_vfx_file {
		return is_explicit_npc_word(trimmed);
	}
	if is_npc_entity_expr(trimmed) {
		return true;
	}
	let root_ident = trimmed
		.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
		.find(|s| !s.is_empty())
		.unwrap_or("");
	if npc_vars.contains(root_ident) {
		return true;
	}
	if is_npc_file {
		let low = trimmed.to_ascii_lowercase();
		let anatomical = contains_ident_word(&low, "head")
			|| contains_ident_word(&low, "torso")
			|| contains_ident_word(&low, "uppertorso")
			|| contains_ident_word(&low, "hrp")
			|| contains_ident_word(&low, "rootpart")
			|| contains_ident_word(&low, "primarypart")
			|| contains_ident_word(&low, "model")
			|| contains_ident_word(&low, "rig");
		if anatomical {
			return true;
		}
	}
	false
}

fn is_rig_motor6d_query(code_part: &str) -> bool {
	let has_class_query = code_part.contains("FindFirstChildOfClass(\"Motor6D\"")
		|| code_part.contains("FindFirstChildOfClass('Motor6D'")
		|| code_part.contains("FindFirstChildWhichIsA(\"Motor6D\"")
		|| code_part.contains("FindFirstChildWhichIsA('Motor6D'")
		|| code_part.contains("IsA(\"Motor6D\"")
		|| code_part.contains("IsA('Motor6D'")
		|| (code_part.contains("ClassName") && code_part.contains("Motor6D"));
	if has_class_query {
		return true;
	}
	// Flag creating a Motor6D only when explicitly naming an anatomical Humanoid rig joint
	// (external prop/tool/rod joints like `RodGripJoint` are valid and not affected by rig migration).
	const ANATOMICAL_JOINTS: &[&str] = &[
		"neck",
		"waist",
		"rootjoint",
		"leftshoulder",
		"rightshoulder",
		"lefthip",
		"righthip",
		"leftelbow",
		"rightelbow",
		"leftknee",
		"rightknee",
		"leftankle",
		"rightankle",
		"leftwrist",
		"rightwrist",
	];
	let low = code_part.to_ascii_lowercase();
	low.contains("motor6d") && ANATOMICAL_JOINTS.iter().any(|j| low.contains(j))
}

fn is_motor6d_cleanup_context(clean_lines: &[(usize, String)], idx: usize) -> bool {
	let is_cleanup_line = |s: &str| {
		s.contains(":Destroy(")
			|| s.contains(":Remove(")
			|| s.contains(".Parent = nil")
			|| s.contains(".Parent=nil")
			|| s.contains(".Enabled = false")
			|| s.contains(".Enabled=false")
	};
	if is_cleanup_line(&clean_lines[idx].1) {
		return true;
	}
	for next in clean_lines.iter().skip(idx + 1).take(2) {
		let t = next.1.trim();
		if t == "end" || t.starts_with("else") {
			break;
		}
		if is_cleanup_line(t) {
			return true;
		}
	}
	false
}

/// Detects high-impact Roblox runtime traps (`--lint-traps`):
/// - `GetDataStore` / `GetOrderedDataStore` without an `IsStudio()` guard in the same script
/// - `:InvokeClient(` (server can hang indefinitely if a client disconnects/exploits)
/// - `Lighting.Technology = ...` (script-not-writable at runtime; throws security error)
/// - Legacy `wait(`, `spawn(`, `delay(` (prefer `task.wait`, `task.spawn`, `task.delay`)
/// - 2026 rules:
///   - `UIGradient` parented directly onto a `TextButton` (darkens/multiplies button text)
///   - `Motor6D`-only rig joint queries without `AnimationConstraint` support
///   - `Instance.new("SurfaceAppearance")` inside loops (HTTP 429 / asset gen storm; `:Clone()` a template)
///   - `BillboardGui` attached to NPC/Humanoid hierarchies (clutter/z-fighting/draw-calls; use `ProximityPrompt` or HUD)
///
/// Supports per-line (`-- polaris-ignore <rule>`), next-line (`-- polaris-ignore-next-line <rule>`),
/// and file-level (`-- polaris-ignore-file <rule>`) suppression comments.
pub fn lint_roblox_traps(source: &str, file: Option<&str>) -> Vec<LintWarning> {
	lint_roblox_traps_with_config(source, file, &[], None)
}

pub fn lint_roblox_traps_with_config(
	source: &str,
	file: Option<&str>,
	config_ignore: &[String],
	rig_mode: Option<&str>,
) -> Vec<LintWarning> {
	let mut ignores = PolarisIgnoreSet::parse(source);
	for rule in config_ignore {
		let r = rule.trim().to_ascii_lowercase();
		if r == "all" || r == "*" {
			ignores.file_all = true;
		} else if !r.is_empty() {
			ignores.file_rules.insert(r);
		}
	}
	if rig_mode.is_some_and(|r| r.trim().eq_ignore_ascii_case("r6")) {
		ignores
			.file_rules
			.insert(String::from("trap-motor6d-no-animconstraint"));
	}
	let mut traps = Vec::new();
	let mut clean_lines: Vec<(usize, String)> = Vec::new();
	let mut in_block_comment = false;
	let mut has_is_studio_guard = false;
	let mut has_animation_constraint = false;

	for (idx, raw_line) in source.lines().enumerate() {
		let line_no = idx + 1;
		let line = if in_block_comment {
			if let Some(pos) = raw_line.find("]]") {
				in_block_comment = false;
				&raw_line[pos + 2..]
			} else {
				continue;
			}
		} else {
			raw_line
		};

		let trimmed = line.trim_start();
		if trimmed.starts_with("--[[") {
			if !trimmed.contains("]]") {
				in_block_comment = true;
			}
			continue;
		}

		let code_part = match find_line_comment_start(line) {
			Some(pos) => &line[..pos],
			None => line,
		};
		if code_part.trim().is_empty() {
			continue;
		}
		if code_part.contains("IsStudio(") {
			has_is_studio_guard = true;
		}
		if code_part.contains("AnimationConstraint") {
			has_animation_constraint = true;
		}
		clean_lines.push((line_no, code_part.to_owned()));
	}

	let is_npc_file = file.is_some_and(|f| {
		let fl = f.to_ascii_lowercase();
		fl.contains("npc")
			|| fl.contains("enemy")
			|| fl.contains("mob")
			|| fl.contains("boss")
			|| fl.contains("shopkeeper")
			|| fl.contains("questgiver")
	});
	let is_vfx_file = !is_npc_file
		&& file.is_some_and(|f| {
			let fl = f.to_ascii_lowercase();
			fl.contains("vfx") || fl.contains("effect") || fl.contains("particle") || fl.contains("feedback")
		});
	let is_viewport_preview_file = (file.is_some_and(|f| {
		let fl = f.to_ascii_lowercase();
		fl.contains("viewport") || fl.contains("preview")
	}) || clean_lines.iter().any(|(_, l)| l.contains("ViewportFrame")))
		&& !clean_lines.iter().any(|(_, l)| l.contains("Humanoid"));

	let extract_assigned_ident = |code: &str, needle: &str| -> Option<String> {
		let eq_pos = code.find('=')?;
		let needle_pos = code.find(needle)?;
		if needle_pos < eq_pos {
			return None;
		}
		let lhs = code[..eq_pos].trim();
		let lhs = lhs.strip_prefix("local ").unwrap_or(lhs).trim();
		// Strip optional Luau type annotation `foo: TextButton`
		let ident = lhs.split(':').next().unwrap_or(lhs).trim();
		if !ident.is_empty() && ident.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
			Some(ident.to_owned())
		} else {
			None
		}
	};

	fn extract_any_assigned_ident(code: &str) -> Option<(String, &str)> {
		let eq_pos = code.find('=')?;
		let after_eq = &code[eq_pos + 1..];
		if after_eq.starts_with('=') {
			return None;
		}
		let before_eq = &code[..eq_pos];
		if before_eq.ends_with('~') || before_eq.ends_with('<') || before_eq.ends_with('>') {
			return None;
		}
		let lhs = before_eq.trim();
		let lhs = lhs.strip_prefix("local ").unwrap_or(lhs).trim();
		let ident = lhs.split(':').next().unwrap_or(lhs).trim();
		if !ident.is_empty() && ident.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
			Some((ident.to_owned(), after_eq.trim()))
		} else {
			None
		}
	}

	let mut text_button_vars: std::collections::HashSet<String> = std::collections::HashSet::new();
	let mut ui_gradient_vars: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
	let mut billboard_vars: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
	let mut flagged_billboards: std::collections::HashSet<String> = std::collections::HashSet::new();
	let mut npc_part_vars: std::collections::HashSet<String> = std::collections::HashSet::new();
	// Track block stack to know accurately if we are inside a `for`/`while`/`repeat` loop
	let mut block_stack: Vec<bool> = Vec::new(); // true = loop block, false = non-loop block
	let mut motor6d_flagged = false;

	for (line_idx, (line_no, code_part)) in clean_lines.iter().enumerate() {
		let trimmed = code_part.trim();

		// Track variables explicitly derived from NPC/Humanoid expressions
		if let Some((ident, rhs)) = extract_any_assigned_ident(code_part) {
			if !rhs.contains("Instance.new(\"BillboardGui\"")
				&& !rhs.contains("Instance.new('BillboardGui'")
				&& is_npc_entity_expr(rhs)
			{
				npc_part_vars.insert(ident);
			}
		}

		// 1. GetDataStore / GetOrderedDataStore without RunService:IsStudio() guard
		if !has_is_studio_guard
			&& (code_part.contains("GetDataStore(") || code_part.contains("GetOrderedDataStore("))
			&& !ignores.is_ignored(*line_no, "trap-datastore-no-studio-guard")
		{
			traps.push(LintWarning {
				file: file.map(str::to_owned),
				line: *line_no,
				rule: String::from("trap-datastore-no-studio-guard"),
				message: String::from(
					"GetDataStore/GetOrderedDataStore called without RunService:IsStudio() guard (risks writing LIVE DataStores from Studio)",
				),
			});
		}

		// 2. RemoteFunction:InvokeClient(...)
		if code_part.contains(":InvokeClient(") && !ignores.is_ignored(*line_no, "trap-invoke-client") {
			traps.push(LintWarning {
				file: file.map(str::to_owned),
				line: *line_no,
				rule: String::from("trap-invoke-client"),
				message: String::from(
					"RemoteFunction:InvokeClient() can hang the server forever if the client disconnects or exploits; use RemoteEvent instead",
				),
			});
		}

		// 3. Lighting.Technology = ... (assignment, not == comparison)
		if let Some(pos) = code_part.find(".Technology") {
			let after = code_part[pos + ".Technology".len()..].trim_start();
			if after.starts_with('=') && !after.starts_with("==") {
				let before = &code_part[..pos];
				if (before.contains("Lighting") || before.contains("lighting"))
					&& !ignores.is_ignored(*line_no, "trap-lighting-technology-assign")
				{
					traps.push(LintWarning {
						file: file.map(str::to_owned),
						line: *line_no,
						rule: String::from("trap-lighting-technology-assign"),
						message: String::from(
							"Lighting.Technology is not writable by scripts at runtime (throws security error in Playtest); set it in Studio properties instead",
						),
					});
				}
			}
		}

		// 4. Legacy global wait(), spawn(), delay()
		if !ignores.is_ignored(*line_no, "trap-legacy-scheduler") {
			for (legacy, modern) in [("wait", "task.wait"), ("spawn", "task.spawn"), ("delay", "task.delay")] {
				if has_bare_call(code_part, legacy) {
					traps.push(LintWarning {
						file: file.map(str::to_owned),
						line: *line_no,
						rule: String::from("trap-legacy-scheduler"),
						message: format!("Legacy '{legacy}()' is deprecated and throttled; replace with '{modern}()'"),
					});
				}
			}
		}

		// 5. (2026) Direct UIGradient parented onto a TextButton
		if code_part.contains("Instance.new(\"TextButton\"") || code_part.contains("Instance.new('TextButton'") {
			if let Some(ident) = extract_assigned_ident(code_part, "Instance.new(") {
				text_button_vars.insert(ident);
			}
		}
		if code_part.contains("Instance.new(\"UIGradient\"") || code_part.contains("Instance.new('UIGradient'") {
			if let Some(ident) = extract_assigned_ident(code_part, "Instance.new(") {
				ui_gradient_vars.insert(ident, *line_no);
			}
			// Check 2-arg form: Instance.new("UIGradient", textBtn)
			if let Some(pos) = code_part.find("UIGradient") {
				let after = &code_part[pos + "UIGradient".len()..];
				if let Some(comma) = after.find(',') {
					let arg2 = after[comma + 1..].split(')').next().unwrap_or("").trim();
					if text_button_vars.contains(arg2) && !ignores.is_ignored(*line_no, "trap-uigradient-on-textbutton")
					{
						traps.push(LintWarning {
							file: file.map(str::to_owned),
							line: *line_no,
							rule: String::from("trap-uigradient-on-textbutton"),
							message: format!(
								"UIGradient parented directly to TextButton '{arg2}' multiplies and darkens button TextColor3; apply UIGradient to a child background Frame instead"
							),
						});
					}
				}
			}
		}
		if let Some(pos) = code_part.find(".Parent") {
			let after = code_part[pos + ".Parent".len()..].trim_start();
			if let Some(rest) = after.strip_prefix('=') {
				if !rest.starts_with('=') {
					let lhs = code_part[..pos].trim();
					let rhs = rest.trim().trim_end_matches(';').trim();
					if let Some(&created_line) = ui_gradient_vars.get(lhs) {
						if text_button_vars.contains(rhs)
							&& !ignores.is_ignored_any(&[created_line, *line_no], "trap-uigradient-on-textbutton")
						{
							traps.push(LintWarning {
								file: file.map(str::to_owned),
								line: *line_no,
								rule: String::from("trap-uigradient-on-textbutton"),
								message: format!(
									"UIGradient '{lhs}' parented directly to TextButton '{rhs}' multiplies and darkens button TextColor3; apply UIGradient to a child background Frame instead"
								),
							});
						}
					}
					if let Some(&created_line) = billboard_vars.get(lhs) {
						if !flagged_billboards.contains(lhs)
							&& !is_non_npc_billboard_name(lhs)
							&& is_npc_billboard_target(rhs, &npc_part_vars, is_npc_file, is_vfx_file)
						{
							flagged_billboards.insert(lhs.to_owned());
							if !ignores.is_ignored_any(&[created_line, *line_no], "trap-billboardgui-on-npc") {
								traps.push(LintWarning {
									file: file.map(str::to_owned),
									line: *line_no,
									rule: String::from("trap-billboardgui-on-npc"),
									message: String::from(
										"BillboardGui on NPCs adds draw-call overhead and visual clutter/z-fighting; prefer ProximityPrompt or a pooled screen-space indicator",
									),
								});
							}
						}
					}
				}
			}
		}

		// 6. (2026) Motor6D-only rig joint queries without AnimationConstraint support
		if !motor6d_flagged
			&& !has_animation_constraint
			&& !is_viewport_preview_file
			&& is_rig_motor6d_query(code_part)
			&& !is_motor6d_cleanup_context(&clean_lines, line_idx)
			&& !ignores.is_ignored(*line_no, "trap-motor6d-no-animconstraint")
		{
			motor6d_flagged = true;
			traps.push(LintWarning {
				file: file.map(str::to_owned),
				line: *line_no,
				rule: String::from("trap-motor6d-no-animconstraint"),
				message: String::from(
					"Motor6D rig query without AnimationConstraint fallback; modern Roblox rigs migrate joints to AnimationConstraint",
				),
			});
		}

		// 7. (2026) Instance.new("SurfaceAppearance") inside a loop (HTTP 429 / engine asset storm)
		let in_loop = block_stack.iter().any(|&is_loop| is_loop);
		if in_loop
			&& (code_part.contains("Instance.new(\"SurfaceAppearance\"")
				|| code_part.contains("Instance.new('SurfaceAppearance'"))
			&& !ignores.is_ignored(*line_no, "trap-surfaceappearance-in-loop")
		{
			traps.push(LintWarning {
				file: file.map(str::to_owned),
				line: *line_no,
				rule: String::from("trap-surfaceappearance-in-loop"),
				message: String::from(
					"Instance.new(\"SurfaceAppearance\") inside a loop triggers HTTP 429 / texture generation storms; create one template outside the loop and :Clone() it",
				),
			});
		}

		// 8. (2026) BillboardGui attached to NPC/Humanoid hierarchies
		if code_part.contains("Instance.new(\"BillboardGui\"") || code_part.contains("Instance.new('BillboardGui'") {
			if let Some(ident) = extract_assigned_ident(code_part, "Instance.new(") {
				billboard_vars.insert(ident.clone(), *line_no);
				// Check 2-arg form: Instance.new("BillboardGui", npcHead)
				if let Some(pos) = code_part.find("BillboardGui") {
					let after = &code_part[pos + "BillboardGui".len()..];
					if let Some(comma) = after.find(',') {
						let arg2 = after[comma + 1..].split(')').next().unwrap_or("").trim();
						if !is_non_npc_billboard_name(&ident)
							&& is_npc_billboard_target(arg2, &npc_part_vars, is_npc_file, is_vfx_file)
						{
							flagged_billboards.insert(ident);
							if !ignores.is_ignored(*line_no, "trap-billboardgui-on-npc") {
								traps.push(LintWarning {
									file: file.map(str::to_owned),
									line: *line_no,
									rule: String::from("trap-billboardgui-on-npc"),
									message: String::from(
										"BillboardGui on NPCs adds draw-call overhead and visual clutter/z-fighting; prefer ProximityPrompt or a pooled screen-space indicator",
									),
								});
							}
						}
					}
				}
			} else if let Some(pos) = code_part.find("BillboardGui") {
				let after = &code_part[pos + "BillboardGui".len()..];
				if let Some(comma) = after.find(',') {
					let arg2 = after[comma + 1..].split(')').next().unwrap_or("").trim();
					if is_npc_billboard_target(arg2, &npc_part_vars, is_npc_file, is_vfx_file)
						&& !ignores.is_ignored(*line_no, "trap-billboardgui-on-npc")
					{
						traps.push(LintWarning {
							file: file.map(str::to_owned),
							line: *line_no,
							rule: String::from("trap-billboardgui-on-npc"),
							message: String::from(
								"BillboardGui on NPCs adds draw-call overhead and visual clutter/z-fighting; prefer ProximityPrompt or a pooled screen-space indicator",
							),
						});
					}
				}
			}
		}
		if let Some(pos) = code_part.find(".Adornee") {
			let after = code_part[pos + ".Adornee".len()..].trim_start();
			if let Some(rest) = after.strip_prefix('=') {
				if !rest.starts_with('=') {
					let lhs = code_part[..pos].trim();
					let rhs = rest.trim().trim_end_matches(';').trim();
					if let Some(&created_line) = billboard_vars.get(lhs) {
						if !flagged_billboards.contains(lhs)
							&& !is_non_npc_billboard_name(lhs)
							&& is_npc_billboard_target(rhs, &npc_part_vars, is_npc_file, is_vfx_file)
						{
							flagged_billboards.insert(lhs.to_owned());
							if !ignores.is_ignored_any(&[created_line, *line_no], "trap-billboardgui-on-npc") {
								traps.push(LintWarning {
									file: file.map(str::to_owned),
									line: *line_no,
									rule: String::from("trap-billboardgui-on-npc"),
									message: String::from(
										"BillboardGui on NPCs adds draw-call overhead and visual clutter/z-fighting; prefer ProximityPrompt or a pooled screen-space indicator",
									),
								});
							}
						}
					}
				}
			}
		}

		// Update simple line-based Luau block/loop stack after scanning line statements
		let words: Vec<&str> = trimmed
			.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
			.filter(|w| !w.is_empty())
			.collect();
		let mut i = 0;
		while i < words.len() {
			match words[i] {
				"for" | "while" => {
					// Count as loop if `do` appears on this line (or multiline header)
					if words[i + 1..].contains(&"do") || i == 0 {
						block_stack.push(true);
					}
				}
				"repeat" => {
					block_stack.push(true);
				}
				"function" => {
					block_stack.push(false);
				}
				"if" => {
					// Only count block `if ... then`, not inline ternary `if a then b else c`
					let has_else_expr = words[i + 1..].contains(&"else") && !words[i + 1..].contains(&"end");
					if words[i + 1..].contains(&"then") && !has_else_expr {
						block_stack.push(false);
					}
				}
				"do" => {
					// Standalone `do` block (not preceded by `for`/`while` on same line)
					if i == 0 {
						block_stack.push(false);
					}
				}
				"end" | "until" => {
					let _ = block_stack.pop();
				}
				_ => {}
			}
			i += 1;
		}
	}

	traps
}

/// Extracts simple static `require(...)` chains like `require(script.Parent.Foo)`
/// or `require(game:GetService("ReplicatedStorage").Shared.Config)` for tree validation.
pub fn extract_static_requires(source: &str) -> Vec<StaticRequire> {
	let mut out = Vec::new();
	let mut in_block_comment = false;

	for (idx, raw_line) in source.lines().enumerate() {
		let line_no = idx + 1;
		let line = if in_block_comment {
			if let Some(pos) = raw_line.find("]]") {
				in_block_comment = false;
				&raw_line[pos + 2..]
			} else {
				continue;
			}
		} else {
			raw_line
		};

		let trimmed = line.trim_start();
		if trimmed.starts_with("--[[") {
			if !trimmed.contains("]]") {
				in_block_comment = true;
			}
			continue;
		}
		let code_part = line.split("--").next().unwrap_or(line);

		let mut search_from = 0usize;
		while let Some(rel) = code_part[search_from..].find("require(") {
			let start = search_from + rel;
			// Ensure `require(` isn't part of another identifier like `my_require(`
			if start > 0 {
				let prev_b = code_part.as_bytes()[start - 1];
				if prev_b.is_ascii_alphanumeric() || prev_b == b'_' || prev_b == b'.' || prev_b == b':' {
					search_from = start + 8;
					continue;
				}
			}

			let arg_start = start + 8;
			let bytes = code_part.as_bytes();
			let mut depth = 1usize;
			let mut pos = arg_start;
			while pos < bytes.len() && depth > 0 {
				match bytes[pos] {
					b'(' => depth += 1,
					b')' => depth -= 1,
					_ => {}
				}
				pos += 1;
			}
			if depth != 0 {
				break;
			}
			let inner = code_part[arg_start..pos - 1].trim();
			search_from = pos;

			if let Some(parsed) = parse_static_require_expr(inner, line_no) {
				out.push(parsed);
			}
		}
	}

	out
}

fn parse_static_require_expr(expr: &str, line: usize) -> Option<StaticRequire> {
	// Reject dynamic expressions (WaitForChild, FindFirstChild, indexing, calls other than GetService)
	if expr.contains('[') || expr.contains("WaitForChild") || expr.contains("FindFirstChild") || expr.contains(' ') {
		return None;
	}

	let is_ident = |s: &str| {
		!s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') && !s.as_bytes()[0].is_ascii_digit()
	};

	if let Some(rest) = expr.strip_prefix("script.") {
		let segments: Vec<String> = rest.split('.').map(str::to_owned).collect();
		if !segments.is_empty() && segments.iter().all(|s| is_ident(s)) {
			return Some(StaticRequire {
				line,
				root_is_script: true,
				segments,
				raw: expr.to_owned(),
			});
		}
		return None;
	}

	if let Some(rest) = expr.strip_prefix("game.") {
		let segments: Vec<String> = rest.split('.').map(str::to_owned).collect();
		if segments.len() >= 2 && segments.iter().all(|s| is_ident(s)) {
			return Some(StaticRequire {
				line,
				root_is_script: false,
				segments,
				raw: expr.to_owned(),
			});
		}
		return None;
	}

	if let Some(after) = expr.strip_prefix("game:GetService(") {
		let close = after.find(").")?;
		let svc_quoted = &after[..close];
		let svc = svc_quoted
			.strip_prefix('"')
			.and_then(|s| s.strip_suffix('"'))
			.or_else(|| svc_quoted.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))?;
		let rest = &after[close + 2..];
		let mut segments = vec![svc.to_owned()];
		for part in rest.split('.') {
			if !is_ident(part) {
				return None;
			}
			segments.push(part.to_owned());
		}
		if segments.len() >= 2 && is_ident(svc) {
			return Some(StaticRequire {
				line,
				root_is_script: false,
				segments,
				raw: expr.to_owned(),
			});
		}
	}

	None
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn accepts_valid_modern_luau() {
		let src = r#"
--!strict
type Item = { name: string, count: number }

local function greet(name: string, loud: boolean?): string
	local tag = if loud then "LOUD" else "quiet"
	local msg = `Hello {if loud then string.upper(name) else name} ({tag})`
	for i, v in { 1, 2, 3 } do
		if i == 2 then
			continue
		end
	end
	repeat
		break
	until true
	return msg
end

return greet
"#;
		let issues = validate_luau(src, None);
		assert!(issues.is_empty(), "unexpected issues: {issues:?}");
	}

	#[test]
	fn catches_unclosed_block_and_invalid_ops() {
		let src = "local function broken(a)\n\tif a != 1 then\n\t\tprint(a)\nend\n";
		let issues = validate_luau(src, None);
		assert!(!issues.is_empty());
		assert!(issues.iter().any(|i| i.message.contains("!=")));
		assert!(issues.iter().any(|i| i.message.contains("Unclosed")));
	}

	#[test]
	fn catches_unterminated_string() {
		let src = "local s = \"oops\nreturn s";
		let issues = validate_luau(src, None);
		assert_eq!(issues.len(), 1);
		assert!(issues[0].message.contains("Unterminated string"));
	}

	#[test]
	fn catches_mismatched_parens() {
		let issues = validate_luau("local x = ({1, 2)}\n", None);
		assert!(!issues.is_empty());
		assert!(issues[0].message.contains("Mismatched delimiter"));
	}

	#[test]
	fn catches_over_200_local_registers_offline() {
		let mut src = String::from("local function huge()\n");
		for i in 1..=205 {
			src.push_str(&format!("\tlocal v{i} = {i}\n"));
		}
		src.push_str("end\n");
		let issues = validate_luau(&src, Some("Huge.luau"));
		assert!(
			issues.iter().any(|i| i.message.contains("200 local registers")),
			"expected 200-local error, got: {issues:?}"
		);

		// Scoped blocks reuse registers, so 220 locals in separate `do ... end` blocks must pass!
		let mut scoped = String::from("local function okScoped()\n");
		for i in 1..=220 {
			scoped.push_str(&format!("\tdo local v{i} = {i} end\n"));
		}
		scoped.push_str("end\n");
		let scoped_issues = validate_luau(&scoped, Some("Scoped.luau"));
		assert!(scoped_issues.is_empty(), "unexpected issues: {scoped_issues:?}");
	}

	#[test]
	fn lints_client_server_service_and_extracts_static_requires() {
		let src = r#"
local ss = game:GetService("ServerStorage")
local a = require(script.Parent.Util)
local b = require(game:GetService("ReplicatedStorage").Shared.Config)
"#;
		let warnings = lint_luau_source(src, Some("src/Client/Bad.client.luau"), false);
		assert_eq!(warnings.len(), 1);
		assert_eq!(warnings[0].rule, "client-server-service");

		let reqs = extract_static_requires(src);
		assert_eq!(reqs.len(), 2);
		assert!(reqs[0].root_is_script);
		assert_eq!(reqs[0].segments, vec!["Parent", "Util"]);
		assert!(!reqs[1].root_is_script);
		assert_eq!(reqs[1].segments, vec!["ReplicatedStorage", "Shared", "Config"]);
	}

	#[test]
	fn lints_server_client_apis_deprecated_and_unbounded_loops() {
		let src = r#"
local uis = game:GetService("UserInputService")
local lp = game.Players.LocalPlayer
wait(0.5)
while true do
	local x = 1 + 1
end
"#;
		let warnings = lint_luau_source(src, Some("src/Server/Bad.server.luau"), false);
		assert!(warnings
			.iter()
			.any(|w| w.rule == "server-client-only" && w.message.contains("UserInputService")));
		assert!(warnings
			.iter()
			.any(|w| w.rule == "server-client-only" && w.message.contains("LocalPlayer")));
		assert!(warnings
			.iter()
			.any(|w| w.rule == "deprecated-api" && w.message.contains("wait()")));
		assert!(warnings.iter().any(|w| w.rule == "unbounded-loop"));

		// Safe loop with task.wait must NOT trigger unbounded-loop or deprecated-api
		let good = "while true do\n\ttask.wait(1)\nend\n";
		let good_w = lint_luau_source(good, Some("src/Server/Good.server.luau"), false);
		assert!(good_w.is_empty(), "expected no warnings, got: {good_w:?}");
	}

	#[test]
	fn lint_roblox_traps_catches_all_four_patterns_and_respects_guards() {
		let bad = r#"
local ds = game:GetService("DataStoreService"):GetDataStore("PlayerData")
local res = remoteFunc:InvokeClient(player, "ping")
game.Lighting.Technology = Enum.Technology.Future
wait(0.2)
spawn(function() end)
delay(1, function() end)
"#;
		let traps = lint_roblox_traps(bad, Some("src/Server/Data.server.luau"));
		assert!(traps.iter().any(|t| t.rule == "trap-datastore-no-studio-guard"));
		assert!(traps.iter().any(|t| t.rule == "trap-invoke-client"));
		assert!(traps.iter().any(|t| t.rule == "trap-lighting-technology-assign"));
		assert_eq!(traps.iter().filter(|t| t.rule == "trap-legacy-scheduler").count(), 3);

		let safe = r#"
local RunService = game:GetService("RunService")
if not RunService:IsStudio() then
	local ds = game:GetService("DataStoreService"):GetDataStore("PlayerData")
end
if game.Lighting.Technology == Enum.Technology.Future then
	task.wait(0.1)
	task.spawn(function() end)
	task.delay(1, function() end)
end
"#;
		let safe_traps = lint_roblox_traps(safe, Some("src/Server/Safe.server.luau"));
		assert!(safe_traps.is_empty(), "expected 0 traps, got: {safe_traps:?}");
	}

	#[test]
	fn lint_roblox_traps_2026_rules_detect_and_allow_safe_patterns() {
		let bad = r#"
local playBtn = Instance.new("TextButton")
local grad = Instance.new("UIGradient")
grad.Parent = playBtn
local motor = rig:FindFirstChildOfClass("Motor6D")
for _, part in ipairs(parts) do
	local sa = Instance.new("SurfaceAppearance")
	sa.Parent = part
end
local npcHead = npcModel:FindFirstChild("Head")
local tag = Instance.new("BillboardGui")
tag.Adornee = npcHead
"#;
		let traps = lint_roblox_traps(bad, Some("src/Client/HudAndNpc.client.luau"));
		assert!(
			traps.iter().any(|t| t.rule == "trap-uigradient-on-textbutton"),
			"missing uigradient trap: {traps:?}"
		);
		assert!(
			traps.iter().any(|t| t.rule == "trap-motor6d-no-animconstraint"),
			"missing motor6d trap: {traps:?}"
		);
		assert!(
			traps.iter().any(|t| t.rule == "trap-surfaceappearance-in-loop"),
			"missing surfaceappearance loop trap: {traps:?}"
		);
		assert!(
			traps.iter().any(|t| t.rule == "trap-billboardgui-on-npc"),
			"missing billboardgui npc trap: {traps:?}"
		);

		let good = r#"
local bgFrame = Instance.new("Frame")
local grad = Instance.new("UIGradient")
grad.Parent = bgFrame
local joint = rig:FindFirstChildOfClass("AnimationConstraint") or rig:FindFirstChildOfClass("Motor6D")
local saTemplate = Instance.new("SurfaceAppearance")
for _, part in ipairs(parts) do
	local sa = saTemplate:Clone()
	sa.Parent = part
end
"#;
		let good_traps = lint_roblox_traps(good, Some("src/Client/Clean.client.luau"));
		assert!(good_traps.is_empty(), "expected 0 traps, got: {good_traps:?}");
	}

	#[test]
	fn lint_roblox_traps_no_false_positives_for_world_billboards_and_prop_motor6d() {
		let fishing_script = r#"
local player = game.Players.LocalPlayer
local hrp = player.Character:FindFirstChild("HumanoidRootPart")

-- World BillboardGui on water bobber / ground popup (not an NPC)
local aimTag = Instance.new("BillboardGui")
aimTag.Name = "AimDistanceTag"
aimTag.Adornee = waterMarker
aimTag.Parent = waterMarker

local popup = Instance.new("BillboardGui")
popup.Name = "BaitPopup"
popup.Parent = groundNode

-- External prop Motor6D attaching a fishing rod to hand
local grip = Instance.new("Motor6D")
grip.Name = "RodGripJoint"
grip.Part0 = rightHand
grip.Part1 = rodHandle
grip.Parent = rightHand
"#;
		let traps = lint_roblox_traps(fishing_script, Some("src/Client/FishingController.client.luau"));
		assert!(
			traps.is_empty(),
			"expected 0 traps for world billboards & prop Motor6D, got: {traps:?}"
		);
	}

	#[test]
	fn lint_roblox_traps_supports_polaris_ignore_comments() {
		let ignored = r#"
-- polaris-ignore trap-motor6d-no-animconstraint
local motor = rig:FindFirstChildOfClass("Motor6D")
local npcHead = npcModel:FindFirstChild("Head")
local tag = Instance.new("BillboardGui") -- polaris-ignore trap-billboardgui-on-npc (intentional debug tag)
tag.Adornee = npcHead
wait(0.1) -- polaris-ignore trap-legacy-scheduler
"#;
		let traps = lint_roblox_traps(ignored, Some("src/Client/Debug.client.luau"));
		assert!(
			traps.is_empty(),
			"expected all ignored traps suppressed, got: {traps:?}"
		);

		let file_ignored = r#"
-- polaris-ignore-file trap-legacy-scheduler
wait(0.1)
spawn(function() end)
"#;
		let traps_file = lint_roblox_traps(file_ignored, Some("src/Client/Legacy.client.luau"));
		assert!(
			traps_file.is_empty(),
			"expected file-ignored traps suppressed, got: {traps_file:?}"
		);
	}

	#[test]
	fn lint_roblox_traps_respects_polaris_toml_r6_and_ignore_list() {
		let r6_src = r#"
local motor = rig:FindFirstChildOfClass("Motor6D")
local promptUi = Instance.new("BillboardGui")
promptUi.Adornee = npcHead
local districtWaypoint = Instance.new("BillboardGui")
districtWaypoint.Adornee = npcModel
"#;
		let traps = lint_roblox_traps_with_config(r6_src, Some("src/Client/R6Combat.client.luau"), &[], Some("R6"));
		assert!(
			traps.is_empty(),
			"expected R6 rig + prompt/waypoint billboards clean, got: {traps:?}"
		);

		let npc_src = r#"
local npcHead = npcModel:FindFirstChild("Head")
local tag = Instance.new("BillboardGui")
tag.Adornee = npcHead
"#;
		let suppressed = lint_roblox_traps_with_config(
			npc_src,
			Some("src/Client/Npc.client.luau"),
			&[String::from("trap-billboardgui-on-npc")],
			None,
		);
		assert!(suppressed.is_empty());
	}

	#[test]
	fn lint_roblox_traps_ignores_viewport_motor6d_cleanup_and_vfx_popups() {
		let preview_src = r#"
local viewport = Instance.new("ViewportFrame")
for _, d in ipairs(clone:GetDescendants()) do
	if d:IsA("Motor6D") or d:IsA("Weld") then
		d:Destroy()
	end
end
"#;
		let traps_preview = lint_roblox_traps(preview_src, Some("src/Client/GearPreview3D.luau"));
		assert!(
			traps_preview.is_empty(),
			"expected 0 traps for ViewportFrame Motor6D cleanup, got: {traps_preview:?}"
		);

		let generic_cleanup_src = r#"
for _, d in ipairs(model:GetDescendants()) do
	if d:IsA("Motor6D") then
		d:Destroy()
	end
end
"#;
		let traps_cleanup = lint_roblox_traps(generic_cleanup_src, Some("src/Server/PropBuilder.luau"));
		assert!(
			traps_cleanup.is_empty(),
			"expected 0 traps when Motor6D is only destroyed, got: {traps_cleanup:?}"
		);

		let vfx_src = r#"
local hrp = player.Character:FindFirstChild("HumanoidRootPart")
local gui = Instance.new("BillboardGui")
gui.Adornee = hrp
gui.Parent = hrp
local floatPopup = Instance.new("BillboardGui", player.Character.Head)
"#;
		let traps_vfx = lint_roblox_traps(vfx_src, Some("src/Client/VFXController.luau"));
		assert!(
			traps_vfx.is_empty(),
			"expected 0 traps for floating VFX BillboardGui, got: {traps_vfx:?}"
		);
	}
}
