pub mod cst;
pub mod format;
pub mod hover;
pub mod layout;
pub mod lexer;
pub mod macros;
pub mod parser;
pub mod service;
pub mod token;
pub mod walk;

use std::path::PathBuf;

pub use cst::*;
pub use layout::layout;
pub use lexer::{LexMode, Lexer};
pub use parser::{ParseError, Parser};
pub use token::{Span, Token, TokenKind};

static NEXT_FILE_ID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);

pub fn parse(src: &str) -> Result<Module, ParseError> {
    parse_with_path(src, PathBuf::from("<memory>"))
}

pub fn parse_with_path(src: &str, path: PathBuf) -> Result<Module, ParseError> {
    let (laid_out, map) = layout::layout_with_map(src);
    let file = NEXT_FILE_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let lexer = Lexer::new(&laid_out).with_position_map(map).with_file(file);
    let mut parser = Parser::new(lexer);
    parser.parse_module(path)
}

pub fn parse_expression(src: &str) -> Result<Expr, ParseError> {
    let laid_out = layout::layout(src);
    // A fresh file id, so the spans of an interpolated expression do not collide with the spans
    // of the source around it (they are relative to the snippet).
    let file = NEXT_FILE_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let lexer = Lexer::new(&laid_out).with_file(file);
    let mut parser = Parser::new(lexer);
    parser.parse_expr()
}
