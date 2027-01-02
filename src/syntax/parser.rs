use std::path::PathBuf;

use super::cst::*;
use super::lexer::{LexMode, Lexer};
use super::token::{Span, Token, TokenKind};
use thiserror::Error;

#[derive(Debug, Error, Clone, PartialEq)]
#[error("{message} at line {line}:{col}", line = span.line, col = span.col)]
pub struct ParseError {
    pub message: String,
    pub span: Span,
}

impl ParseError {
    pub fn new(message: impl Into<String>, span: Span) -> Self {
        Self {
            message: message.into(),
            span,
        }
    }

    pub fn unexpected(expected: impl Into<String>, found: &TokenKind, span: Span) -> Self {
        Self {
            message: format!("Expected {}, found {:?}", expected.into(), found),
            span,
        }
    }
}

pub struct Parser<'a> {
    lexer: Lexer<'a>,
    current: Token,
    peeked: Option<Token>,
    /// The last token taken by `advance`.
    prev_span: Span,
    /// Counts the names and spans made up for `try`/`catch`, so that no two are alike.
    synth: usize,
    /// Statements made by one `let (a, b) = e`, handed out after the first.
    pending: std::collections::VecDeque<Stmt>,
    /// The error names of the enclosing `catch` arms: what `rethrow` returns.
    catch_errs: Vec<String>,
    /// For each enclosing function body: whether it is `main`. Empty at the top level of a module.
    fn_is_main: Vec<bool>,
    in_impl: bool,
}

impl<'a> Parser<'a> {
    pub fn new(mut lexer: Lexer<'a>) -> Self {
        let current = lexer.next_token();
        Self {
            lexer,
            current,
            peeked: None,
            prev_span: Span::default(),
            synth: 0,
            pending: Default::default(),
            catch_errs: Vec::new(),
            fn_is_main: Vec::new(),
            in_impl: false,
        }
    }

    pub fn current(&self) -> &Token {
        &self.current
    }

    pub fn peek(&mut self) -> &Token {
        if self.peeked.is_none() {
            self.peeked = Some(self.lexer.next_token());
        }
        self.peeked.as_ref().unwrap()
    }

    pub fn advance(&mut self) -> Token {
        let taken = if let Some(t) = self.peeked.take() {
            std::mem::replace(&mut self.current, t)
        } else {
            let next = self.lexer.next_token();
            std::mem::replace(&mut self.current, next)
        };
        self.prev_span = taken.span;
        taken
    }

    pub fn check(&self, kind: &TokenKind) -> bool {
        &self.current.kind == kind
    }

    pub fn peek_check(&mut self, kind: &TokenKind) -> bool {
        &self.peek().kind == kind
    }

    pub fn match_token(&mut self, kind: &TokenKind) -> bool {
        if self.check(kind) {
            self.advance();
            true
        } else {
            false
        }
    }

    pub fn expect(&mut self, kind: &TokenKind) -> Result<Token, ParseError> {
        if self.check(kind) {
            Ok(self.advance())
        } else {
            Err(ParseError {
                message: format!("Expected '{}', found '{}'", kind, self.current.kind),
                span: self.current.span,
            })
        }
    }

    pub fn skip_terminators(&mut self) {
        while self.check(&TokenKind::Newline) || self.check(&TokenKind::Semicolon) {
            self.advance();
        }
    }

    // ── Module & Top-level ──────────────────────────────────────────────────

    pub fn parse_module(&mut self, path: PathBuf) -> Result<Module, ParseError> {
        let start_span = self.current.span;
        let mut items = Vec::new();

        self.skip_terminators();
        while !self.check(&TokenKind::Eof) {
            let item = self.parse_item()?;
            items.push(item);
            self.skip_terminators();
        }

        let end_span = self.current.span;
        Ok(Module {
            items,
            path,
            span: start_span.merge(end_span),
        })
    }

    pub fn parse_attrs(&mut self) -> Result<Vec<Attr>, ParseError> {
        let mut attrs = Vec::new();
        while self.check(&TokenKind::At) {
            let at = self.advance();
            let name = self.parse_ident_name()?;
            let mut end_span = self.current.span;
            let mut args = Vec::new();
            if self.match_token(&TokenKind::LParen) {
                while !self.check(&TokenKind::RParen) && !self.check(&TokenKind::Eof) {
                    let arg = match self.current.kind.clone() {
                        TokenKind::String(s) => {
                            self.advance();
                            AttrArg::String(s)
                        }
                        TokenKind::Int(n) => {
                            self.advance();
                            AttrArg::Int(n)
                        }
                        TokenKind::Minus => {
                            self.advance();
                            match self.current.kind.clone() {
                                TokenKind::Int(n) => {
                                    self.advance();
                                    AttrArg::Int(-n)
                                }
                                _ => {
                                    return Err(ParseError {
                                        message: "Expected integer literal after '-' in directive argument".to_string(),
                                        span: self.current.span,
                                    });
                                }
                            }
                        }
                        TokenKind::True => {
                            self.advance();
                            AttrArg::Bool(true)
                        }
                        TokenKind::False => {
                            self.advance();
                            AttrArg::Bool(false)
                        }
                        TokenKind::Ident(id) => {
                            self.advance();
                            AttrArg::Ident(id)
                        }
                        _ => {
                            return Err(ParseError {
                                message: format!("Unexpected token '{}' in directive arguments", self.current.kind),
                                span: self.current.span,
                            });
                        }
                    };
                    args.push(arg);
                    if !self.match_token(&TokenKind::Comma) {
                        break;
                    }
                }
                let rparen = self.expect(&TokenKind::RParen)?;
                end_span = rparen.span;
            }
            attrs.push(Attr {
                name,
                args,
                span: at.span.merge(end_span),
            });
            self.skip_terminators();
        }
        Ok(attrs)
    }

    pub fn parse_item(&mut self) -> Result<Item, ParseError> {
        if let Some(stmt) = self.pending.pop_front() {
            return Ok(Item::Stmt(stmt));
        }
        let attrs = self.parse_attrs()?;
        if self.check_contextual("macro") && self.peek_check(&TokenKind::Fn) {
            let macro_kw = self.advance();
            let mut decl = self.parse_fn_def()?;
            decl.attrs = attrs;
            decl.is_macro = true;
            decl.span = macro_kw.span.merge(decl.span);
            return Ok(Item::Decl(Decl::Fn(decl)));
        }
        if !attrs.is_empty() && self.check_contextual("shared") && self.peek_check(&TokenKind::Static) {
            let mut stmt = self.parse_stmt()?;
            if let Stmt::Const { attrs: a, .. } = &mut stmt {
                *a = attrs;
            }
            return Ok(Item::Stmt(stmt));
        }
        match &self.current.kind {
            TokenKind::Fn => {
                let mut decl = self.parse_fn_def()?;
                decl.attrs = attrs;
                Ok(Item::Decl(Decl::Fn(decl)))
            }
            TokenKind::Struct => {
                let mut decl = self.parse_struct_def()?;
                decl.attrs = attrs;
                Ok(Item::Decl(Decl::Struct(decl)))
            }
            TokenKind::Enum => {
                let mut decl = self.parse_enum_def()?;
                decl.attrs = attrs;
                Ok(Item::Decl(Decl::Enum(decl)))
            }
            TokenKind::Protocol => {
                let mut decl = self.parse_protocol_def()?;
                decl.attrs = attrs;
                Ok(Item::Decl(Decl::Protocol(decl)))
            }
            TokenKind::Impl => {
                let mut decl = self.parse_impl_def()?;
                decl.attrs = attrs;
                Ok(Item::Decl(Decl::Impl(decl)))
            }
            TokenKind::Import if attrs.is_empty() => {
                let decl = self.parse_import_decl()?;
                Ok(Item::Decl(Decl::Import(decl)))
            }
            TokenKind::Let | TokenKind::Const | TokenKind::Static => {
                let mut stmt = self.parse_stmt()?;
                match &mut stmt {
                    Stmt::Let { attrs: a, .. } | Stmt::Const { attrs: a, .. } => *a = attrs,
                    _ => {}
                }
                Ok(Item::Stmt(stmt))
            }
            _ if !attrs.is_empty() => Err(ParseError {
                message: format!("Expected declaration or binding after '@{}' directive", attrs[0].name),
                span: self.current.span,
            }),
            _ => {
                let stmt = self.parse_stmt()?;
                Ok(Item::Stmt(stmt))
            }
        }
    }

    // ── Declarations ────────────────────────────────────────────────────────

    pub fn parse_fn_def(&mut self) -> Result<FnDef, ParseError> {
        let fn_tok = self.expect(&TokenKind::Fn)?;
        let name = self.parse_ident_name()?;
        let type_params = self.parse_opt_type_params()?;

        self.expect(&TokenKind::LParen)?;
        self.lexer.push_mode(LexMode::ExprMl);
        let params = self.parse_param_list()?;
        self.expect(&TokenKind::RParen)?;
        self.lexer.pop_mode();

        let ret_type = if self.match_token(&TokenKind::Arrow) {
            Some(self.parse_type_ann()?)
        } else {
            None
        };

        if self.check(&TokenKind::Colon) {
            self.advance();
        }
        self.skip_terminators();

        self.fn_is_main.push(name == "main" && self.fn_is_main.is_empty() && !self.in_impl);
        let body = self.parse_block();
        self.fn_is_main.pop();
        let body = body?;
        let span = fn_tok.span.merge(body.span);

        Ok(FnDef {
            attrs: vec![],
            is_macro: false,
            name,
            type_params,
            params,
            ret_type,
            body,
            span,
        })
    }

    pub fn parse_struct_def(&mut self) -> Result<StructDef, ParseError> {
        let kw = self.expect(&TokenKind::Struct)?;
        let name = self.parse_ident_name()?;
        let type_params = self.parse_opt_type_params()?;

        if self.check(&TokenKind::Colon) {
            self.advance();
        }
        self.skip_terminators();

        let _lbrace = self.expect(&TokenKind::LBrace)?;
        self.lexer.push_mode(LexMode::ExprMl);
        let mut fields = Vec::new();
        while !self.check(&TokenKind::RBrace) && !self.check(&TokenKind::Eof) {
            self.skip_terminators();
            if self.check(&TokenKind::RBrace) {
                break;
            }
            let field_attrs = self.parse_attrs()?;
            let field_name = self.parse_ident_name()?;
            if self.check(&TokenKind::Colon) {
                self.advance();
            }
            let type_ann = self.parse_type_ann()?;
            let span = type_ann.span();
            fields.push(FieldDef {
                attrs: field_attrs,
                name: field_name,
                type_ann,
                span,
            });
            if self.check(&TokenKind::Comma) || self.check(&TokenKind::Semicolon) {
                self.advance();
            }
            self.skip_terminators();
        }
        let rbrace = self.expect(&TokenKind::RBrace)?;
        self.lexer.pop_mode();

        Ok(StructDef {
            attrs: vec![],
            name,
            type_params,
            fields,
            span: kw.span.merge(rbrace.span),
        })
    }

