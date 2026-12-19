//! Lossless span-preserving KiCad S-expression tokenizer, AST, and bounded regular-file reader.

use super::FormatError;
use std::{
    borrow::Cow,
    fs::{self, OpenOptions},
    io::Read,
    path::Path,
};

#[cfg(target_os = "linux")]
use std::os::unix::fs::OpenOptionsExt;

pub const MAX_SEXPR_DEPTH: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Span {
    pub start: usize,
    pub end: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TokenKind<'a> {
    LParen,
    RParen,
    Atom(&'a str),
    Str(Cow<'a, str>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Token<'a> {
    pub span: Span,
    pub kind: TokenKind<'a>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SexprKind<'a> {
    Atom(&'a str),
    Str(Cow<'a, str>),
    List(Vec<SexprNode<'a>>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SexprNode<'a> {
    pub span: Span,
    pub kind: SexprKind<'a>,
}

impl<'a> SexprNode<'a> {
    pub fn as_str(&self) -> Option<&str> {
        match &self.kind {
            SexprKind::Atom(s) => Some(s),
            SexprKind::Str(s) => Some(s.as_ref()),
            SexprKind::List(_) => None,
        }
    }

    pub fn is_atom(&self, expected: &str) -> bool {
        matches!(self.kind, SexprKind::Atom(s) if s == expected)
    }

    pub fn as_list(&self) -> Option<&[SexprNode<'a>]> {
        match &self.kind {
            SexprKind::List(items) => Some(items),
            _ => None,
        }
    }

    pub fn head(&self) -> Option<&str> {
        let items = self.as_list()?;
        match items.first()?.kind {
            SexprKind::Atom(s) => Some(s),
            _ => None,
        }
    }

    pub fn children(&self) -> &[SexprNode<'a>] {
        match &self.kind {
            SexprKind::List(items) if !items.is_empty() => &items[1..],
            _ => &[],
        }
    }

    pub fn find_child(&self, tag: &str) -> Option<&SexprNode<'a>> {
        self.children().iter().find(|c| c.head() == Some(tag))
    }

    pub fn find_children<'b>(&'b self, tag: &'b str) -> impl Iterator<Item = &'b SexprNode<'a>> {
        self.children()
            .iter()
            .filter(move |c| c.head() == Some(tag))
    }
}

pub fn read_bounded_regular(
    path: &Path,
    max_bytes: usize,
    label: &str,
) -> Result<Vec<u8>, FormatError> {
    let pre_meta = fs::metadata(path)
        .map_err(|e| FormatError::io(format!("cannot stat {label} {}: {e}", path.display())))?;
    if !pre_meta.is_file() {
        return Err(FormatError::invalid(format!(
            "{label} must be a regular file: {}",
            path.display()
        )));
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(target_os = "linux")]
    options.custom_flags(libc::O_NONBLOCK);
    let file = options
        .open(path)
        .map_err(|e| FormatError::io(format!("cannot open {label} {}: {e}", path.display())))?;
    let open_meta = file
        .metadata()
        .map_err(|e| FormatError::io(format!("cannot inspect {label} {}: {e}", path.display())))?;
    if !open_meta.is_file() {
        return Err(FormatError::invalid(format!(
            "{label} must be a regular file: {}",
            path.display()
        )));
    }
    let mut bytes = Vec::new();
    file.take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|e| FormatError::io(format!("cannot read {label} {}: {e}", path.display())))?;
    if bytes.len() > max_bytes {
        return Err(FormatError::admission(format!(
            "{label} exceeds {max_bytes} bytes: {}",
            path.display()
        )));
    }
    Ok(bytes)
}

pub fn unescape_sexpr_str(raw_inner: &str) -> Cow<'_, str> {
    if !raw_inner.contains('\\') {
        return Cow::Borrowed(raw_inner);
    }
    let mut out = String::with_capacity(raw_inner.len());
    let mut chars = raw_inner.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some('\\') => out.push('\\'),
                Some('"') => out.push('"'),
                Some(other) => out.push(other),
                None => out.push('\\'),
            }
        } else {
            out.push(ch);
        }
    }
    Cow::Owned(out)
}

/// Tokenize KiCad S-expressions, optionally skipping `# ... \n` comments (used in
/// `.kicad_dru` and `fp-lib-table`, whereas `.kicad_pcb` treats `#` as an atom char).
pub fn tokenize(text: &str, hash_comments: bool) -> Result<Vec<Token<'_>>, FormatError> {
    let mut tokens = Vec::new();
    visit_tokens(text, hash_comments, |token| {
        tokens.push(token);
        Ok(())
    })?;
    Ok(tokens)
}

