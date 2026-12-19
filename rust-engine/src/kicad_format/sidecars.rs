//! Pure-Rust sidecar admission, `.kicad_pro`/`.kicad_dru` framing, `fp-lib-table` relocation,
//! and strict duplicate-key-rejecting JSON parsing.

use super::{
    sexpr::{read_bounded_regular, tokenize, Span, TokenKind},
    FormatError, MAX_DOCUMENT_BYTES, MAX_SYMLINK_HOPS,
};
use std::{
    borrow::Cow,
    collections::HashSet,
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

const MAX_JSON_DEPTH: usize = 256;

fn parent_dir_or_dot(path: &Path) -> &Path {
    match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    }
}

fn is_canonical_board_alias(path: &Path, resolved: &Path) -> bool {
    if path == resolved {
        return true;
    }
    if path.file_name() != resolved.file_name() {
        return false;
    }
    fs::canonicalize(parent_dir_or_dot(path)).ok().as_deref() == resolved.parent()
}

fn check_sidecar_at(path: &Path, resolved: &Path) -> Result<(), FormatError> {
    if path.file_name().is_none() {
        return Ok(());
    }
    let is_canon = is_canonical_board_alias(path, resolved);
    if fs::canonicalize(parent_dir_or_dot(path)).ok().as_deref() != resolved.parent() {
        let fp_table = path.with_file_name("fp-lib-table");
        if fs::symlink_metadata(&fp_table).is_ok() {
            return Err(FormatError::unsupported(format!(
                "ambiguous symlink-hop fp-lib-table shadows canonical board: {}",
                parent_dir_or_dot(path).display()
            )));
        }
    }
    for ext in ["kicad_pro", "kicad_dru"] {
        let sidecar = path.with_extension(ext);
        match fs::symlink_metadata(&sidecar) {
            Ok(_) => {
                if !is_canon {
                    return Err(FormatError::unsupported(format!(
                        "project/custom-rule ambiguous symlink-hop .{ext} sidecar shadows canonical board: {}",
                        sidecar.display()
                    )));
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(_) => {}
        }
    }
    Ok(())
}

pub fn text_variable_excerpt(text: &str, start: usize) -> &str {
    let tail = &text[start..];
    let mut max_end = tail.len();
    if max_end > 128 {
        // Clamp to a char boundary at or below 128 bytes.
        max_end = 128;
        while !tail.is_char_boundary(max_end) {
            max_end -= 1;
        }
    }
    let window = &tail[..max_end];
    if let Some(rel_close) = window.get(2..).and_then(|s| s.find('}')) {
        &window[..2 + rel_close + 1]
    } else {
        window
    }
}

pub fn check_pro_framing(raw: &[u8]) -> Result<(), FormatError> {
    let text = std::str::from_utf8(raw)
        .map_err(|e| FormatError::invalid(format!("malformed .kicad_pro UTF-8: {e}")))?;
    let doc: serde_json::Value = serde_json::from_str(text)
        .map_err(|e| FormatError::invalid(format!("malformed .kicad_pro JSON: {e}")))?;
    let obj = doc
        .as_object()
        .ok_or_else(|| FormatError::invalid(".kicad_pro root must be a JSON object"))?;
    if let Some(meta_val) = obj.get("meta") {
        let meta = meta_val
            .as_object()
            .ok_or_else(|| FormatError::invalid(".kicad_pro meta must be an object"))?;
        if let Some(ver_val) = meta.get("version") {
            let ver = ver_val.as_u64().ok_or_else(|| {
                FormatError::invalid(".kicad_pro meta.version must be an unsigned integer")
            })?;
            if !(1..=3).contains(&ver) {
                return Err(FormatError::unsupported(format!(
                    "unsupported .kicad_pro meta.version {ver}"
                )));
            }
        }
    }
    Ok(())
}

pub fn check_dru_framing(raw: &[u8]) -> Result<(), FormatError> {
    let text = std::str::from_utf8(raw)
        .map_err(|e| FormatError::invalid(format!(".kicad_dru is not valid UTF-8: {e}")))?;
    // KiCad expands the file before tokenizing it. A multiline variable in a
    // comment can introduce an active rule.
    if let Some(pos) = text.find("${") {
        return Err(FormatError::unsupported(format!(
            ".kicad_dru uses unsupported KiCad text variable {:?}",
            text_variable_excerpt(text, pos)
        )));
    }
    let mut depth: i64 = 0;
    let mut in_str = false;
    let mut esc = false;
    let mut in_comment = false;
    for ch in text.chars() {
        if in_comment {
            if ch == '\n' {
                in_comment = false;
            }
            continue;
        }
        if in_str {
            if esc {
                esc = false;
            } else if ch == '\\' {
                esc = true;
            } else if ch == '"' {
                in_str = false;
            }
            continue;
        }
        match ch {
            '#' => in_comment = true,
            '"' => in_str = true,
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth < 0 {
                    return Err(FormatError::invalid("unbalanced parentheses in .kicad_dru"));
                }
            }
            _ => {}
        }
    }
    if in_str || depth != 0 {
        return Err(FormatError::invalid(
            "unterminated string or unbalanced parentheses in .kicad_dru",
        ));
    }
    let stripped: String = text
        .lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .collect::<Vec<_>>()
        .join("\n");
    let trimmed = stripped.trim();
    let has_version_1 = trimmed
        .strip_prefix('(')
        .map(str::trim_start)
        .and_then(|s| s.strip_prefix("version"))
        .filter(|s| s.starts_with(char::is_whitespace))
        .map(str::trim_start)
        .and_then(|s| s.strip_prefix('1'))
        .map(str::trim_start)
        .is_some_and(|s| s.starts_with(')'));
    if !has_version_1 {
        return Err(FormatError::unsupported(
            ".kicad_dru requires (version 1) header",
        ));
    }
    Ok(())
}

pub fn resolve_sidecars(
    path: &Path,
    project_path: Option<&Path>,
) -> Result<(Option<Vec<u8>>, Option<Vec<u8>>), FormatError> {
    let resolved = fs::canonicalize(path)
        .map_err(|e| FormatError::io(format!("cannot resolve source {}: {e}", path.display())))?;
    let mut cur = path.to_path_buf();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    for hop in 0..=MAX_SYMLINK_HOPS {
        if seen.insert(cur.clone()) {
            check_sidecar_at(&cur, &resolved)?;
        }
        let parent = parent_dir_or_dot(&cur);
        let canon_parent = fs::canonicalize(parent).ok();
        if let (Some(name), Some(cp)) = (cur.file_name(), canon_parent.as_ref()) {
            let norm_cur = cp.join(name);
            if seen.insert(norm_cur.clone()) {
                check_sidecar_at(&norm_cur, &resolved)?;
            }
        }
        let Ok(st) = fs::symlink_metadata(&cur) else {
            break;
        };
        if !st.file_type().is_symlink() {
            break;
        }
        if hop >= MAX_SYMLINK_HOPS {
            return Err(FormatError::io(format!(
                "too many levels of symbolic links: {}",
                path.display()
            )));
        }
        let target = fs::read_link(&cur)
            .map_err(|e| FormatError::io(format!("cannot read symlink {}: {e}", cur.display())))?;
        cur = if target.is_absolute() {
            target
        } else {
            canon_parent
                .unwrap_or_else(|| parent.to_path_buf())
                .join(target)
        };
    }
    if seen.insert(resolved.clone()) {
        check_sidecar_at(&resolved, &resolved)?;
    }

    if let Some(proj) = project_path {
        let ext_ok = proj.extension().and_then(|e| e.to_str()) == Some("kicad_pro");
        if !ext_ok || proj.file_stem() != path.file_stem() {
            return Err(FormatError::invalid(format!(
                "--project {} must be a .kicad_pro matching board stem {}",
                proj.display(),
                path.file_stem().unwrap_or_default().to_string_lossy()
            )));
        }
        let proj_parent_real = fs::canonicalize(parent_dir_or_dot(proj)).map_err(|e| {
            FormatError::invalid(format!(
                "--project {} directory cannot be resolved: {e}",
                proj.display()
            ))
        })?;
        if Some(proj_parent_real.as_path()) != resolved.parent() {
            return Err(FormatError::invalid(format!(
                "--project {} directory does not match board directory {}",
                proj.display(),
                resolved
                    .parent()
                    .map_or_else(|| ".".into(), |p| p.display().to_string())
            )));
        }
        if !proj.exists() {
            return Err(FormatError::invalid(format!(
                "--project file does not exist: {}",
                proj.display()
            )));
        }
    }

    let mut pro_bytes = None;
    let mut dru_bytes = None;
    for ext in ["kicad_pro", "kicad_dru"] {
        let sidecar = resolved.with_extension(ext);
        let lstat = match fs::symlink_metadata(&sidecar) {
            Ok(m) => m,
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(FormatError::invalid(format!(
                    "cannot inspect sidecar {}: {e}",
                    sidecar.display()
                )));
            }
        };
        let meta = if lstat.file_type().is_symlink() {
            fs::metadata(&sidecar).map_err(|_| {
                FormatError::invalid(format!("dangling sidecar symlink: {}", sidecar.display()))
            })?
        } else {
            lstat
        };
        if !meta.is_file() {
            return Err(FormatError::invalid(format!(
                "sidecar must be a regular file: {}",
                sidecar.display()
            )));
        }
        let raw = read_bounded_regular(&sidecar, MAX_DOCUMENT_BYTES, &format!("{ext} sidecar"))?;
        if ext == "kicad_pro" {
            check_pro_framing(&raw)?;
            pro_bytes = Some(raw);
        } else {
            check_dru_framing(&raw)?;
            dru_bytes = Some(raw);
        }
    }
    Ok((pro_bytes, dru_bytes))
}