    pub fn parse_enum_def(&mut self) -> Result<EnumDef, ParseError> {
        let kw = self.expect(&TokenKind::Enum)?;
        let name = self.parse_ident_name()?;
        let type_params = self.parse_opt_type_params()?;

        if self.check(&TokenKind::Colon) {
            self.advance();
        }
        self.skip_terminators();

        let lbrace = self.expect(&TokenKind::LBrace)?;
        self.lexer.push_mode(LexMode::ExprMl);
        let mut variants = Vec::new();
        while !self.check(&TokenKind::RBrace) && !self.check(&TokenKind::Eof) {
            self.skip_terminators();
            if self.check(&TokenKind::RBrace) {
                break;
            }
            let v_attrs = self.parse_attrs()?;
            let v_name = self.parse_ident_name()?;
            let mut payload = Vec::new();
            if self.match_token(&TokenKind::LParen) {
                while !self.check(&TokenKind::RParen) && !self.check(&TokenKind::Eof) {
                    payload.push(self.parse_type_ann()?);
                    if !self.match_token(&TokenKind::Comma) {
                        break;
                    }
                }
                self.expect(&TokenKind::RParen)?;
            }
            variants.push(VariantDef {
                attrs: v_attrs,
                name: v_name,
                payload,
                span: lbrace.span,
            });
            if self.check(&TokenKind::Comma) || self.check(&TokenKind::Semicolon) {
                self.advance();
            }
            self.skip_terminators();
        }
        let rbrace = self.expect(&TokenKind::RBrace)?;
        self.lexer.pop_mode();

        Ok(EnumDef {
            attrs: vec![],
            name,
            type_params,
            variants,
            span: kw.span.merge(rbrace.span),
        })
    }

    pub fn parse_protocol_def(&mut self) -> Result<ProtocolDef, ParseError> {
        let kw = self.expect(&TokenKind::Protocol)?;
        let name = self.parse_ident_name()?;
        let type_params = self.parse_opt_type_params()?;

        if self.check(&TokenKind::Colon) {
            self.advance();
        }
        self.skip_terminators();

        self.expect(&TokenKind::LBrace)?;
        self.lexer.push_mode(LexMode::ExprMl);
        let mut properties = Vec::new();
        let mut methods = Vec::new();
        while !self.check(&TokenKind::RBrace) && !self.check(&TokenKind::Eof) {
            self.skip_terminators();
            if self.check(&TokenKind::RBrace) {
                break;
            }
            if self.check(&TokenKind::Fn) {
                let fn_tok = self.advance();
                let m_name = self.parse_ident_name()?;
                let m_tparams = self.parse_opt_type_params()?;
                self.expect(&TokenKind::LParen)?;
                let params = self.parse_param_list()?;
                self.expect(&TokenKind::RParen)?;
                let ret = if self.match_token(&TokenKind::Arrow) {
                    Some(self.parse_type_ann()?)
                } else {
                    None
                };
                methods.push(FnSig {
                    name: m_name,
                    type_params: m_tparams,
                    params,
                    ret_type: ret,
                    span: fn_tok.span,
                });
            } else {
                let prop_attrs = self.parse_attrs()?;
                let prop_name = self.parse_ident_name()?;
                if self.check(&TokenKind::Colon) {
                    self.advance();
                }
                let type_ann = self.parse_type_ann()?;
                let span = type_ann.span();
                properties.push(FieldDef {
                    attrs: prop_attrs,
                    name: prop_name,
                    type_ann,
                    span,
                });
            }
            if self.check(&TokenKind::Comma) || self.check(&TokenKind::Semicolon) {
                self.advance();
            }
            self.skip_terminators();
        }
        let rbrace = self.expect(&TokenKind::RBrace)?;
        self.lexer.pop_mode();

        Ok(ProtocolDef {
            attrs: vec![],
            name,
            type_params,
            properties,
            methods,
            span: kw.span.merge(rbrace.span),
        })
    }

    pub fn parse_impl_def(&mut self) -> Result<ImplDef, ParseError> {
        let kw = self.expect(&TokenKind::Impl)?;
        let first_type = self.parse_type_ann()?;
        let (target_type, for_protocol) = if self.check(&TokenKind::For) {
            self.advance();
            (self.parse_type_ann()?, Some(first_type))
        } else {
            (first_type, None)
        };

        if self.check(&TokenKind::Colon) {
            self.advance();
        }
        self.skip_terminators();

        self.expect(&TokenKind::LBrace)?;
        let mut methods = Vec::new();
        while !self.check(&TokenKind::RBrace) && !self.check(&TokenKind::Eof) {
            self.skip_terminators();
            if self.check(&TokenKind::RBrace) {
                break;
            }
            let method_attrs = self.parse_attrs()?;
            self.in_impl = true;
            let method = self.parse_fn_def();
            self.in_impl = false;
            let mut method = method?;
            method.attrs = method_attrs;
            methods.push(method);
            self.skip_terminators();
        }
        let rbrace = self.expect(&TokenKind::RBrace)?;

        Ok(ImplDef {
            attrs: vec![],
            target_type,
            for_protocol,
            methods,
            span: kw.span.merge(rbrace.span),
        })
    }

    /// The module named after `import` / `from`: a string, or a dotted name.
    fn parse_import_target(&mut self) -> Result<(ImportTarget, Span), ParseError> {
        match &self.current.kind {
            TokenKind::String(s) => {
                let path = s.clone();
                let end_span = self.current.span;
                self.advance();
                Ok((ImportTarget::Path(path), end_span))
            }
            TokenKind::Ident(_) => {
                let mut end_span = self.current.span;
                let mut parts = vec![self.parse_ident_name()?];
                while self.match_token(&TokenKind::Dot) {
                    end_span = self.current.span;
                    parts.push(self.parse_ident_name()?);
                }
                if parts.len() == 1 {
                    Ok((ImportTarget::Ident(parts.pop().unwrap()), end_span))
                } else {
                    Ok((ImportTarget::Dotted(parts), end_span))
                }
            }
            other => Err(ParseError {
                message: format!(
                    "Expected module path or string after 'import', found '{}'",
                    other
                ),
                span: self.current.span,
            }),
        }
    }

    /// After the identifier `head`: `.Enum`, `.:Variant` or `:Variant` segments that form a
    /// qualified variant pattern. The pattern's name is `path:Variant`.
    fn parse_qualified_variant_pattern(
        &mut self,
        head: &str,
        start: Span,
    ) -> Result<Option<PatternNode>, ParseError> {
        let mut path = head.to_string();
        let mut end = start;
        loop {
            if let TokenKind::Atom(variant) = self.current.kind.clone() {
                let capitalized = path
                    .rsplit('.')
                    .next()
                    .and_then(|last| last.chars().next())
                    .is_some_and(char::is_uppercase);
                let dotted_omitted = path.ends_with('.');
                if !touches(end, self.current.span) || !(capitalized || dotted_omitted) {
                    return Ok(None);
                }
                let atom = self.advance();
                let mut args = Vec::new();
                let mut span = start.merge(atom.span);
                if self.check(&TokenKind::LParen) {
                    self.advance();
                    while !self.check(&TokenKind::RParen) && !self.check(&TokenKind::Eof) {
                        args.push(self.parse_pattern()?);
                        if !self.match_token(&TokenKind::Comma) {
                            break;
                        }
                    }
                    span = span.merge(self.expect(&TokenKind::RParen)?.span);
                }
                return Ok(Some(PatternNode::EnumVariant {
                    name: format!("{}:{}", path, variant),
                    args,
                    span,
                }));
            }
            if !(self.check(&TokenKind::Dot) && !path.ends_with('.')) {
                return Ok(None);
            }
            // Only commit to a qualified pattern when the dots lead to an atom or an identifier
            // that is followed by one; otherwise leave the tokens alone.
            let next = self.peek().clone();
            match next.kind {
                TokenKind::Atom(_) if touches(self.current.span, next.span) => {
                    end = self.current.span;
                    self.advance();
                    path.push('.');
                }
                TokenKind::Ident(seg) => {
                    self.advance();
                    let ident = self.advance();
                    path.push('.');
                    path.push_str(&seg);
                    end = ident.span;
                }
                _ => return Ok(None),
            }
        }
    }

    /// The token after the current `.` is a `:Atom` directly after it.
    fn peek_is_adjacent_atom(&mut self) -> bool {
        let dot = self.current.span;
        let next = self.peek();
        matches!(next.kind, TokenKind::Atom(_)) && touches(dot, next.span)
    }

    /// `expr` is a name (`Color`, `geo.Color`) with a capitalized last segment that the current
    /// `:Atom` touches: `Color:Red`.
    fn atom_follows_enum_name(&self, expr: &Expr) -> bool {
        let last = match expr {
            Expr::Ident(name, _) => name.as_str(),
            Expr::FieldAccess { field, base, .. }
                if !field.starts_with(':') && matches!(**base, Expr::Ident(..) | Expr::FieldAccess { .. }) =>
            {
                field.as_str()
            }
            _ => return false,
        };
        last.chars().next().is_some_and(char::is_uppercase)
            && touches(self.prev_span, self.current.span)
    }

    fn check_contextual(&self, word: &str) -> bool {
        matches!(&self.current.kind, TokenKind::Ident(name) if name == word)
    }

    /// `import m`, `import m as alias`, `import (a:, B: C) from m`
    pub fn parse_import_decl(&mut self) -> Result<ImportDef, ParseError> {
        let start_tok = self.expect(&TokenKind::Import)?;
        if self.check(&TokenKind::LParen) {
            return self.parse_destructuring_import(start_tok.span);
        }
        let (target, mut end_span) = self.parse_import_target()?;
        let mut alias = None;
        if self.check_contextual("as") {
            self.advance();
            end_span = self.current.span;
            alias = Some(self.parse_ident_name()?);
        }
        let span = start_tok.span.merge(end_span);
        if self.check(&TokenKind::Semicolon) {
            self.advance();
        }
        Ok(ImportDef {
            target,
            binding: ImportBinding::Namespace { alias },
            span,
        })
    }