/// Consume tokens as they are scanned. On a structural error finish
/// lexing without emitting any more tokens. As in tokenize followed by
/// parsing, malformed string/escape errors take precedence.
pub(super) fn visit_tokens<'a>(
    text: &'a str,
    hash_comments: bool,
    mut visit: impl FnMut(Token<'a>) -> Result<(), FormatError>,
) -> Result<(), FormatError> {
    let mut result = Ok(());
    let mut emit = |token| {
        if result.is_ok() {
            result = visit(token);
        }
    };
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if hash_comments && b == b'#' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'(' {
            emit(Token {
                span: Span {
                    start: i,
                    end: i + 1,
                },
                kind: TokenKind::LParen,
            });
            i += 1;
            continue;
        }
        if b == b')' {
            emit(Token {
                span: Span {
                    start: i,
                    end: i + 1,
                },
                kind: TokenKind::RParen,
            });
            i += 1;
            continue;
        }
        if b == b'"' {
            let start = i;
            i += 1;
            let inner_start = i;
            let mut closed = false;
            while i < bytes.len() {
                let ch = bytes[i];
                if ch == b'"' {
                    let inner_end = i;
                    i += 1;
                    emit(Token {
                        span: Span { start, end: i },
                        kind: TokenKind::Str(unescape_sexpr_str(&text[inner_start..inner_end])),
                    });
                    closed = true;
                    break;
                }
                if ch == b'\\' {
                    i += 1;
                    if i >= bytes.len() {
                        return Err(FormatError::invalid(
                            "unterminated escape in S-expression string",
                        ));
                    }
                    let ch_len = text[i..].chars().next().map_or(1, char::len_utf8);
                    i += ch_len;
                } else {
                    i += 1;
                }
            }
            if !closed {
                return Err(FormatError::invalid(
                    "unterminated string in native board expression",
                ));
            }
            continue;
        }
        let start = i;
        while i < bytes.len() {
            let ch = bytes[i];
            if ch.is_ascii_whitespace()
                || matches!(ch, b'(' | b')' | b'"')
                || (hash_comments && ch == b'#')
            {
                break;
            }
            i += 1;
        }
        emit(Token {
            span: Span { start, end: i },
            kind: TokenKind::Atom(&text[start..i]),
        });
    }
    result
}

pub fn parse_all(text: &str, hash_comments: bool) -> Result<Vec<SexprNode<'_>>, FormatError> {
    let mut stack: Vec<(usize, Vec<SexprNode<'_>>)> = Vec::new();
    let mut top: Vec<SexprNode<'_>> = Vec::new();

    visit_tokens(text, hash_comments, |tok| {
        match tok.kind {
            TokenKind::LParen => {
                if stack.len() >= MAX_SEXPR_DEPTH {
                    return Err(FormatError::unsupported(
                        "S-expression exceeds maximum nesting depth",
                    ));
                }
                stack.push((tok.span.start, Vec::new()));
            }
            TokenKind::RParen => {
                let (start, items) = stack
                    .pop()
                    .ok_or_else(|| FormatError::invalid("unbalanced native board expression"))?;
                let node = SexprNode {
                    span: Span {
                        start,
                        end: tok.span.end,
                    },
                    kind: SexprKind::List(items),
                };
                if let Some((_, parent)) = stack.last_mut() {
                    parent.push(node);
                } else {
                    top.push(node);
                }
            }
            TokenKind::Atom(s) => {
                let node = SexprNode {
                    span: tok.span,
                    kind: SexprKind::Atom(s),
                };
                if let Some((_, parent)) = stack.last_mut() {
                    parent.push(node);
                } else {
                    top.push(node);
                }
            }
            TokenKind::Str(s) => {
                let node = SexprNode {
                    span: tok.span,
                    kind: SexprKind::Str(s),
                };
                if let Some((_, parent)) = stack.last_mut() {
                    parent.push(node);
                } else {
                    top.push(node);
                }
            }
        }
        Ok(())
    })?;

    if !stack.is_empty() {
        return Err(FormatError::invalid("unbalanced native board expression"));
    }
    Ok(top)
}

pub fn parse_single_root(text: &str, hash_comments: bool) -> Result<SexprNode<'_>, FormatError> {
    let mut nodes = parse_all(text, hash_comments)?;
    if nodes.len() != 1 {
        return Err(FormatError::invalid(
            "expected a single top-level S-expression",
        ));
    }
    Ok(nodes.pop().unwrap())
}