/// Clear `board.design_settings.drc_exclusions` in a `.kicad_pro` copy prepared for DRC
/// so KiCad evaluates all underlying findings without suppressed exclusions.
pub fn clear_drc_exclusions(pro_bytes: &[u8]) -> Result<Vec<u8>, FormatError> {
    let text = std::str::from_utf8(pro_bytes)
        .map_err(|e| FormatError::invalid(format!("malformed .kicad_pro UTF-8: {e}")))?;
    let mut doc: serde_json::Value = serde_json::from_str(text)
        .map_err(|e| FormatError::invalid(format!("malformed .kicad_pro JSON: {e}")))?;
    let Some(obj) = doc.as_object_mut() else {
        return Ok(pro_bytes.to_vec());
    };
    let mut changed = false;
    if let Some(board_val) = obj.get_mut("board") {
        let board_obj = board_val
            .as_object_mut()
            .ok_or_else(|| FormatError::invalid(".kicad_pro board must be an object"))?;
        if let Some(ds_val) = board_obj.get_mut("design_settings") {
            if let Some(ds_obj) = ds_val.as_object_mut() {
                if let Some(excl) = ds_obj.get_mut("drc_exclusions") {
                    let non_empty = match excl {
                        serde_json::Value::Array(a) => !a.is_empty(),
                        serde_json::Value::Object(m) => !m.is_empty(),
                        serde_json::Value::Bool(b) => *b,
                        serde_json::Value::String(s) => !s.is_empty(),
                        serde_json::Value::Null => false,
                        serde_json::Value::Number(_) => true,
                    };
                    if non_empty {
                        *excl = serde_json::Value::Array(Vec::new());
                        changed = true;
                    }
                }
            }
        }
    }
    if changed {
        serde_json::to_vec(&doc)
            .map_err(|e| FormatError::invalid(format!("cannot serialize .kicad_pro: {e}")))
    } else {
        Ok(pro_bytes.to_vec())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableToken<'a> {
    pub span: Span,
    pub raw: &'a str,
    pub value: Cow<'a, str>,
    pub is_uri: bool,
}

pub fn table_tokens(text: &str) -> Result<Vec<TableToken<'_>>, FormatError> {
    let toks = tokenize(text, true)?;
    let mut out = Vec::with_capacity(toks.len());
    let mut prev_raw: Option<&str> = None;
    let mut want_uri = false;
    for tok in toks {
        let raw = &text[tok.span.start..tok.span.end];
        let value = match tok.kind {
            TokenKind::LParen => Cow::Borrowed("("),
            TokenKind::RParen => Cow::Borrowed(")"),
            TokenKind::Atom(s) => Cow::Borrowed(s),
            TokenKind::Str(s) => s,
        };
        out.push(TableToken {
            span: tok.span,
            raw,
            value,
            is_uri: want_uri,
        });
        want_uri = prev_raw == Some("(") && raw == "uri";
        prev_raw = Some(raw);
    }
    Ok(out)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LibRef {
    Path(PathBuf),
    Env(String),
}

fn is_ident_word(s: &str) -> bool {
    let mut bytes = s.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn is_kicad_footprint_env_var(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("KICAD") else {
        return false;
    };
    let after_digits = rest.trim_start_matches(|c: char| c.is_ascii_digit());
    matches!(after_digits, "_FOOTPRINT_DIR" | "_3RD_PARTY")
}

pub fn library_reference(uri: &str, directory: &Path) -> Result<LibRef, FormatError> {
    if Path::new(uri).is_absolute() && !uri.contains('$') {
        return Ok(LibRef::Path(PathBuf::from(uri)));
    }
    if let Some(after_dollar) = uri.strip_prefix('$') {
        let parsed = if let Some(rest) = after_dollar.strip_prefix('{') {
            rest.split_once("}/")
        } else if let Some(rest) = after_dollar.strip_prefix('(') {
            rest.split_once(")/")
        } else {
            None
        };
        if let Some((name, suffix)) = parsed {
            if is_ident_word(name) && !suffix.is_empty() && !suffix.contains('$') {
                if name == "KIPRJMOD" && !Path::new(suffix).is_absolute() {
                    return Ok(LibRef::Path(directory.join(suffix)));
                }
                if name != "KIPRJMOD"
                    && (is_kicad_footprint_env_var(name)
                        || std::env::var_os(name).is_some_and(|v| Path::new(&v).is_absolute()))
                {
                    return Ok(LibRef::Env(format!("${{{name}}}/{suffix}")));
                }
            }
        }
    }
    Err(FormatError::unsupported(format!(
        "cannot relocate footprint library URI {uri:?}; use an absolute path, ${{KIPRJMOD}}/, or a KiCad footprint directory variable"
    )))
}

pub fn same_library(left: &Path, right: &Path) -> Result<bool, FormatError> {
    if left == right {
        return Ok(true);
    }
    let Ok(lcanon) = fs::canonicalize(left) else {
        return Ok(false);
    };
    let Ok(rcanon) = fs::canonicalize(right) else {
        return Ok(false);
    };
    if lcanon == rcanon {
        return Ok(true);
    }
    if left.is_file() && right.is_file() {
        let lb = read_bounded_regular(left, MAX_DOCUMENT_BYTES, "footprint library")?;
        let rb = read_bounded_regular(right, MAX_DOCUMENT_BYTES, "footprint library")?;
        return Ok(lb == rb);
    }
    let ext_is_pretty = |p: &Path| p.extension().and_then(|e| e.to_str()) == Some("pretty");
    if !(left.is_dir() && right.is_dir() && ext_is_pretty(left) && ext_is_pretty(right)) {
        return Ok(false);
    }
    let is_mod = |p: &Path| p.extension().and_then(|e| e.to_str()) == Some("kicad_mod");
    let left_entries = match fs::read_dir(left) {
        Ok(rd) => rd,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
        Err(e) => {
            return Err(FormatError::io(format!(
                "cannot read {}: {e}",
                left.display()
            )))
        }
    };
    for entry in left_entries {
        let entry = entry.map_err(|e| FormatError::io(e.to_string()))?;
        let item = entry.path();
        if is_mod(&item) {
            let other = right.join(entry.file_name());
            if !other.is_file() {
                return Ok(false);
            }
            let lb = read_bounded_regular(&item, MAX_DOCUMENT_BYTES, "footprint")?;
            let rb = read_bounded_regular(&other, MAX_DOCUMENT_BYTES, "footprint")?;
            if lb != rb {
                return Ok(false);
            }
        }
    }
    let right_entries = match fs::read_dir(right) {
        Ok(rd) => rd,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
        Err(e) => {
            return Err(FormatError::io(format!(
                "cannot read {}: {e}",
                right.display()
            )))
        }
    };
    for entry in right_entries {
        let entry = entry.map_err(|e| FormatError::io(e.to_string()))?;
        let item = entry.path();
        if is_mod(&item) && !left.join(entry.file_name()).is_file() {
            return Ok(false);
        }
    }
    Ok(true)
}

pub fn equivalent_tables(
    raw: &[u8],
    project: &Path,
    incumbent: &[u8],
    destination: &Path,
) -> Result<bool, FormatError> {
    let left_str = std::str::from_utf8(raw)
        .map_err(|e| FormatError::invalid(format!("invalid fp-lib-table UTF-8: {e}")))?;
    let right_str = std::str::from_utf8(incumbent)
        .map_err(|e| FormatError::invalid(format!("invalid fp-lib-table UTF-8: {e}")))?;
    let left = table_tokens(left_str)?;
    let right = table_tokens(right_str)?;
    if left.len() != right.len() {
        return Ok(false);
    }
    for (src, tgt) in left.iter().zip(right.iter()) {
        if src.is_uri != tgt.is_uri {
            return Ok(false);
        }
        if src.is_uri {
            let ref_a = library_reference(&src.value, project)?;
            let ref_b = library_reference(&tgt.value, destination)?;
            match (ref_a, ref_b) {
                (LibRef::Path(pa), LibRef::Path(pb)) => {
                    if !same_library(&pa, &pb)? {
                        return Ok(false);
                    }
                }
                (LibRef::Env(ea), LibRef::Env(eb)) => {
                    if ea != eb {
                        return Ok(false);
                    }
                }
                _ => return Ok(false),
            }
            continue;
        }
        if src.raw != tgt.raw {
            return Ok(false);
        }
    }
    Ok(true)
}

pub fn relocated_footprint_table(
    raw: &[u8],
    project: &Path,
    destination: Option<&Path>,
) -> Result<Vec<u8>, FormatError> {
    let text = std::str::from_utf8(raw)
        .map_err(|e| FormatError::invalid(format!("invalid fp-lib-table UTF-8: {e}")))?;
    let tokens = table_tokens(text)?;
    let mut out = String::new();
    let mut offset = 0usize;
    let mut size = raw.len();
    let mut any_changed = false;
    for tok in tokens {
        if !tok.is_uri {
            continue;
        }
        let uri = tok.value.as_ref();
        let lib_ref = library_reference(uri, project)?;
        if !(uri.starts_with("${KIPRJMOD}/") || uri.starts_with("$(KIPRJMOD)/")) {
            continue;
        }
        let LibRef::Path(path) = lib_ref else {
            continue;
        };
        if let Some(dest) = destination {
            if let Ok(LibRef::Path(dest_path)) = library_reference(uri, dest) {
                if same_library(&path, &dest_path)? {
                    continue;
                }
            }
            if !path.exists() {
                return Err(FormatError::unsupported(format!(
                    "cannot relocate missing source footprint library {}",
                    path.display()
                )));
            }
        }
        let path_str = path
            .to_str()
            .ok_or_else(|| FormatError::invalid("footprint library path is not valid UTF-8"))?;
        let substitution = serde_json::to_string(path_str)
            .map_err(|e| FormatError::invalid(format!("cannot encode URI: {e}")))?;
        let new_size = size as isize + substitution.len() as isize - tok.raw.len() as isize;
        if new_size < 0 || (new_size as usize) > MAX_DOCUMENT_BYTES {
            return Err(FormatError::invalid(format!(
                "relocated footprint library table exceeds {MAX_DOCUMENT_BYTES} bytes"
            )));
        }
        size = new_size as usize;
        out.push_str(&text[offset..tok.span.start]);
        out.push_str(&substitution);
        offset = tok.span.end;
        any_changed = true;
    }
    if !any_changed {
        return Ok(raw.to_vec());
    }
    out.push_str(&text[offset..]);
    Ok(out.into_bytes())
}

/// Strict RFC 8259 JSON object parser rejecting duplicate keys at any nesting depth.
pub fn parse_json_object_no_dup_keys(
    bytes: &[u8],
) -> Result<serde_json::Map<String, serde_json::Value>, FormatError> {
    strict_object::<true>(bytes)
}

// Payloads are decoded into Input separately. Check every key and value
// without also building a second tree of the filled polygon coordinates.
pub(crate) fn check_json_object_no_dup_keys(bytes: &[u8]) -> Result<(), FormatError> {
    strict_object::<false>(bytes).map(drop)
}

fn strict_object<const RETAIN: bool>(
    bytes: &[u8],
) -> Result<serde_json::Map<String, serde_json::Value>, FormatError> {
    let text = std::str::from_utf8(bytes)
        .map_err(|e| FormatError::invalid(format!("expected request is not valid UTF-8: {e}")))?;
    let mut parser = StrictJsonParser::<RETAIN> {
        src: text.as_bytes(),
        pos: 0,
    };
    let val = parser.parse_value(0)?;
    parser.skip_ws();
    if parser.pos != parser.src.len() {
        return Err(FormatError::invalid("trailing data after JSON object"));
    }
    match val {
        serde_json::Value::Object(map) => Ok(map),
        _ => Err(FormatError::invalid("JSON input must be an object")),
    }
}

struct StrictJsonParser<'a, const RETAIN: bool> {
    src: &'a [u8],
    pos: usize,
}

impl<'a, const RETAIN: bool> StrictJsonParser<'a, RETAIN> {
    fn skip_ws(&mut self) {
        while self.pos < self.src.len()
            && matches!(self.src[self.pos], b' ' | b'\t' | b'\n' | b'\r')
        {
            self.pos += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.src.get(self.pos).copied()
    }

    fn parse_value(&mut self, depth: usize) -> Result<serde_json::Value, FormatError> {
        if depth > MAX_JSON_DEPTH {
            return Err(FormatError::invalid(
                "JSON input exceeds parser nesting capacity",
            ));
        }
        self.skip_ws();
        let Some(b) = self.peek() else {
            return Err(FormatError::invalid("unexpected end of JSON input"));
        };
        match b {
            b'{' => self.parse_object(depth + 1),
            b'[' => self.parse_array(depth + 1),
            b'"' => self.parse_string().map(serde_json::Value::String),
            b't' => self.expect_lit(b"true", serde_json::Value::Bool(true)),
            b'f' => self.expect_lit(b"false", serde_json::Value::Bool(false)),
            b'n' => self.expect_lit(b"null", serde_json::Value::Null),
            b'-' | b'0'..=b'9' => self.parse_number(),
            _ => Err(FormatError::invalid(format!(
                "unexpected byte '{}' in JSON",
                b as char
            ))),
        }
    }

    fn expect_lit(
        &mut self,
        lit: &[u8],
        val: serde_json::Value,
    ) -> Result<serde_json::Value, FormatError> {
        if self.src[self.pos..].starts_with(lit) {
            self.pos += lit.len();
            Ok(val)
        } else {
            Err(FormatError::invalid("malformed JSON literal"))
        }
    }

    fn parse_object(&mut self, depth: usize) -> Result<serde_json::Value, FormatError> {
        self.pos += 1; // '{'
        let mut map = serde_json::Map::new();
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(serde_json::Value::Object(map));
        }
        loop {
            self.skip_ws();
            if self.peek() != Some(b'"') {
                return Err(FormatError::invalid("expected JSON object key string"));
            }
            let key = self.parse_string()?;
            if map.contains_key(&key) {
                return Err(FormatError::invalid(format!("duplicate JSON field: {key}")));
            }
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err(FormatError::invalid("expected ':' after JSON object key"));
            }
            self.pos += 1;
            let val = self.parse_value(depth)?;
            map.insert(key, if RETAIN { val } else { serde_json::Value::Null });
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(serde_json::Value::Object(map));
                }
                _ => return Err(FormatError::invalid("expected ',' or '}' in JSON object")),
            }
        }
    }

    fn parse_array(&mut self, depth: usize) -> Result<serde_json::Value, FormatError> {
        self.pos += 1; // '['
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(serde_json::Value::Array(items));
        }
        loop {
            let value = self.parse_value(depth)?;
            if RETAIN {
                items.push(value);
            }
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(serde_json::Value::Array(items));
                }
                _ => return Err(FormatError::invalid("expected ',' or ']' in JSON array")),
            }
        }
    }

    fn parse_string(&mut self) -> Result<String, FormatError> {
        let start = self.pos;
        self.pos += 1; // '"'
        while self.pos < self.src.len() {
            let b = self.src[self.pos];
            if b == b'"' {
                self.pos += 1;
                return serde_json::from_slice(&self.src[start..self.pos])
                    .map_err(|e| FormatError::invalid(format!("invalid JSON string: {e}")));
            }
            if b == b'\\' {
                self.pos += 2;
                if self.pos > self.src.len() {
                    return Err(FormatError::invalid("unterminated escape in JSON string"));
                }
            } else if b < 0x20 {
                return Err(FormatError::invalid(
                    "unescaped control char in JSON string",
                ));
            } else {
                self.pos += 1;
            }
        }
        Err(FormatError::invalid("unterminated JSON string"))
    }

    fn parse_number(&mut self) -> Result<serde_json::Value, FormatError> {
        let start = self.pos;
        while self.pos < self.src.len()
            && !matches!(
                self.src[self.pos],
                b' ' | b'\t' | b'\n' | b'\r' | b',' | b']' | b'}'
            )
        {
            self.pos += 1;
        }
        // A short decimal integer always fits in i64. Leave leading
        // zeroes, fractions, exponents, longer tokens and errors to the
        // same JSON number parser used for retained values.
        if !RETAIN {
            let token = &self.src[start..self.pos];
            let digits = token.strip_prefix(b"-").unwrap_or(token);
            if (1..=18).contains(&digits.len())
                && (digits.len() == 1 || digits[0] != b'0')
                && digits.iter().all(u8::is_ascii_digit)
            {
                return Ok(serde_json::Value::Null);
            }
        }
        serde_json::from_slice(&self.src[start..self.pos])
            .map_err(|e| FormatError::invalid(format!("invalid JSON number: {e}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validation_and_materialization_return_identical_json_errors() {
        for token in [
            "-1",
            "0",
            "-0",
            "123456789012345678",
            "18446744073709551615",
            "0.125",
            "1e-9",
            "1e999",
            "1e",
            "--1",
            "-",
            "-00",
            "07",
            "3x",
            r#"{"x":[{"net":2,"\u006eet":3}]}"#,
            r#"{"x":1,"x":2}"#,
            r#"{"x":1,"y":[false,null,true,"copper"]}"#,
            r#""\uD800""#,
        ] {
            let bytes = format!(r#"{{"zones":[[1,2],{token},[3,4]]}}"#);
            assert_eq!(
                check_json_object_no_dup_keys(bytes.as_bytes()),
                parse_json_object_no_dup_keys(bytes.as_bytes()).map(drop),
                "{token}"
            );
        }
        for bytes in [
            &br#"{"x":[{"id":0,"\u0069d":1}]}"#[..],
            b"[]",
            b"{} []",
            b"{\"x\":-00}",
            b"{\"x\":[1,]}",
            b"{\"x\":1e999}",
        ] {
            assert!(check_json_object_no_dup_keys(bytes).is_err());
        }
    }
}