    /// `import (sqrt:, Vec2: Vec) from maths`: the pattern is a record pattern whose keys name
    /// definitions of the module.
    fn parse_destructuring_import(&mut self, start: Span) -> Result<ImportDef, ParseError> {
        let pattern = self.parse_pattern()?;
        let PatternNode::Struct {
            name: None, fields, ..
        } = pattern
        else {
            return Err(ParseError::new(
                "Expected a record pattern like (name:, other: alias) after 'import'",
                start,
            ));
        };
        let mut names = Vec::new();
        for field in fields {
            match field {
                StructPatternNode::Shorthand { key, span } => names.push(ImportName {
                    name: key,
                    alias: None,
                    span,
                }),
                StructPatternNode::KeyValue { key, value, span } => match *value {
                    PatternNode::Bind(bound, _) => names.push(ImportName {
                        name: key,
                        alias: Some(bound),
                        span,
                    }),
                    PatternNode::Wildcard(_) => {}
                    other => {
                        return Err(ParseError::new(
                            format!(
                                "Only names can be bound by an import, found a pattern for '{}'",
                                key
                            ),
                            other.span(),
                        ));
                    }
                },
            }
        }
        if !self.check_contextual("from") {
            return Err(ParseError::new(
                format!("Expected 'from' after the import pattern, found '{}'", self.current.kind),
                self.current.span,
            ));
        }
        self.advance();
        let (target, end_span) = self.parse_import_target()?;
        if let ImportTarget::Ident(name) = &target {
            return Err(ParseError::new(
                format!("Write the module after 'from' as a string: from \"{}\"", name),
                end_span,
            ));
        }
        if self.check(&TokenKind::Semicolon) {
            self.advance();
        }
        Ok(ImportDef {
            target,
            binding: ImportBinding::Names(names),
            span: start.merge(end_span),
        })
    }

    // ── Statements ──────────────────────────────────────────────────────────

    pub fn parse_stmt(&mut self) -> Result<Stmt, ParseError> {
        let attrs = self.parse_attrs()?;
        // `shared static X = ...`: `shared` is a word of its own, not a keyword.
        if self.check_contextual("shared") && self.peek_check(&TokenKind::Static) {
            self.advance();
            let mut stmt = self.parse_stmt()?;
            if let Stmt::Const { shared, frozen, span, attrs: a, .. } = &mut stmt {
                if *frozen {
                    return Err(ParseError::new("a `static const` is frozen; it can't also be `shared`", *span));
                }
                *shared = true;
                if !attrs.is_empty() {
                    *a = attrs;
                }
            }
            return Ok(stmt);
        }
        // `optimistic X.a = v`: change a shared static by compare-and-swap instead of holding it.
        // `exclusive X.a = v` says what is already the default.
        let optimistic_word = self.check_contextual("optimistic");
        if (optimistic_word || self.check_contextual("exclusive")) && matches!(self.peek().kind, TokenKind::Ident(_)) {
            let word = self.advance();
            let mut stmt = self.parse_stmt()?;
            match &mut stmt {
                Stmt::Assign { optimistic, .. } | Stmt::AugAssign { optimistic, .. } => *optimistic = optimistic_word,
                _ => return Err(ParseError::new("`optimistic` and `exclusive` go before an assignment", word.span)),
            }
            return Ok(stmt);
        }
        // `wait s until cond:` and a block: wait until the state is right, without spinning.
        if self.check_contextual("wait") && matches!(self.peek().kind, TokenKind::Ident(_)) {
            return self.parse_wait_until();
        }
        let let_tuple = self.check(&TokenKind::Let) && self.peek_check(&TokenKind::LParen);
        match &self.current.kind {
            TokenKind::Let if let_tuple => {
                // `let (a, b) = e`: a name for the whole value, then one name per element.
                let kw = self.advance();
                self.expect(&TokenKind::LParen)?;
                let mut names = Vec::new();
                loop {
                    names.push(self.parse_ident_name()?);
                    if self.match_token(&TokenKind::Comma) {
                        if self.check(&TokenKind::RParen) {
                            break;
                        }
                        continue;
                    }
                    break;
                }
                self.expect(&TokenKind::RParen)?;
                self.expect(&TokenKind::Eq)?;
                let init = self.parse_expr()?;
                let span = kw.span.merge(init.span());
                if self.check(&TokenKind::Semicolon) {
                    self.advance();
                }
                self.synth += 1;
                let whole = format!("__let{}", self.synth);
                let mut parts = Vec::new();
                for (at, name) in names.into_iter().enumerate() {
                    let base = self.synth_ident(&whole, span);
                    let index_span = self.synth_span(span);
                    let index = Expr::Literal(LitVal::Int(at as i64), self.synth_span(span));
                    let item = Expr::Index { base: Box::new(base), index: Box::new(index), span: index_span };
                    parts.push(Stmt::Let { attrs: vec![], name, type_ann: None, init: item, span: self.synth_span(span) });
                }
                self.pending.extend(parts);
                Ok(Stmt::Let { attrs: vec![], name: whole, type_ann: None, init, span })
            }
            TokenKind::Let => {
                let kw = self.advance();
                let name = self.parse_ident_name()?;
                let type_ann = if self.match_token(&TokenKind::Colon) {
                    Some(self.parse_type_ann()?)
                } else {
                    None
                };
                self.expect(&TokenKind::Eq)?;
                let init = self.parse_expr()?;
                let span = kw.span.merge(init.span());
                if self.check(&TokenKind::Semicolon) {
                    self.advance();
                }
                Ok(Stmt::Let {
                    attrs,
                    name,
                    type_ann,
                    init,
                    span,
                })
            }
            TokenKind::Const | TokenKind::Static => {
                let kw = self.advance();
                let is_static = kw.kind == TokenKind::Static;
                let frozen = is_static && self.match_token(&TokenKind::Const);
                let name = self.parse_ident_name()?;
                let type_ann = if self.match_token(&TokenKind::Colon) {
                    Some(self.parse_type_ann()?)
                } else {
                    None
                };
                self.expect(&TokenKind::Eq)?;
                let init = self.parse_expr()?;
                let span = kw.span.merge(init.span());
                if self.check(&TokenKind::Semicolon) {
                    self.advance();
                }
                Ok(Stmt::Const {
                    attrs,
                    name,
                    type_ann,
                    init,
                    is_static,
                    frozen,
                    shared: false,
                    span,
                })
            }
            TokenKind::While => {
                let kw = self.advance();
                let cond = self.parse_expr()?;
                if self.check(&TokenKind::Colon) {
                    self.advance();
                }
                self.skip_terminators();
                let body = self.parse_block()?;
                let span = kw.span.merge(body.span);
                Ok(Stmt::While { cond, body, span })
            }
            TokenKind::Loop => {
                let kw = self.advance();
                if self.check(&TokenKind::Colon) {
                    self.advance();
                }
                self.skip_terminators();
                let body = self.parse_block()?;
                let span = kw.span.merge(body.span);
                Ok(Stmt::Loop { body, span })
            }
            TokenKind::Return => {
                let kw = self.advance();
                let val = if self.check(&TokenKind::Semicolon)
                    || self.check(&TokenKind::Newline)
                    || self.check(&TokenKind::RBrace)
                    || self.check(&TokenKind::Eof)
                {
                    None
                } else {
                    Some(self.parse_expr()?)
                };
                let span = if let Some(ref v) = val {
                    kw.span.merge(v.span())
                } else {
                    kw.span
                };
                if self.check(&TokenKind::Semicolon) {
                    self.advance();
                }
                Ok(Stmt::Return { val, span })
            }
            TokenKind::Break => {
                let tok = self.advance();
                if self.check(&TokenKind::Semicolon) {
                    self.advance();
                }
                Ok(Stmt::Break(tok.span))
            }
            TokenKind::Continue => {
                let tok = self.advance();
                if self.check(&TokenKind::Semicolon) {
                    self.advance();
                }
                Ok(Stmt::Continue(tok.span))
            }
            _ => {
                let expr = self.parse_expr()?;
                if self.match_token(&TokenKind::Eq) {
                    let val = self.parse_expr()?;
                    let span = expr.span().merge(val.span());
                    if self.check(&TokenKind::Semicolon) {
                        self.advance();
                    }
                    Ok(Stmt::Assign {
                        target: expr,
                        val,
                        optimistic: false,
                        span,
                    })
                } else if let Some(op) = self.match_aug_assign_op() {
                    let val = self.parse_expr()?;
                    let span = expr.span().merge(val.span());
                    if self.check(&TokenKind::Semicolon) {
                        self.advance();
                    }
                    Ok(Stmt::AugAssign {
                        target: expr,
                        op,
                        val,
                        optimistic: false,
                        span,
                    })
                } else {
                    if self.check(&TokenKind::Semicolon) {
                        self.advance();
                    }
                    Ok(Stmt::Expr(expr))
                }
            }
        }
    }

    fn match_aug_assign_op(&mut self) -> Option<BinOp> {
        let op = match &self.current.kind {
            TokenKind::PlusEq => Some(BinOp::Add),
            TokenKind::MinusEq => Some(BinOp::Sub),
            TokenKind::StarEq => Some(BinOp::Mul),
            TokenKind::SlashEq => Some(BinOp::Div),
            TokenKind::RemEq => Some(BinOp::Rem),
            _ => None,
        };
        if op.is_some() {
            self.advance();
        }
        op
    }

