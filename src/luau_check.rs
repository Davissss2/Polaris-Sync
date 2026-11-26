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
		let issues = validate_luau("local s = \"oops\nreturn s", None);
		assert_eq!(issues.len(), 1);
		assert!(issues[0].message.contains("Unterminated string"));
	}

	#[test]
	fn catches_mismatched_parens() {
		let issues = validate_luau("local x = ({1, 2)}\n", None);
		assert!(!issues.is_empty());
		assert!(issues[0].message.contains("Mismatched delimiter"));
	}
}