    /// A `receive:` with `wait` arms. The process enlists on each signal first; the VM turns a
    /// firing into a message `(__signal: i, value: v)` in its own mailbox, which the arm for
    /// signal `i` takes like any message. Every arm first leaves the signals (`signal_leave`), which
    /// gives a firing it did not take to the next waiter. The arms are tried in the order a
    /// `receive:` always tries them: messages by age, so a firing comes after the messages that are
    /// already in the mailbox.
    fn desugar_wait_arms(
        &mut self,
        span: Span,
        arms: Vec<MatchArm>,
        waits: Vec<(Expr, Option<String>, Expr)>,
        after: Option<Box<(Expr, Expr)>>,
    ) -> Expr {
        self.synth += 1;
        let id = self.synth;
        let mut stmts = Vec::new();
        let mut new_arms = Vec::new();
        let make_leave_block = |p: &mut Self, body: Expr| {
            let leave = p.call_stmt("signal_leave", vec![], span);
            Expr::Block(Block { stmts: vec![leave], tail_expr: Some(Box::new(body)), span: p.synth_span(span) })
        };
        for arm in arms {
            let body = make_leave_block(self, arm.body);
            new_arms.push(MatchArm { pattern: arm.pattern, body, span: arm.span });
        }
        for (at, (signal, name, body)) in waits.into_iter().enumerate() {
            let var = format!("__sg{id}_{at}");
            stmts.push(Stmt::Let { attrs: vec![], name: var.clone(), type_ann: None, init: signal, span: self.synth_span(span) });
            let sig = self.synth_ident(&var, span);
            let tag = Expr::Literal(LitVal::Int(at as i64), self.synth_span(span));
            stmts.push(self.call_stmt("receive_enlist", vec![sig, tag], span));
            let tag_pattern = PatternNode::Literal(LitVal::Int(at as i64), self.synth_span(span));
            let value_pattern = match name {
                Some(name) => PatternNode::Bind(name, self.synth_span(span)),
                None => PatternNode::Wildcard(self.synth_span(span)),
            };
            let pattern = PatternNode::Struct {
                name: None,
                fields: vec![
                    StructPatternNode::KeyValue { key: "__signal".to_string(), value: Box::new(tag_pattern), span: self.synth_span(span) },
                    StructPatternNode::KeyValue { key: "value".to_string(), value: Box::new(value_pattern), span: self.synth_span(span) },
                ],
                span: self.synth_span(span),
            };
            let body = make_leave_block(self, body);
            new_arms.push(MatchArm { pattern, body, span: self.synth_span(span) });
        }
        let after = after.map(|pair| {
            let (ms, body) = *pair;
            Box::new((ms, make_leave_block(self, body)))
        });
        let receive = Expr::Match {
            target: Box::new(Expr::Receive(span)),
            arms: new_arms,
            selective: true,
            after,
            exhaustive: false,
            span,
        };
        Expr::Block(Block { stmts, tail_expr: Some(Box::new(receive)), span: self.synth_span(span) })
    }

    fn call_stmt(&mut self, name: &str, args: Vec<Expr>, base: Span) -> Stmt {
        let callee = self.synth_ident(name, base);
        Stmt::Expr(Expr::Call { callee: Box::new(callee), args, span: self.synth_span(base) })
    }

    fn block_of(&mut self, stmts: Vec<Stmt>, base: Span) -> Block {
        Block { stmts, tail_expr: None, span: self.synth_span(base) }
    }

    fn if_stmt(&mut self, cond: Expr, then: Vec<Stmt>, otherwise: Vec<Stmt>, base: Span) -> Stmt {
        let then_branch = self.block_of(then, base);
        let else_branch = Some(self.block_of(otherwise, base));
        Stmt::Expr(Expr::If { cond: Box::new(cond), then_branch, else_branch, span: self.synth_span(base) })
    }

    /// `wait s until cond:` with a block. The process puts itself on the waiters of `s` *before* it
    /// looks at `cond`, so a firing in between is not missed, and then parks until it is woken. A
    /// wake that finds `cond` false gives the firing to the next waiter and starts again. Written
    /// out (`cond` is evaluated twice per round, so it must not have effects):
    ///
    ///     let sig = s; let go = false
    ///     while go == false:
    ///         let t = signal_enlist(sig)
    ///         if cond: ticket_cancel(t); go = true
    ///         else:
    ///             let c = ticket_wait(t)
    ///             if cond: claim_done(c); go = true
    ///             else: (if claim_closed(c): __fail(..)); claim_release(c)
    ///     { body }
    fn parse_wait_until(&mut self) -> Result<Stmt, ParseError> {
        let kw = self.advance();
        let signal = self.parse_expr()?;
        if !self.check_contextual("until") {
            return Err(ParseError::new("expected `until` and a condition after `wait <signal>`", self.current.span));
        }
        self.advance();
        let cond = self.parse_expr()?;
        if self.check(&TokenKind::Colon) {
            self.advance();
        }
        self.skip_terminators();
        let body = self.parse_block()?;
        let base = kw.span;
        self.synth += 1;
        let id = self.synth;
        let (sig, go, ticket, claim, hold) =
            (format!("__ws{id}"), format!("__wg{id}"), format!("__wt{id}"), format!("__wc{id}"), format!("__wh{id}"));
        let set_go = |p: &mut Self| {
            let target = p.synth_ident(&go, base);
            let val = Expr::Literal(LitVal::Bool(true), p.synth_span(base));
            Stmt::Assign { target, val, optimistic: false, span: p.synth_span(base) }
        };
        // `__wait_*` markers: the checker and the lowering give them their meaning. With a shared
        // static in the condition, the condition is checked and the block runs under the hold on
        // that static (taken before each check, let go before parking). Without one they do nothing.
        let take_hold = |p: &mut Self| {
            let target = p.synth_ident(&hold, base);
            let callee = p.synth_ident("__wait_hold", base);
            let val = Expr::Call { callee: Box::new(callee), args: vec![cond.clone()], span: p.synth_span(base) };
            Stmt::Assign { target, val, optimistic: false, span: p.synth_span(base) }
        };
        let marker = |p: &mut Self, name: &str| {
            let h = p.synth_ident(&hold, base);
            p.call_stmt(name, vec![h, cond.clone()], base)
        };
        // The pieces of one round.
        let enlist = {
            let callee = self.synth_ident("signal_enlist", base);
            let arg = self.synth_ident(&sig, base);
            Stmt::Let { attrs: vec![], name: ticket.clone(), type_ann: None, init: Expr::Call { callee: Box::new(callee), args: vec![arg], span: self.synth_span(base) }, span: self.synth_span(base) }
        };
        let cancel = { let a = self.synth_ident(&ticket, base); self.call_stmt("ticket_cancel", vec![a], base) };
        let first_yes = vec![cancel, set_go(self)];
        let wait = {
            let callee = self.synth_ident("ticket_wait", base);
            let arg = self.synth_ident(&ticket, base);
            Stmt::Let { attrs: vec![], name: claim.clone(), type_ann: None, init: Expr::Call { callee: Box::new(callee), args: vec![arg], span: self.synth_span(base) }, span: self.synth_span(base) }
        };
        let done = { let a = self.synth_ident(&claim, base); self.call_stmt("claim_done", vec![a], base) };
        let second_yes = vec![done, set_go(self)];
        let closed_test = {
            let callee = self.synth_ident("claim_closed", base);
            let arg = self.synth_ident(&claim, base);
            Expr::Call { callee: Box::new(callee), args: vec![arg], span: self.synth_span(base) }
        };
        let fail = {
            let msg = Expr::Literal(LitVal::String("wait until: the signal is closed and its condition is false".to_string()), self.synth_span(base));
            self.call_stmt("__fail", vec![msg], base)
        };
        let fail_if_closed = {
            let then_branch = self.block_of(vec![fail], base);
            Stmt::Expr(Expr::If { cond: Box::new(closed_test), then_branch, else_branch: None, span: self.synth_span(base) })
        };
        let release = { let a = self.synth_ident(&claim, base); self.call_stmt("claim_release", vec![a], base) };
        let second_hold = take_hold(self);
        let drop_on_fail = marker(self, "__wait_drop");
        let second = self.if_stmt(cond.clone(), second_yes, vec![drop_on_fail, fail_if_closed, release], base);
        let drop_before_park = marker(self, "__wait_drop");
        let first = self.if_stmt(cond.clone(), first_yes, vec![drop_before_park, wait, second_hold, second], base);
        let first_hold = take_hold(self);
        // Hold first, then enlist: waiting for the hold must not happen while enlisted, or a
        // firing meant for the signal could land on the wait for the hold. Every change of the
        // state is made under the hold, so nothing is missed between the check and parking.
        let round = self.block_of(vec![first_hold, enlist, first], base);
        let go_false = Expr::Binary {
            op: BinOp::Eq,
            left: Box::new(self.synth_ident(&go, base)),
            right: Box::new(Expr::Literal(LitVal::Bool(false), self.synth_span(base))),
            span: self.synth_span(base),
        };
        let body_begin = marker(self, "__wait_body");
        let body_end = marker(self, "__wait_end");
        let lets = vec![
            Stmt::Let { attrs: vec![], name: sig, type_ann: None, init: signal, span: self.synth_span(base) },
            Stmt::Let { attrs: vec![], name: go.clone(), type_ann: None, init: Expr::Literal(LitVal::Bool(false), self.synth_span(base)), span: self.synth_span(base) },
            Stmt::Let { attrs: vec![], name: hold.clone(), type_ann: None, init: Expr::ArrayLit(Vec::new(), self.synth_span(base)), span: self.synth_span(base) },
            Stmt::While { cond: go_false, body: round, span: self.synth_span(base) },
            body_begin,
            Stmt::Expr(Expr::Block(body)),
            body_end,
        ];
        let span = base;
        let outer = Block { stmts: lets, tail_expr: None, span };
        Ok(Stmt::Expr(Expr::Block(outer)))
    }

    // ── Block ───────────────────────────────────────────────────────────────

    pub fn parse_block(&mut self) -> Result<Block, ParseError> {
        let lbrace = self.expect(&TokenKind::LBrace)?;
        let mut stmts = Vec::new();
        let mut tail_expr = None;

        self.skip_terminators();
        while !self.check(&TokenKind::RBrace) && !self.check(&TokenKind::Eof) {
            let stmt = self.parse_stmt()?;
            if !self.pending.is_empty() {
                // `let (a, b) = e` made several statements: they all go in, in order.
                stmts.push(stmt);
                stmts.extend(self.pending.drain(..));
                self.skip_terminators();
                continue;
            }
            self.skip_terminators();

            // Check if last stmt can be tail expression
            if self.check(&TokenKind::RBrace) {
                if let Stmt::Expr(e) = stmt {
                    tail_expr = Some(Box::new(e));
                    break;
                }
            }
            stmts.push(stmt);
            self.skip_terminators();
        }
        let rbrace = self.expect(&TokenKind::RBrace)?;

        Ok(Block {
            stmts,
            tail_expr,
            span: lbrace.span.merge(rbrace.span),
        })
    }

    // ── Expressions (Pratt Precedence) ──────────────────────────────────────

    pub fn parse_expr(&mut self) -> Result<Expr, ParseError> {
        self.parse_expr_prec(0)
    }

    fn parse_expr_prec(&mut self, min_prec: u8) -> Result<Expr, ParseError> {
        let mut left = self.parse_unary_or_primary()?;

        while let Some((op, prec, r_assoc)) = self.current_infix_op() {
            if prec < min_prec {
                break;
            }
            self.advance();
            let next_prec = if r_assoc { prec } else { prec + 1 };
            let right = self.parse_expr_prec(next_prec)?;
            let span = left.span().merge(right.span());
            left = Expr::Binary {
                op,
                left: Box::new(left),
                right: Box::new(right),
                span,
            };
        }

        Ok(left)
    }

    fn current_infix_op(&self) -> Option<(BinOp, u8, bool)> {
        match &self.current.kind {
            TokenKind::Or => Some((BinOp::Or, 1, false)),
            TokenKind::And => Some((BinOp::And, 2, false)),
            TokenKind::EqEq => Some((BinOp::Eq, 3, false)),
            TokenKind::NotEq => Some((BinOp::NotEq, 3, false)),
            TokenKind::Lt => Some((BinOp::Lt, 4, false)),
            TokenKind::LtEq => Some((BinOp::LtEq, 4, false)),
            TokenKind::Gt => Some((BinOp::Gt, 4, false)),
            TokenKind::GtEq => Some((BinOp::GtEq, 4, false)),
            TokenKind::Plus => Some((BinOp::Add, 5, false)),
            TokenKind::Minus => Some((BinOp::Sub, 5, false)),
            TokenKind::Star => Some((BinOp::Mul, 6, false)),
            TokenKind::Slash => Some((BinOp::Div, 6, false)),
            TokenKind::Rem => Some((BinOp::Rem, 6, false)),
            _ => None,
        }
    }

    fn parse_unary_or_primary(&mut self) -> Result<Expr, ParseError> {
        match &self.current.kind {
            TokenKind::Minus => {
                let op_tok = self.advance();
                let operand = self.parse_unary_or_primary()?;
                let span = op_tok.span.merge(operand.span());
                Ok(Expr::Unary {
                    op: UnaryOp::Neg,
                    operand: Box::new(operand),
                    span,
                })
            }
            TokenKind::Not => {
                let op_tok = self.advance();
                let operand = self.parse_unary_or_primary()?;
                let span = op_tok.span.merge(operand.span());
                Ok(Expr::Unary {
                    op: UnaryOp::Not,
                    operand: Box::new(operand),
                    span,
                })
            }
            TokenKind::Try => {
                let kw = self.advance();
                let operand = self.parse_unary_or_primary()?;
                self.synth += 1;
                let id = self.synth;
                Ok(self.desugar_catch(id, kw.span, operand, None))
            }
            _ => self.parse_postfix_expr(),
        }
    }

    fn synth_span(&mut self, base: Span) -> Span {
        self.synth += 1;
        Span { col: base.col + self.synth, ..base }
    }

    fn synth_ident(&mut self, name: &str, base: Span) -> Expr {
        Expr::Ident(name.to_string(), self.synth_span(base))
    }

    /// `return :err(name)`, as an expression. In `main` (and at the top level of a module) there is
    /// nobody to return the error to: `__fail` ends the process with it instead.
    fn err_return(&mut self, name: &str, base: Span) -> Expr {
        if self.fn_is_main.last().copied().unwrap_or(true) {
            let (callee_span, call_span, block_span) =
                (self.synth_span(base), self.synth_span(base), self.synth_span(base));
            let error = self.synth_ident(name, base);
            let fail = Expr::Call {
                callee: Box::new(Expr::Ident("__fail".to_string(), callee_span)),
                args: vec![error],
                span: call_span,
            };
            return Expr::Block(Block {
                stmts: vec![
                    Stmt::Expr(fail),
                    Stmt::Return { val: None, span: block_span },
                ],
                tail_expr: None,
                span: block_span,
            });
        }
        let (atom_span, call_span, block_span) =
            (self.synth_span(base), self.synth_span(base), self.synth_span(base));
        let arg = self.synth_ident(name, base);
        let err = Expr::Call {
            callee: Box::new(Expr::Atom(":err".to_string(), atom_span)),
            args: vec![arg],
            span: call_span,
        };
        Expr::Block(Block {
            stmts: vec![Stmt::Return { val: Some(err), span: block_span }],
            tail_expr: None,
            span: block_span,
        })
    }

    /// `try e` and `catch e: arms`, as a `match` on the Result: `:ok(v)` gives v, and `:err(x)`
    /// returns `:err(x)` from the function (`try`) or matches x against the arms (`catch`).
    fn desugar_catch(&mut self, id: usize, kw: Span, target: Expr, arms: Option<Vec<MatchArm>>) -> Expr {
        let (v, e) = (format!("__try_v{id}"), format!("__try_e{id}"));
        let span = kw.merge(target.span());
        let ok_pat = PatternNode::EnumVariant {
            name: ":ok".to_string(),
            args: vec![PatternNode::Bind(v.clone(), self.synth_span(kw))],
            span: self.synth_span(kw),
        };
        let err_pat = PatternNode::EnumVariant {
            name: ":err".to_string(),
            args: vec![PatternNode::Bind(e.clone(), self.synth_span(kw))],
            span: self.synth_span(kw),
        };
        let ok_body = self.synth_ident(&v, kw);
        let err_body = match arms {
            None => self.err_return(&e, kw),
            Some(arms) => Expr::Match {
                target: Box::new(self.synth_ident(&e, kw)),
                arms,
                selective: false,
                after: None,
                exhaustive: true,
                span,
            },
        };
        Expr::Match {
            target: Box::new(target),
            arms: vec![
                MatchArm { pattern: ok_pat, body: ok_body, span },
                MatchArm { pattern: err_pat, body: err_body, span },
            ],
            selective: false,
            after: None,
            exhaustive: false,
            span,
        }
    }

    fn parse_postfix_expr(&mut self) -> Result<Expr, ParseError> {
        let mut expr = self.parse_primary()?;

        loop {
            if self.check(&TokenKind::LParen) {
                // Call
                self.advance();
                self.lexer.push_mode(LexMode::ExprMl);
                let mut args = Vec::new();
                while !self.check(&TokenKind::RParen) && !self.check(&TokenKind::Eof) {
                    args.push(self.parse_expr()?);
                    if !self.match_token(&TokenKind::Comma) {
                        break;
                    }
                }
                let rparen = self.expect(&TokenKind::RParen)?;
                self.lexer.pop_mode();
                let span = expr.span().merge(rparen.span);
                expr = Expr::Call {
                    callee: Box::new(expr),
                    args,
                    span,
                };
            } else if self.check(&TokenKind::Dot) && self.peek_is_adjacent_atom() {
                // `geo.:Red`: a variant of some enum of the namespace `geo`
                self.advance();
                let TokenKind::Atom(variant) = self.current.kind.clone() else {
                    unreachable!()
                };
                let atom = self.advance();
                let span = expr.span().merge(atom.span);
                expr = Expr::FieldAccess {
                    base: Box::new(expr),
                    field: format!(":{}", variant),
                    span,
                };
            } else if let (TokenKind::Atom(variant), true) =
                (&self.current.kind, self.atom_follows_enum_name(&expr))
            {
                // `Color:Red`, `geo.Color:Red`: no space before the colon, and a capitalized
                // enum name.
                let variant = variant.clone();
                let atom = self.advance();
                let span = expr.span().merge(atom.span);
                expr = Expr::FieldAccess {
                    base: Box::new(expr),
                    field: format!(":{}", variant),
                    span,
                };
            } else if self.check(&TokenKind::Dot) {
                // Field access
                self.advance();
                let field_tok = self.expect_ident()?;
                let span = expr.span().merge(field_tok.span);
                expr = Expr::FieldAccess {
                    base: Box::new(expr),
                    field: field_tok.text,
                    span,
                };
            } else if self.check(&TokenKind::LBracket) {
                // Index
                self.advance();
                self.lexer.push_mode(LexMode::ExprMl);
                let index = self.parse_expr()?;
                let rbracket = self.expect(&TokenKind::RBracket)?;
                self.lexer.pop_mode();
                let span = expr.span().merge(rbracket.span);
                expr = Expr::Index {
                    base: Box::new(expr),
                    index: Box::new(index),
                    span,
                };
            } else {
                break;
            }
        }

        Ok(expr)
    }

    fn parse_primary(&mut self) -> Result<Expr, ParseError> {
        match &self.current.kind {
            TokenKind::Int(i) => {
                let val = *i;
                let tok = self.advance();
                Ok(Expr::Literal(LitVal::Int(val), tok.span))
            }
            TokenKind::Float(bits) => {
                let val = f64::from_bits(*bits);
                let tok = self.advance();
                Ok(Expr::Literal(LitVal::Float(val), tok.span))
            }
            TokenKind::String(s) => {
                let val = s.clone();
                let tok = self.advance();
                if val.contains("${") {
                    self.parse_interpolated_string(&val, tok.span)
                } else {
                    Ok(Expr::Literal(LitVal::String(val), tok.span))
                }
            }
            TokenKind::True => {
                let tok = self.advance();
                Ok(Expr::Literal(LitVal::Bool(true), tok.span))
            }
            TokenKind::False => {
                let tok = self.advance();
                Ok(Expr::Literal(LitVal::Bool(false), tok.span))
            }
            TokenKind::Unit => {
                let tok = self.advance();
                Ok(Expr::Literal(LitVal::Unit, tok.span))
            }
            TokenKind::Nil => {
                let tok = self.advance();
                Ok(Expr::Literal(LitVal::Nil, tok.span))
            }
            TokenKind::Atom(s) => {
                let val = s.clone();
                let tok = self.advance();
                Ok(Expr::Atom(val, tok.span))
            }
            TokenKind::Ident(s) => {
                let val = s.clone();
                let tok = self.advance();
                if self.match_token(&TokenKind::Bang) {
                    self.expect(&TokenKind::LParen)?;
                    self.lexer.push_mode(LexMode::ExprMl);
                    let mut args = Vec::new();
                    while !self.check(&TokenKind::RParen) && !self.check(&TokenKind::Eof) {
                        args.push(self.parse_expr()?);
                        if !self.match_token(&TokenKind::Comma) {
                            break;
                        }
                    }
                    let rparen = self.expect(&TokenKind::RParen)?;
                    self.lexer.pop_mode();
                    return Ok(Expr::MacroCall {
                        name: val,
                        args,
                        span: tok.span.merge(rparen.span),
                    });
                }
                Ok(Expr::Ident(val, tok.span))
            }
            TokenKind::LParen => {
                let lparen = self.advance();
                self.lexer.push_mode(LexMode::ExprMl);
                self.skip_terminators();
                if self.check(&TokenKind::RParen) {
                    let rparen = self.advance();
                    self.lexer.pop_mode();
                    return Ok(Expr::Literal(LitVal::Unit, lparen.span.merge(rparen.span)));
                }

                // Check if this is a Record literal: (x: 10, y: 20) or (x:, y:)
                if let TokenKind::Ident(_) = &self.current.kind {
                    if self.peek_check(&TokenKind::Colon) {
                        let mut fields = Vec::new();
                        while !self.check(&TokenKind::RParen) && !self.check(&TokenKind::Eof) {
                            self.skip_terminators();
                            if self.check(&TokenKind::RParen) {
                                break;
                            }
                            let key = self.parse_ident_name()?;
                            self.expect(&TokenKind::Colon)?;
                            self.skip_terminators();
                            let val = if self.check(&TokenKind::Comma)
                                || self.check(&TokenKind::RParen)
                            {
                                Expr::Ident(key.clone(), lparen.span)
                            } else {
                                self.parse_expr()?
                            };
                            fields.push((key, val));
                            self.skip_terminators();
                            if !self.match_token(&TokenKind::Comma) {
                                self.skip_terminators();
                                break;
                            }
                            self.skip_terminators();
                        }
                        let rparen = self.expect(&TokenKind::RParen)?;
                        self.lexer.pop_mode();
                        return Ok(Expr::RecordLit(fields, lparen.span.merge(rparen.span)));
                    }
                }

                let first = self.parse_expr()?;
                self.skip_terminators();
                if self.match_token(&TokenKind::Comma) {
                    // Tuple literal
                    let mut items = vec![first];
                    self.skip_terminators();
                    while !self.check(&TokenKind::RParen) && !self.check(&TokenKind::Eof) {
                        items.push(self.parse_expr()?);
                        self.skip_terminators();
                        if !self.match_token(&TokenKind::Comma) {
                            self.skip_terminators();
                            break;
                        }
                        self.skip_terminators();
                    }
                    self.skip_terminators();
                    let rparen = self.expect(&TokenKind::RParen)?;
                    self.lexer.pop_mode();
                    Ok(Expr::TupleLit(items, lparen.span.merge(rparen.span)))
                } else {
                    let _rparen = self.expect(&TokenKind::RParen)?;
                    self.lexer.pop_mode();
                    Ok(first)
                }
            }
            TokenKind::LBracket => {
                let lbracket = self.advance();
                self.lexer.push_mode(LexMode::ExprMl);
                let mut items = Vec::new();
                self.skip_terminators();
                while !self.check(&TokenKind::RBracket) && !self.check(&TokenKind::Eof) {
                    items.push(self.parse_expr()?);
                    self.skip_terminators();
                    if !self.match_token(&TokenKind::Comma) {
                        self.skip_terminators();
                        break;
                    }
                    self.skip_terminators();
                }
                self.skip_terminators();
                let rbracket = self.expect(&TokenKind::RBracket)?;
                self.lexer.pop_mode();
                Ok(Expr::ArrayLit(items, lbracket.span.merge(rbracket.span)))
            }
            TokenKind::LBrace => {
                let block = self.parse_block()?;
                Ok(Expr::Block(block))
            }
            TokenKind::If => {
                let kw = self.advance();
                let cond = self.parse_expr()?;
                if self.check(&TokenKind::Colon) {
                    self.advance();
                }
                self.skip_terminators();
                let then_branch = self.parse_block()?;
                self.skip_terminators();

                let else_branch = if self.match_token(&TokenKind::Else) {
                    if self.check(&TokenKind::Colon) {
                        self.advance();
                    }
                    self.skip_terminators();
                    if self.check(&TokenKind::If) {
                        let nested_if = self.parse_expr()?;
                        let span = nested_if.span();
                        Some(Block {
                            stmts: vec![],
                            tail_expr: Some(Box::new(nested_if)),
                            span,
                        })
                    } else {
                        Some(self.parse_block()?)
                    }
                } else {
                    None
                };

                let span = kw.span.merge(
                    else_branch
                        .as_ref()
                        .map(|b| b.span)
                        .unwrap_or(then_branch.span),
                );

                Ok(Expr::If {
                    cond: Box::new(cond),
                    then_branch,
                    else_branch,
                    span,
                })
            }
            TokenKind::Match => {
                let kw = self.advance();
                let target = self.parse_expr()?;
                if self.check(&TokenKind::Colon) {
                    self.advance();
                }
                self.skip_terminators();
                self.expect(&TokenKind::LBrace)?;
                self.lexer.push_mode(LexMode::ExprMl);

                let mut arms = Vec::new();
                while !self.check(&TokenKind::RBrace) && !self.check(&TokenKind::Eof) {
                    self.skip_terminators();
                    if self.check(&TokenKind::RBrace) {
                        break;
                    }
                    let pat = self.parse_pattern()?;
                    self.expect(&TokenKind::FatArrow)?;
                    let body = self.parse_expr()?;
                    let span = pat.span().merge(body.span());
                    arms.push(MatchArm {
                        pattern: pat,
                        body,
                        span,
                    });
                    if self.check(&TokenKind::Comma) || self.check(&TokenKind::Semicolon) {
                        self.advance();
                    }
                    self.skip_terminators();
                }

                let rbrace = self.expect(&TokenKind::RBrace)?;
                self.lexer.pop_mode();
                Ok(Expr::Match {
                    target: Box::new(target),
                    arms,
                    selective: false,
                    after: None,
                    exhaustive: false,
                    span: kw.span.merge(rbrace.span),
                })
            }
            TokenKind::Rethrow => {
                let kw = self.advance();
                let Some(name) = self.catch_errs.last().cloned() else {
                    return Err(ParseError::new("'rethrow' is only allowed in a 'catch' arm", kw.span));
                };
                Ok(self.err_return(&name, kw.span))
            }
            TokenKind::Catch => {
                let kw = self.advance();
                let target = self.parse_expr()?;
                if self.check(&TokenKind::Colon) {
                    self.advance();
                }
                self.skip_terminators();
                self.expect(&TokenKind::LBrace)?;
                self.lexer.push_mode(LexMode::ExprMl);
                // The name `rethrow` returns is made up before the arms, which mention it.
                self.synth += 1;
                let id = self.synth;
                self.catch_errs.push(format!("__try_e{id}"));
                let mut arms = Vec::new();
                while !self.check(&TokenKind::RBrace) && !self.check(&TokenKind::Eof) {
                    self.skip_terminators();
                    if self.check(&TokenKind::RBrace) {
                        break;
                    }
                    let pat = self.parse_pattern()?;
                    self.expect(&TokenKind::FatArrow)?;
                    let body = self.parse_expr()?;
                    let span = pat.span().merge(body.span());
                    arms.push(MatchArm { pattern: pat, body, span });
                    if self.check(&TokenKind::Comma) || self.check(&TokenKind::Semicolon) {
                        self.advance();
                    }
                    self.skip_terminators();
                }
                self.catch_errs.pop();
                let rbrace = self.expect(&TokenKind::RBrace)?;
                self.lexer.pop_mode();
                Ok(self.desugar_catch(id, kw.span.merge(rbrace.span), target, Some(arms)))
            }
            TokenKind::Spawn => {
                let kw = self.advance();
                let callee = self.parse_primary()?;
                self.expect(&TokenKind::LParen)?;
                self.lexer.push_mode(LexMode::ExprMl);
                let mut args = Vec::new();
                while !self.check(&TokenKind::RParen) && !self.check(&TokenKind::Eof) {
                    args.push(self.parse_expr()?);
                    if !self.match_token(&TokenKind::Comma) {
                        break;
                    }
                }
                let rparen = self.expect(&TokenKind::RParen)?;
                self.lexer.pop_mode();
                Ok(Expr::Spawn {
                    callee: Box::new(callee),
                    args,
                    span: kw.span.merge(rparen.span),
                })
            }
            TokenKind::Send => {
                let kw = self.advance();
                self.expect(&TokenKind::LParen)?;
                self.lexer.push_mode(LexMode::ExprMl);
                let receiver = self.parse_expr()?;
                self.expect(&TokenKind::Comma)?;
                let message = self.parse_expr()?;
                let rparen = self.expect(&TokenKind::RParen)?;
                self.lexer.pop_mode();
                Ok(Expr::Send {
                    receiver: Box::new(receiver),
                    message: Box::new(message),
                    span: kw.span.merge(rparen.span),
                })
            }
            TokenKind::Receive => {
                let kw = self.advance();
                // `receive()` and `receive`: the oldest message.
                if self.check(&TokenKind::LParen) {
                    self.advance();
                    let rparen = self.expect(&TokenKind::RParen)?;
                    return Ok(Expr::Receive(kw.span.merge(rparen.span)));
                }
                if !self.check(&TokenKind::Colon) {
                    return Ok(Expr::Receive(kw.span));
                }
                // `receive:` with arms: the oldest message that fits one.
                self.advance();
                self.skip_terminators();
                self.expect(&TokenKind::LBrace)?;
                self.lexer.push_mode(LexMode::ExprMl);
                let mut arms = Vec::new();
                let mut after = None;
                // `wait sig as v => body` arms: (signal, name for the payload, body).
                let mut waits: Vec<(Expr, Option<String>, Expr)> = Vec::new();
                while !self.check(&TokenKind::RBrace) && !self.check(&TokenKind::Eof) {
                    self.skip_terminators();
                    if self.check(&TokenKind::RBrace) {
                        break;
                    }
                    if self.check_contextual("wait") && matches!(self.peek().kind, TokenKind::Ident(_)) {
                        let wait_kw = self.advance();
                        if after.is_some() {
                            return Err(ParseError::new("The 'after' arm comes last in a 'receive'", wait_kw.span));
                        }
                        let signal = self.parse_expr()?;
                        let name = if self.check_contextual("as") {
                            self.advance();
                            Some(self.parse_ident_name()?)
                        } else {
                            None
                        };
                        self.expect(&TokenKind::FatArrow)?;
                        let body = self.parse_expr()?;
                        waits.push((signal, name, body));
                        if self.check(&TokenKind::Comma) || self.check(&TokenKind::Semicolon) {
                            self.advance();
                        }
                        self.skip_terminators();
                        continue;
                    }
                    let is_after = matches!(&self.current.kind, TokenKind::Ident(name) if name == "after")
                        && !self.peek_check(&TokenKind::FatArrow);
                    if is_after {
                        let after_kw = self.advance();
                        let ms = self.parse_expr()?;
                        self.expect(&TokenKind::FatArrow)?;
                        let body = self.parse_expr()?;
                        if after.is_some() {
                            return Err(ParseError {
                                message: "A 'receive' has at most one 'after' arm".to_string(),
                                span: after_kw.span,
                            });
                        }
                        after = Some(Box::new((ms, body)));
                    } else {
                        if after.is_some() {
                            return Err(ParseError {
                                message: "The 'after' arm comes last in a 'receive'".to_string(),
                                span: self.current.span,
                            });
                        }
                        let pat = self.parse_pattern()?;
                        self.expect(&TokenKind::FatArrow)?;
                        let body = self.parse_expr()?;
                        let span = pat.span().merge(body.span());
                        arms.push(MatchArm { pattern: pat, body, span });
                    }
                    if self.check(&TokenKind::Comma) || self.check(&TokenKind::Semicolon) {
                        self.advance();
                    }
                    self.skip_terminators();
                }
                let rbrace = self.expect(&TokenKind::RBrace)?;
                self.lexer.pop_mode();
                let span = kw.span.merge(rbrace.span);
                if !waits.is_empty() {
                    return Ok(self.desugar_wait_arms(span, arms, waits, after));
                }
                Ok(Expr::Match {
                    target: Box::new(Expr::Receive(kw.span)),
                    arms,
                    selective: true,
                    after,
                    exhaustive: false,
                    span,
                })
            }
            TokenKind::Fn => {
                let kw = self.advance();
                self.expect(&TokenKind::LParen)?;
                self.lexer.push_mode(LexMode::ExprMl);
                let params = self.parse_param_list()?;
                self.expect(&TokenKind::RParen)?;
                self.lexer.pop_mode();
                let ret_type = if self.match_token(&TokenKind::Arrow) {
                    Some(self.parse_type_ann()?)
                } else {
                    None
                };
                if self.check(&TokenKind::Colon) {
                    self.advance();
                }
                self.skip_terminators();
                self.fn_is_main.push(false);
                let body = self.parse_block();
                self.fn_is_main.pop();
                let body = body?;
                let span = kw.span.merge(body.span);
                Ok(Expr::Lambda {
                    params,
                    ret_type,
                    body,
                    span,
                })
            }
            other => Err(ParseError {
                message: format!("Unexpected token in expression: '{}'", other),
                span: self.current.span,
            }),
        }
    }

    fn parse_interpolated_string(&self, s: &str, span: Span) -> Result<Expr, ParseError> {
        let mut parts = Vec::new();
        let mut last_idx = 0;
        let mut i = 0;
        let bytes = s.as_bytes();

        while i < bytes.len() {
            if bytes[i] == b'$' && i + 1 < bytes.len() && bytes[i + 1] == b'{' {
                if i > last_idx {
                    parts.push(StringPart::Literal(s[last_idx..i].to_string()));
                }
                let expr_start = i + 2;
                let mut brace_depth = 1;
                let mut expr_end = expr_start;
                let mut j = expr_start;

                while j < bytes.len() {
                    if bytes[j] == b'{' {
                        brace_depth += 1;
                    } else if bytes[j] == b'}' {
                        brace_depth -= 1;
                        if brace_depth == 0 {
                            expr_end = j;
                            break;
                        }
                    }
                    j += 1;
                }

                if brace_depth != 0 {
                    return Err(ParseError::new(
                        "Unclosed '${' in interpolated string",
                        span,
                    ));
                }

                let expr_src = &s[expr_start..expr_end];
                let expr = crate::syntax::parse_expression(expr_src)?;
                parts.push(StringPart::Expr(expr));
                last_idx = expr_end + 1;
                i = last_idx;
            } else {
                i += 1;
            }
        }

        if last_idx < s.len() {
            parts.push(StringPart::Literal(s[last_idx..].to_string()));
        }

        Ok(Expr::InterpolatedString(parts, span))
    }

    // ── Patterns ────────────────────────────────────────────────────────────

    pub fn parse_pattern(&mut self) -> Result<PatternNode, ParseError> {
        match &self.current.kind {
            TokenKind::Ident(s) if s == "_" => {
                let tok = self.advance();
                Ok(PatternNode::Wildcard(tok.span))
            }
            TokenKind::Int(i) => {
                let val = *i;
                let tok = self.advance();
                // Check if followed by .. or ..=
                if self.check(&TokenKind::DotDot) {
                    self.advance();
                    let inclusive = self.match_token(&TokenKind::Eq);
                    let end_expr = if self.check_pattern_end() {
                        None
                    } else {
                        Some(Box::new(self.parse_expr()?))
                    };
                    let span = tok
                        .span
                        .merge(end_expr.as_ref().map(|e| e.span()).unwrap_or(tok.span));
                    Ok(PatternNode::Range {
                        start: Some(Box::new(Expr::Literal(LitVal::Int(val), tok.span))),
                        end: end_expr,
                        inclusive,
                        span,
                    })
                } else {
                    Ok(PatternNode::Literal(LitVal::Int(val), tok.span))
                }
            }
            TokenKind::Float(bits) => {
                let val = f64::from_bits(*bits);
                let tok = self.advance();
                Ok(PatternNode::Literal(LitVal::Float(val), tok.span))
            }
            TokenKind::String(s) => {
                let val = s.clone();
                let tok = self.advance();
                Ok(PatternNode::Literal(LitVal::String(val), tok.span))
            }
            TokenKind::True => {
                let tok = self.advance();
                Ok(PatternNode::Literal(LitVal::Bool(true), tok.span))
            }
            TokenKind::False => {
                let tok = self.advance();
                Ok(PatternNode::Literal(LitVal::Bool(false), tok.span))
            }
            TokenKind::Unit => {
                let tok = self.advance();
                Ok(PatternNode::Literal(LitVal::Unit, tok.span))
            }
            TokenKind::Nil => {
                let tok = self.advance();
                Ok(PatternNode::Literal(LitVal::Nil, tok.span))
            }
            TokenKind::LParen => {
                let lparen = self.advance();
                if self.match_token(&TokenKind::RParen) {
                    return Ok(PatternNode::Literal(LitVal::Unit, lparen.span));
                }
                // Check if this is a Record pattern: (x: 10, y: 20) or (x:, y:)
                if let TokenKind::Ident(_) = &self.current.kind {
                    if self.peek_check(&TokenKind::Colon) {
                        let mut fields = Vec::new();
                        while !self.check(&TokenKind::RParen) && !self.check(&TokenKind::Eof) {
                            let field_name = self.parse_ident_name()?;
                            self.expect(&TokenKind::Colon)?;
                            if self.check(&TokenKind::Comma) || self.check(&TokenKind::RParen) {
                                fields.push(StructPatternNode::Shorthand {
                                    key: field_name,
                                    span: lparen.span,
                                });
                            } else {
                                let field_pat = self.parse_pattern()?;
                                fields.push(StructPatternNode::KeyValue {
                                    key: field_name,
                                    value: Box::new(field_pat),
                                    span: lparen.span,
                                });
                            }
                            if !self.match_token(&TokenKind::Comma) {
                                break;
                            }
                        }
                        let rparen = self.expect(&TokenKind::RParen)?;
                        return Ok(PatternNode::Struct {
                            name: None,
                            fields,
                            span: lparen.span.merge(rparen.span),
                        });
                    }
                }
                let mut pats = Vec::new();
                while !self.check(&TokenKind::RParen) && !self.check(&TokenKind::Eof) {
                    pats.push(self.parse_pattern()?);
                    if !self.match_token(&TokenKind::Comma) {
                        break;
                    }
                }
                let rparen = self.expect(&TokenKind::RParen)?;
                Ok(PatternNode::Tuple(pats, lparen.span.merge(rparen.span)))
            }
            TokenKind::LBracket => {
                // Array pattern with list decomposition support!
                let lbracket = self.advance();
                let mut segments = Vec::new();

                while !self.check(&TokenKind::RBracket) && !self.check(&TokenKind::Eof) {
                    if self.check(&TokenKind::DotDot) {
                        let dotdot = self.advance();
                        if self.check(&TokenKind::Ident("_".to_string())) {
                            let tok = self.advance();
                            segments
                                .push(PatternSegment::WildcardList(dotdot.span.merge(tok.span)));
                        } else if let TokenKind::Ident(bind_name) = &self.current.kind {
                            let name = bind_name.clone();
                            let tok = self.advance();
                            segments
                                .push(PatternSegment::BindList(name, dotdot.span.merge(tok.span)));
                        } else {
                            segments.push(PatternSegment::WildcardList(dotdot.span));
                        }
                    } else {
                        let pat = self.parse_pattern()?;
                        segments.push(PatternSegment::Element(pat));
                    }

                    if self.check(&TokenKind::Pipe) || self.check(&TokenKind::Comma) {
                        self.advance();
                    } else {
                        break;
                    }
                }

                let rbracket = self.expect(&TokenKind::RBracket)?;
                Ok(PatternNode::Array {
                    segments,
                    span: lbracket.span.merge(rbracket.span),
                })
            }
            TokenKind::Ident(s) => {
                let name = s.clone();
                let tok = self.advance();

                // `geo.Color:Red`, `Color:Red`, `geo.:Red` (with a payload pattern if `(` follows)
                if let Some(qualified) = self.parse_qualified_variant_pattern(&name, tok.span)? {
                    return Ok(qualified);
                }

                // Check for Enum variant match Variant(p1, p2)
                if self.check(&TokenKind::LParen) {
                    self.advance();
                    if name.starts_with(":") {
                        let mut args = Vec::new();
                        while !self.check(&TokenKind::RParen) && !self.check(&TokenKind::Eof) {
                            args.push(self.parse_pattern()?);
                            if !self.match_token(&TokenKind::Comma) {
                                break;
                            }
                        }
                        let rparen = self.expect(&TokenKind::RParen)?;
                        Ok(PatternNode::EnumVariant {
                            name,
                            args,
                            span: tok.span.merge(rparen.span),
                        })
                    } else {
                        let mut fields = Vec::new();
                        while !self.check(&TokenKind::RParen) && !self.check(&TokenKind::Eof) {
                            let field_name = self.parse_ident_name()?;
                            if self.check(&TokenKind::Colon) {
                                self.advance();
                                if self.check(&TokenKind::Comma) || self.check(&TokenKind::RParen) {
                                    fields.push(StructPatternNode::Shorthand {
                                        key: field_name,
                                        span: tok.span,
                                    });
                                } else {
                                    let field_pat = self.parse_pattern()?;
                                    fields.push(StructPatternNode::KeyValue {
                                        key: field_name,
                                        value: Box::new(field_pat),
                                        span: tok.span,
                                    });
                                }
                            } else {
                                fields.push(StructPatternNode::Shorthand {
                                    key: field_name,
                                    span: tok.span,
                                });
                            }
                            if !self.match_token(&TokenKind::Comma) {
                                break;
                            }
                        }
                        let rparen = self.expect(&TokenKind::RParen)?;
                        Ok(PatternNode::Struct {
                            name: Some(name),
                            fields,
                            span: tok.span.merge(rparen.span),
                        })
                    }
                } else {
                    Ok(PatternNode::Bind(name, tok.span))
                }
            }
            TokenKind::Atom(s) => {
                let name = s.clone();
                let tok = self.advance();
                if self.check(&TokenKind::LParen) {
                    self.advance();
                    let mut args = Vec::new();
                    while !self.check(&TokenKind::RParen) && !self.check(&TokenKind::Eof) {
                        args.push(self.parse_pattern()?);
                        if !self.match_token(&TokenKind::Comma) {
                            break;
                        }
                    }
                    let rparen = self.expect(&TokenKind::RParen)?;
                    Ok(PatternNode::EnumVariant {
                        name,
                        args,
                        span: tok.span.merge(rparen.span),
                    })
                } else {
                    Ok(PatternNode::EnumVariant {
                        name,
                        args: vec![],
                        span: tok.span,
                    })
                }
            }
            other => Err(ParseError {
                message: format!("Unexpected token in pattern: '{}'", other),
                span: self.current.span,
            }),
        }
    }

    fn check_pattern_end(&self) -> bool {
        self.check(&TokenKind::FatArrow)
            || self.check(&TokenKind::Comma)
            || self.check(&TokenKind::Pipe)
            || self.check(&TokenKind::RBracket)
            || self.check(&TokenKind::RParen)
            || self.check(&TokenKind::Semicolon)
    }

    // ── Types ───────────────────────────────────────────────────────────────

    pub fn parse_type_ann(&mut self) -> Result<TypeAnn, ParseError> {
        match &self.current.kind {
            TokenKind::Fn => {
                let kw = self.advance();
                self.expect(&TokenKind::LParen)?;
                let mut params = Vec::new();
                while !self.check(&TokenKind::RParen) && !self.check(&TokenKind::Eof) {
                    params.push(self.parse_type_ann()?);
                    if !self.match_token(&TokenKind::Comma) {
                        break;
                    }
                }
                self.expect(&TokenKind::RParen)?;
                self.expect(&TokenKind::Arrow)?;
                let ret = self.parse_type_ann()?;
                let span = kw.span.merge(ret.span());
                Ok(TypeAnn::Fn {
                    params,
                    ret: Box::new(ret),
                    span,
                })
            }
            TokenKind::LParen => {
                let lparen = self.advance();
                let mut types = Vec::new();
                while !self.check(&TokenKind::RParen) && !self.check(&TokenKind::Eof) {
                    types.push(self.parse_type_ann()?);
                    if !self.match_token(&TokenKind::Comma) {
                        break;
                    }
                }
                let rparen = self.expect(&TokenKind::RParen)?;
                Ok(TypeAnn::Tuple(types, lparen.span.merge(rparen.span)))
            }
            TokenKind::LBracket => {
                let lbracket = self.advance();
                let inner = self.parse_type_ann()?;
                let rbracket = self.expect(&TokenKind::RBracket)?;
                Ok(TypeAnn::Named {
                    name: "Array".to_string(),
                    args: vec![inner],
                    span: lbracket.span.merge(rbracket.span),
                })
            }
            TokenKind::Ident(name) => {
                let type_name = name.clone();
                let tok = self.advance();
                let mut args = Vec::new();
                let mut span = tok.span;
                // `module.Type`
                let mut type_name = type_name;
                while self.check(&TokenKind::Dot)
                    && matches!(self.peek().kind, TokenKind::Ident(_))
                {
                    self.advance();
                    span = span.merge(self.current.span);
                    type_name.push('.');
                    type_name.push_str(&self.parse_ident_name()?);
                }

                // `shared Point`: a struct that processes share.
                if type_name == "shared" && matches!(self.current.kind, TokenKind::Ident(_)) {
                    let inner = self.parse_type_ann()?;
                    return Ok(TypeAnn::Named {
                        name: crate::types::ty::SHARED_STRUCT.to_string(),
                        span: span.merge(inner.span()),
                        args: vec![inner],
                    });
                }

                if self.match_token(&TokenKind::LBracket) {
                    while !self.check(&TokenKind::RBracket) && !self.check(&TokenKind::Eof) {
                        args.push(self.parse_type_ann()?);
                        if !self.match_token(&TokenKind::Comma) {
                            break;
                        }
                    }
                    let rbracket = self.expect(&TokenKind::RBracket)?;
                    span = span.merge(rbracket.span);
                }

                Ok(TypeAnn::Named {
                    name: type_name,
                    args,
                    span,
                })
            }
            other => Err(ParseError {
                message: format!("Expected type annotation, found '{}'", other),
                span: self.current.span,
            }),
        }
    }

    // ── Helpers ─────────────────────────────────────────────────────────────

    fn parse_ident_name(&mut self) -> Result<String, ParseError> {
        if let TokenKind::Ident(s) = &self.current.kind {
            let name = s.clone();
            self.advance();
            Ok(name)
        } else {
            Err(ParseError {
                message: format!("Expected identifier, found '{}'", self.current.kind),
                span: self.current.span,
            })
        }
    }

    fn expect_ident(&mut self) -> Result<Token, ParseError> {
        if let TokenKind::Ident(_) = &self.current.kind {
            Ok(self.advance())
        } else {
            Err(ParseError {
                message: format!("Expected identifier, found '{}'", self.current.kind),
                span: self.current.span,
            })
        }
    }

    fn parse_opt_type_params(&mut self) -> Result<Vec<String>, ParseError> {
        if self.match_token(&TokenKind::LBracket) {
            let mut params = Vec::new();
            while !self.check(&TokenKind::RBracket) && !self.check(&TokenKind::Eof) {
                params.push(self.parse_ident_name()?);
                if !self.match_token(&TokenKind::Comma) {
                    break;
                }
            }
            self.expect(&TokenKind::RBracket)?;
            Ok(params)
        } else {
            Ok(vec![])
        }
    }

    fn parse_param_list(&mut self) -> Result<Vec<Param>, ParseError> {
        let mut params = Vec::new();
        while !self.check(&TokenKind::RParen) && !self.check(&TokenKind::Eof) {
            let name = self.parse_ident_name()?;
            let type_ann = if self.match_token(&TokenKind::Colon) {
                Some(self.parse_type_ann()?)
            } else {
                None
            };
            params.push(Param {
                name,
                type_ann,
                span: self.current.span,
            });
            if !self.match_token(&TokenKind::Comma) {
                break;
            }
        }
        Ok(params)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse;

    #[test]
    fn test_parse_simple_fn() {
        let src = r#"
        fn add(a: Int, b: Int) -> Int: {
            return a + b;
        }
        "#;
        let module = parse(src).expect("parsed");
        assert_eq!(module.items.len(), 1);
        if let Item::Decl(Decl::Fn(f)) = &module.items[0] {
            assert_eq!(f.name, "add");
            assert_eq!(f.params.len(), 2);
            assert_eq!(f.body.stmts.len(), 1);
        } else {
            panic!("expected fn");
        }
    }

    #[test]
    fn test_parse_annotated_local_in_indented_function() {
        let src = r#"
fn inner_sqrt(x: Float) -> Float:
    const nguess: Float = (x + 1.0) / 2.0
    return nguess
"#;
        let module = parse(src).expect("parsed");
        assert_eq!(module.items.len(), 1);
        let Item::Decl(Decl::Fn(function)) = &module.items[0] else {
            panic!("expected fn");
        };
        assert_eq!(function.body.stmts.len(), 2);
    }

    #[test]
    fn test_parse_protocol_impl() {
        let src = r#"
        impl ToString for Point: {
            fn to_string() -> String: {
                return "Point";
            }
        }
        "#;
        let module = parse(src).expect("parsed");
        let Item::Decl(Decl::Impl(impl_def)) = &module.items[0] else {
            panic!("expected impl");
        };
        assert_eq!(impl_def.target_type.get_compiled_name(), "Point");
        assert_eq!(
            impl_def
                .for_protocol
                .as_ref()
                .map(TypeAnn::get_compiled_name),
            Some("ToString".to_string())
        );
        assert_eq!(impl_def.methods[0].name, "to_string");
    }

    #[test]
    fn test_parse_match_with_array_decomposition() {
        let src = r#"
        fn classify(arr: Array[Int]) -> Int: {
            match arr: {
                [..a | b] => b,
                [head | ..tail] => head,
                [a, b | ..c] => a + b,
                [5..10] => 1,
                _ => 0,
            }
        }
        "#;
        let module = parse(src).expect("parsed");
        assert_eq!(module.items.len(), 1);
    }

    #[test]
    fn test_parse_struct_and_enum() {
        let src = r#"
        struct Point: {
            x: Float,
            y: Float,
        }

        enum Shape: {
            Circle(Float),
            Rect(Float, Float),
        }
        "#;
        let module = parse(src).expect("parsed");
        assert_eq!(module.items.len(), 2);
    }

    #[test]
    fn test_parse_record_literal_and_pattern() {
        let src = r#"
        fn main(): {
            let r = (x: 10, y: 20)
            let s = (x:, y: 30)
            match r: {
                (x: a, y: b) => a + b,
                (x:, y:) => x + y,
                _ => 0,
            }
        }
        "#;
        let module = parse(src).expect("parsed record literal and pattern");
        assert_eq!(module.items.len(), 1);
    }
}

/// `b` starts right where `a` ends, on the same line (spans are positions in the laid-out
/// source, so the columns are compared).
fn touches(a: Span, b: Span) -> bool {
    a.line == b.line && b.col == a.col + (a.end - a.start)
}
