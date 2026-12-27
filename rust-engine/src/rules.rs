//! Effective `.kicad_pro`, netclass, and `.kicad_dru` rule parsing and evaluation.
//! Zero external regex dependencies: uses a bounded linear-time Thompson NFA
//! alongside KiCad wildcard matching for `netclass_patterns`, and a fail-closed
//! recursive-descent S-expression / condition evaluator for `.kicad_dru`.

use crate::model::{Failure, Input, Net, Rules, Status, MAX_NM};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

mod prepared;
pub(crate) use prepared::PreparedRules;

const MAX_NFA_STATES: usize = 1024;
const MAX_REGEX_LEN: usize = 1024;
const MAX_DRU_EXPR_DEPTH: usize = 64;

fn mm_to_nm(val: f64, label: &str) -> Result<i64, Failure> {
    if !val.is_finite() || val < 0.0 || val > 200.0 {
        return Err(Failure::new(
            Status::Invalid,
            format!("{label} must be finite, nonnegative, and <= 200 mm"),
        ));
    }
    let nm = (val * 1_000_000.0).round();
    if !nm.is_finite() || nm < 0.0 || nm > (2 * MAX_NM) as f64 {
        return Err(Failure::new(
            Status::Invalid,
            format!("{label} exceeds supported nanometre bounds"),
        ));
    }
    Ok(nm as i64)
}

fn json_mm_field(
    obj: &serde_json::Map<String, serde_json::Value>,
    key: &str,
    default_nm: i64,
) -> Result<i64, Failure> {
    match obj.get(key) {
        None | Some(serde_json::Value::Null) => Ok(default_nm),
        Some(v) => {
            let f = v.as_f64().ok_or_else(|| {
                Failure::new(
                    Status::Invalid,
                    format!(".kicad_pro {key} must be a number"),
                )
            })?;
            mm_to_nm(f, key)
        }
    }
}

fn json_bool_field(
    obj: &serde_json::Map<String, serde_json::Value>,
    key: &str,
    default_val: bool,
) -> Result<bool, Failure> {
    match obj.get(key) {
        None | Some(serde_json::Value::Null) => Ok(default_val),
        Some(v) => v.as_bool().ok_or_else(|| {
            Failure::new(
                Status::Invalid,
                format!(".kicad_pro {key} must be a boolean"),
            )
        }),
    }
}

fn json_opt_bool_field(
    obj: &serde_json::Map<String, serde_json::Value>,
    key: &str,
) -> Result<Option<bool>, Failure> {
    match obj.get(key) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(v) => v.as_bool().map(Some).ok_or_else(|| {
            Failure::new(
                Status::Invalid,
                format!(".kicad_pro {key} must be a boolean"),
            )
        }),
    }
}

fn json_nonneg_rounded_i64_field(
    obj: &serde_json::Map<String, serde_json::Value>,
    key: &str,
    required: bool,
    default_val: i64,
) -> Result<i64, Failure> {
    match obj.get(key) {
        None => {
            if required {
                Err(Failure::new(
                    Status::Invalid,
                    format!(".kicad_pro {key} is required"),
                ))
            } else {
                Ok(default_val)
            }
        }
        Some(v) => {
            if let Some(i) = v.as_i64() {
                if i < 0 {
                    return Err(Failure::new(
                        Status::Invalid,
                        format!(".kicad_pro {key} must be nonnegative"),
                    ));
                }
                return Ok(i);
            }
            if let Some(u) = v.as_u64() {
                return i64::try_from(u).map_err(|_| {
                    Failure::new(
                        Status::Invalid,
                        format!(".kicad_pro {key} exceeds i64 bounds"),
                    )
                });
            }
            if let Some(f) = v.as_f64() {
                if !f.is_finite() || f < 0.0 {
                    return Err(Failure::new(
                        Status::Invalid,
                        format!(".kicad_pro {key} must be finite and nonnegative"),
                    ));
                }
                let r = f.round();
                if !r.is_finite() || r < 0.0 || r >= (i64::MAX as f64) {
                    return Err(Failure::new(
                        Status::Invalid,
                        format!(".kicad_pro {key} exceeds i64 bounds"),
                    ));
                }
                return Ok(r as i64);
            }
            Err(Failure::new(
                Status::Invalid,
                format!(".kicad_pro {key} must be a number"),
            ))
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct BoardDesignSettings {
    /// Native display names for active copper layers and the two solder-mask layers.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub layer_aliases: BTreeMap<String, String>,
    pub min_track_width_nm: i64,
    pub min_clearance_nm: i64,
    pub min_edge_clearance_nm: i64,
    pub min_via_diameter_nm: i64,
    pub min_via_annular_width_nm: i64,
    pub min_through_hole_diameter_nm: i64,
    pub min_hole_clearance_nm: i64,
    pub min_hole_to_hole_nm: i64,
    pub min_microvia_diameter_nm: i64,
    pub min_microvia_drill_nm: i64,
    pub solder_mask_expansion_nm: i64,
    pub solder_mask_min_width_nm: i64,
    pub solder_mask_to_copper_clearance_nm: i64,
    pub default_clearance_nm: i64,
    pub default_track_width_nm: i64,
    pub default_via_diameter_nm: i64,
    pub default_via_drill_nm: i64,
    pub default_microvia_diameter_nm: i64,
    pub default_microvia_drill_nm: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_resolved_spokes: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_error_nm: Option<i64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub netclasses: Vec<NetClassDef>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub netclass_assignments: BTreeMap<String, Vec<String>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub pad_to_die_length_nm: BTreeMap<String, i64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub pad_mask_expansion_nm: BTreeMap<String, i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub use_height_for_length_calcs: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub board_thickness_nm: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outer_solder_mask_thickness_nm: Option<i64>,
    #[serde(default)]
    pub cap_vias: bool,
    #[serde(default)]
    pub fill_vias: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BoardMinimums {
    pub min_track_width_nm: i64,
    pub min_clearance_nm: i64,
    pub min_edge_clearance_nm: i64,
    pub min_via_diameter_nm: i64,
    pub min_via_annular_width_nm: i64,
    pub min_through_hole_diameter_nm: i64,
    pub min_hole_clearance_nm: i64,
    pub min_hole_to_hole_nm: i64,
    pub min_microvia_diameter_nm: i64,
    pub min_microvia_drill_nm: i64,
    pub solder_mask_expansion_nm: i64,
    pub solder_mask_min_width_nm: i64,
    pub solder_mask_to_copper_clearance_nm: i64,
    pub allow_blind_buried_vias: bool,
    pub allow_microvias: bool,
    pub hole_to_hole_active: bool,
    pub hole_clearance_active: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_resolved_spokes: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_error_nm: Option<i64>,
}

impl Default for BoardMinimums {
    fn default() -> Self {
        Self {
            min_track_width_nm: 0,
            min_clearance_nm: 0,
            min_edge_clearance_nm: 0,
            min_via_diameter_nm: 0,
            min_via_annular_width_nm: 0,
            min_through_hole_diameter_nm: 0,
            min_hole_clearance_nm: 0,
            min_hole_to_hole_nm: 0,
            min_microvia_diameter_nm: 0,
            min_microvia_drill_nm: 0,
            solder_mask_expansion_nm: 0,
            solder_mask_min_width_nm: 0,
            solder_mask_to_copper_clearance_nm: 0,
            allow_blind_buried_vias: false,
            allow_microvias: false,
            hole_to_hole_active: true,
            hole_clearance_active: true,
            min_resolved_spokes: None,
            max_error_nm: None,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct NetClassDef {
    pub name: String,
    pub priority: i64,
    #[serde(default = "unset_dimension")]
    pub clearance_nm: i64,
    #[serde(default = "unset_dimension")]
    pub track_width_nm: i64,
    #[serde(default = "unset_dimension")]
    pub via_diameter_nm: i64,
    #[serde(default = "unset_dimension")]
    pub via_drill_nm: i64,
    #[serde(default = "unset_dimension")]
    pub microvia_diameter_nm: i64,
    #[serde(default = "unset_dimension")]
    pub microvia_drill_nm: i64,
    #[serde(default = "unset_dimension")]
    pub diff_pair_width_nm: i64,
    #[serde(default = "unset_dimension")]
    pub diff_pair_gap_nm: i64,
    #[serde(default = "unset_dimension")]
    pub diff_pair_via_gap_nm: i64,
    // These schematic fields also decide whether KiCad adds Default to the compound name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_wire_width: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_bus_width: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tuning_profile: Option<String>,
}

impl BoardDesignSettings {
    pub(crate) fn validate_dimensions(&self) -> Result<(), Failure> {
        let fields = [
            self.min_track_width_nm,
            self.min_clearance_nm,
            self.min_edge_clearance_nm,
            self.min_via_diameter_nm,
            self.min_via_annular_width_nm,
            self.min_through_hole_diameter_nm,
            self.min_hole_clearance_nm,
            self.min_hole_to_hole_nm,
            self.min_microvia_diameter_nm,
            self.min_microvia_drill_nm,
            self.solder_mask_expansion_nm,
            self.solder_mask_min_width_nm,
            self.solder_mask_to_copper_clearance_nm,
            self.default_clearance_nm,
            self.default_track_width_nm,
            self.default_via_diameter_nm,
            self.default_via_drill_nm,
            self.default_microvia_diameter_nm,
            self.default_microvia_drill_nm,
        ];
        if fields.iter().any(|&v| v < 0) {
            return Err(Failure::new(
                Status::Invalid,
                "board_design_settings values must be nonnegative",
            ));
        }
        if fields.iter().any(|&v| v > 2 * MAX_NM) {
            return Err(Failure::new(
                Status::Invalid,
                "board_design_settings dimensions cannot exceed 200000000 nm",
            ));
        }
        for class in &self.netclasses {
            // -1 denotes an absent field in KiCad. Explicit zero is meaningful.
            if [
                class.clearance_nm,
                class.track_width_nm,
                class.via_diameter_nm,
                class.via_drill_nm,
                class.microvia_diameter_nm,
                class.microvia_drill_nm,
                class.diff_pair_width_nm,
                class.diff_pair_gap_nm,
                class.diff_pair_via_gap_nm,
            ]
            .into_iter()
            .any(|v| !(-1..=2 * MAX_NM).contains(&v))
            {
                return Err(Failure::new(
                    Status::Invalid,
                    format!(
                        "board netclass {:?} dimension outside supported range",
                        class.name
                    ),
                ));
            }
        }
        Ok(())
    }
}

fn unset_dimension() -> i64 {
    -1
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct TuningProfileLayerEntry {
    pub signal_layer: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_reference_layer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bottom_reference_layer: Option<String>,
    pub width_nm: i64,
    pub diff_pair_gap_nm: i64,
    pub delay_as_per_mm: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct TuningViaOverride {
    #[serde(default)]
    pub via_diameter_nm: i64,
    #[serde(default)]
    pub start_layer: String,
    #[serde(default)]
    pub end_layer: String,
    #[serde(default)]
    pub signal_layer_from: String,
    #[serde(default)]
    pub signal_layer_to: String,
    #[serde(default)]
    pub via_layer_from: String,
    #[serde(default)]
    pub via_layer_to: String,
    pub delay_as: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct TuningProfile {
    pub profile_name: String,
    pub profile_type: i64,
    pub target_impedance_ohm: i64,
    pub enable_time_domain_tuning: bool,
    pub layer_entries: Vec<TuningProfileLayerEntry>,
    pub via_prop_delay_as_per_mm: i64,
    pub via_overrides: Vec<TuningViaOverride>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NetClassPattern {
    pub netclass: String,
    pub pattern: String,
    matcher: PatternMatcher,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectRules {
    pub version: Option<u32>,
    pub minimums: BoardMinimums,
    pub classes: Vec<NetClassDef>,
    pub assignments: BTreeMap<String, Vec<String>>,
    pub patterns: Vec<NetClassPattern>,
    pub tuning_profiles: Vec<TuningProfile>,
    pub use_height_for_length_calcs: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum CharMatcher {
    Any,
    Literal(char),
    Class {
        negated: bool,
        ranges: Vec<(char, char)>,
        shorthands: Vec<u8>,
    },
}

impl CharMatcher {
    fn matches(&self, c: char) -> bool {
        match self {
            Self::Any => true,
            Self::Literal(ch) => c == *ch,
            Self::Class {
                negated,
                ranges,
                shorthands,
            } => {
                let mut hit = ranges.iter().any(|&(lo, hi)| c >= lo && c <= hi);
                if !hit {
                    for &s in shorthands {
                        let m = match s {
                            b'd' => c.is_ascii_digit(),
                            b'D' => !c.is_ascii_digit(),
                            b'w' => c.is_ascii_alphanumeric() || c == '_',
                            b'W' => !(c.is_ascii_alphanumeric() || c == '_'),
                            b's' => c.is_whitespace(),
                            b'S' => !c.is_whitespace(),
                            _ => false,
                        };
                        if m {
                            hit = true;
                            break;
                        }
                    }
                }
                if *negated {
                    !hit
                } else {
                    hit
                }
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum NfaNode {
    Match,
    AnchorStart(usize),
    AnchorEnd(usize),
    Step { matcher: CharMatcher, next: usize },
    Split(usize, usize),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Nfa {
    nodes: Vec<NfaNode>,
    start: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PatternMatcher {
    regex: Option<Nfa>,
    wildcard: String,
}

impl PatternMatcher {
    fn compile(pattern: &str) -> Result<Self, Failure> {
        if pattern.len() > MAX_REGEX_LEN {
            return Err(Failure::new(
                Status::Unsupported,
                "netclass pattern exceeds maximum length",
            ));
        }
        // CTX_NETCLASS keeps the wildcard matcher when wxRegEx cannot compile
        // the other arm. A quantifier immediately after the start anchor has
        // no operand, regardless of the remaining pattern.
        let anchored = format!(
            "{}{}{}",
            if pattern.starts_with('^') { "" } else { "^" },
            pattern,
            if pattern.ends_with('$') { "" } else { "$" },
        );
        let leading_quantifier = pattern
            .strip_prefix('^')
            .unwrap_or(pattern)
            .starts_with(['*', '+', '?']);
        let simple_glob = pattern.contains(['*', '?'])
            && !pattern.contains(['^', '$', '\\', '+', '[', ']', '(', ')', '{', '}', '|']);
        let regex = match compile_nfa(&anchored) {
            Ok(nfa) => Some(nfa),
            Err(err) if err.status == Status::Invalid && (leading_quantifier || simple_glob) => {
                None
            }
            Err(mut err) => {
                err.reason = format!("netclass pattern {pattern:?}: {}", err.reason);
                return Err(err);
            }
        };
        Ok(Self {
            regex,
            wildcard: pattern.to_owned(),
        })
    }

    fn matches(&self, text: &str) -> bool {
        self.regex
            .as_ref()
            .is_some_and(|nfa| nfa.matches_at_start(text))
            || wildcard_full_match(&self.wildcard, text)
    }
}

fn wildcard_full_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut match_ti = 0usize;
    while ti < t.len() {
        if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            match_ti = ti;
            pi += 1;
        } else if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            match_ti += 1;
            ti = match_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

#[derive(Clone, Debug)]
enum RegexAst {
    Empty,
    AnchorStart,
    AnchorEnd,
    Char(CharMatcher),
    Seq(Vec<RegexAst>),
    Alt(Vec<RegexAst>),
    Repeat {
        inner: Box<RegexAst>,
        min: usize,
        max: Option<usize>,
    },
}

struct RegexParser<'a> {
    chars: &'a [char],
    pos: usize,
}

impl<'a> RegexParser<'a> {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn next(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.pos += 1;
        Some(ch)
    }

    fn parse_alt(&mut self, depth: usize) -> Result<RegexAst, Failure> {
        if depth > 32 {
            return Err(Failure::new(Status::Unsupported, "regex nesting too deep"));
        }
        let mut branches = vec![self.parse_seq(depth)?];
        while self.peek() == Some('|') {
            self.next();
            branches.push(self.parse_seq(depth)?);
        }
        if branches.len() == 1 {
            Ok(branches.pop().unwrap())
        } else {
            Ok(RegexAst::Alt(branches))
        }
    }

    fn parse_seq(&mut self, depth: usize) -> Result<RegexAst, Failure> {
        let mut items = Vec::new();
        while let Some(ch) = self.peek() {
            if ch == ')' || ch == '|' {
                break;
            }
            items.push(self.parse_quantified(depth)?);
        }
        if items.is_empty() {
            Ok(RegexAst::Empty)
        } else if items.len() == 1 {
            Ok(items.pop().unwrap())
        } else {
            Ok(RegexAst::Seq(items))
        }
    }

    fn parse_quantified(&mut self, depth: usize) -> Result<RegexAst, Failure> {
        let atom = self.parse_atom(depth)?;
        let (min, max) = match self.peek() {
            Some(ch @ ('*' | '+' | '?')) => {
                self.next();
                (usize::from(ch == '+'), (ch == '?').then_some(1))
            }
            Some('{') => self.parse_brace_quantifier()?,
            _ => return Ok(atom),
        };
        if self.peek() == Some('?') {
            self.next(); // non-greedy repetition has the same membership test
        }
        if matches!(atom, RegexAst::AnchorStart | RegexAst::AnchorEnd)
            || matches!(self.peek(), Some('*' | '+' | '?' | '{'))
        {
            return Err(Failure::new(Status::Invalid, "invalid regex repetition"));
        }
        Ok(RegexAst::Repeat {
            inner: Box::new(atom),
            min,
            max,
        })
    }

    fn parse_brace_quantifier(&mut self) -> Result<(usize, Option<usize>), Failure> {
        self.next(); // '{'
        let mut num1 = String::new();
        while let Some(c) = self.peek() {
            if c.is_ascii_digit() {
                num1.push(c);
                self.next();
            } else {
                break;
            }
        }
        if num1.is_empty() {
            return Err(Failure::new(
                Status::Invalid,
                "invalid regex quantifier '{'",
            ));
        }
        let min: usize = num1
            .parse()
            .map_err(|_| Failure::new(Status::Unsupported, "regex quantifier too large"))?;
        let max = match self.peek() {
            Some('}') => {
                self.next();
                Some(min)
            }
            Some(',') => {
                self.next();
                if self.peek() == Some('}') {
                    self.next();
                    None
                } else {
                    let mut num2 = String::new();
                    while let Some(c) = self.peek() {
                        if c.is_ascii_digit() {
                            num2.push(c);
                            self.next();
                        } else {
                            break;
                        }
                    }
                    if self.next() != Some('}') || num2.is_empty() {
                        return Err(Failure::new(Status::Invalid, "invalid regex quantifier"));
                    }
                    let mx: usize = num2.parse().map_err(|_| {
                        Failure::new(Status::Unsupported, "regex quantifier too large")
                    })?;
                    if mx < min {
                        return Err(Failure::new(Status::Invalid, "regex quantifier max < min"));
                    }
                    Some(mx)
                }
            }
            _ => {
                return Err(Failure::new(
                    Status::Invalid,
                    "unclosed regex quantifier '{'",
                ))
            }
        };
        if min > 64 || max.is_some_and(|m| m > 64) {
            return Err(Failure::new(
                Status::Unsupported,
                "regex quantifier bound > 64",
            ));
        }
        Ok((min, max))
    }

    fn parse_atom(&mut self, depth: usize) -> Result<RegexAst, Failure> {
        let Some(ch) = self.next() else {
            return Err(Failure::new(Status::Invalid, "unexpected end of regex"));
        };
        match ch {
            '*' | '+' | '?' | '{' | ')' | ']' | '}' => Err(Failure::new(
                Status::Invalid,
                format!("unexpected regex token '{ch}'"),
            )),
            '^' => Ok(RegexAst::AnchorStart),
            '$' => Ok(RegexAst::AnchorEnd),
            '.' => Ok(RegexAst::Char(CharMatcher::Any)),
            '[' => self.parse_char_class(),
            '(' => {
                if self.peek() == Some('?') {
                    self.next();
                    if self.next() != Some(':') {
                        return Err(Failure::new(
                            Status::Unsupported,
                            "unsupported regex group construct",
                        ));
                    }
                }
                let inner = self.parse_alt(depth + 1)?;
                if self.next() != Some(')') {
                    return Err(Failure::new(Status::Invalid, "unclosed regex group '('"));
                }
                Ok(inner)
            }
            '\\' => self.parse_escape(),
            lit => Ok(RegexAst::Char(CharMatcher::Literal(lit))),
        }
    }

    fn parse_escape(&mut self) -> Result<RegexAst, Failure> {
        let Some(ch) = self.next() else {
            return Err(Failure::new(Status::Invalid, "trailing regex backslash"));
        };
        match ch {
            'd' | 'D' | 'w' | 'W' | 's' | 'S' => Ok(RegexAst::Char(CharMatcher::Class {
                negated: false,
                ranges: Vec::new(),
                shorthands: vec![ch as u8],
            })),
            // wxRegEx's PCRE2_ALT_BSUX mode treats uppercase \U as a literal U.
            'U' => Ok(RegexAst::Char(CharMatcher::Literal('U'))),
            'n' => Ok(RegexAst::Char(CharMatcher::Literal('\n'))),
            'r' => Ok(RegexAst::Char(CharMatcher::Literal('\r'))),
            't' => Ok(RegexAst::Char(CharMatcher::Literal('\t'))),
            '1'..='9' => Err(Failure::new(
                Status::Unsupported,
                "regex backreferences are unsupported",
            )),
            c if c.is_ascii_punctuation() || c == ' ' => {
                Ok(RegexAst::Char(CharMatcher::Literal(c)))
            }
            other => Err(Failure::new(
                Status::Unsupported,
                format!("unsupported regex escape \\{other}"),
            )),
        }
    }

    fn parse_char_class(&mut self) -> Result<RegexAst, Failure> {
        let negated = if self.peek() == Some('^') {
            self.next();
            true
        } else {
            false
        };
        let mut ranges = Vec::new();
        let mut shorthands = Vec::new();
        let mut first = true;
        loop {
            let Some(ch) = self.next() else {
                return Err(Failure::new(Status::Invalid, "unclosed regex class '['"));
            };
            if ch == ']' && !first {
                break;
            }
            first = false;
            if ch == '\\' {
                let Some(esc) = self.next() else {
                    return Err(Failure::new(Status::Invalid, "unclosed regex class '['"));
                };
                match esc {
                    'd' | 'D' | 'w' | 'W' | 's' | 'S' => shorthands.push(esc as u8),
                    'n' => ranges.push(('\n', '\n')),
                    'r' => ranges.push(('\r', '\r')),
                    't' => ranges.push(('\t', '\t')),
                    c => ranges.push((c, c)),
                }
                continue;
            }
            if self.peek() == Some('-')
                && self
                    .chars
                    .get(self.pos + 1)
                    .copied()
                    .is_some_and(|n| n != ']')
            {
                self.next(); // '-'
                let end_ch = self
                    .next()
                    .ok_or_else(|| Failure::new(Status::Invalid, "unclosed regex class range"))?;
                let hi = if end_ch == '\\' {
                    self.next().ok_or_else(|| {
                        Failure::new(Status::Invalid, "unclosed regex class range")
                    })?
                } else {
                    end_ch
                };
                if ch > hi {
                    return Err(Failure::new(
                        Status::Invalid,
                        "invalid character class range",
                    ));
                }
                ranges.push((ch, hi));
            } else {
                ranges.push((ch, ch));
            }
        }
        Ok(RegexAst::Char(CharMatcher::Class {
            negated,
            ranges,
            shorthands,
        }))
    }
}

fn alloc_nfa_node(nodes: &mut Vec<NfaNode>, node: NfaNode) -> Result<usize, Failure> {
    if nodes.len() >= MAX_NFA_STATES {
        return Err(Failure::new(
            Status::Unsupported,
            "regex pattern exceeds NFA state budget",
        ));
    }
    let idx = nodes.len();
    nodes.push(node);
    Ok(idx)
}

fn compile_ast(ast: &RegexAst, next: usize, nodes: &mut Vec<NfaNode>) -> Result<usize, Failure> {
    match ast {
        RegexAst::Empty => Ok(next),
        RegexAst::AnchorStart => alloc_nfa_node(nodes, NfaNode::AnchorStart(next)),
        RegexAst::AnchorEnd => alloc_nfa_node(nodes, NfaNode::AnchorEnd(next)),
        RegexAst::Char(m) => alloc_nfa_node(
            nodes,
            NfaNode::Step {
                matcher: m.clone(),
                next,
            },
        ),
        RegexAst::Seq(items) => {
            let mut cur = next;
            for item in items.iter().rev() {
                cur = compile_ast(item, cur, nodes)?;
            }
            Ok(cur)
        }
        RegexAst::Alt(branches) => {
            let mut it = branches.iter().rev();
            let last = it
                .next()
                .ok_or_else(|| Failure::new(Status::Invalid, "empty alternation"))?;
            let mut cur = compile_ast(last, next, nodes)?;
            for b in it {
                let left = compile_ast(b, next, nodes)?;
                cur = alloc_nfa_node(nodes, NfaNode::Split(left, cur))?;
            }
            Ok(cur)
        }
        RegexAst::Repeat { inner, min, max } => {
            let mut cur = match max {
                None => {
                    let s = alloc_nfa_node(nodes, NfaNode::Split(0, next))?;
                    let body = compile_ast(inner, s, nodes)?;
                    nodes[s] = NfaNode::Split(body, next);
                    s
                }
                Some(mx) => {
                    let mut c = next;
                    for _ in *min..*mx {
                        let opt_body = compile_ast(inner, c, nodes)?;
                        c = alloc_nfa_node(nodes, NfaNode::Split(opt_body, c))?;
                    }
                    c
                }
            };
            for _ in 0..*min {
                cur = compile_ast(inner, cur, nodes)?;
            }
            Ok(cur)
        }
    }
}

fn compile_nfa(pattern: &str) -> Result<Nfa, Failure> {
    let chars: Vec<char> = pattern.chars().collect();
    let mut parser = RegexParser {
        chars: &chars,
        pos: 0,
    };
    let ast = parser.parse_alt(0)?;
    if parser.pos != chars.len() {
        return Err(Failure::new(
            Status::Invalid,
            "unexpected trailing token in regex",
        ));
    }
    let mut nodes = vec![NfaNode::Match];
    let start = compile_ast(&ast, 0, &mut nodes)?;
    Ok(Nfa { nodes, start })
}

impl Nfa {
    fn epsilon_closure(&self, seeds: &[usize], at_start: bool, at_end: bool) -> Vec<usize> {
        let mut seen = vec![false; self.nodes.len()];
        let mut stack: Vec<usize> = Vec::with_capacity(seeds.len());
        let mut out = Vec::new();
        for &s in seeds {
            if !seen[s] {
                seen[s] = true;
                stack.push(s);
            }
        }
        while let Some(idx) = stack.pop() {
            match &self.nodes[idx] {
                NfaNode::AnchorStart(n) => {
                    if at_start && !seen[*n] {
                        seen[*n] = true;
                        stack.push(*n);
                    }
                }
                NfaNode::AnchorEnd(n) => {
                    if at_end && !seen[*n] {
                        seen[*n] = true;
                        stack.push(*n);
                    }
                }
                NfaNode::Split(a, b) => {
                    if !seen[*a] {
                        seen[*a] = true;
                        stack.push(*a);
                    }
                    if !seen[*b] {
                        seen[*b] = true;
                        stack.push(*b);
                    }
                }
                NfaNode::Match | NfaNode::Step { .. } => {
                    out.push(idx);
                }
            }
        }
        out
    }

    fn matches_at_start(&self, text: &str) -> bool {
        let chars: Vec<char> = text.chars().collect();
        let mut current = self.epsilon_closure(&[self.start], true, chars.is_empty());
        for (i, &ch) in chars.iter().enumerate() {
            if current.contains(&0) {
                return true;
            }
            let mut next_seeds = Vec::new();
            for &idx in &current {
                if let NfaNode::Step { matcher, next } = &self.nodes[idx] {
                    if matcher.matches(ch) {
                        next_seeds.push(*next);
                    }
                }
            }
            if next_seeds.is_empty() {
                return false;
            }
            current = self.epsilon_closure(&next_seeds, false, i + 1 == chars.len());
        }
        current.contains(&0)
    }
}

pub fn parse_kicad_pro(bytes: &[u8]) -> Result<ProjectRules, Failure> {
    let text = std::str::from_utf8(bytes).map_err(|e| {
        Failure::new(
            Status::Invalid,
            format!(".kicad_pro is not valid UTF-8: {e}"),
        )
    })?;
    let root: serde_json::Value = serde_json::from_str(text)
        .map_err(|e| Failure::new(Status::Invalid, format!("malformed .kicad_pro JSON: {e}")))?;
    let obj = root
        .as_object()
        .ok_or_else(|| Failure::new(Status::Invalid, ".kicad_pro root must be a JSON object"))?;
    let version = if let Some(meta) = obj.get("meta") {
        let meta = meta
            .as_object()
            .ok_or_else(|| Failure::new(Status::Invalid, ".kicad_pro meta must be an object"))?;
        meta.get("version")
            .map(|value| {
                let n = value.as_u64().ok_or_else(|| {
                    Failure::new(
                        Status::Invalid,
                        ".kicad_pro meta.version must be an unsigned integer",
                    )
                })?;
                if !(1..=3).contains(&n) {
                    return Err(Failure::new(
                        Status::Unsupported,
                        format!("unsupported .kicad_pro meta.version {n}"),
                    ));
                }
                Ok(n as u32)
            })
            .transpose()?
    } else {
        None
    };

    let mut minimums = BoardMinimums::default();
    let mut use_height_for_length_calcs: Option<bool> = None;
    if let Some(board_val) = obj.get("board") {
        let board_obj = board_val
            .as_object()
            .ok_or_else(|| Failure::new(Status::Invalid, ".kicad_pro board must be an object"))?;
        if let Some(ds_val) = board_obj.get("design_settings") {
            let ds = ds_val.as_object().ok_or_else(|| {
                Failure::new(
                    Status::Invalid,
                    ".kicad_pro board.design_settings must be an object",
                )
            })?;
            if let Some(rules_val) = ds.get("rules") {
                let r = rules_val.as_object().ok_or_else(|| {
                    Failure::new(
                        Status::Invalid,
                        ".kicad_pro design_settings.rules must be an object",
                    )
                })?;
                if let Some(v) = json_opt_bool_field(r, "use_height_for_length_calcs")? {
                    use_height_for_length_calcs = Some(v);
                }
                minimums.min_track_width_nm = json_mm_field(r, "min_track_width", 0)?;
                minimums.min_clearance_nm = json_mm_field(r, "min_clearance", 0)?;
                minimums.min_edge_clearance_nm = json_mm_field(r, "min_copper_edge_clearance", 0)?;
                minimums.min_via_diameter_nm = json_mm_field(r, "min_via_diameter", 0)?;
                minimums.min_via_annular_width_nm = json_mm_field(r, "min_via_annular_width", 0)?;
                minimums.min_through_hole_diameter_nm =
                    json_mm_field(r, "min_through_hole_diameter", 0)?;
                minimums.min_hole_clearance_nm = json_mm_field(r, "min_hole_clearance", 0)?;
                minimums.min_hole_to_hole_nm = json_mm_field(r, "min_hole_to_hole", 0)?;
                minimums.min_microvia_diameter_nm = json_mm_field(r, "min_microvia_diameter", 0)?;
                minimums.min_microvia_drill_nm = json_mm_field(r, "min_microvia_drill", 0)?;
                minimums.solder_mask_expansion_nm = json_mm_field(r, "solder_mask_expansion", 0)?;
                minimums.solder_mask_min_width_nm = json_mm_field(r, "solder_mask_min_width", 0)?;
                minimums.solder_mask_to_copper_clearance_nm =
                    json_mm_field(r, "solder_mask_to_copper_clearance", 0)?;
                minimums.allow_blind_buried_vias =
                    json_bool_field(r, "allow_blind_buried_vias", false)?;
                minimums.allow_microvias = json_bool_field(r, "allow_microvias", false)?;
                if let Some(v) = r.get("min_resolved_spokes") {
                    if !v.is_null() {
                        let n = v.as_u64().ok_or_else(|| {
                            Failure::new(
                                Status::Invalid,
                                ".kicad_pro min_resolved_spokes must be a nonnegative integer",
                            )
                        })?;
                        if n > 16 {
                            return Err(Failure::new(
                                Status::Invalid,
                                ".kicad_pro min_resolved_spokes exceeds supported range",
                            ));
                        }
                        minimums.min_resolved_spokes = Some(n as u32);
                    }
                }
            }
            if let Some(sev_val) = ds.get("rule_severities") {
                let sev = sev_val.as_object().ok_or_else(|| {
                    Failure::new(
                        Status::Invalid,
                        ".kicad_pro rule_severities must be an object",
                    )
                })?;
                if sev.get("hole_to_hole").and_then(|v| v.as_str()) == Some("ignore") {
                    minimums.hole_to_hole_active = false;
                }
                if sev.get("hole_clearance").and_then(|v| v.as_str()) == Some("ignore") {
                    minimums.hole_clearance_active = false;
                }
            }
        }
    }

    let mut classes = Vec::new();
    let mut assignments = BTreeMap::new();
    let mut patterns = Vec::new();
    if let Some(ns_val) = obj.get("net_settings") {
        let ns = ns_val.as_object().ok_or_else(|| {
            Failure::new(Status::Invalid, ".kicad_pro net_settings must be an object")
        })?;
        let schema = ns
            .get("meta")
            .and_then(|v| v.get("version"))
            .map(|v| {
                v.as_u64().filter(|v| *v <= 5).ok_or_else(|| {
                    Failure::new(
                        Status::Unsupported,
                        "unsupported .kicad_pro net_settings version",
                    )
                })
            })
            .transpose()?;
        let legacy_patterns = schema.is_some_and(|v| v <= 2) && ns.contains_key("classes");
        let mut legacy_priority = 0;
        let mut class_indices = BTreeMap::new();
        if let Some(cls_val) = ns.get("classes") {
            let cls_arr = cls_val.as_array().ok_or_else(|| {
                Failure::new(
                    Status::Invalid,
                    ".kicad_pro net_settings.classes must be an array",
                )
            })?;
            for item in cls_arr {
                let c = item.as_object().ok_or_else(|| {
                    Failure::new(
                        Status::Invalid,
                        ".kicad_pro netclass entry must be an object",
                    )
                })?;
                let name = c
                    .get("name")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| {
                        Failure::new(Status::Invalid, ".kicad_pro netclass missing name")
                    })?
                    .to_owned();
                let index = *class_indices.entry(name.clone()).or_insert(classes.len());
                let priority = if schema.is_some_and(|v| v <= 3) {
                    if name == "Default" {
                        i64::from(i32::MAX)
                    } else {
                        legacy_priority += 1;
                        legacy_priority - 1
                    }
                } else {
                    c.get("priority")
                        .map(|v| {
                            v.as_i64()
                                .filter(|n| i32::try_from(*n).is_ok())
                                .ok_or_else(|| {
                                    Failure::new(
                                        Status::Unsupported,
                                        "netclass priority must be a signed 32-bit integer",
                                    )
                                })
                        })
                        .transpose()?
                        .unwrap_or(-1)
                };
                if legacy_patterns {
                    if let Some(nets) = c.get("nets").and_then(|v| v.as_array()) {
                        for value in nets {
                            let pattern = value.as_str().ok_or_else(|| {
                                Failure::new(
                                    Status::Invalid,
                                    ".kicad_pro legacy netclass nets must be strings",
                                )
                            })?;
                            if schema == Some(0) && pattern.contains('~') {
                                return Err(Failure::new(
                                    Status::Unsupported,
                                    "legacy netclass overbar notation requires project migration",
                                ));
                            }
                            patterns.push(NetClassPattern {
                                netclass: name.clone(),
                                pattern: pattern.to_owned(),
                                matcher: PatternMatcher::compile(pattern)?,
                            });
                        }
                    }
                }
                let tuning_profile = match c.get("tuning_profile") {
                    None | Some(serde_json::Value::Null) => None,
                    Some(v) => {
                        let s = v.as_str().ok_or_else(|| {
                            Failure::new(
                                Status::Invalid,
                                ".kicad_pro netclass tuning_profile must be a string",
                            )
                        })?;
                        (!s.is_empty()).then(|| s.to_owned())
                    }
                };
                let class = NetClassDef {
                    name,
                    priority,
                    clearance_nm: json_mm_field(c, "clearance", -1)?,
                    track_width_nm: json_mm_field(c, "track_width", -1)?,
                    via_diameter_nm: json_mm_field(c, "via_diameter", -1)?,
                    via_drill_nm: json_mm_field(c, "via_drill", -1)?,
                    microvia_diameter_nm: json_mm_field(c, "microvia_diameter", -1)?,
                    microvia_drill_nm: json_mm_field(c, "microvia_drill", -1)?,
                    diff_pair_width_nm: json_mm_field(c, "diff_pair_width", -1)?,
                    diff_pair_gap_nm: json_mm_field(c, "diff_pair_gap", -1)?,
                    diff_pair_via_gap_nm: json_mm_field(c, "diff_pair_via_gap", -1)?,
                    has_wire_width: Some(c.get("wire_width").is_some_and(|v| v.is_number())),
                    has_bus_width: Some(c.get("bus_width").is_some_and(|v| v.is_number())),
                    tuning_profile: tuning_profile.filter(|_| !schema.is_some_and(|v| v <= 4)),
                };
                if index == classes.len() {
                    classes.push(class);
                } else {
                    // KiCad keeps the last definition with a given name.
                    classes[index] = class;
                }
            }
        }
        if let Some(assign_val) = ns.get("netclass_assignments") {
            if !assign_val.is_null() {
                if let Some(arr) = assign_val.as_array() {
                    if !arr.is_empty() {
                        return Err(Failure::new(
                            Status::Invalid,
                            ".kicad_pro netclass_assignments must be an object",
                        ));
                    }
                } else {
                    let map = assign_val.as_object().ok_or_else(|| {
                        Failure::new(
                            Status::Invalid,
                            ".kicad_pro netclass_assignments must be an object",
                        )
                    })?;
                    for (net_name, val) in map {
                        match val {
                            serde_json::Value::String(s) => {
                                assignments.insert(net_name.clone(), vec![s.clone()]);
                            }
                            serde_json::Value::Array(arr) => {
                                let mut list = Vec::with_capacity(arr.len());
                                for elem in arr {
                                    let s = elem.as_str().ok_or_else(|| {
                                        Failure::new(
                                            Status::Invalid,
                                            ".kicad_pro netclass_assignments list entries must be strings",
                                        )
                                    })?;
                                    list.push(s.to_owned());
                                }
                                assignments.insert(net_name.clone(), list);
                            }
                            _ => {
                                return Err(Failure::new(
                                    Status::Invalid,
                                    ".kicad_pro netclass_assignments values must be string or list",
                                ));
                            }
                        }
                    }
                }
            }
        }
        if let Some(pat_val) = ns.get("netclass_patterns").filter(|_| !legacy_patterns) {
            if !pat_val.is_null() {
                let arr = pat_val.as_array().ok_or_else(|| {
                    Failure::new(
                        Status::Invalid,
                        ".kicad_pro netclass_patterns must be an array",
                    )
                })?;
                for item in arr {
                    let p = item.as_object().ok_or_else(|| {
                        Failure::new(
                            Status::Invalid,
                            ".kicad_pro pattern entry must be an object",
                        )
                    })?;
                    let netclass = p
                        .get("netclass")
                        .and_then(|v| v.as_str())
                        .ok_or_else(|| {
                            Failure::new(Status::Invalid, ".kicad_pro pattern missing netclass")
                        })?
                        .to_owned();
                    let pattern = p
                        .get("pattern")
                        .and_then(|v| v.as_str())
                        .ok_or_else(|| {
                            Failure::new(Status::Invalid, ".kicad_pro pattern missing pattern")
                        })?
                        .to_owned();
                    let matcher = PatternMatcher::compile(&pattern)?;
                    patterns.push(NetClassPattern {
                        netclass,
                        pattern,
                        matcher,
                    });
                }
            }
        }
    }

    let mut tuning_profiles = Vec::new();
    if let Some(tp_val) = obj.get("tuning_profiles") {
        if !tp_val.is_null() {
            let tp_obj = tp_val.as_object().ok_or_else(|| {
                Failure::new(
                    Status::Invalid,
                    ".kicad_pro tuning_profiles must be an object",
                )
            })?;
            if let Some(arr_val) = tp_obj.get("tuning_profiles_impedance_geometric") {
                if !arr_val.is_null() {
                    let arr = arr_val.as_array().ok_or_else(|| {
                        Failure::new(
                            Status::Invalid,
                            ".kicad_pro tuning_profiles_impedance_geometric must be an array",
                        )
                    })?;
                    for item in arr {
                        let p = item.as_object().ok_or_else(|| {
                            Failure::new(
                                Status::Invalid,
                                ".kicad_pro tuning profile entry must be an object",
                            )
                        })?;
                        let profile_name = p
                            .get("profile_name")
                            .and_then(|v| v.as_str())
                            .ok_or_else(|| {
                                Failure::new(
                                    Status::Invalid,
                                    ".kicad_pro tuning profile missing profile_name",
                                )
                            })?
                            .to_owned();
                        let profile_type = json_nonneg_rounded_i64_field(p, "type", false, 0)?;
                        let target_impedance_ohm =
                            json_nonneg_rounded_i64_field(p, "target_impedance", false, 0)?;
                        let enable_time_domain_tuning =
                            json_bool_field(p, "enable_time_domain_tuning", false)?;
                        let via_prop_delay_as_per_mm =
                            json_nonneg_rounded_i64_field(p, "via_prop_delay", false, 0)?;
                        let mut layer_entries = Vec::new();
                        if let Some(le_arr) = p.get("layer_entries").and_then(|v| v.as_array()) {
                            for le_val in le_arr {
                                let le = le_val.as_object().ok_or_else(|| {
                                    Failure::new(
                                        Status::Invalid,
                                        ".kicad_pro tuning profile layer_entry must be an object",
                                    )
                                })?;
                                let signal_layer = le
                                    .get("signal_layer")
                                    .and_then(|v| v.as_str())
                                    .ok_or_else(|| {
                                        Failure::new(
                                            Status::Invalid,
                                            ".kicad_pro layer_entry missing signal_layer",
                                        )
                                    })?
                                    .to_owned();
                                let clean_ref = |k: &str| {
                                    le.get(k)
                                        .and_then(|v| v.as_str())
                                        .filter(|s| !s.is_empty() && *s != "UNDEFINED")
                                        .map(str::to_owned)
                                };
                                let width_nm =
                                    json_nonneg_rounded_i64_field(le, "width", false, 0)?;
                                let diff_pair_gap_nm =
                                    json_nonneg_rounded_i64_field(le, "diff_pair_gap", false, 0)?;
                                let delay_as_per_mm =
                                    json_nonneg_rounded_i64_field(le, "delay", false, 0)?;
                                layer_entries.push(TuningProfileLayerEntry {
                                    signal_layer,
                                    top_reference_layer: clean_ref("top_reference_layer"),
                                    bottom_reference_layer: clean_ref("bottom_reference_layer"),
                                    width_nm,
                                    diff_pair_gap_nm,
                                    delay_as_per_mm,
                                });
                            }
                        }
                        let mut via_overrides = Vec::new();
                        if let Some(vo_arr) = p.get("via_overrides").and_then(|v| v.as_array()) {
                            for vo_val in vo_arr {
                                let vo = vo_val.as_object().ok_or_else(|| {
                                    Failure::new(
                                        Status::Invalid,
                                        ".kicad_pro via_override entry must be an object",
                                    )
                                })?;
                                let via_diameter_nm =
                                    json_nonneg_rounded_i64_field(vo, "via_diameter", false, 0)?;
                                let signal_layer_from = vo
                                    .get("signal_layer_from")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("")
                                    .to_owned();
                                let signal_layer_to = vo
                                    .get("signal_layer_to")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("")
                                    .to_owned();
                                let via_layer_from = vo
                                    .get("via_layer_from")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("")
                                    .to_owned();
                                let via_layer_to = vo
                                    .get("via_layer_to")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("")
                                    .to_owned();
                                let start_layer = vo
                                    .get("start_layer")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("")
                                    .to_owned();
                                let end_layer = vo
                                    .get("end_layer")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("")
                                    .to_owned();
                                let delay_as = json_nonneg_rounded_i64_field(vo, "delay", true, 0)?;
                                via_overrides.push(TuningViaOverride {
                                    via_diameter_nm,
                                    start_layer,
                                    end_layer,
                                    signal_layer_from,
                                    signal_layer_to,
                                    via_layer_from,
                                    via_layer_to,
                                    delay_as,
                                });
                            }
                        }
                        tuning_profiles.push(TuningProfile {
                            profile_name,
                            profile_type,
                            target_impedance_ohm,
                            enable_time_domain_tuning,
                            layer_entries,
                            via_prop_delay_as_per_mm,
                            via_overrides,
                        });
                    }
                }
            }
        }
    }

    Ok(ProjectRules {
        version,
        minimums,
        classes,
        assignments,
        patterns,
        tuning_profiles,
        use_height_for_length_calcs,
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Sexpr {
    Atom(String),
    Str(String),
    List(Vec<Sexpr>),
}

fn parse_sexprs(input: &str) -> Result<Vec<Sexpr>, Failure> {
    let bytes = input.as_bytes();
    let mut i = 0usize;
    let mut stack: Vec<Vec<Sexpr>> = Vec::new();
    let mut top: Vec<Sexpr> = Vec::new();

    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b == b'#' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'(' {
            if stack.len() >= MAX_DRU_EXPR_DEPTH {
                return Err(Failure::new(
                    Status::Unsupported,
                    ".kicad_dru S-expression exceeds nesting depth",
                ));
            }
            stack.push(Vec::new());
            i += 1;
            continue;
        }
        if b == b')' {
            let list = stack
                .pop()
                .ok_or_else(|| Failure::new(Status::Invalid, "unexpected ')' in .kicad_dru"))?;
            let node = Sexpr::List(list);
            if let Some(parent) = stack.last_mut() {
                parent.push(node);
            } else {
                top.push(node);
            }
            i += 1;
            continue;
        }
        if b == b'"' {
            i += 1;
            let mut s = String::new();
            let mut closed = false;
            while i < bytes.len() {
                let ch = input[i..].chars().next().unwrap();
                if ch == '"' {
                    i += 1;
                    closed = true;
                    break;
                }
                if ch == '\\' {
                    i += 1;
                    if i >= bytes.len() {
                        return Err(Failure::new(
                            Status::Invalid,
                            "unterminated escape in .kicad_dru string",
                        ));
                    }
                    let esc = input[i..].chars().next().unwrap();
                    i += esc.len_utf8();
                    match esc {
                        'n' => s.push('\n'),
                        'r' => s.push('\r'),
                        't' => s.push('\t'),
                        '\\' => s.push('\\'),
                        '"' => s.push('"'),
                        other => s.push(other),
                    }
                } else {
                    s.push(ch);
                    i += ch.len_utf8();
                }
            }
            if !closed {
                return Err(Failure::new(
                    Status::Invalid,
                    "unterminated string in .kicad_dru",
                ));
            }
            let node = Sexpr::Str(s);
            if let Some(parent) = stack.last_mut() {
                parent.push(node);
            } else {
                top.push(node);
            }
            continue;
        }
        let start = i;
        while i < bytes.len() {
            let ch = bytes[i];
            if ch.is_ascii_whitespace() || matches!(ch, b'(' | b')' | b'"' | b'#') {
                break;
            }
            i += 1;
        }
        let atom = input[start..i].to_owned();
        let node = Sexpr::Atom(atom);
        if let Some(parent) = stack.last_mut() {
            parent.push(node);
        } else {
            top.push(node);
        }
    }
    if !stack.is_empty() {
        return Err(Failure::new(Status::Invalid, "unclosed '(' in .kicad_dru"));
    }
    Ok(top)
}

fn parse_dru_dim_nm(tok: &str) -> Result<i64, Failure> {
    let s = tok.trim();
    let (num_str, scale_nm) = if let Some(v) = s.strip_suffix("mm") {
        (v, 1_000_000.0)
    } else if let Some(v) = s.strip_suffix("um") {
        (v, 1_000.0)
    } else if let Some(v) = s.strip_suffix("mil") {
        (v, 25_400.0)
    } else if let Some(v) = s.strip_suffix("in") {
        (v, 25_400_000.0)
    } else if let Some(v) = s.strip_suffix("nm") {
        (v, 1.0)
    } else {
        return Err(Failure::new(
            Status::Unsupported,
            format!("unsupported .kicad_dru dimension unit: {tok}"),
        ));
    };
    let val: f64 = num_str.trim().parse().map_err(|_| {
        Failure::new(
            Status::Invalid,
            format!("invalid .kicad_dru dimension: {tok}"),
        )
    })?;
    if !val.is_finite() || val < 0.0 {
        return Err(Failure::new(
            Status::Invalid,
            format!(".kicad_dru dimension must be finite and nonnegative: {tok}"),
        ));
    }
    let nm = (val * scale_nm).round();
    if !nm.is_finite() || nm < 0.0 || nm > (2 * MAX_NM) as f64 {
        return Err(Failure::new(
            Status::Invalid,
            format!(".kicad_dru dimension exceeds bounds: {tok}"),
        ));
    }
    Ok(nm as i64)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DruLengthOrDelay {
    LengthNm(i64),
    DelayAs(i64),
}

fn parse_dru_length_or_delay(tok: &str) -> Result<DruLengthOrDelay, Failure> {
    let s = tok.trim();
    let time_scale = if let Some(v) = s.strip_suffix("ps") {
        Some((v, 1_000_000.0))
    } else if let Some(v) = s.strip_suffix("ns") {
        Some((v, 1_000_000_000.0))
    } else if let Some(v) = s.strip_suffix("us") {
        Some((v, 1_000_000_000_000.0))
    } else if let Some(v) = s.strip_suffix("fs") {
        Some((v, 1_000.0))
    } else if let Some(v) = s.strip_suffix("as") {
        Some((v, 1.0))
    } else {
        None
    };
    if let Some((num_str, scale_as)) = time_scale {
        let val: f64 = num_str.trim().parse().map_err(|_| {
            Failure::new(
                Status::Invalid,
                format!("invalid .kicad_dru time dimension: {tok}"),
            )
        })?;
        if !val.is_finite() || val < 0.0 {
            return Err(Failure::new(
                Status::Invalid,
                format!(".kicad_dru time dimension must be finite and nonnegative: {tok}"),
            ));
        }
        let as_val = (val * scale_as).round();
        if !as_val.is_finite() || as_val < 0.0 || as_val > (i64::MAX / 2) as f64 {
            return Err(Failure::new(
                Status::Invalid,
                format!(".kicad_dru time dimension exceeds bounds: {tok}"),
            ));
        }
        return Ok(DruLengthOrDelay::DelayAs(as_val as i64));
    }
    Ok(DruLengthOrDelay::LengthNm(parse_dru_dim_nm(tok)?))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DruSeverity {
    Error,
    Warning,
    Ignore,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub enum Side {
    A,
    B,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub enum DruProp {
    NetClass,
    NetName,
    Net,
    Type,
    PadType,
    FabricationProperty,
    Reference,
    Layer,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub enum DruValueExpr {
    Prop(Side, DruProp),
    StrLit(String),
    IntLit(i64),
    LayerNames(Vec<String>),
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub enum DruExpr {
    BoolLit(bool),
    Not(Box<DruExpr>),
    And(Box<DruExpr>, Box<DruExpr>),
    Or(Box<DruExpr>, Box<DruExpr>),
    Eq(DruValueExpr, DruValueExpr),
    Ne(DruValueExpr, DruValueExpr),
    SameNet,
    IsPlated { side: Side },
    MemberOfFootprint { side: Side, pattern: String },
    ExistsOnLayer { side: Side, layer: LayerSelector },
    HasNetClass { side: Side, class_name: String },
    InDiffPair { side: Side, pattern: String },
    FromTo { side: Side, a: String, b: String },
}

impl DruExpr {
    // The native export distinguishes plated holes and mechanical pads.
    // Undrilled pads can include SMD and connector pads. Neither is one
    // of the drilled types, but we cannot distinguish the two here.
    fn check_pad_types(&self) -> Result<(), Failure> {
        match self {
            Self::Not(a) => a.check_pad_types(),
            Self::And(a, b) | Self::Or(a, b) => {
                a.check_pad_types()?;
                b.check_pad_types()
            }
            Self::Eq(a, b) | Self::Ne(a, b) => {
                let literal = match (a, b) {
                    (DruValueExpr::Prop(_, DruProp::PadType), other)
                    | (other, DruValueExpr::Prop(_, DruProp::PadType)) => other,
                    _ => return Ok(()),
                };
                if matches!(literal, DruValueExpr::StrLit(s)
                    if s.eq_ignore_ascii_case("Through-hole")
                        || s.eq_ignore_ascii_case("NPTH, mechanical"))
                {
                    return Ok(());
                }
                Err(Failure::new(
                    Status::Unsupported,
                    "Pad_Type requires a literal Through-hole or NPTH, mechanical",
                ))
            }
            _ => Ok(()),
        }
    }

    // Both sides must exclude tracks and vias, even if KiCad exchanges
    // A and B. An OR must establish the exclusion on *every* branch.
    fn requires_fixed_item(&self, side: Side, aliases: &BTreeMap<String, String>) -> bool {
        match self {
            Self::Eq(DruValueExpr::Prop(s, DruProp::Type), DruValueExpr::StrLit(kind))
                if *s == side =>
            {
                ["Pad", "Text", "Text Box"]
                    .iter()
                    .any(|name| kind.eq_ignore_ascii_case(name))
            }
            Self::Eq(DruValueExpr::Prop(s, DruProp::Layer), DruValueExpr::StrLit(pattern))
                if *s == side =>
            {
                matches!(
                    pattern.as_str(),
                    "?.Silkscreen"
                        | "F.Silkscreen"
                        | "B.Silkscreen"
                        | "?.SilkS"
                        | "F.SilkS"
                        | "B.SilkS"
                ) && !aliases.values().any(|name| dru_string_eq(name, pattern))
            }
            Self::And(a, b) => {
                a.requires_fixed_item(side, aliases) || b.requires_fixed_item(side, aliases)
            }
            Self::Or(a, b) => {
                a.requires_fixed_item(side, aliases) && b.requires_fixed_item(side, aliases)
            }
            _ => false,
        }
    }

    fn resolve_layers(
        &mut self,
        layers: &[String],
        aliases: &BTreeMap<String, String>,
        known_via: [bool; 2],
    ) -> Result<(), Failure> {
        match self {
            Self::Not(expr) => expr.resolve_layers(layers, aliases, known_via)?,
            Self::And(a, b) | Self::Or(a, b) => {
                a.resolve_layers(layers, aliases, known_via)?;
                b.resolve_layers(layers, aliases, known_via)?;
            }
            Self::ExistsOnLayer { side, layer } => {
                if !known_via[*side as usize] {
                    layer.require_copper_membership(aliases)?;
                }
                layer.resolve(layers, aliases);
            }
            Self::Eq(a, b) | Self::Ne(a, b) => {
                let (lit, on_right) = match (a, b) {
                    (DruValueExpr::Prop(_, DruProp::Layer), lit) => (lit, true),
                    (lit, DruValueExpr::Prop(_, DruProp::Layer)) => (lit, false),
                    _ => return Ok(()),
                };
                if let DruValueExpr::StrLit(value) = lit {
                    let names = matching_layer_names(layers, aliases, |name| {
                        if on_right {
                            layer_pattern_matches(value, name)
                        } else {
                            layer_pattern_matches(name, value)
                        }
                    });
                    *lit = DruValueExpr::LayerNames(names);
                }
            }
            _ => {}
        }
        Ok(())
    }

    // An AND needs one proof of the required type. An OR needs both.
    // Flip those obligations when negating the result.
    fn requires_type(&self, side: Side, when_true: bool, kind: &str) -> bool {
        match self {
            Self::Eq(a, b) | Self::Ne(a, b) if matches!(self, Self::Eq(_, _)) == when_true => {
                match (a, b) {
                    (DruValueExpr::Prop(s, DruProp::Type), DruValueExpr::StrLit(name))
                    | (DruValueExpr::StrLit(name), DruValueExpr::Prop(s, DruProp::Type)) => {
                        *s == side && name.eq_ignore_ascii_case(kind)
                    }
                    _ => false,
                }
            }
            Self::Not(x) => x.requires_type(side, !when_true, kind),
            Self::And(a, b) | Self::Or(a, b) => {
                if matches!(self, Self::And(_, _)) == when_true {
                    a.requires_type(side, when_true, kind) || b.requires_type(side, when_true, kind)
                } else {
                    a.requires_type(side, when_true, kind) && b.requires_type(side, when_true, kind)
                }
            }
            _ => false,
        }
    }

    // Footprint predicates stay in the typed rules for KiCad to evaluate.
    // They cannot establish that a positive silk rule involves fixed items.
    fn check_footprints(&self, allowed: bool) -> Result<(), Failure> {
        let valid = match self {
            Self::Not(x) => return x.check_footprints(allowed),
            Self::And(a, b) | Self::Or(a, b) => {
                a.check_footprints(allowed)?;
                return b.check_footprints(allowed);
            }
            Self::MemberOfFootprint { pattern, .. } => allowed && !pattern.is_empty(),
            Self::Eq(a, b) | Self::Ne(a, b) => match (a, b) {
                (DruValueExpr::Prop(_, DruProp::Reference), DruValueExpr::StrLit(s)) => {
                    allowed && !s.is_empty()
                }
                (DruValueExpr::Prop(_, DruProp::Reference), _)
                | (_, DruValueExpr::Prop(_, DruProp::Reference)) => false,
                _ => true,
            },
            _ => true,
        };
        if valid {
            Ok(())
        } else {
            Err(Failure::new(
                Status::Unsupported,
                "footprint predicate needs a literal in a fixed silk rule or footprint exception",
            ))
        }
    }

    fn requires_footprint(&self) -> bool {
        match self {
            Self::MemberOfFootprint { .. }
            | Self::Eq(DruValueExpr::Prop(_, DruProp::Reference), DruValueExpr::StrLit(_)) => true,
            Self::And(a, b) => a.requires_footprint() || b.requires_footprint(),
            Self::Or(a, b) => a.requires_footprint() && b.requires_footprint(),
            _ => false,
        }
    }

    // Fabrication properties belong to the footprint. Keep the literal
    // expression for KiCad and admit it only on proven pad-only drill
    // checks. A physical clearance that involves a generated track or
    // via needs a model of that property and must still be refused.
    fn check_fabrication(&self, pad_drill: bool) -> Result<(), Failure> {
        match self {
            Self::Not(x) => x.check_fabrication(pad_drill),
            Self::And(a, b) | Self::Or(a, b) => {
                a.check_fabrication(pad_drill)?;
                b.check_fabrication(pad_drill)
            }
            Self::Eq(a, b) | Self::Ne(a, b) => {
                let value = match (a, b) {
                    (DruValueExpr::Prop(side, DruProp::FabricationProperty), other)
                    | (other, DruValueExpr::Prop(side, DruProp::FabricationProperty)) => {
                        (*side, other)
                    }
                    _ => return Ok(()),
                };
                if pad_drill && matches!(value, (Side::A, DruValueExpr::StrLit(s)) if !s.is_empty())
                {
                    return Ok(());
                }
                Err(Failure::new(
                    Status::Unsupported,
                    "Fabrication_Property needs a literal in a pad-only hole_size rule",
                ))
            }
            _ => Ok(()),
        }
    }

    fn path_predicate(&self) -> Option<&'static str> {
        match self {
            Self::InDiffPair { .. } => Some("inDiffPair"),
            Self::FromTo { .. } => Some("fromTo"),
            Self::Not(x) => x.path_predicate(),
            Self::And(a, b) | Self::Or(a, b) => a.path_predicate().or_else(|| b.path_predicate()),
            _ => None,
        }
    }

    fn selects_whole_nets(&self) -> bool {
        match self {
            Self::BoolLit(_) | Self::HasNetClass { side: Side::A, .. } => true,
            Self::Not(x) => x.selects_whole_nets(),
            Self::And(a, b) | Self::Or(a, b) => a.selects_whole_nets() && b.selects_whole_nets(),
            Self::Eq(a, b) | Self::Ne(a, b) => [a, b].iter().all(|v| {
                matches!(
                    v,
                    DruValueExpr::StrLit(_)
                        | DruValueExpr::IntLit(_)
                        | DruValueExpr::Prop(
                            Side::A,
                            DruProp::Net | DruProp::NetName | DruProp::NetClass
                        )
                )
            }),
            _ => false,
        }
    }

    fn uses_layer(&self) -> bool {
        match self {
            Self::ExistsOnLayer { .. } => true,
            Self::Eq(a, b) | Self::Ne(a, b) => [a, b]
                .iter()
                .any(|v| matches!(v, DruValueExpr::Prop(_, DruProp::Layer))),
            Self::Not(x) => x.uses_layer(),
            Self::And(x, y) | Self::Or(x, y) => x.uses_layer() || y.uses_layer(),
            _ => false,
        }
    }

    fn tests_span(&self) -> bool {
        match self {
            Self::ExistsOnLayer { .. } => true,
            Self::Not(x) => x.tests_span(),
            Self::And(x, y) | Self::Or(x, y) => x.tests_span() || y.tests_span(),
            _ => false,
        }
    }

    fn uses_b_or_ab(&self) -> bool {
        match self {
            Self::BoolLit(_) => false,
            Self::Not(x) => x.uses_b_or_ab(),
            Self::And(a, b) | Self::Or(a, b) => a.uses_b_or_ab() || b.uses_b_or_ab(),
            Self::Eq(l, r) | Self::Ne(l, r) => {
                matches!(l, DruValueExpr::Prop(Side::B, _))
                    || matches!(r, DruValueExpr::Prop(Side::B, _))
            }
            Self::SameNet => true,
            Self::IsPlated { side }
            | Self::MemberOfFootprint { side, .. }
            | Self::ExistsOnLayer { side, .. }
            | Self::HasNetClass { side, .. }
            | Self::InDiffPair { side, .. }
            | Self::FromTo { side, .. } => *side == Side::B,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub enum ExceptionKind {
    Clearance,
    HoleClearance,
    SilkClearance,
    CourtyardClearance,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub enum DruConstraint {
    // A boundless footprint exception contributes no dimension. Keep every
    // other routing clearance in force, even where KiCad grants an exception.
    FootprintException(ExceptionKind),
    // Text dimensions and proven fixed-object silk checks stay in the
    // effective rules. KiCad compiles and grades the intact project sidecar.
    TextHeight {
        min_nm: i64,
        max_nm: Option<i64>,
    },
    TextThickness {
        min_nm: i64,
        max_nm: Option<i64>,
    },
    SilkClearance {
        min_nm: i64,
    },
    Clearance {
        min_nm: i64,
    },
    TrackWidth {
        min_nm: i64,
        max_nm: Option<i64>,
    },
    ViaDiameter {
        min_nm: i64,
        max_nm: Option<i64>,
    },
    ViaDrill {
        min_nm: i64,
        max_nm: Option<i64>,
    },
    PadDrill {
        min_nm: i64,
        max_nm: Option<i64>,
    },
    HoleClearance {
        min_nm: i64,
    },
    HoleToHole {
        min_nm: i64,
    },
    EdgeClearance {
        min_nm: i64,
    },
    AnnularWidth {
        min_nm: i64,
    },
    ViaCount {
        max: u32,
    },
    Disallow {
        track: bool,
        via: bool,
    },
    DiffPairGap {
        min_nm: Option<i64>,
        max_nm: Option<i64>,
    },
    DiffPairUncoupled {
        min_nm: Option<i64>,
        max_nm: i64,
    },
    Length {
        min_nm: Option<i64>,
        max_nm: Option<i64>,
        min_as: Option<i64>,
        max_as: Option<i64>,
    },
    Skew {
        min_nm: Option<i64>,
        max_nm: Option<i64>,
        min_as: Option<i64>,
        max_as: Option<i64>,
        within_diff_pairs: bool,
    },
}

impl DruConstraint {
    fn native_grade_only(&self) -> bool {
        self.text_dimension()
            || matches!(
                self,
                Self::SilkClearance { .. } | Self::PadDrill { .. } | Self::FootprintException(_)
            )
    }

    fn text_dimension(&self) -> bool {
        matches!(self, Self::TextHeight { .. } | Self::TextThickness { .. })
    }

    fn is_binary(&self) -> bool {
        matches!(
            self,
            Self::Clearance { .. }
                | Self::FootprintException(_)
                | Self::HoleClearance { .. }
                | Self::HoleToHole { .. }
                | Self::SilkClearance { .. }
        )
    }
}

/// Single strings preserve the existing effective-rule format, including bare
/// `outer`/`inner` groups. Quoted patterns using those names remain distinct.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(untagged)]
pub enum LayerSelector {
    NameOrGroup(String),
    Pattern { pattern: String },
    Layers(Vec<String>),
}

impl From<&str> for LayerSelector {
    fn from(name: &str) -> Self {
        Self::NameOrGroup(name.to_owned())
    }
}

impl LayerSelector {
    fn pattern(name: String) -> Self {
        if matches!(name.as_str(), "outer" | "inner") {
            Self::Pattern { pattern: name }
        } else {
            Self::NameOrGroup(name)
        }
    }

    pub(crate) fn matches(&self, layer: &str) -> bool {
        match self {
            Self::NameOrGroup(name) if name == "outer" => matches!(layer, "F.Cu" | "B.Cu"),
            Self::NameOrGroup(name) if name == "inner" => !matches!(layer, "F.Cu" | "B.Cu"),
            Self::NameOrGroup(pattern) | Self::Pattern { pattern } => {
                layer_pattern_matches(pattern, layer)
            }
            Self::Layers(names) => names.iter().any(|name| name == layer),
        }
    }

    fn require_copper_membership(&self, aliases: &BTreeMap<String, String>) -> Result<(), Failure> {
        let pattern = match self {
            Self::NameOrGroup(group) if matches!(group.as_str(), "inner" | "outer") => {
                return Ok(())
            }
            Self::NameOrGroup(pattern) | Self::Pattern { pattern } => pattern,
            Self::Layers(_) => return Ok(()),
        };
        let matches = |layer: &str| {
            layer_pattern_matches(pattern, layer)
                || aliases
                    .get(layer)
                    .is_some_and(|alias| layer_pattern_matches(pattern, alias))
        };
        for (copper, mask) in [("F.Cu", "F.Mask"), ("B.Cu", "B.Mask")] {
            if matches(mask) && !matches(copper) {
                return Err(Failure::new(Status::Unsupported, format!(
                    "layer selector '{pattern}' depends on {mask} membership; the router does not model per-item mask openings"
                )));
            }
        }
        Ok(())
    }

    fn resolve(&mut self, layers: &[String], aliases: &BTreeMap<String, String>) {
        match self {
            Self::NameOrGroup(group) if matches!(group.as_str(), "inner" | "outer") => {}
            Self::NameOrGroup(pattern) | Self::Pattern { pattern } => {
                *self = Self::Layers(resolve_layer_pattern(pattern, layers, aliases));
            }
            Self::Layers(_) => {}
        }
    }
}

fn layer_pattern_matches(pattern: &str, name: &str) -> bool {
    if pattern.contains(['*', '?']) {
        wildcard_full_match(pattern, name)
    } else {
        pattern == name
    }
}

fn resolve_layer_pattern(
    pattern: &str,
    layers: &[String],
    aliases: &BTreeMap<String, String>,
) -> Vec<String> {
    matching_layer_names(layers, aliases, |name| layer_pattern_matches(pattern, name))
}

fn matching_layer_names(
    layers: &[String],
    aliases: &BTreeMap<String, String>,
    matches: impl Fn(&str) -> bool,
) -> Vec<String> {
    layers
        .iter()
        .filter(|layer| matches(layer) || aliases.get(*layer).is_some_and(|name| matches(name)))
        .cloned()
        .collect()
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct DruRule {
    pub name: String,
    pub layer: Option<LayerSelector>,
    pub condition: Option<DruExpr>,
    pub constraint: DruConstraint,
    pub severity: DruSeverity,
}

impl DruRule {
    fn check_native_scope(&self) -> Result<(), Failure> {
        let fixed = matches!(self.constraint, DruConstraint::PadDrill { .. });
        if fixed
            && !self
                .condition
                .as_ref()
                .is_some_and(|c| !c.uses_b_or_ab() && c.requires_type(Side::A, true, "Pad"))
        {
            return Err(Failure::new(
                Status::Unsupported,
                "fixed hole_size rule must require a pad",
            ));
        }
        let exception = matches!(self.constraint, DruConstraint::FootprintException(_));
        if exception
            && (self.severity != DruSeverity::Ignore
                || !self
                    .condition
                    .as_ref()
                    .is_some_and(DruExpr::requires_footprint))
        {
            return Err(Failure::new(
                Status::Unsupported,
                "unbounded clearance requires severity ignore and a positive footprint selector",
            ));
        }
        if let Some(c) = &self.condition {
            c.check_footprints(
                exception || matches!(self.constraint, DruConstraint::SilkClearance { .. }),
            )?;
            c.check_fabrication(fixed)?;
        }
        check_silk_scope(self, &BTreeMap::new())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ExprTok {
    LParen,
    RParen,
    Comma,
    AndAnd,
    OrOr,
    Not,
    EqEq,
    NotEq,
    Str(String),
    Ident(String),
    Int(i64),
}

fn tokenize_dru_expr(s: &str) -> Result<Vec<ExprTok>, Failure> {
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0usize;
    let mut toks = Vec::new();
    while i < chars.len() {
        let ch = chars[i];
        if ch.is_whitespace() {
            i += 1;
            continue;
        }
        match ch {
            '(' => {
                toks.push(ExprTok::LParen);
                i += 1;
            }
            ')' => {
                toks.push(ExprTok::RParen);
                i += 1;
            }
            ',' => {
                toks.push(ExprTok::Comma);
                i += 1;
            }
            '&' if chars.get(i + 1) == Some(&'&') => {
                toks.push(ExprTok::AndAnd);
                i += 2;
            }
            '|' if chars.get(i + 1) == Some(&'|') => {
                toks.push(ExprTok::OrOr);
                i += 2;
            }
            '=' if chars.get(i + 1) == Some(&'=') => {
                toks.push(ExprTok::EqEq);
                i += 2;
            }
            '!' if chars.get(i + 1) == Some(&'=') => {
                toks.push(ExprTok::NotEq);
                i += 2;
            }
            '!' => {
                toks.push(ExprTok::Not);
                i += 1;
            }
            '\'' | '"' => {
                let quote = ch;
                i += 1;
                let mut out = String::new();
                let mut closed = false;
                while i < chars.len() {
                    let c = chars[i];
                    if c == quote {
                        i += 1;
                        closed = true;
                        break;
                    }
                    if c == '\\' {
                        i += 1;
                        let esc = *chars.get(i).ok_or_else(|| {
                            Failure::new(
                                Status::Invalid,
                                "unterminated escape in .kicad_dru condition",
                            )
                        })?;
                        out.push(esc);
                        i += 1;
                    } else {
                        out.push(c);
                        i += 1;
                    }
                }
                if !closed {
                    return Err(Failure::new(
                        Status::Invalid,
                        "unterminated string in .kicad_dru condition",
                    ));
                }
                toks.push(ExprTok::Str(out));
            }
            c if c.is_ascii_digit() => {
                let start = i;
                while i < chars.len() && chars[i].is_ascii_digit() {
                    i += 1;
                }
                if i < chars.len() && (chars[i].is_ascii_alphabetic() || chars[i] == '.') {
                    return Err(Failure::new(
                        Status::Unsupported,
                        "unsupported numeric/unit literal in .kicad_dru condition",
                    ));
                }
                let num_str: String = chars[start..i].iter().collect();
                let v: i64 = num_str.parse().map_err(|_| {
                    Failure::new(Status::Invalid, "invalid integer in .kicad_dru condition")
                })?;
                toks.push(ExprTok::Int(v));
            }
            c if c.is_ascii_alphabetic() || c == '_' => {
                let start = i;
                while i < chars.len()
                    && (chars[i].is_ascii_alphanumeric() || chars[i] == '_' || chars[i] == '.')
                {
                    i += 1;
                }
                let ident: String = chars[start..i].iter().collect();
                toks.push(ExprTok::Ident(ident));
            }
            other => {
                return Err(Failure::new(
                    Status::Unsupported,
                    format!("unsupported operator/token '{other}' in .kicad_dru condition"),
                ));
            }
        }
    }
    Ok(toks)
}

struct ExprParser<'a> {
    toks: &'a [ExprTok],
    pos: usize,
}

impl<'a> ExprParser<'a> {
    fn peek(&self) -> Option<&ExprTok> {
        self.toks.get(self.pos)
    }

    fn next(&mut self) -> Option<&ExprTok> {
        let t = self.toks.get(self.pos)?;
        self.pos += 1;
        Some(t)
    }

    fn parse_or(&mut self, depth: usize) -> Result<DruExpr, Failure> {
        if depth > MAX_DRU_EXPR_DEPTH {
            return Err(Failure::new(
                Status::Unsupported,
                ".kicad_dru condition exceeds nesting depth",
            ));
        }
        let mut lhs = self.parse_and(depth)?;
        while self.peek() == Some(&ExprTok::OrOr) {
            self.next();
            let rhs = self.parse_and(depth)?;
            lhs = DruExpr::Or(Box::new(lhs), Box::new(rhs));
        }
        Ok(lhs)
    }

    fn parse_and(&mut self, depth: usize) -> Result<DruExpr, Failure> {
        let mut lhs = self.parse_unary(depth)?;
        while self.peek() == Some(&ExprTok::AndAnd) {
            self.next();
            let rhs = self.parse_unary(depth)?;
            lhs = DruExpr::And(Box::new(lhs), Box::new(rhs));
        }
        Ok(lhs)
    }

    fn parse_unary(&mut self, depth: usize) -> Result<DruExpr, Failure> {
        if self.peek() == Some(&ExprTok::Not) {
            self.next();
            let inner = self.parse_unary(depth + 1)?;
            return Ok(DruExpr::Not(Box::new(inner)));
        }
        self.parse_primary(depth)
    }

    fn parse_primary(&mut self, depth: usize) -> Result<DruExpr, Failure> {
        if self.peek() == Some(&ExprTok::LParen) {
            self.next();
            let inner = self.parse_or(depth + 1)?;
            if self.next() != Some(&ExprTok::RParen) {
                return Err(Failure::new(
                    Status::Invalid,
                    "unclosed '(' in .kicad_dru condition",
                ));
            }
            return Ok(inner);
        }
        let lhs_val = self.parse_value_or_bool()?;
        match lhs_val {
            Ok(val) => {
                let op = self.next().ok_or_else(|| {
                    Failure::new(
                        Status::Unsupported,
                        "expected comparison operator in .kicad_dru condition",
                    )
                })?;
                let is_eq = match op {
                    ExprTok::EqEq => true,
                    ExprTok::NotEq => false,
                    _ => {
                        return Err(Failure::new(
                            Status::Unsupported,
                            "unsupported comparison operator in .kicad_dru condition",
                        ));
                    }
                };
                let rhs = match self.parse_value_or_bool()? {
                    Ok(v) => v,
                    Err(_) => {
                        return Err(Failure::new(
                            Status::Unsupported,
                            "cannot compare boolean predicate in .kicad_dru condition",
                        ));
                    }
                };
                if matches!(val, DruValueExpr::IntLit(_)) != matches!(rhs, DruValueExpr::IntLit(_))
                {
                    return Err(Failure::new(
                        Status::Unsupported,
                        "unsupported comparison between an integer and a KiCad item property or string",
                    ));
                }
                if let (DruValueExpr::Prop(_, p), DruValueExpr::Prop(_, q)) = (&val, &rhs) {
                    if p != q {
                        return Err(Failure::new(
                            Status::Unsupported,
                            "comparison between different KiCad item properties is unsupported",
                        ));
                    }
                }
                // KiCad net codes can be compared to one another. A numeric
                // literal here can make KiCad discard the entire rules file.
                if matches!(val, DruValueExpr::Prop(_, DruProp::Net))
                    != matches!(rhs, DruValueExpr::Prop(_, DruProp::Net))
                {
                    return Err(Failure::new(
                        Status::Unsupported,
                        "compare Net with another Net property or match NetName against a string",
                    ));
                }
                Ok(if is_eq {
                    DruExpr::Eq(val, rhs)
                } else {
                    DruExpr::Ne(val, rhs)
                })
            }
            Err(bool_expr) => Ok(bool_expr),
        }
    }

    fn parse_value_or_bool(&mut self) -> Result<Result<DruValueExpr, DruExpr>, Failure> {
        let tok = self
            .next()
            .ok_or_else(|| {
                Failure::new(
                    Status::Invalid,
                    "unexpected end of .kicad_dru condition expression",
                )
            })?
            .clone();
        match tok {
            ExprTok::Str(s) => Ok(Ok(DruValueExpr::StrLit(s))),
            ExprTok::Int(v) => Ok(Ok(DruValueExpr::IntLit(v))),
            ExprTok::Ident(ident) => {
                if self.peek() == Some(&ExprTok::LParen) {
                    self.next(); // '('
                    let mut fn_args: Vec<String> = Vec::new();
                    if self.peek() != Some(&ExprTok::RParen) {
                        loop {
                            match self.peek() {
                                Some(ExprTok::Str(s)) => {
                                    fn_args.push(s.clone());
                                    self.next();
                                }
                                _ => {
                                    return Err(Failure::new(
                                        Status::Unsupported,
                                        format!(
                                            "unsupported function call argument in .kicad_dru: {ident}"
                                        ),
                                    ));
                                }
                            }
                            if self.peek() == Some(&ExprTok::Comma) {
                                self.next();
                                continue;
                            }
                            break;
                        }
                    }
                    if self.next() != Some(&ExprTok::RParen) {
                        return Err(Failure::new(
                            Status::Unsupported,
                            format!("unsupported function call syntax in .kicad_dru: {ident}"),
                        ));
                    }
                    return match ident.as_str() {
                        "A.memberOfFootprint" | "B.memberOfFootprint" if fn_args.len() == 1 => {
                            Ok(Err(DruExpr::MemberOfFootprint {
                                side: if ident.starts_with("A.") {
                                    Side::A
                                } else {
                                    Side::B
                                },
                                pattern: fn_args.pop().unwrap(),
                            }))
                        }
                        "A.isPlated" if fn_args.is_empty() => {
                            Ok(Err(DruExpr::IsPlated { side: Side::A }))
                        }
                        "B.isPlated" if fn_args.is_empty() => {
                            Ok(Err(DruExpr::IsPlated { side: Side::B }))
                        }
                        "A.existsOnLayer" if fn_args.len() == 1 => {
                            Ok(Err(DruExpr::ExistsOnLayer {
                                side: Side::A,
                                layer: LayerSelector::pattern(fn_args.pop().unwrap()),
                            }))
                        }
                        "B.existsOnLayer" if fn_args.len() == 1 => {
                            Ok(Err(DruExpr::ExistsOnLayer {
                                side: Side::B,
                                layer: LayerSelector::pattern(fn_args.pop().unwrap()),
                            }))
                        }
                        "A.hasNetclass" | "A.hasNetClass" if fn_args.len() == 1 => {
                            Ok(Err(DruExpr::HasNetClass {
                                side: Side::A,
                                class_name: fn_args.pop().unwrap(),
                            }))
                        }
                        "B.hasNetclass" | "B.hasNetClass" if fn_args.len() == 1 => {
                            Ok(Err(DruExpr::HasNetClass {
                                side: Side::B,
                                class_name: fn_args.pop().unwrap(),
                            }))
                        }
                        "A.inDiffPair" if fn_args.len() == 1 => Ok(Err(DruExpr::InDiffPair {
                            side: Side::A,
                            pattern: fn_args.pop().unwrap(),
                        })),
                        "B.inDiffPair" if fn_args.len() == 1 => Ok(Err(DruExpr::InDiffPair {
                            side: Side::B,
                            pattern: fn_args.pop().unwrap(),
                        })),
                        "A.fromTo" if fn_args.len() == 2 => {
                            let b = fn_args.pop().unwrap();
                            let a = fn_args.pop().unwrap();
                            Ok(Err(DruExpr::FromTo {
                                side: Side::A,
                                a,
                                b,
                            }))
                        }
                        "B.fromTo" if fn_args.len() == 2 => {
                            let b = fn_args.pop().unwrap();
                            let a = fn_args.pop().unwrap();
                            Ok(Err(DruExpr::FromTo {
                                side: Side::B,
                                a,
                                b,
                            }))
                        }
                        _ => Err(Failure::new(
                            Status::Unsupported,
                            format!("unsupported .kicad_dru condition function: {ident}"),
                        )),
                    };
                }
                match ident.as_str() {
                    "A.NetClass" => Ok(Ok(DruValueExpr::Prop(Side::A, DruProp::NetClass))),
                    "B.NetClass" => Ok(Ok(DruValueExpr::Prop(Side::B, DruProp::NetClass))),
                    "A.Net" => Ok(Ok(DruValueExpr::Prop(Side::A, DruProp::Net))),
                    "B.Net" => Ok(Ok(DruValueExpr::Prop(Side::B, DruProp::Net))),
                    "A.NetName" => Ok(Ok(DruValueExpr::Prop(Side::A, DruProp::NetName))),
                    "B.NetName" => Ok(Ok(DruValueExpr::Prop(Side::B, DruProp::NetName))),
                    "A.Type" => Ok(Ok(DruValueExpr::Prop(Side::A, DruProp::Type))),
                    "B.Type" => Ok(Ok(DruValueExpr::Prop(Side::B, DruProp::Type))),
                    "A.Reference" => Ok(Ok(DruValueExpr::Prop(Side::A, DruProp::Reference))),
                    "B.Reference" => Ok(Ok(DruValueExpr::Prop(Side::B, DruProp::Reference))),
                    "A.Pad_Type" => Ok(Ok(DruValueExpr::Prop(Side::A, DruProp::PadType))),
                    "B.Pad_Type" => Ok(Ok(DruValueExpr::Prop(Side::B, DruProp::PadType))),
                    "A.Fabrication_Property" => Ok(Ok(DruValueExpr::Prop(
                        Side::A,
                        DruProp::FabricationProperty,
                    ))),
                    "A.Layer" => Ok(Ok(DruValueExpr::Prop(Side::A, DruProp::Layer))),
                    "B.Layer" => Ok(Ok(DruValueExpr::Prop(Side::B, DruProp::Layer))),
                    _ => Err(Failure::new(
                        Status::Unsupported,
                        format!("unsupported .kicad_dru condition identifier: {ident}"),
                    )),
                }
            }
            _ => Err(Failure::new(
                Status::Invalid,
                "unexpected token in .kicad_dru condition",
            )),
        }
    }
}

fn parse_dru_condition(s: &str) -> Result<DruExpr, Failure> {
    let toks = tokenize_dru_expr(s)?;
    if toks.is_empty() {
        return Err(Failure::new(
            Status::Invalid,
            "empty .kicad_dru condition expression",
        ));
    }
    let mut parser = ExprParser {
        toks: &toks,
        pos: 0,
    };
    let expr = parser.parse_or(0)?;
    if parser.pos != toks.len() {
        return Err(Failure::new(
            Status::Unsupported,
            "unexpected trailing tokens in .kicad_dru condition",
        ));
    }
    expr.check_pad_types()?;
    Ok(expr)
}

fn sexpr_str(s: &Sexpr) -> Option<&str> {
    match s {
        Sexpr::Atom(a) | Sexpr::Str(a) => Some(a.as_str()),
        Sexpr::List(_) => None,
    }
}

fn parse_min_max_dims(
    args: &[Sexpr],
    allow_max: bool,
    kind: &str,
) -> Result<(Option<i64>, Option<i64>), Failure> {
    let mut min_nm = None;
    let mut max_nm = None;
    for item in args {
        let Sexpr::List(pair) = item else {
            return Err(Failure::new(
                Status::Unsupported,
                format!("unsupported .kicad_dru {kind} argument"),
            ));
        };
        if pair.len() != 2 {
            return Err(Failure::new(
                Status::Unsupported,
                format!("unsupported .kicad_dru {kind} subclause"),
            ));
        }
        let key = sexpr_str(&pair[0]).ok_or_else(|| {
            Failure::new(Status::Invalid, "expected keyword in .kicad_dru constraint")
        })?;
        let val_tok = sexpr_str(&pair[1]).ok_or_else(|| {
            Failure::new(
                Status::Invalid,
                "expected dimension in .kicad_dru constraint",
            )
        })?;
        match key {
            "min" => {
                if min_nm.is_some() {
                    return Err(Failure::new(
                        Status::Invalid,
                        "duplicate min in .kicad_dru constraint",
                    ));
                }
                min_nm = Some(parse_dru_dim_nm(val_tok)?);
            }
            "max" if allow_max => {
                if max_nm.is_some() {
                    return Err(Failure::new(
                        Status::Invalid,
                        "duplicate max in .kicad_dru constraint",
                    ));
                }
                max_nm = Some(parse_dru_dim_nm(val_tok)?);
            }
            _ => {
                return Err(Failure::new(
                    Status::Unsupported,
                    format!("unsupported .kicad_dru {kind} bound '{key}'"),
                ));
            }
        }
    }
    if min_nm.is_none() && (!allow_max || max_nm.is_none()) {
        return Err(Failure::new(
            Status::Unsupported,
            format!(".kicad_dru {kind} constraint missing required bound"),
        ));
    }
    if let (Some(lo), Some(hi)) = (min_nm, max_nm) {
        if lo > hi {
            return Err(Failure::new(
                Status::Invalid,
                format!(".kicad_dru {kind} min exceeds max"),
            ));
        }
    }
    Ok((min_nm, max_nm))
}

#[allow(clippy::type_complexity)]
fn parse_length_or_delay_bounds(
    args: &[Sexpr],
    allow_within_diff_pairs: bool,
    kind: &str,
) -> Result<(Option<i64>, Option<i64>, Option<i64>, Option<i64>, bool), Failure> {
    let mut min_nm: Option<i64> = None;
    let mut max_nm: Option<i64> = None;
    let mut min_as: Option<i64> = None;
    let mut max_as: Option<i64> = None;
    let mut within_diff_pairs = false;

    for item in args {
        if allow_within_diff_pairs {
            if let Sexpr::Atom(a) = item {
                if a == "within_diff_pairs" {
                    within_diff_pairs = true;
                    continue;
                }
            }
            if let Sexpr::List(list) = item {
                if list.len() == 1 && sexpr_str(&list[0]) == Some("within_diff_pairs") {
                    within_diff_pairs = true;
                    continue;
                }
            }
        }
        let Sexpr::List(pair) = item else {
            return Err(Failure::new(
                Status::Unsupported,
                format!("unsupported .kicad_dru {kind} argument"),
            ));
        };
        if pair.len() != 2 {
            return Err(Failure::new(
                Status::Unsupported,
                format!("unsupported .kicad_dru {kind} subclause"),
            ));
        }
        let key = sexpr_str(&pair[0]).ok_or_else(|| {
            Failure::new(Status::Invalid, "expected keyword in .kicad_dru constraint")
        })?;
        let val_tok = sexpr_str(&pair[1]).ok_or_else(|| {
            Failure::new(
                Status::Invalid,
                "expected dimension in .kicad_dru constraint",
            )
        })?;
        let parsed = parse_dru_length_or_delay(val_tok)?;
        match key {
            "min" => {
                if min_nm.is_some() || min_as.is_some() {
                    return Err(Failure::new(
                        Status::Invalid,
                        "duplicate min in .kicad_dru constraint",
                    ));
                }
                match parsed {
                    DruLengthOrDelay::LengthNm(v) => min_nm = Some(v),
                    DruLengthOrDelay::DelayAs(v) => min_as = Some(v),
                }
            }
            "max" => {
                if max_nm.is_some() || max_as.is_some() {
                    return Err(Failure::new(
                        Status::Invalid,
                        "duplicate max in .kicad_dru constraint",
                    ));
                }
                match parsed {
                    DruLengthOrDelay::LengthNm(v) => max_nm = Some(v),
                    DruLengthOrDelay::DelayAs(v) => max_as = Some(v),
                }
            }
            _ => {
                return Err(Failure::new(
                    Status::Unsupported,
                    format!("unsupported .kicad_dru {kind} bound '{key}'"),
                ));
            }
        }
    }
    if min_nm.is_none() && max_nm.is_none() && min_as.is_none() && max_as.is_none() {
        return Err(Failure::new(
            Status::Unsupported,
            format!(".kicad_dru {kind} constraint missing required bound"),
        ));
    }
    if (min_nm.is_some() || max_nm.is_some()) && (min_as.is_some() || max_as.is_some()) {
        return Err(Failure::new(
            Status::Invalid,
            format!(".kicad_dru {kind} cannot mix length and time bounds"),
        ));
    }
    if let (Some(lo), Some(hi)) = (min_nm, max_nm) {
        if lo > hi {
            return Err(Failure::new(
                Status::Invalid,
                format!(".kicad_dru {kind} min exceeds max"),
            ));
        }
    }
    if let (Some(lo), Some(hi)) = (min_as, max_as) {
        if lo > hi {
            return Err(Failure::new(
                Status::Invalid,
                format!(".kicad_dru {kind} min exceeds max"),
            ));
        }
    }
    Ok((min_nm, max_nm, min_as, max_as, within_diff_pairs))
}

fn parse_dru_constraint(items: &[Sexpr]) -> Result<DruConstraint, Failure> {
    if items.len() < 2 {
        return Err(Failure::new(
            Status::Invalid,
            "malformed .kicad_dru constraint",
        ));
    }
    let kind = sexpr_str(&items[1])
        .ok_or_else(|| Failure::new(Status::Invalid, "expected constraint kind in .kicad_dru"))?;
    let args = &items[2..];
    if args.is_empty() {
        let exception = match kind {
            "clearance" => Some(ExceptionKind::Clearance),
            "hole_clearance" => Some(ExceptionKind::HoleClearance),
            "silk_clearance" => Some(ExceptionKind::SilkClearance),
            "courtyard_clearance" => Some(ExceptionKind::CourtyardClearance),
            _ => None,
        };
        if let Some(k) = exception {
            return Ok(DruConstraint::FootprintException(k));
        }
    }
    match kind {
        "text_height" | "text_thickness" => {
            let (min_nm, max_nm) = parse_min_max_dims(args, true, kind)?;
            let min_nm = min_nm.unwrap_or(0);
            Ok(if kind == "text_height" {
                DruConstraint::TextHeight { min_nm, max_nm }
            } else {
                DruConstraint::TextThickness { min_nm, max_nm }
            })
        }
        "silk_clearance" => {
            let (min_nm, _) = parse_min_max_dims(args, false, kind)?;
            Ok(DruConstraint::SilkClearance {
                min_nm: min_nm.unwrap(),
            })
        }
        "clearance" => {
            let (min_nm, _) = parse_min_max_dims(args, false, kind)?;
            Ok(DruConstraint::Clearance {
                min_nm: min_nm.unwrap(),
            })
        }
        "hole_clearance" => {
            let (min_nm, _) = parse_min_max_dims(args, false, kind)?;
            Ok(DruConstraint::HoleClearance {
                min_nm: min_nm.unwrap(),
            })
        }
        "hole_to_hole" => {
            let (min_nm, _) = parse_min_max_dims(args, false, kind)?;
            Ok(DruConstraint::HoleToHole {
                min_nm: min_nm.unwrap(),
            })
        }
        "edge_clearance" => {
            let (min_nm, _) = parse_min_max_dims(args, false, kind)?;
            Ok(DruConstraint::EdgeClearance {
                min_nm: min_nm.unwrap(),
            })
        }
        "annular_width" => {
            let (min_nm, _) = parse_min_max_dims(args, false, kind)?;
            Ok(DruConstraint::AnnularWidth {
                min_nm: min_nm.unwrap(),
            })
        }
        "track_width" => {
            let (min_nm, max_nm) = parse_min_max_dims(args, true, kind)?;
            Ok(DruConstraint::TrackWidth {
                min_nm: min_nm.unwrap_or(0),
                max_nm,
            })
        }
        "via_diameter" => {
            let (min_nm, max_nm) = parse_min_max_dims(args, true, kind)?;
            Ok(DruConstraint::ViaDiameter {
                min_nm: min_nm.unwrap_or(0),
                max_nm,
            })
        }
        "hole_size" => {
            let (min_nm, max_nm) = parse_min_max_dims(args, true, kind)?;
            Ok(DruConstraint::ViaDrill {
                min_nm: min_nm.unwrap_or(0),
                max_nm,
            })
        }
        "via_count" => {
            if args.len() != 1 {
                return Err(Failure::new(
                    Status::Unsupported,
                    "unsupported via_count arguments",
                ));
            }
            let Sexpr::List(pair) = &args[0] else {
                return Err(Failure::new(
                    Status::Unsupported,
                    "unsupported via_count argument",
                ));
            };
            if pair.len() != 2 || sexpr_str(&pair[0]) != Some("max") {
                return Err(Failure::new(
                    Status::Unsupported,
                    "via_count only supports (max N)",
                ));
            }
            let n_str = sexpr_str(&pair[1])
                .ok_or_else(|| Failure::new(Status::Invalid, "via_count max must be an integer"))?;
            let max: u32 = n_str.parse().map_err(|_| {
                Failure::new(
                    Status::Invalid,
                    "via_count max must be a nonnegative integer",
                )
            })?;
            Ok(DruConstraint::ViaCount { max })
        }
        "disallow" => {
            if args.is_empty() {
                return Err(Failure::new(
                    Status::Invalid,
                    "empty disallow constraint in .kicad_dru",
                ));
            }
            let mut track = false;
            let mut via = false;
            for a in args {
                match sexpr_str(a) {
                    Some("track") => track = true,
                    Some("via") => via = true,
                    _ => {
                        return Err(Failure::new(
                            Status::Unsupported,
                            "unsupported disallow target in .kicad_dru (only track and via are supported)",
                        ));
                    }
                }
            }
            Ok(DruConstraint::Disallow { track, via })
        }
        "diff_pair_gap" => {
            let (min_nm, max_nm) = parse_min_max_dims(args, true, kind)?;
            Ok(DruConstraint::DiffPairGap { min_nm, max_nm })
        }
        "diff_pair_uncoupled" => {
            let (min_nm, max_nm) = parse_min_max_dims(args, true, kind)?;
            let max_nm = max_nm.ok_or_else(|| {
                Failure::new(
                    Status::Unsupported,
                    ".kicad_dru diff_pair_uncoupled constraint missing max bound",
                )
            })?;
            Ok(DruConstraint::DiffPairUncoupled { min_nm, max_nm })
        }
        "length" => {
            let (min_nm, max_nm, min_as, max_as, _) =
                parse_length_or_delay_bounds(args, false, kind)?;
            Ok(DruConstraint::Length {
                min_nm,
                max_nm,
                min_as,
                max_as,
            })
        }
        "skew" => {
            let (min_nm, max_nm, min_as, max_as, within_diff_pairs) =
                parse_length_or_delay_bounds(args, true, kind)?;
            Ok(DruConstraint::Skew {
                min_nm,
                max_nm,
                min_as,
                max_as,
                within_diff_pairs,
            })
        }
        other => Err(Failure::new(
            Status::Unsupported,
            format!("unsupported .kicad_dru constraint '{other}'"),
        )),
    }
}

pub fn parse_kicad_dru(bytes: &[u8]) -> Result<Vec<DruRule>, Failure> {
    let text = std::str::from_utf8(bytes).map_err(|e| {
        Failure::new(
            Status::Invalid,
            format!(".kicad_dru is not valid UTF-8: {e}"),
        )
    })?;
    let forms = parse_sexprs(text)?;
    if forms.is_empty() {
        return Err(Failure::new(
            Status::Invalid,
            ".kicad_dru is empty (missing (version 1))",
        ));
    }
    let Sexpr::List(ver) = &forms[0] else {
        return Err(Failure::new(
            Status::Invalid,
            "expected (version 1) header in .kicad_dru",
        ));
    };
    if ver.len() != 2 || sexpr_str(&ver[0]) != Some("version") || sexpr_str(&ver[1]) != Some("1") {
        return Err(Failure::new(
            Status::Unsupported,
            ".kicad_dru requires (version 1) header",
        ));
    }

    // Diagnose independent blockers together. Never return a partial set of
    // accepted rules. Limit the report size separately from the rule checks.
    let mut refused = Vec::new();
    let mut total_refused = 0;
    let mut native_only = 0;
    let mut rules = Vec::new();
    for form in &forms[1..] {
        let Sexpr::List(items) = form else {
            return Err(Failure::new(
                Status::Invalid,
                "expected (rule ...) form in .kicad_dru",
            ));
        };
        if items.len() < 3 || sexpr_str(&items[0]) != Some("rule") {
            return Err(Failure::new(
                Status::Unsupported,
                "unsupported top-level form in .kicad_dru",
            ));
        }
        let name = sexpr_str(&items[1])
            .ok_or_else(|| Failure::new(Status::Invalid, ".kicad_dru rule missing name"))?
            .to_owned();
        match parse_dru_rule(items, &name) {
            Ok(group) => {
                if group.iter().all(|rule| rule.constraint.native_grade_only()) {
                    native_only += 1;
                }
                rules.extend(group);
            }
            Err(failure) if failure.status == Status::Unsupported => {
                total_refused += 1;
                if refused.len() < 16 {
                    let label: String = name.chars().take(96).collect();
                    let reason: String = failure.reason.chars().take(224).collect();
                    refused.push(format!("{label:?}: {reason}"));
                }
            }
            Err(failure) => return Err(failure),
        }
    }
    if total_refused != 0 {
        let total = forms.len() - 1;
        let routing = total - total_refused - native_only;
        return Err(Failure::new(
            Status::Unsupported,
            format!(
                "unsupported .kicad_dru rules ({total_refused} of {total}, {routing} routing, {native_only} native grade only): {}",
                refused.join("; ")
            ),
        ));
    }
    Ok(rules)
}

fn parse_dru_rule(items: &[Sexpr], name: &str) -> Result<Vec<DruRule>, Failure> {
    let mut rules = Vec::new();
    let mut layer = None;
    let mut condition: Option<DruExpr> = None;
    let mut constraints: Vec<DruConstraint> = Vec::new();
    let mut severity: Option<DruSeverity> = None;

    for clause in &items[2..] {
        let Sexpr::List(cl) = clause else {
            return Err(Failure::new(
                Status::Invalid,
                "malformed clause in .kicad_dru rule",
            ));
        };
        if cl.is_empty() {
            return Err(Failure::new(
                Status::Invalid,
                "empty clause in .kicad_dru rule",
            ));
        }
        match sexpr_str(&cl[0]) {
            Some("layer") => {
                if layer.is_some() || cl.len() != 2 {
                    return Err(Failure::new(
                        Status::Unsupported,
                        "invalid or duplicate layer clause in .kicad_dru",
                    ));
                }
                let l = sexpr_str(&cl[1]).ok_or_else(|| {
                    Failure::new(Status::Invalid, "expected layer string in .kicad_dru")
                })?;
                layer = Some(if matches!(&cl[1], Sexpr::Atom(_)) {
                    LayerSelector::NameOrGroup(l.to_owned())
                } else {
                    LayerSelector::pattern(l.to_owned())
                });
            }
            Some("condition") => {
                if condition.is_some() || cl.len() != 2 {
                    return Err(Failure::new(
                        Status::Unsupported,
                        "invalid or duplicate condition clause in .kicad_dru",
                    ));
                }
                let cond_str = sexpr_str(&cl[1]).ok_or_else(|| {
                    Failure::new(Status::Invalid, "expected condition string in .kicad_dru")
                })?;
                condition = Some(parse_dru_condition(cond_str)?);
            }
            Some("severity") => {
                if severity.is_some() || cl.len() != 2 {
                    return Err(Failure::new(
                        Status::Unsupported,
                        "invalid or duplicate severity clause in .kicad_dru",
                    ));
                }
                let sev = match sexpr_str(&cl[1]) {
                    Some("error") => DruSeverity::Error,
                    Some("warning") => DruSeverity::Warning,
                    Some("ignore") => DruSeverity::Ignore,
                    _ => {
                        return Err(Failure::new(
                            Status::Unsupported,
                            "unsupported severity in .kicad_dru",
                        ));
                    }
                };
                severity = Some(sev);
            }
            Some("constraint") => {
                let next = parse_dru_constraint(cl)?;
                if !constraints.is_empty()
                    && (matches!(next, DruConstraint::FootprintException(_))
                        || constraints
                            .iter()
                            .any(|c| matches!(c, DruConstraint::FootprintException(_))))
                {
                    return Err(Failure::new(
                        Status::Unsupported,
                        "a footprint exception must be the only constraint in its rule",
                    ));
                }
                if constraints.iter().any(|c| {
                    std::mem::discriminant(c) == std::mem::discriminant(&next)
                        || (!c.text_dimension() && !next.text_dimension())
                }) {
                    return Err(Failure::new(
                        Status::Unsupported,
                        "duplicate or multiple non-text constraints in .kicad_dru rule",
                    ));
                }
                constraints.push(next);
            }
            Some(other) => {
                return Err(Failure::new(
                    Status::Unsupported,
                    format!("unsupported clause '{other}' in .kicad_dru rule"),
                ));
            }
            None => {
                return Err(Failure::new(
                    Status::Invalid,
                    "malformed clause head in .kicad_dru",
                ));
            }
        }
    }
    if constraints.is_empty() {
        return Err(Failure::new(
            Status::Invalid,
            format!(".kicad_dru rule '{name}' missing constraint"),
        ));
    }
    for constraint in constraints {
        if !constraint.is_binary() && condition.as_ref().is_some_and(DruExpr::uses_b_or_ab) {
            return Err(Failure::new(
                Status::Unsupported,
                format!(".kicad_dru unary rule '{name}' cannot reference B or AB"),
            ));
        }
        let constraint = match constraint {
            DruConstraint::ViaDrill { min_nm, max_nm }
                if condition
                    .as_ref()
                    .is_some_and(|c| c.requires_type(Side::A, true, "Pad")) =>
            {
                DruConstraint::PadDrill { min_nm, max_nm }
            }
            other => other,
        };
        let rule = DruRule {
            name: name.to_owned(),
            layer: layer.clone(),
            condition: condition.clone(),
            constraint,
            severity: severity.unwrap_or(DruSeverity::Error),
        };
        rule.check_native_scope()?;
        rules.push(rule);
    }
    Ok(rules)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DruItemKind {
    Track,
    Via,
    Pad,
    ThroughHolePad,
    MechanicalPad,
    Hole,
    Graphic,
    Zone,
}

impl DruItemKind {
    pub(crate) fn pad(pad: &crate::model::Pad) -> Self {
        if pad.drill.is_some() {
            Self::ThroughHolePad
        } else {
            Self::Pad
        }
    }

    fn is_pad(self) -> bool {
        matches!(self, Self::Pad | Self::ThroughHolePad | Self::MechanicalPad)
    }

    fn as_kicad_str(self) -> &'static str {
        match self {
            Self::Track => "Track",
            Self::Via => "Via",
            Self::Pad | Self::ThroughHolePad | Self::MechanicalPad => "Pad",
            Self::Hole => "Hole",
            Self::Graphic => "Graphic",
            Self::Zone => "Zone",
        }
    }
}

pub struct DruItem<'a> {
    pub net_id: u32,
    pub net_name: &'a str,
    pub net_class: &'a str,
    pub class_members: &'a [String],
    pub kind: DruItemKind,
    pub layers: &'a [String],
}

// KiCad string comparisons match the left value against the right-hand pattern.
fn dru_string_eq(value: &str, pattern: &str) -> bool {
    if !pattern.contains(['*', '?']) {
        return value.eq_ignore_ascii_case(pattern)
            || ((!value.is_ascii() || !pattern.is_ascii())
                && value.to_lowercase() == pattern.to_lowercase());
    }
    wildcard_full_match(&pattern.to_lowercase(), &value.to_lowercase())
}

fn eval_value_eq(
    val_a: &DruValueExpr,
    val_b: &DruValueExpr,
    a: &DruItem<'_>,
    b: Option<&DruItem<'_>>,
) -> bool {
    let pick = |side: Side| -> Option<&DruItem<'_>> {
        match side {
            Side::A => Some(a),
            Side::B => b,
        }
    };
    match (val_a, val_b) {
        (DruValueExpr::StrLit(x), DruValueExpr::StrLit(y)) => dru_string_eq(x, y),
        (DruValueExpr::IntLit(x), DruValueExpr::IntLit(y)) => x == y,
        (DruValueExpr::Prop(s, DruProp::Layer), DruValueExpr::StrLit(l)) => {
            pick(*s).is_some_and(|it| it.layers.iter().any(|name| layer_pattern_matches(l, name)))
        }
        (DruValueExpr::StrLit(l), DruValueExpr::Prop(s, DruProp::Layer)) => {
            pick(*s).is_some_and(|it| it.layers.iter().any(|name| layer_pattern_matches(name, l)))
        }
        (DruValueExpr::Prop(s, DruProp::Layer), DruValueExpr::LayerNames(names))
        | (DruValueExpr::LayerNames(names), DruValueExpr::Prop(s, DruProp::Layer)) => {
            pick(*s).is_some_and(|it| it.layers.iter().any(|name| names.contains(name)))
        }
        (DruValueExpr::Prop(s1, DruProp::Layer), DruValueExpr::Prop(s2, DruProp::Layer)) => {
            match (pick(*s1), pick(*s2)) {
                (Some(i1), Some(i2)) => i1.layers.iter().any(|l| i2.layers.contains(l)),
                _ => false,
            }
        }
        (DruValueExpr::Prop(s, DruProp::Net), DruValueExpr::IntLit(n))
        | (DruValueExpr::IntLit(n), DruValueExpr::Prop(s, DruProp::Net)) => {
            pick(*s).is_some_and(|it| i64::from(it.net_id) == *n)
        }
        (DruValueExpr::Prop(s1, DruProp::Net), DruValueExpr::Prop(s2, DruProp::Net)) => {
            match (pick(*s1), pick(*s2)) {
                (Some(i1), Some(i2)) => i1.net_id == i2.net_id,
                _ => false,
            }
        }
        (DruValueExpr::Prop(s, p), DruValueExpr::StrLit(lit))
        | (DruValueExpr::StrLit(lit), DruValueExpr::Prop(s, p)) => {
            let Some(it) = pick(*s) else { return false };
            let matches = |value: &str| {
                if matches!(val_b, DruValueExpr::StrLit(_)) {
                    dru_string_eq(value, lit)
                } else {
                    dru_string_eq(lit, value)
                }
            };
            match p {
                DruProp::NetClass => std::iter::once(it.net_class)
                    .chain(it.class_members.iter().map(String::as_str))
                    .any(matches),
                DruProp::NetName | DruProp::Net => matches(it.net_name),
                DruProp::Type => matches(it.kind.as_kicad_str()),
                DruProp::PadType => match it.kind {
                    DruItemKind::ThroughHolePad => matches("Through-hole"),
                    DruItemKind::MechanicalPad => matches("NPTH, mechanical"),
                    _ => false,
                },
                DruProp::FabricationProperty | DruProp::Reference => false, // native checks only
                DruProp::Layer => unreachable!(),
            }
        }
        (DruValueExpr::Prop(s1, p1), DruValueExpr::Prop(s2, p2)) if p1 == p2 => {
            match (pick(*s1), pick(*s2)) {
                (Some(i1), Some(i2)) => match p1 {
                    DruProp::NetClass => {
                        i1.net_class == i2.net_class && i1.class_members == i2.class_members
                    }
                    DruProp::NetName => dru_string_eq(i1.net_name, i2.net_name),
                    DruProp::Type => i1.kind.as_kicad_str() == i2.kind.as_kicad_str(),
                    DruProp::PadType | DruProp::FabricationProperty | DruProp::Reference => false,
                    DruProp::Net | DruProp::Layer => unreachable!(),
                },
                _ => false,
            }
        }
        _ => false,
    }
}

fn eval_dru_expr(expr: &DruExpr, a: &DruItem<'_>, b: Option<&DruItem<'_>>) -> bool {
    eval_dru_expr_for_context(expr, a, b, None, None)
}

pub fn eval_dru_expr_for_context(
    expr: &DruExpr,
    a: &DruItem<'_>,
    b: Option<&DruItem<'_>>,
    in_diff_pair_stem: Option<&str>,
    fromto_tokens: Option<&[String]>,
) -> bool {
    match expr {
        DruExpr::BoolLit(v) => *v,
        DruExpr::Not(x) => !eval_dru_expr_for_context(x, a, b, in_diff_pair_stem, fromto_tokens),
        DruExpr::And(x, y) => {
            eval_dru_expr_for_context(x, a, b, in_diff_pair_stem, fromto_tokens)
                && eval_dru_expr_for_context(y, a, b, in_diff_pair_stem, fromto_tokens)
        }
        DruExpr::Or(x, y) => {
            eval_dru_expr_for_context(x, a, b, in_diff_pair_stem, fromto_tokens)
                || eval_dru_expr_for_context(y, a, b, in_diff_pair_stem, fromto_tokens)
        }
        DruExpr::Eq(l, r) | DruExpr::Ne(l, r) => {
            // Undefined properties make both comparison operators false.
            // Boolean ! still negates the comparison.
            let undefined = [l, r].iter().any(|v| match v {
                DruValueExpr::Prop(_, DruProp::FabricationProperty | DruProp::Reference) => true,
                DruValueExpr::Prop(Side::A, DruProp::PadType) => !a.kind.is_pad(),
                DruValueExpr::Prop(Side::B, DruProp::PadType) => b.is_none_or(|i| !i.kind.is_pad()),
                DruValueExpr::Prop(Side::A, DruProp::Layer) => a.kind == DruItemKind::Via,
                DruValueExpr::Prop(Side::B, DruProp::Layer) => {
                    b.is_some_and(|i| i.kind == DruItemKind::Via)
                }
                _ => false,
            });
            !undefined && (eval_value_eq(l, r, a, b) == matches!(expr, DruExpr::Eq(_, _)))
        }
        DruExpr::MemberOfFootprint { .. } => false, // never evaluated for routing
        DruExpr::SameNet => b.is_some_and(|ib| a.net_id == ib.net_id),
        DruExpr::IsPlated { side } => {
            let item = match side {
                Side::A => Some(a),
                Side::B => b,
            };
            item.is_some_and(|it| matches!(it.kind, DruItemKind::Via | DruItemKind::ThroughHolePad))
        }
        DruExpr::ExistsOnLayer { side, layer } => {
            let it = match side {
                Side::A => Some(a),
                Side::B => b,
            };
            it.is_some_and(|item| item.layers.iter().any(|l| layer.matches(l)))
        }
        DruExpr::HasNetClass { side, class_name } => {
            let it = match side {
                Side::A => Some(a),
                Side::B => b,
            };
            it.is_some_and(|item| {
                item.class_members.iter().any(|member| {
                    if class_name.contains(['*', '?']) {
                        wildcard_full_match(class_name, member)
                    } else {
                        member == class_name
                    }
                })
            })
        }
        DruExpr::InDiffPair { side, pattern } => {
            if *side != Side::A {
                return false;
            }
            let Some(stem) = in_diff_pair_stem else {
                return false;
            };
            wildcard_full_match(pattern, stem)
                || stem
                    .strip_suffix('_')
                    .is_some_and(|s| wildcard_full_match(pattern, s))
        }
        DruExpr::FromTo {
            side,
            a: ft_a,
            b: ft_b,
        } => {
            if *side != Side::A {
                return false;
            }
            let Some(tokens) = fromto_tokens else {
                return false;
            };
            ft_a != ft_b && tokens.iter().any(|t| t == ft_a) && tokens.iter().any(|t| t == ft_b)
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NetResolvedRules {
    pub net_id: u32,
    pub net_name: String,
    pub class_name: String,
    pub class_members: Vec<String>,
    pub width_nm: i64,
    pub clearance_nm: i64,
    pub via_diameter_nm: i64,
    pub via_drill_nm: i64,
    pub microvia_diameter_nm: i64,
    pub microvia_drill_nm: i64,
    pub edge_clearance_nm: i64,
    pub hole_clearance_nm: i64,
    pub hole_to_hole_nm: i64,
    pub annular_width_nm: i64,
    pub max_via_count: Option<u32>,
    #[serde(default)]
    pub diff_pair_width_nm: i64,
    #[serde(default)]
    pub diff_pair_gap_nm: i64,
    #[serde(default)]
    pub diff_pair_via_gap_nm: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tuning_profile: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EffectiveRules {
    pub minimums: BoardMinimums,
    pub net_rules: BTreeMap<u32, NetResolvedRules>,
    pub dru_rules: Vec<DruRule>,
    pub allow_blind_buried_vias: bool,
    pub allow_microvias: bool,
    pub via_cost: u64,
    pub max_pair_clearance_nm: i64,
    pub max_hole_clearance_nm: i64,
    pub max_hole_to_hole_nm: i64,
    pub max_edge_clearance_nm: i64,
    pub max_track_width_nm: i64,
    pub max_via_diameter_nm: i64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tuning_profiles: Vec<TuningProfile>,
    #[serde(default)]
    pub use_height_for_length_calcs: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub board_thickness_nm: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outer_solder_mask_thickness_nm: Option<i64>,
}

impl EffectiveRules {
    pub fn from_uniform_rules(rules: Rules, nets: &[Net]) -> Self {
        let mut net_rules = BTreeMap::new();
        let make_net = |id: u32, name: String| NetResolvedRules {
            net_id: id,
            net_name: name,
            class_name: "Default".to_owned(),
            class_members: vec!["Default".to_owned()],
            width_nm: rules.width_nm,
            clearance_nm: rules.clearance_nm,
            via_diameter_nm: (rules.width_nm * 2).max(600_000),
            via_drill_nm: rules.width_nm.max(300_000),
            microvia_diameter_nm: 300_000,
            microvia_drill_nm: 150_000,
            edge_clearance_nm: rules.edge_clearance_nm,
            hole_clearance_nm: rules.hole_clearance_nm,
            hole_to_hole_nm: 0,
            annular_width_nm: 0,
            max_via_count: None,
            diff_pair_width_nm: 0,
            diff_pair_gap_nm: 0,
            diff_pair_via_gap_nm: 0,
            tuning_profile: None,
        };
        net_rules.insert(0, make_net(0, String::new()));
        for n in nets {
            net_rules.insert(n.id, make_net(n.id, n.name.clone()));
        }
        Self {
            minimums: BoardMinimums::default(),
            net_rules,
            dru_rules: Vec::new(),
            allow_blind_buried_vias: false,
            allow_microvias: false,
            via_cost: 1,
            max_pair_clearance_nm: rules.clearance_nm,
            max_hole_clearance_nm: rules
                .hole_clearance_nm
                .max(rules.same_net_hole_clearance_nm),
            max_hole_to_hole_nm: 0,
            max_edge_clearance_nm: rules.edge_clearance_nm,
            max_track_width_nm: rules.width_nm,
            max_via_diameter_nm: (rules.width_nm * 2).max(600_000),
            tuning_profiles: Vec::new(),
            use_height_for_length_calcs: false,
            board_thickness_nm: None,
            outer_solder_mask_thickness_nm: None,
        }
    }

    pub fn validate(&self) -> Result<(), Failure> {
        if !self.net_rules.contains_key(&0) {
            return Err(Failure::new(
                Status::Invalid,
                "effective_rules must contain net 0 fallback",
            ));
        }
        if self
            .board_thickness_nm
            .is_some_and(|bt| !(1..=2 * MAX_NM).contains(&bt))
        {
            return Err(Failure::new(
                Status::Invalid,
                "effective_rules board_thickness_nm must be in 1..=200000000 nm",
            ));
        }
        if self
            .outer_solder_mask_thickness_nm
            .is_some_and(|m| !(0..=2 * MAX_NM).contains(&m))
        {
            return Err(Failure::new(
                Status::Invalid,
                "effective_rules outer_solder_mask_thickness_nm must be in 0..=200000000 nm",
            ));
        }
        if let (Some(bt), Some(mask)) =
            (self.board_thickness_nm, self.outer_solder_mask_thickness_nm)
        {
            if mask > bt {
                return Err(Failure::new(
                    Status::Invalid,
                    "effective_rules outer_solder_mask_thickness_nm exceeds board_thickness_nm",
                ));
            }
        }
        let m = &self.minimums;
        if [
            m.min_track_width_nm,
            m.min_clearance_nm,
            m.min_edge_clearance_nm,
            m.min_via_diameter_nm,
            m.min_via_annular_width_nm,
            m.min_through_hole_diameter_nm,
            m.min_hole_clearance_nm,
            m.min_hole_to_hole_nm,
            m.min_microvia_diameter_nm,
            m.min_microvia_drill_nm,
            m.solder_mask_expansion_nm,
            m.solder_mask_min_width_nm,
            m.solder_mask_to_copper_clearance_nm,
            self.max_pair_clearance_nm,
            self.max_hole_clearance_nm,
            self.max_hole_to_hole_nm,
            self.max_edge_clearance_nm,
            self.max_track_width_nm,
            self.max_via_diameter_nm,
        ]
        .iter()
        .any(|&v| !(0..=2 * MAX_NM).contains(&v))
        {
            return Err(Failure::new(
                Status::Invalid,
                "effective_rules minimums and maximums must be in 0..=200000000 nm",
            ));
        }
        let mut req_pair_clearance_nm = m.min_clearance_nm;
        let mut req_hole_clearance_nm = if m.hole_clearance_active {
            m.min_hole_clearance_nm
        } else {
            0
        };
        let mut req_hole_to_hole_nm = if m.hole_to_hole_active {
            m.min_hole_to_hole_nm
        } else {
            0
        };
        let mut req_edge_clearance_nm = m.min_edge_clearance_nm;
        let mut req_track_width_nm = m.min_track_width_nm;
        let mut req_via_diameter_nm = m.min_via_diameter_nm;
        let mut max_via_drill_nm = m.min_through_hole_diameter_nm;
        let mut max_via_annular_nm = m.min_via_annular_width_nm;
        if self.allow_microvias {
            req_via_diameter_nm = req_via_diameter_nm.max(m.min_microvia_diameter_nm);
            max_via_drill_nm = max_via_drill_nm.max(m.min_microvia_drill_nm);
        }

        for (&id, nr) in &self.net_rules {
            if nr.net_id != id
                || !(1..=MAX_NM).contains(&nr.width_nm)
                || !(1..=2 * MAX_NM).contains(&nr.via_drill_nm)
                || !(nr.via_drill_nm + 1..=2 * MAX_NM).contains(&nr.via_diameter_nm)
            {
                return Err(Failure::new(
                    Status::Invalid,
                    "effective_rules net entry has invalid id, track width, or via dimensions",
                ));
            }
            if self.allow_microvias
                && (!(1..=2 * MAX_NM).contains(&nr.microvia_drill_nm)
                    || !(nr.microvia_drill_nm + 1..=2 * MAX_NM).contains(&nr.microvia_diameter_nm))
            {
                return Err(Failure::new(
                    Status::Invalid,
                    "effective_rules net entry has invalid microvia dimensions",
                ));
            }
            if [
                nr.clearance_nm,
                nr.microvia_diameter_nm,
                nr.microvia_drill_nm,
                nr.edge_clearance_nm,
                nr.hole_clearance_nm,
                nr.hole_to_hole_nm,
                nr.annular_width_nm,
                nr.diff_pair_width_nm,
                nr.diff_pair_gap_nm,
                nr.diff_pair_via_gap_nm,
            ]
            .iter()
            .any(|&v| !(0..=2 * MAX_NM).contains(&v))
            {
                return Err(Failure::new(
                    Status::Invalid,
                    "effective_rules net entry values must be in 0..=200000000 nm",
                ));
            }
            req_pair_clearance_nm = req_pair_clearance_nm.max(nr.clearance_nm);
            req_hole_clearance_nm = req_hole_clearance_nm.max(nr.hole_clearance_nm);
            req_hole_to_hole_nm = req_hole_to_hole_nm.max(nr.hole_to_hole_nm);
            req_edge_clearance_nm = req_edge_clearance_nm.max(nr.edge_clearance_nm);
            req_track_width_nm = req_track_width_nm.max(nr.width_nm);
            req_via_diameter_nm = req_via_diameter_nm.max(nr.via_diameter_nm);
            max_via_drill_nm = max_via_drill_nm.max(nr.via_drill_nm);
            max_via_annular_nm = max_via_annular_nm.max(nr.annular_width_nm);
            if self.allow_microvias {
                req_via_diameter_nm = req_via_diameter_nm.max(nr.microvia_diameter_nm);
                max_via_drill_nm = max_via_drill_nm.max(nr.microvia_drill_nm);
            }
        }
        for rule in &self.dru_rules {
            rule.check_native_scope()?;
            if let Some(condition) = &rule.condition {
                condition.check_pad_types()?;
            }
            let valid_dim = |v: i64| (0..=2 * MAX_NM).contains(&v);
            match rule.constraint {
                DruConstraint::Clearance { min_nm }
                | DruConstraint::SilkClearance { min_nm }
                | DruConstraint::HoleClearance { min_nm }
                | DruConstraint::HoleToHole { min_nm }
                | DruConstraint::EdgeClearance { min_nm }
                | DruConstraint::AnnularWidth { min_nm } => {
                    if !valid_dim(min_nm) {
                        return Err(Failure::new(
                            Status::Invalid,
                            "effective_rules dru_rules constraint dimension out of bounds",
                        ));
                    }
                }
                DruConstraint::TrackWidth { min_nm, max_nm }
                | DruConstraint::TextHeight { min_nm, max_nm }
                | DruConstraint::TextThickness { min_nm, max_nm }
                | DruConstraint::PadDrill { min_nm, max_nm }
                | DruConstraint::ViaDiameter { min_nm, max_nm }
                | DruConstraint::ViaDrill { min_nm, max_nm } => {
                    if !valid_dim(min_nm) || max_nm.is_some_and(|mx| !valid_dim(mx) || min_nm > mx)
                    {
                        return Err(Failure::new(
                            Status::Invalid,
                            "effective_rules dru_rules min/max constraint bounds are invalid",
                        ));
                    }
                }
                DruConstraint::ViaCount { .. }
                | DruConstraint::Disallow { .. }
                | DruConstraint::FootprintException(_) => {}
                DruConstraint::DiffPairGap { min_nm, max_nm } => {
                    if min_nm.is_some_and(|v| !valid_dim(v))
                        || max_nm.is_some_and(|v| !valid_dim(v))
                        || min_nm.zip(max_nm).is_some_and(|(lo, hi)| lo > hi)
                    {
                        return Err(Failure::new(
                            Status::Invalid,
                            "effective_rules dru_rules diff_pair_gap bounds are invalid",
                        ));
                    }
                }
                DruConstraint::DiffPairUncoupled { min_nm, max_nm } => {
                    if min_nm.is_some_and(|v| !valid_dim(v))
                        || !valid_dim(max_nm)
                        || min_nm.is_some_and(|lo| lo > max_nm)
                    {
                        return Err(Failure::new(
                            Status::Invalid,
                            "effective_rules dru_rules diff_pair_uncoupled bounds are invalid",
                        ));
                    }
                }
                DruConstraint::Length {
                    min_nm,
                    max_nm,
                    min_as,
                    max_as,
                }
                | DruConstraint::Skew {
                    min_nm,
                    max_nm,
                    min_as,
                    max_as,
                    ..
                } => {
                    if min_nm.is_some_and(|v| !valid_dim(v))
                        || max_nm.is_some_and(|v| !valid_dim(v))
                        || min_nm.zip(max_nm).is_some_and(|(lo, hi)| lo > hi)
                        || min_as.is_some_and(|v| v < 0)
                        || max_as.is_some_and(|v| v < 0)
                        || min_as.zip(max_as).is_some_and(|(lo, hi)| lo > hi)
                    {
                        return Err(Failure::new(
                            Status::Invalid,
                            "effective_rules dru_rules length/skew bounds are invalid",
                        ));
                    }
                }
            }
            if rule.severity == DruSeverity::Ignore || rule.constraint.native_grade_only() {
                continue;
            }
            match rule.constraint {
                DruConstraint::Clearance { min_nm } => {
                    req_pair_clearance_nm = req_pair_clearance_nm.max(min_nm);
                }
                DruConstraint::HoleClearance { min_nm } => {
                    req_hole_clearance_nm = req_hole_clearance_nm.max(min_nm);
                }
                DruConstraint::HoleToHole { min_nm } => {
                    req_hole_to_hole_nm = req_hole_to_hole_nm.max(min_nm);
                }
                DruConstraint::EdgeClearance { min_nm } => {
                    req_edge_clearance_nm = req_edge_clearance_nm.max(min_nm);
                }
                DruConstraint::TrackWidth { min_nm, .. } => {
                    req_track_width_nm = req_track_width_nm.max(min_nm);
                }
                DruConstraint::ViaDiameter { min_nm, .. } => {
                    req_via_diameter_nm = req_via_diameter_nm.max(min_nm);
                }
                DruConstraint::ViaDrill { min_nm, .. } => {
                    max_via_drill_nm = max_via_drill_nm.max(min_nm);
                }
                DruConstraint::AnnularWidth { min_nm } => {
                    max_via_annular_nm = max_via_annular_nm.max(min_nm);
                }
                DruConstraint::ViaCount { .. }
                | DruConstraint::FootprintException(_)
                | DruConstraint::TextHeight { .. }
                | DruConstraint::TextThickness { .. }
                | DruConstraint::PadDrill { .. }
                | DruConstraint::SilkClearance { .. }
                | DruConstraint::Disallow { .. }
                | DruConstraint::DiffPairGap { .. }
                | DruConstraint::DiffPairUncoupled { .. }
                | DruConstraint::Length { .. }
                | DruConstraint::Skew { .. } => {}
            }
        }
        let req_via_diameter_i128 = i128::from(req_via_diameter_nm)
            .max(i128::from(max_via_drill_nm) + 2 * i128::from(max_via_annular_nm));
        if self.max_pair_clearance_nm < req_pair_clearance_nm {
            return Err(Failure::new(
                Status::Invalid,
                "effective_rules max_pair_clearance_nm understates minimums/net_rules/dru_rules",
            ));
        }
        if self.max_hole_clearance_nm < req_hole_clearance_nm {
            return Err(Failure::new(
                Status::Invalid,
                "effective_rules max_hole_clearance_nm understates minimums/net_rules/dru_rules",
            ));
        }
        if self.max_hole_to_hole_nm < req_hole_to_hole_nm {
            return Err(Failure::new(
                Status::Invalid,
                "effective_rules max_hole_to_hole_nm understates minimums/net_rules/dru_rules",
            ));
        }
        if self.max_edge_clearance_nm < req_edge_clearance_nm {
            return Err(Failure::new(
                Status::Invalid,
                "effective_rules max_edge_clearance_nm understates minimums/net_rules/dru_rules",
            ));
        }
        if self.max_track_width_nm < req_track_width_nm {
            return Err(Failure::new(
                Status::Invalid,
                "effective_rules max_track_width_nm understates minimums/net_rules/dru_rules",
            ));
        }
        if i128::from(self.max_via_diameter_nm) < req_via_diameter_i128 {
            return Err(Failure::new(
                Status::Invalid,
                "effective_rules max_via_diameter_nm understates minimums/net_rules/dru_rules",
            ));
        }
        Ok(())
    }

    pub fn net(&self, net_id: u32) -> &NetResolvedRules {
        self.net_rules
            .get(&net_id)
            .or_else(|| self.net_rules.get(&0))
            .expect("net 0 fallback exists")
    }

    pub fn track_width_for(&self, net_id: u32, layer: &str) -> Result<i64, Failure> {
        let nr = self.net(net_id);
        if self.dru_rules.is_empty() && (1..=MAX_NM).contains(&nr.width_nm) {
            return Ok(nr.width_nm);
        }
        let mut width = nr.width_nm;
        let mut max_cap: Option<i64> = None;
        let layer_owned = layer.to_owned();
        let item = DruItem {
            net_id: nr.net_id,
            net_name: &nr.net_name,
            net_class: &nr.class_name,
            class_members: &nr.class_members,
            kind: DruItemKind::Track,
            layers: std::slice::from_ref(&layer_owned),
        };
        for rule in &self.dru_rules {
            if rule.severity == DruSeverity::Ignore || rule.constraint.native_grade_only() {
                continue;
            }
            if let Some(l) = &rule.layer {
                if !l.matches(layer) {
                    continue;
                }
            }
            if let Some(cond) = &rule.condition {
                if !eval_dru_expr(cond, &item, None) {
                    continue;
                }
            }
            if let DruConstraint::TrackWidth { min_nm, max_nm } = rule.constraint {
                width = width.max(min_nm);
                if let Some(mx) = max_nm {
                    max_cap = Some(max_cap.map_or(mx, |c| c.min(mx)));
                }
            }
        }
        if let Some(mx) = max_cap {
            if width > mx {
                return Err(Failure::new(
                    Status::Unroutable,
                    format!(
                        "net {} track_width {width} nm exceeds .kicad_dru max {mx} nm",
                        nr.net_name
                    ),
                ));
            }
        }
        if !(1..=MAX_NM).contains(&width) {
            return Err(Failure::new(
                Status::Unroutable,
                format!(
                    "net {} track_width {width} nm is outside supported track width bounds",
                    nr.net_name
                ),
            ));
        }
        Ok(width)
    }

    pub(crate) fn whole_net_length_limit(&self, net: u32) -> Option<(&str, i64)> {
        let item = self.make_item(net, DruItemKind::Track, &[]);
        // Later applicable KiCad rules replace earlier rules of the same kind.
        for rule in self.dru_rules.iter().rev() {
            if let DruConstraint::Length { max_nm, .. } = rule.constraint {
                // An ignored item-specific rule cannot cancel a whole-net bound.
                if rule.layer.is_none()
                    && rule
                        .condition
                        .as_ref()
                        .is_none_or(|c| c.selects_whole_nets() && eval_dru_expr(c, &item, None))
                {
                    return max_nm
                        .filter(|_| rule.severity != DruSeverity::Ignore)
                        .map(|max| (rule.name.as_str(), max));
                }
            }
        }
        None
    }

    fn make_item<'a>(
        &'a self,
        net_id: u32,
        kind: DruItemKind,
        layers: &'a [String],
    ) -> DruItem<'a> {
        let nr = self.net(net_id);
        // Both native exporters store non-plated mechanical pads as
        // unnetted holes. Other standalone drills have no pad attribute.
        let kind = if kind == DruItemKind::Hole && net_id == 0 {
            DruItemKind::MechanicalPad
        } else {
            kind
        };
        DruItem {
            net_id: nr.net_id,
            net_name: &nr.net_name,
            net_class: &nr.class_name,
            class_members: &nr.class_members,
            kind,
            layers,
        }
    }

    pub fn pair_clearance(
        &self,
        net_a: u32,
        kind_a: DruItemKind,
        net_b: u32,
        kind_b: DruItemKind,
        layer: &str,
        local_clearance_nm: Option<i64>,
    ) -> i64 {
        self.pair_clearance_on_layer(
            (net_a, kind_a, &[]),
            (net_b, kind_b, &[]),
            layer,
            local_clearance_nm,
        )
    }

    /// The comparison layer filters the rule. existsOnLayer uses each item's
    /// physical span, which can also include layers away from the encounter.
    pub fn pair_clearance_on_layer(
        &self,
        (net_a, kind_a, span_a): (u32, DruItemKind, &[String]),
        (net_b, kind_b, span_b): (u32, DruItemKind, &[String]),
        layer: &str,
        local_clearance_nm: Option<i64>,
    ) -> i64 {
        let na = self.net(net_a);
        let nb = self.net(net_b);
        let mut clr = na
            .clearance_nm
            .max(nb.clearance_nm)
            .max(self.minimums.min_clearance_nm);
        if let Some(lc) = local_clearance_nm {
            clr = clr.max(lc);
        }
        if !self.dru_rules.is_empty() {
            let layers = [layer.to_owned()];
            let ia = self.make_item(
                net_a,
                kind_a,
                if span_a.is_empty() { &layers } else { span_a },
            );
            let ib = self.make_item(
                net_b,
                kind_b,
                if span_b.is_empty() { &layers } else { span_b },
            );
            for rule in &self.dru_rules {
                if rule.severity == DruSeverity::Ignore || rule.constraint.native_grade_only() {
                    continue;
                }
                let DruConstraint::Clearance { min_nm } = rule.constraint else {
                    continue;
                };
                if let Some(l) = &rule.layer {
                    if !l.matches(layer) {
                        continue;
                    }
                }
                let matched = match &rule.condition {
                    None => true,
                    Some(cond) => {
                        // Legacy callers may supply just the encounter layer for a via.
                        // A missing span must never drop a possibly applicable clearance.
                        let unknown_via = (kind_a == DruItemKind::Via && span_a.is_empty())
                            || (kind_b == DruItemKind::Via && span_b.is_empty());
                        (unknown_via && cond.tests_span())
                            || eval_dru_expr(cond, &ia, Some(&ib))
                            || eval_dru_expr(cond, &ib, Some(&ia))
                    }
                };
                if matched {
                    clr = clr.max(min_nm);
                }
            }
        }
        clr
    }

    pub fn pair_hole_clearance(
        &self,
        net_a: u32,
        kind_a: DruItemKind,
        layers_a: &[String],
        net_b: u32,
        kind_b: DruItemKind,
        layers_b: &[String],
    ) -> i64 {
        let na = self.net(net_a);
        let nb = self.net(net_b);
        let mut clr = na.hole_clearance_nm.max(nb.hole_clearance_nm);
        if !self.dru_rules.is_empty() {
            let ia = self.make_item(net_a, kind_a, layers_a);
            let ib = self.make_item(net_b, kind_b, layers_b);
            for rule in &self.dru_rules {
                if rule.severity == DruSeverity::Ignore || rule.constraint.native_grade_only() {
                    continue;
                }
                let DruConstraint::HoleClearance { min_nm } = rule.constraint else {
                    continue;
                };
                if let Some(l) = &rule.layer {
                    let overlap = layers_a
                        .iter()
                        .any(|la| layers_b.contains(la) && l.matches(la));
                    if !overlap {
                        continue;
                    }
                }
                let matched = match &rule.condition {
                    None => true,
                    Some(cond) => {
                        eval_dru_expr(cond, &ia, Some(&ib)) || eval_dru_expr(cond, &ib, Some(&ia))
                    }
                };
                if matched {
                    clr = clr.max(min_nm);
                }
            }
        }
        clr
    }

    pub fn pair_hole_to_hole(
        &self,
        net_a: u32,
        kind_a: DruItemKind,
        layers_a: &[String],
        net_b: u32,
        kind_b: DruItemKind,
        layers_b: &[String],
    ) -> i64 {
        let na = self.net(net_a);
        let nb = self.net(net_b);
        let mut clr = na.hole_to_hole_nm.max(nb.hole_to_hole_nm);
        if !self.dru_rules.is_empty() {
            let ia = self.make_item(net_a, kind_a, layers_a);
            let ib = self.make_item(net_b, kind_b, layers_b);
            for rule in &self.dru_rules {
                if rule.severity == DruSeverity::Ignore || rule.constraint.native_grade_only() {
                    continue;
                }
                let DruConstraint::HoleToHole { min_nm } = rule.constraint else {
                    continue;
                };
                if let Some(l) = &rule.layer {
                    let overlap = layers_a
                        .iter()
                        .any(|la| layers_b.contains(la) && l.matches(la));
                    if !overlap {
                        continue;
                    }
                }
                let matched = match &rule.condition {
                    None => true,
                    Some(cond) => {
                        eval_dru_expr(cond, &ia, Some(&ib)) || eval_dru_expr(cond, &ib, Some(&ia))
                    }
                };
                if matched {
                    clr = clr.max(min_nm);
                }
            }
        }
        clr
    }
}

impl EffectiveRules {
    pub fn edge_clearance_for(&self, net_id: u32, kind: DruItemKind, layers: &[String]) -> i64 {
        let nr = self.net(net_id);
        let mut clr = nr.edge_clearance_nm;
        if !self.dru_rules.is_empty() {
            let item = self.make_item(net_id, kind, layers);
            for rule in &self.dru_rules {
                if rule.severity == DruSeverity::Ignore || rule.constraint.native_grade_only() {
                    continue;
                }
                let DruConstraint::EdgeClearance { min_nm } = rule.constraint else {
                    continue;
                };
                if let Some(l) = &rule.layer {
                    if !layers.iter().any(|il| l.matches(il)) {
                        continue;
                    }
                }
                if rule
                    .condition
                    .as_ref()
                    .is_none_or(|c| eval_dru_expr(c, &item, None))
                {
                    clr = clr.max(min_nm);
                }
            }
        }
        clr
    }

    pub fn via_dims_for(
        &self,
        net_id: u32,
        is_micro: bool,
        span_layers: &[String],
    ) -> Result<(i64, i64), Failure> {
        let nr = self.net(net_id);
        let (mut diam, mut drill) = if is_micro {
            (nr.microvia_diameter_nm, nr.microvia_drill_nm)
        } else {
            (nr.via_diameter_nm, nr.via_drill_nm)
        };
        let mut annular = nr
            .annular_width_nm
            .max(self.minimums.min_via_annular_width_nm);
        let mut max_diam: Option<i64> = None;
        let mut max_drill: Option<i64> = None;

        if !self.dru_rules.is_empty() {
            let item = self.make_item(net_id, DruItemKind::Via, span_layers);
            for rule in &self.dru_rules {
                if rule.severity == DruSeverity::Ignore || rule.constraint.native_grade_only() {
                    continue;
                }
                if let Some(l) = &rule.layer {
                    // Native tests uniform via width and annulus on the one
                    // padstack geometry entry, ALL_LAYERS (F.Cu), for every via type.
                    let matches = match rule.constraint {
                        DruConstraint::ViaDiameter { .. } | DruConstraint::AnnularWidth { .. } => {
                            l.matches("F.Cu")
                        }
                        _ => span_layers.iter().any(|il| l.matches(il)),
                    };
                    if !matches {
                        continue;
                    }
                }
                if !rule
                    .condition
                    .as_ref()
                    .is_none_or(|c| eval_dru_expr(c, &item, None))
                {
                    continue;
                }
                match rule.constraint {
                    DruConstraint::ViaDiameter { min_nm, max_nm } => {
                        diam = diam.max(min_nm);
                        if let Some(mx) = max_nm {
                            max_diam = Some(max_diam.map_or(mx, |c| c.min(mx)));
                        }
                    }
                    DruConstraint::ViaDrill { min_nm, max_nm } => {
                        drill = drill.max(min_nm);
                        if let Some(mx) = max_nm {
                            max_drill = Some(max_drill.map_or(mx, |c| c.min(mx)));
                        }
                    }
                    DruConstraint::AnnularWidth { min_nm } => {
                        annular = annular.max(min_nm);
                    }
                    _ => {}
                }
            }
        }
        let diam_i128 = i128::from(diam).max(i128::from(drill) + 2 * i128::from(annular));
        if !(1..=2 * MAX_NM).contains(&drill)
            || diam_i128 <= i128::from(drill)
            || diam_i128 > i128::from(2 * MAX_NM)
        {
            return Err(Failure::new(
                Status::Unroutable,
                format!(
                    "net {} via dimensions ({diam_i128} nm / {drill} nm) violate valid via invariants",
                    nr.net_name
                ),
            ));
        }
        let diam = diam_i128 as i64;
        if let Some(mx) = max_drill {
            if drill > mx {
                return Err(Failure::new(
                    Status::Unroutable,
                    format!(
                        "net {} via drill {drill} nm exceeds .kicad_dru max {mx} nm",
                        nr.net_name
                    ),
                ));
            }
        }
        if let Some(mx) = max_diam {
            if diam > mx {
                return Err(Failure::new(
                    Status::Unroutable,
                    format!(
                        "net {} via diameter {diam} nm exceeds .kicad_dru max {mx} nm",
                        nr.net_name
                    ),
                ));
            }
        }
        Ok((diam, drill))
    }

    pub fn disallow_track_on(&self, net_id: u32, layer: &str) -> bool {
        if self.dru_rules.is_empty() {
            return false;
        }
        let layers = [layer.to_owned()];
        let item = self.make_item(net_id, DruItemKind::Track, &layers);
        for rule in &self.dru_rules {
            if rule.severity == DruSeverity::Ignore || rule.constraint.native_grade_only() {
                continue;
            }
            let DruConstraint::Disallow { track: true, .. } = rule.constraint else {
                continue;
            };
            if let Some(l) = &rule.layer {
                if !l.matches(layer) {
                    continue;
                }
            }
            if rule
                .condition
                .as_ref()
                .is_none_or(|c| eval_dru_expr(c, &item, None))
            {
                return true;
            }
        }
        false
    }

    pub fn disallow_via_on(&self, net_id: u32, span_layers: &[String]) -> bool {
        if self.dru_rules.is_empty() {
            return false;
        }
        let item = self.make_item(net_id, DruItemKind::Via, span_layers);
        for rule in &self.dru_rules {
            if rule.severity == DruSeverity::Ignore || rule.constraint.native_grade_only() {
                continue;
            }
            let DruConstraint::Disallow { via: true, .. } = rule.constraint else {
                continue;
            };
            if let Some(l) = &rule.layer {
                if !span_layers.iter().any(|il| l.matches(il)) {
                    continue;
                }
            }
            if rule
                .condition
                .as_ref()
                .is_none_or(|c| eval_dru_expr(c, &item, None))
            {
                return true;
            }
        }
        false
    }
}

fn merge_minimums(bds: Option<&BoardDesignSettings>, pro: Option<&ProjectRules>) -> BoardMinimums {
    let mut m = pro.map_or_else(BoardMinimums::default, |p| p.minimums.clone());
    if let Some(b) = bds {
        m.min_track_width_nm = m.min_track_width_nm.max(b.min_track_width_nm);
        m.min_clearance_nm = m.min_clearance_nm.max(b.min_clearance_nm);
        m.min_edge_clearance_nm = m.min_edge_clearance_nm.max(b.min_edge_clearance_nm);
        m.min_via_diameter_nm = m.min_via_diameter_nm.max(b.min_via_diameter_nm);
        m.min_via_annular_width_nm = m.min_via_annular_width_nm.max(b.min_via_annular_width_nm);
        m.min_through_hole_diameter_nm = m
            .min_through_hole_diameter_nm
            .max(b.min_through_hole_diameter_nm);
        m.min_hole_clearance_nm = m.min_hole_clearance_nm.max(b.min_hole_clearance_nm);
        m.min_hole_to_hole_nm = m.min_hole_to_hole_nm.max(b.min_hole_to_hole_nm);
        m.min_microvia_diameter_nm = m.min_microvia_diameter_nm.max(b.min_microvia_diameter_nm);
        m.min_microvia_drill_nm = m.min_microvia_drill_nm.max(b.min_microvia_drill_nm);
        m.solder_mask_expansion_nm = m.solder_mask_expansion_nm.max(b.solder_mask_expansion_nm);
        m.solder_mask_min_width_nm = m.solder_mask_min_width_nm.max(b.solder_mask_min_width_nm);
        m.solder_mask_to_copper_clearance_nm = m
            .solder_mask_to_copper_clearance_nm
            .max(b.solder_mask_to_copper_clearance_nm);
        m.min_resolved_spokes = m.min_resolved_spokes.or(b.min_resolved_spokes);
        m.max_error_nm = b.max_error_nm;
    }
    m
}

fn resolve_net_classes(net_name: &str, pro: &ProjectRules) -> (String, Vec<String>, NetClassDef) {
    let mut names = BTreeSet::new();
    if !net_name.is_empty() {
        if let Some(assigned) = pro.assignments.get(net_name) {
            names.extend(
                assigned
                    .iter()
                    .map(String::as_str)
                    .filter(|name| !name.is_empty()),
            );
        }
        for pattern in &pro.patterns {
            if pattern.matcher.matches(net_name) {
                names.insert(pattern.netclass.as_str());
            }
        }
    }
    let default = pro.classes.iter().find(|class| class.name == "Default");
    // Implicit label classes contribute their name to DRU predicates but no dimensions.
    let mut ordered: Vec<_> = names
        .into_iter()
        .map(|name| (name, pro.classes.iter().find(|class| class.name == name)))
        .collect();
    ordered.sort_by_key(|(name, class)| {
        (class.map_or(i64::from(i32::MAX - 1), |c| c.priority), *name)
    });
    let mut members: Vec<_> = ordered.iter().map(|(name, _)| (*name).to_owned()).collect();
    let defs: Vec<_> = ordered.iter().filter_map(|(_, class)| *class).collect();
    let mut needs_default = members.is_empty()
        || !defs.iter().any(|c| c.has_wire_width.unwrap_or(true))
        || !defs.iter().any(|c| c.has_bus_width.unwrap_or(true));
    let tuning_profile = defs
        .iter()
        .find_map(|c| c.tuning_profile.clone())
        .or_else(|| {
            let profile = default?.tuning_profile.clone()?;
            needs_default = true;
            Some(profile)
        });
    // Unlike the other dimensions, KiCad does not inherit a missing diff-pair via gap.
    let via_gap = if members.is_empty() {
        default.map_or(-1, |c| c.diff_pair_via_gap_nm)
    } else {
        defs.iter()
            .map(|c| c.diff_pair_via_gap_nm)
            .find(|n| *n >= 0)
            .unwrap_or(-1)
    };
    let mut dimension = |get: fn(&NetClassDef) -> i64| {
        defs.iter()
            .map(|c| get(c))
            .find(|n| *n >= 0)
            .unwrap_or_else(|| {
                needs_default = true;
                default.map_or(-1, get)
            })
    };
    let effective = NetClassDef {
        clearance_nm: dimension(|c| c.clearance_nm),
        track_width_nm: dimension(|c| c.track_width_nm),
        via_diameter_nm: dimension(|c| c.via_diameter_nm),
        via_drill_nm: dimension(|c| c.via_drill_nm),
        microvia_diameter_nm: dimension(|c| c.microvia_diameter_nm),
        microvia_drill_nm: dimension(|c| c.microvia_drill_nm),
        diff_pair_width_nm: dimension(|c| c.diff_pair_width_nm),
        diff_pair_gap_nm: dimension(|c| c.diff_pair_gap_nm),
        diff_pair_via_gap_nm: via_gap,
        tuning_profile,
        ..Default::default()
    };
    if needs_default && !members.iter().any(|name| name == "Default") {
        members.push("Default".to_owned());
    }
    (members.join(","), members, effective)
}

fn check_native_pattern_members(
    net: &str,
    resolved: &[String],
    project: &ProjectRules,
    board: Option<&BoardDesignSettings>,
) -> Result<(), Failure> {
    if project.patterns.is_empty() {
        return Ok(());
    }
    let Some(native) = board.and_then(|b| b.netclass_assignments.get(net)) else {
        return Ok(());
    };
    // The Default class also supplies inherited fields. Compare explicit named members.
    fn named(members: &[String]) -> BTreeSet<&str> {
        members
            .iter()
            .map(String::as_str)
            .filter(|&name| name != "Default")
            .collect()
    }
    if named(native) != named(resolved) {
        let patterns: Vec<_> = project
            .patterns
            .iter()
            .filter(|p| native.contains(&p.netclass) != resolved.contains(&p.netclass))
            .map(|p| p.pattern.as_str())
            .collect();
        return Err(Failure::new(Status::Unsupported, format!(
            "unsupported netclass pattern assignment for net {net:?}: patterns {patterns:?}, resolved {resolved:?}, native {native:?}")));
    }
    Ok(())
}

fn check_silk_scope(rule: &DruRule, aliases: &BTreeMap<String, String>) -> Result<(), Failure> {
    if matches!(rule.constraint, DruConstraint::SilkClearance { .. })
        && !rule.condition.as_ref().is_some_and(|condition| {
            condition.requires_fixed_item(Side::A, aliases)
                && condition.requires_fixed_item(Side::B, aliases)
        })
    {
        return Err(Failure::new(
            Status::Unsupported,
            "silk_clearance may apply to generated tracks or vias",
        ));
    }
    Ok(())
}

fn resolve_rule_layers(
    rules: &mut [DruRule],
    layers: &[String],
    aliases: &BTreeMap<String, String>,
) -> Result<(), Failure> {
    for rule in rules {
        check_silk_scope(rule, aliases)?;
        if rule.constraint.native_grade_only() {
            // Preserve non-copper layer selectors for the native compiler.
            continue;
        }
        if rule.severity == DruSeverity::Ignore {
            continue;
        }
        if let DruConstraint::Length {
            min_nm,
            max_nm,
            min_as,
            max_as,
        } = rule.constraint
        {
            if min_nm.is_some()
                || max_nm.is_none()
                || min_as.is_some()
                || max_as.is_some()
                || rule.layer.is_some()
                || rule
                    .condition
                    .as_ref()
                    .is_some_and(|c| !c.selects_whole_nets())
            {
                return Err(Failure::new(Status::Unsupported, format!(
                    "unsupported length rule {:?}: only a whole-net maximum in length units is supported", rule.name)));
            }
        }
        if !matches!(
            rule.constraint,
            DruConstraint::DiffPairGap { .. }
                | DruConstraint::DiffPairUncoupled { .. }
                | DruConstraint::Skew { .. }
        ) {
            if let Some(path) = rule.condition.as_ref().and_then(DruExpr::path_predicate) {
                return Err(Failure::new(Status::Unsupported, format!(
                    "unsupported .kicad_dru rule {:?}: {path} has no path context for this constraint", rule.name)));
            }
        }
        if matches!(rule.constraint, DruConstraint::ViaCount { .. })
            && (rule.layer.is_some() || rule.condition.as_ref().is_some_and(DruExpr::uses_layer))
        {
            return Err(Failure::new(
                Status::Unsupported,
                "layer-dependent via_count is unsupported; the router counts vias per net",
            ));
        }
        if let Some(layer) = &mut rule.layer {
            if matches!(rule.constraint, DruConstraint::Disallow { track: true, .. })
                && !rule
                    .condition
                    .as_ref()
                    .is_some_and(|c| c.requires_type(Side::A, true, "Via"))
            {
                layer.require_copper_membership(aliases)?;
            }
            layer.resolve(layers, aliases);
        }
        if let Some(condition) = &mut rule.condition {
            let only_via = matches!(
                rule.constraint,
                DruConstraint::ViaDiameter { .. }
                    | DruConstraint::ViaDrill { .. }
                    | DruConstraint::AnnularWidth { .. }
                    | DruConstraint::ViaCount { .. }
                    | DruConstraint::Disallow {
                        via: true,
                        track: false
                    }
            );
            let known_via = [
                only_via || condition.requires_type(Side::A, true, "Via"),
                condition.requires_type(Side::B, true, "Via"),
            ];
            condition.resolve_layers(layers, aliases, known_via)?;
        }
    }
    Ok(())
}

pub fn resolve_effective_rules(input: &mut Input) -> Result<EffectiveRules, Failure> {
    if !input.rules.is_omitted() {
        input.rules.validate_dimensions()?;
    }
    if let Some(settings) = &input.board_design_settings {
        settings.validate_dimensions()?;
    }
    if input.project_rules.is_none()
        && input.custom_rules.is_none()
        && input.board_design_settings.is_none()
    {
        if let Some(eff) = &input.effective_rules {
            eff.validate()?;
            if input.rules.is_omitted() {
                let nr = eff.net(0);
                input.rules = Rules {
                    width_nm: nr.width_nm.max(1),
                    clearance_nm: nr.clearance_nm.max(0),
                    grid_nm: nr.width_nm.clamp(100_000, 500_000),
                    edge_clearance_nm: nr.edge_clearance_nm.max(0),
                    hole_clearance_nm: nr.hole_clearance_nm.max(0),
                    same_net_hole_clearance_nm: 0,
                    solder_mask_expansion_nm: eff.minimums.solder_mask_expansion_nm.max(0),
                    solder_mask_min_width_nm: eff.minimums.solder_mask_min_width_nm.max(0),
                    solder_mask_to_copper_clearance_nm: eff
                        .minimums
                        .solder_mask_to_copper_clearance_nm
                        .max(0),
                };
            }
            let mut eff = eff.clone();
            resolve_rule_layers(&mut eff.dru_rules, &input.active_layers(), &BTreeMap::new())?;
            return Ok(eff);
        }
        if !input.rules.is_omitted() {
            return Ok(EffectiveRules::from_uniform_rules(input.rules, &input.nets));
        }
        return Err(Failure::new(
            Status::Invalid,
            "missing routing rules and project/board design settings",
        ));
    }

    let pro = match &input.project_rules {
        Some(text) => {
            let mut project = parse_kicad_pro(text.as_bytes())?;
            if project.version.is_none() {
                // Sparse KiCad projects inherit their missing electrical rules from the
                // loaded board. Do not supply guessed width or via sizes for a raw request.
                let missing_default = || {
                    Failure::new(
                    Status::Unsupported,
                    "unversioned .kicad_pro requires resolved native Default netclass track width, clearance, and via dimensions",
                )
                };
                let board = input
                    .board_design_settings
                    .as_ref()
                    .ok_or_else(missing_default)?;
                let default = board
                    .netclasses
                    .iter()
                    .find(|class| class.name == "Default")
                    .ok_or_else(missing_default)?;
                if default.track_width_nm <= 0
                    || default.clearance_nm < 0
                    || default.via_drill_nm <= 0
                    || default.via_diameter_nm <= default.via_drill_nm
                {
                    return Err(missing_default());
                }
                if let Some(raw) = project.classes.iter().find(|class| class.name == "Default") {
                    if raw.track_width_nm != default.track_width_nm
                        || raw.clearance_nm != default.clearance_nm
                        || raw.via_diameter_nm != default.via_diameter_nm
                        || raw.via_drill_nm != default.via_drill_nm
                    {
                        return Err(Failure::new(Status::Invalid,
                            "unversioned .kicad_pro Default netclass disagrees with native board settings"));
                    }
                }
                let declared: BTreeSet<_> =
                    project.classes.iter().map(|c| c.name.clone()).collect();
                project.classes.extend(
                    board
                        .netclasses
                        .iter()
                        .filter(|class| !declared.contains(&class.name))
                        .cloned(),
                );
                if project.assignments.is_empty() && project.patterns.is_empty() {
                    project.assignments.clone_from(&board.netclass_assignments);
                }
            } else if !project.classes.iter().any(|class| class.name == "Default") {
                if let Some(default) = input.board_design_settings.as_ref().and_then(|settings| {
                    settings
                        .netclasses
                        .iter()
                        .find(|class| class.name == "Default")
                }) {
                    project.classes.push(default.clone());
                }
            }
            Some(project)
        }
        None => input.board_design_settings.as_ref().and_then(|bds| {
            if bds.netclasses.is_empty() && bds.netclass_assignments.is_empty() {
                None
            } else {
                Some(ProjectRules {
                    version: None,
                    minimums: BoardMinimums::default(),
                    classes: bds.netclasses.clone(),
                    assignments: bds.netclass_assignments.clone(),
                    patterns: Vec::new(),
                    tuning_profiles: Vec::new(),
                    use_height_for_length_calcs: bds.use_height_for_length_calcs,
                })
            }
        }),
    };
    let mut dru_rules = match &input.custom_rules {
        Some(text) => parse_kicad_dru(text.as_bytes())?,
        None => Vec::new(),
    };
    let layers_ref = input.active_layers();
    let empty_aliases = BTreeMap::new();
    let aliases = input
        .board_design_settings
        .as_ref()
        .map_or(&empty_aliases, |settings| &settings.layer_aliases);
    if aliases.iter().any(|(layer, name)| {
        (!layers_ref.contains(layer) && !matches!(layer.as_str(), "F.Mask" | "B.Mask"))
            || name.is_empty()
    }) {
        return Err(Failure::new(
            Status::Invalid,
            "layer_aliases must map an active copper or outer solder-mask layer to a nonempty display name",
        ));
    }
    resolve_rule_layers(&mut dru_rules, &layers_ref, aliases)?;
    if let Some(bds) = &input.board_design_settings {
        if bds.min_resolved_spokes.is_some_and(|n| n > 16) {
            return Err(Failure::new(
                Status::Invalid,
                "board_design_settings min_resolved_spokes exceeds supported range",
            ));
        }
        if bds.max_error_nm.is_some_and(|e| !(0..=MAX_NM).contains(&e)) {
            return Err(Failure::new(
                Status::Invalid,
                "board_design_settings max_error_nm must be 0..=100000000 nm",
            ));
        }
        if bds
            .board_thickness_nm
            .is_some_and(|bt| !(1..=2 * MAX_NM).contains(&bt))
        {
            return Err(Failure::new(
                Status::Invalid,
                "board_design_settings board_thickness_nm must be in 1..=200000000 nm",
            ));
        }
        if bds
            .outer_solder_mask_thickness_nm
            .is_some_and(|m| !(0..=2 * MAX_NM).contains(&m))
        {
            return Err(Failure::new(
                Status::Invalid,
                "board_design_settings outer_solder_mask_thickness_nm must be in 0..=200000000 nm",
            ));
        }
        if let (Some(bt), Some(mask)) = (bds.board_thickness_nm, bds.outer_solder_mask_thickness_nm)
        {
            if mask > bt {
                return Err(Failure::new(
                    Status::Invalid,
                    "board_design_settings outer_solder_mask_thickness_nm exceeds board_thickness_nm",
                ));
            }
        }
    }
    let minimums = merge_minimums(input.board_design_settings.as_ref(), pro.as_ref());

    let explicit_rules = if input.rules.is_omitted() {
        None
    } else {
        Some(input.rules)
    };
    if let Some(explicit) = explicit_rules {
        if explicit.width_nm < minimums.min_track_width_nm {
            return Err(Failure::new(
                Status::Invalid,
                format!(
                    "width_nm={} is below native/project floor {}",
                    explicit.width_nm, minimums.min_track_width_nm
                ),
            ));
        }
        if explicit.clearance_nm < minimums.min_clearance_nm {
            return Err(Failure::new(
                Status::Invalid,
                format!(
                    "clearance_nm={} is below native/project floor {}",
                    explicit.clearance_nm, minimums.min_clearance_nm
                ),
            ));
        }
        if explicit.edge_clearance_nm < minimums.min_edge_clearance_nm {
            return Err(Failure::new(
                Status::Invalid,
                format!(
                    "edge_clearance_nm={} is below native/project floor {}",
                    explicit.edge_clearance_nm, minimums.min_edge_clearance_nm
                ),
            ));
        }
    }

    let explicit_rules = input.rules;
    let bds_default = input.board_design_settings.as_ref();
    let default_cls = pro
        .as_ref()
        .and_then(|p| p.classes.iter().find(|c| c.name == "Default"));
    let default_width = default_cls
        .map_or_else(
            || bds_default.map_or(0, |b| b.default_track_width_nm),
            |c| c.track_width_nm,
        )
        .max(minimums.min_track_width_nm);
    let default_width = if default_width > 0 {
        default_width
    } else {
        200_000
    };
    let default_clearance = default_cls
        .map_or_else(
            || bds_default.map_or(0, |b| b.default_clearance_nm),
            |c| c.clearance_nm,
        )
        .max(minimums.min_clearance_nm);

    let base_rules = if !explicit_rules.is_omitted() {
        let mut r = explicit_rules;
        if minimums.hole_clearance_active {
            r.hole_clearance_nm = r.hole_clearance_nm.max(minimums.min_hole_clearance_nm);
        }
        r.solder_mask_expansion_nm = r
            .solder_mask_expansion_nm
            .max(minimums.solder_mask_expansion_nm);
        r.solder_mask_min_width_nm = r
            .solder_mask_min_width_nm
            .max(minimums.solder_mask_min_width_nm);
        r.solder_mask_to_copper_clearance_nm = r
            .solder_mask_to_copper_clearance_nm
            .max(minimums.solder_mask_to_copper_clearance_nm);
        r
    } else {
        Rules {
            width_nm: default_width,
            clearance_nm: default_clearance,
            grid_nm: default_width.clamp(100_000, 500_000),
            edge_clearance_nm: minimums.min_edge_clearance_nm,
            hole_clearance_nm: if minimums.hole_clearance_active {
                minimums.min_hole_clearance_nm
            } else {
                0
            },
            same_net_hole_clearance_nm: 0,
            solder_mask_expansion_nm: minimums.solder_mask_expansion_nm,
            solder_mask_min_width_nm: minimums.solder_mask_min_width_nm,
            solder_mask_to_copper_clearance_nm: minimums.solder_mask_to_copper_clearance_nm,
        }
    };
    input.rules = base_rules;

    let mut net_rules = BTreeMap::new();
    let mut all_nets: Vec<Net> = input.nets.clone();
    if !all_nets.iter().any(|n| n.id == 0) {
        all_nets.push(Net {
            id: 0,
            name: String::new(),
        });
    }

    // Only board-wide conditions can set the shared per-net minima. The
    // remaining rules are evaluated for each physical track or via.
    let net_wide_rules: Vec<_> = dru_rules
        .iter()
        .filter(|rule| {
            rule.severity != DruSeverity::Ignore
                && !rule.constraint.native_grade_only()
                && rule.layer.is_none()
                && !rule.condition.as_ref().is_some_and(DruExpr::uses_layer)
        })
        .collect();

    for net in all_nets {
        let (class_name, class_members, class) = match &pro {
            Some(p) => {
                let (name, members, dimensions) = resolve_net_classes(&net.name, p);
                check_native_pattern_members(
                    &net.name,
                    &members,
                    p,
                    input.board_design_settings.as_ref(),
                )?;
                (name, members, dimensions)
            }
            None => (
                "Default".to_owned(),
                vec!["Default".to_owned()],
                NetClassDef {
                    clearance_nm: -1,
                    ..Default::default()
                },
            ),
        };
        let cls_w = class.track_width_nm;
        let cls_c = class.clearance_nm;
        let cls_vd = class.via_diameter_nm;
        let cls_vdr = class.via_drill_nm;
        let cls_mvd = class.microvia_diameter_nm;
        let cls_mvdr = class.microvia_drill_nm;
        let diff_pair_width_nm = class.diff_pair_width_nm.max(0);
        let diff_pair_gap_nm = class.diff_pair_gap_nm.max(0);
        let diff_pair_via_gap_nm = class.diff_pair_via_gap_nm.max(0);
        let tuning_profile = class.tuning_profile;

        let mut width_nm = (if cls_w > 0 {
            cls_w
        } else {
            base_rules.width_nm
        })
        .max(minimums.min_track_width_nm);
        let mut clearance_nm = (if cls_c >= 0 {
            cls_c
        } else {
            base_rules.clearance_nm
        })
        .max(minimums.min_clearance_nm);
        if !explicit_rules.is_omitted() {
            width_nm = width_nm.max(explicit_rules.width_nm);
            clearance_nm = clearance_nm.max(explicit_rules.clearance_nm);
        }

        let fallback_vd = if pro.is_none() {
            bds_default.map_or(0, |b| b.default_via_diameter_nm)
        } else {
            0
        };
        let fallback_vdr = if pro.is_none() {
            bds_default.map_or(0, |b| b.default_via_drill_nm)
        } else {
            0
        };
        let fallback_mvd = if pro.is_none() {
            bds_default.map_or(0, |b| b.default_microvia_diameter_nm)
        } else {
            0
        };
        let fallback_mvdr = if pro.is_none() {
            bds_default.map_or(0, |b| b.default_microvia_drill_nm)
        } else {
            0
        };

        let mut via_drill_nm = if cls_vdr > 0 {
            cls_vdr
        } else if fallback_vdr > 0 {
            fallback_vdr
        } else {
            300_000
        }
        .max(minimums.min_through_hole_diameter_nm)
        .max(1);
        let mut annular_width_nm = minimums.min_via_annular_width_nm;
        let mut via_diameter_nm = if cls_vd > 0 {
            cls_vd
        } else if fallback_vd > 0 {
            fallback_vd
        } else {
            600_000
        }
        .max(minimums.min_via_diameter_nm)
        .max(via_drill_nm + 2 * annular_width_nm);
        let microvia_drill_nm = if cls_mvdr > 0 {
            cls_mvdr
        } else if fallback_mvdr > 0 {
            fallback_mvdr
        } else {
            150_000
        }
        .max(minimums.min_microvia_drill_nm)
        .max(1);
        let microvia_diameter_nm = if cls_mvd > 0 {
            cls_mvd
        } else if fallback_mvd > 0 {
            fallback_mvd
        } else {
            300_000
        }
        .max(minimums.min_microvia_diameter_nm)
        .max(microvia_drill_nm + 2 * annular_width_nm);

        let mut edge_clearance_nm = base_rules
            .edge_clearance_nm
            .max(minimums.min_edge_clearance_nm);
        let mut hole_clearance_nm = base_rules.hole_clearance_nm;
        let mut hole_to_hole_nm = if minimums.hole_to_hole_active {
            minimums.min_hole_to_hole_nm
        } else {
            0
        };
        let mut max_via_count: Option<u32> = None;

        let item_track = DruItem {
            net_id: net.id,
            net_name: &net.name,
            net_class: &class_name,
            class_members: &class_members,
            kind: DruItemKind::Track,
            layers: &layers_ref,
        };
        let item_via = DruItem {
            net_id: net.id,
            net_name: &net.name,
            net_class: &class_name,
            class_members: &class_members,
            kind: DruItemKind::Via,
            layers: &layers_ref,
        };
        for rule in &net_wide_rules {
            let matches_for = |it: &DruItem<'_>| -> bool {
                rule.condition
                    .as_ref()
                    .is_none_or(|c| eval_dru_expr(c, it, None))
            };
            match rule.constraint {
                DruConstraint::TrackWidth { min_nm, .. } => {
                    if matches_for(&item_track) {
                        width_nm = width_nm.max(min_nm);
                    }
                }
                DruConstraint::ViaDiameter { min_nm, .. } => {
                    if matches_for(&item_via) {
                        via_diameter_nm = via_diameter_nm.max(min_nm);
                    }
                }
                DruConstraint::ViaDrill { min_nm, .. } => {
                    if matches_for(&item_via) {
                        via_drill_nm = via_drill_nm.max(min_nm);
                    }
                }
                DruConstraint::AnnularWidth { min_nm } => {
                    if matches_for(&item_via) {
                        annular_width_nm = annular_width_nm.max(min_nm);
                    }
                }
                DruConstraint::EdgeClearance { min_nm } => {
                    if matches_for(&item_track) {
                        edge_clearance_nm = edge_clearance_nm.max(min_nm);
                    }
                }
                DruConstraint::ViaCount { max } => {
                    if matches_for(&item_via) {
                        max_via_count = Some(max_via_count.map_or(max, |m| m.min(max)));
                    }
                }
                _ => {}
            }
        }
        via_diameter_nm = via_diameter_nm.max(via_drill_nm + 2 * annular_width_nm);
        let _ = (&mut hole_clearance_nm, &mut hole_to_hole_nm);

        net_rules.insert(
            net.id,
            NetResolvedRules {
                net_id: net.id,
                net_name: net.name,
                class_name,
                class_members,
                width_nm,
                clearance_nm,
                via_diameter_nm,
                via_drill_nm,
                microvia_diameter_nm,
                microvia_drill_nm,
                edge_clearance_nm,
                hole_clearance_nm,
                hole_to_hole_nm,
                annular_width_nm,
                max_via_count,
                diff_pair_width_nm,
                diff_pair_gap_nm,
                diff_pair_via_gap_nm,
                tuning_profile,
            },
        );
    }

    let mut max_pair_clearance_nm = base_rules.clearance_nm.max(minimums.min_clearance_nm);
    let mut max_hole_clearance_nm = base_rules
        .hole_clearance_nm
        .max(base_rules.same_net_hole_clearance_nm);
    let mut max_hole_to_hole_nm = if minimums.hole_to_hole_active {
        minimums.min_hole_to_hole_nm
    } else {
        0
    };
    let mut max_edge_clearance_nm = base_rules.edge_clearance_nm;
    let mut max_track_width_nm = base_rules.width_nm;
    let mut max_via_diameter_nm = minimums.min_via_diameter_nm;
    let mut max_via_drill_nm = minimums.min_through_hole_diameter_nm;
    let mut max_via_annular_nm = minimums.min_via_annular_width_nm;

    for nr in net_rules.values() {
        max_pair_clearance_nm = max_pair_clearance_nm.max(nr.clearance_nm);
        max_hole_clearance_nm = max_hole_clearance_nm.max(nr.hole_clearance_nm);
        max_hole_to_hole_nm = max_hole_to_hole_nm.max(nr.hole_to_hole_nm);
        max_edge_clearance_nm = max_edge_clearance_nm.max(nr.edge_clearance_nm);
        max_track_width_nm = max_track_width_nm.max(nr.width_nm);
        max_via_diameter_nm = max_via_diameter_nm.max(nr.via_diameter_nm);
        max_via_drill_nm = max_via_drill_nm.max(nr.via_drill_nm);
        max_via_annular_nm = max_via_annular_nm.max(nr.annular_width_nm);
        if minimums.allow_microvias {
            max_via_diameter_nm = max_via_diameter_nm.max(nr.microvia_diameter_nm);
            max_via_drill_nm = max_via_drill_nm.max(nr.microvia_drill_nm);
        }
    }
    for rule in &dru_rules {
        if rule.severity == DruSeverity::Ignore || rule.constraint.native_grade_only() {
            continue;
        }
        match rule.constraint {
            DruConstraint::Clearance { min_nm } => {
                max_pair_clearance_nm = max_pair_clearance_nm.max(min_nm);
            }
            DruConstraint::HoleClearance { min_nm } => {
                max_hole_clearance_nm = max_hole_clearance_nm.max(min_nm);
            }
            DruConstraint::HoleToHole { min_nm } => {
                max_hole_to_hole_nm = max_hole_to_hole_nm.max(min_nm);
            }
            DruConstraint::EdgeClearance { min_nm } => {
                max_edge_clearance_nm = max_edge_clearance_nm.max(min_nm);
            }
            DruConstraint::TrackWidth { min_nm, .. } => {
                max_track_width_nm = max_track_width_nm.max(min_nm);
            }
            DruConstraint::ViaDiameter { min_nm, .. } => {
                max_via_diameter_nm = max_via_diameter_nm.max(min_nm);
            }
            DruConstraint::ViaDrill { min_nm, .. } => {
                max_via_drill_nm = max_via_drill_nm.max(min_nm);
            }
            DruConstraint::AnnularWidth { min_nm } => {
                max_via_annular_nm = max_via_annular_nm.max(min_nm);
            }
            _ => {}
        }
    }
    max_via_diameter_nm = max_via_diameter_nm.max(max_via_drill_nm + 2 * max_via_annular_nm);

    let use_height_for_length_calcs = pro
        .as_ref()
        .and_then(|p| p.use_height_for_length_calcs)
        .or_else(|| {
            input
                .board_design_settings
                .as_ref()
                .and_then(|b| b.use_height_for_length_calcs)
        })
        .unwrap_or(false);
    let board_thickness_nm = input
        .board_design_settings
        .as_ref()
        .and_then(|b| b.board_thickness_nm);
    let outer_solder_mask_thickness_nm = input
        .board_design_settings
        .as_ref()
        .and_then(|b| b.outer_solder_mask_thickness_nm);
    let tuning_profiles = pro
        .as_ref()
        .map(|p| p.tuning_profiles.clone())
        .unwrap_or_default();

    Ok(EffectiveRules {
        allow_blind_buried_vias: minimums.allow_blind_buried_vias,
        allow_microvias: minimums.allow_microvias,
        minimums,
        net_rules,
        dru_rules,
        via_cost: 40,
        max_pair_clearance_nm,
        max_hole_clearance_nm,
        max_hole_to_hole_nm,
        max_edge_clearance_nm,
        max_track_width_nm,
        max_via_diameter_nm,
        tuning_profiles,
        use_height_for_length_calcs,
        board_thickness_nm,
        outer_solder_mask_thickness_nm,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn regex_nfa_and_wildcard_matching_semantics() {
        let p_in = PatternMatcher::compile(r"^in\d+$").unwrap();
        assert!(p_in.matches("in1"));
        assert!(p_in.matches("in42"));
        assert!(!p_in.matches("plain_in"));
        assert!(!p_in.matches("x_in1"));

        let p_out = PatternMatcher::compile(r".*out\d+$").unwrap();
        assert!(p_out.matches("clk_out2"));
        assert!(!p_out.matches("clk_out"));

        let p_pwr = PatternMatcher::compile(r"^PWR.*").unwrap();
        assert!(p_pwr.matches("PWR_3V3"));
        assert!(!p_pwr.matches("X_PWR"));

        let p_alt = PatternMatcher::compile(r"^(3V3|VBUS|GND)$").unwrap();
        assert!(p_alt.matches("3V3"));
        assert!(p_alt.matches("GND"));
        assert!(!p_alt.matches("5V"));

        let p_glob = PatternMatcher::compile("*PWR*").unwrap();
        assert!(p_glob.matches("SYS_PWR_3V3"));
        assert!(!p_glob.matches("SIGNAL"));

        // Each interpretation can add a match.
        let leading_question = PatternMatcher::compile("?ABC").unwrap();
        assert!(leading_question.matches("XABC"));
        assert!(!leading_question.matches("ABC"));
        let adjacent_stars = PatternMatcher::compile("SIG**").unwrap();
        assert!(adjacent_stars.matches("SIG_A"));
        assert!(!adjacent_stars.matches("SI"));

        let p_pwr_glob = PatternMatcher::compile("PWR*").unwrap();
        assert!(p_pwr_glob.matches("PWR"));
        assert!(p_pwr_glob.matches("PWR_3V3"));
        assert!(p_pwr_glob.matches("PW"));

        let p_usb_glob = PatternMatcher::compile("USB?").unwrap();
        assert!(p_usb_glob.matches("USB1"));
        assert!(p_usb_glob.matches("USBA"));
        assert!(p_usb_glob.matches("USB"));
        assert!(p_usb_glob.matches("US"));
        assert!(!p_usb_glob.matches("SUB"));

        let p_dot_glob = PatternMatcher::compile("3.3V*").unwrap();
        assert!(p_dot_glob.matches("3.3V_SYS"));
        assert!(p_dot_glob.matches("3a3"));
        assert!(!p_dot_glob.matches("3a3_SYS"));
        assert!(PatternMatcher::compile("a|b").unwrap().matches("alphabet"));
        assert!(!PatternMatcher::compile("a|b").unwrap().matches("xxb"));

        let p_dotstar_re = PatternMatcher::compile("HV_.*").unwrap();
        assert!(p_dotstar_re.matches("HV_BUS"));
        assert!(!p_dotstar_re.matches("LV_BUS"));

        // ReDoS adversarial pattern remains linear-time
        let redos = PatternMatcher::compile(r"(a+)+b").unwrap();
        assert!(!redos.matches(&"a".repeat(50)));

        // Unsupported/malformed patterns fail closed
        assert_eq!(
            PatternMatcher::compile(r"(?=a)b").unwrap_err().status,
            Status::Unsupported
        );
        assert_eq!(
            PatternMatcher::compile(r"[unclosed").unwrap_err().status,
            Status::Invalid
        );
        assert_eq!(
            PatternMatcher::compile(r"(a)\1").unwrap_err().status,
            Status::Unsupported
        );
    }

    #[test]
    fn absolute_rail_and_escaped_pin_function_patterns_match_native_kicad() {
        // CTX_NETCLASS in KiCad 10.0.8 tries each compiled matcher independently.
        let power = PatternMatcher::compile("+3.3V").unwrap();
        assert!(power.matches("+3.3V"));
        assert!(!power.matches("+3a3V"));
        let glob = PatternMatcher::compile("*[bank]+?").unwrap();
        assert!(glob.matches("port[bank]+1"));
        assert!(!glob.matches("porta+1"));

        let mux = PatternMatcher::compile(r"/GPIO\UART").unwrap();
        assert!(mux.matches(r"/GPIO\UART"));
        assert!(mux.matches("/GPIOUART"));
        assert!(!mux.matches("/GPIOART"));
        let unicode_digits = PatternMatcher::compile(r"\U00000041").unwrap();
        assert!(unicode_digits.matches("U00000041"));
        assert!(!unicode_digits.matches("A"));
    }

    #[test]
    fn kicad_pro_parses_versions_minimums_and_assignments() {
        let bad_ver = br#"{"meta": {"version": 999}}"#;
        assert_eq!(
            parse_kicad_pro(bad_ver).unwrap_err().status,
            Status::Unsupported
        );

        let pro = br#"{
            "meta": {"version": 3},
            "board": {
                "design_settings": {
                    "rules": {
                        "min_track_width": 0.3,
                        "min_via_diameter": 1.5,
                        "min_via_annular_width": 0.15,
                        "min_hole_to_hole": 0.5,
                        "allow_blind_buried_vias": true,
                        "allow_microvias": false
                    },
                    "rule_severities": {"hole_to_hole": "error"}
                }
            },
            "net_settings": {
                "classes": [
                    {"name": "Default", "priority": 0, "clearance": 0.2, "track_width": 0.2, "via_diameter": 0.6, "via_drill": 0.3},
                    {"name": "FastIn", "priority": 1, "clearance": 0.25, "track_width": 0.35, "via_diameter": 0.8, "via_drill": 0.4}
                ],
                "netclass_assignments": {"VCC": "FastIn", "BUS": ["FastIn"]},
                "netclass_patterns": [{"netclass": "FastIn", "pattern": "^in\\d+$"}]
            }
        }"#;
        let parsed = parse_kicad_pro(pro).unwrap();
        assert_eq!(parsed.version, Some(3));
        assert_eq!(parsed.minimums.min_track_width_nm, 300_000);
        assert_eq!(parsed.minimums.min_via_diameter_nm, 1_500_000);
        assert!(parsed.minimums.allow_blind_buried_vias);
        assert!(!parsed.minimums.allow_microvias);
        assert_eq!(resolve_net_classes("in1", &parsed).0, "FastIn,Default");
        assert_eq!(resolve_net_classes("plain_in", &parsed).0, "Default");
        assert_eq!(resolve_net_classes("VCC", &parsed).0, "FastIn,Default");
    }

    #[test]
    fn compound_class_uses_priority_per_field_and_preserves_constituents() {
        let mut ns = serde_json::json!({
            "meta": {"version": 5},
            "classes": [
                {"name":"Default","via_drill":0.35,"diff_pair_via_gap":0.9,"tuning_profile":"DEFAULT"},
                {"name":"Power","priority":4,"track_width":0.50,"clearance":0.0,"diff_pair_gap":0.19},
                {"name":"HV","priority":1,"track_width":0.25,"via_diameter":0.85,"microvia_drill":0.12}
            ],
            "netclass_patterns":[{"pattern":"VIN","netclass":"Power"},{"pattern":"VIN","netclass":"HV"}]
        });
        let resolve = |ns: &serde_json::Value| {
            let pro = serde_json::json!({"meta":{"version":1}, "net_settings":ns});
            let parsed = parse_kicad_pro(pro.to_string().as_bytes()).unwrap();
            resolve_net_classes("VIN", &parsed)
        };
        for version in [3, 4, 5] {
            ns["meta"]["version"] = version.into();
            let (name, _, rules) = resolve(&ns);
            let expected = if version == 3 {
                ("Power,HV,Default", 500_000)
            } else {
                ("HV,Power,Default", 250_000)
            };
            assert_eq!((name.as_str(), rules.track_width_nm), expected);
            assert_eq!(
                (rules.via_diameter_nm, rules.via_drill_nm),
                (850_000, 350_000)
            );
            assert_eq!(
                (
                    rules.clearance_nm,
                    rules.microvia_drill_nm,
                    rules.diff_pair_gap_nm
                ),
                (0, 120_000, 190_000)
            );
            assert_eq!(rules.diff_pair_via_gap_nm, -1);
            assert_eq!(
                rules.tuning_profile.as_deref(),
                (version == 5).then_some("DEFAULT")
            );
        }
        ns["classes"][1]["priority"] = 1.into();
        ns["netclass_assignments"] = serde_json::json!({"VIN":["Tag,with comma"]});
        let (name, members, _) = resolve(&ns);
        assert_eq!(members, ["HV", "Power", "Tag,with comma", "Default"]);
        assert_eq!(name, "HV,Power,Tag,with comma,Default");
        let item = DruItem {
            net_id: 1,
            net_name: "VIN",
            net_class: &name,
            class_members: &members,
            kind: DruItemKind::Track,
            layers: &[],
        };
        for (pattern, expected) in [("H?", true), ("Power", true), (&name, false)] {
            assert_eq!(
                eval_dru_expr(
                    &DruExpr::HasNetClass {
                        side: Side::A,
                        class_name: pattern.to_owned()
                    },
                    &item,
                    None
                ),
                expected
            );
        }
        ns["meta"]["version"] = 2.into();
        ns["classes"][1]["nets"] = serde_json::json!(["VIN"]);
        ns["netclass_assignments"] = serde_json::Value::Null;
        let (name, _, rules) = resolve(&ns);
        assert_eq!(
            (name.as_str(), rules.track_width_nm),
            ("Power,Default", 500_000)
        );
    }

    #[test]
    fn kicad_dru_patterns_use_the_right_operand_and_preserve_literal_stars_in_values() {
        assert!(dru_string_eq("TrAcK", "TR*"));
        assert!(!dru_string_eq("TR*", "TrAcK"));
        assert!(dru_string_eq("NET*17", "net*"));
        assert!(!dru_string_eq("NET*17", "net?"));
    }

    #[test]
    fn kicad_dru_parses_supported_and_fails_closed_on_unsupported() {
        let dru = br#"
        (version 1)
        # comment
        (rule "pwr_clr"
          (condition "A.NetClass == 'Power' && B.NetClass != 'Power'")
          (constraint clearance (min 0.4mm)))
        (rule "via_h2h"
          (layer "In1.Cu")
          (condition "A.Type == 'Via' && B.Type == 'Via'")
          (constraint hole_to_hole (min 3.0mm)))
        "#;
        let rules = parse_kicad_dru(dru).unwrap();
        assert_eq!(rules.len(), 2);

        for (bad, expected) in [
            ("(version 2)", Status::Unsupported),
            (r#"(version 1)(rule x (constraint via_drill (min 0.3mm)))"#, Status::Unsupported),
            (r#"(version 1)(rule x (condition "AB.sameNet") (constraint clearance (min 0.3mm)))"#, Status::Unsupported),
            (r#"(version 1)(rule x (condition "true") (constraint track_width (min 0.3mm)))"#, Status::Unsupported),
            (r#"(version 1)(rule x (condition "A.Net == 1") (constraint track_width (min 0.3mm)))"#, Status::Unsupported),
            ("(version 1)\n(rule \"x\" (constraint clearance", Status::Invalid),
            ("(version 1)\n(rule \"x\" (constraint courtyard_clearance (min 0.2mm)))", Status::Unsupported),
            ("(version 1)\n(rule \"x\" (constraint disallow bogus))", Status::Unsupported),
            ("(version 1)\n(rule \"x\" (condition \"A.onLayer('F.Cu')\") (constraint clearance (min 0.2mm)))", Status::Unsupported),
            ("(version 1)\n(rule \"x\" (condition \"B.NetClass == 'Power'\") (constraint track_width (min 0.3mm)))", Status::Unsupported),
        ] {
            let err = parse_kicad_dru(bad.as_bytes()).unwrap_err();
            assert_eq!(err.status, expected, "input: {bad}");
        }
    }

    #[test]
    fn grouped_text_constraints_preserve_copper_and_severity() {
        let rules = parse_kicad_dru(
            br#"(version 1)
            (rule mixed (layer outer) (severity warning)
                (constraint text_thickness (min 0.15mm))
                (constraint track_width (min 0.35mm))
                (constraint text_height (min 1mm)))"#,
        )
        .unwrap();
        assert_eq!(rules.len(), 3);
        assert!(rules
            .iter()
            .all(|r| r.severity == DruSeverity::Warning
                && r.layer == Some(LayerSelector::from("outer"))));
        assert!(matches!(
            rules[0].constraint,
            DruConstraint::TextThickness { min_nm: 150000, .. }
        ));
        assert!(matches!(
            rules[1].constraint,
            DruConstraint::TrackWidth { min_nm: 350000, .. }
        ));
        assert!(matches!(
            rules[2].constraint,
            DruConstraint::TextHeight {
                min_nm: 1000000,
                ..
            }
        ));
    }

    #[test]
    fn footprint_exceptions_keep_names_predicates_and_active_clearance_floors() {
        use DruItemKind::{ThroughHolePad, Track};
        let mut q = layer_probe_input(serde_json::json!({}), "", "clearance (min 0.1mm)");
        q.custom_rules = Some(
            r#"(version 1)
            (rule spacing (constraint clearance (min 0.42mm)))
            (rule drill (constraint hole_clearance (min 0.51mm)))
            (rule legend (layer outer)
              (condition "A.Type == 'Pad' && B.Layer == '?.Silkscreen' && A.Reference != 'TP*'")
              (constraint silk_clearance (min 0.18mm)))
            (rule body (constraint courtyard_clearance)
              (condition "A.Reference == 'MH*'") (severity ignore))
            (rule mark (severity ignore) (constraint silk_clearance)
              (condition "A.memberOfFootprint('IC8') || B.memberOfFootprint('D5')"))
            (rule hole (condition "B.memberOfFootprint('J3')")
              (constraint hole_clearance) (severity ignore))
            (rule pads (severity ignore)
              (condition "A.Type == 'Pad' && B.Type == 'Pad' && A.memberOfFootprint('J3')")
              (constraint clearance))"#
                .into(),
        );
        let effective = resolve_effective_rules(&mut q).unwrap();
        effective.validate().unwrap();
        let rs = &effective.dru_rules;
        assert_eq!(
            rs.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(),
            ["spacing", "drill", "legend", "body", "mark", "hole", "pads"]
        );
        assert!(rs[2..].iter().all(|r| r.constraint.native_grade_only()));
        assert_eq!(rs[2].severity, DruSeverity::Error);
        assert!(rs[3..].iter().all(|r| r.severity == DruSeverity::Ignore));
        assert_ne!(rs[3].constraint, rs[4].constraint);
        assert_ne!(rs[5].constraint, rs[6].constraint);
        let wire = serde_json::to_vec(rs).unwrap();
        assert_eq!(serde_json::from_slice::<Vec<DruRule>>(&wire).unwrap(), *rs);
        for pattern in ["TP*", "MH*", "IC8", "D5", "J3"] {
            assert!(std::str::from_utf8(&wire).unwrap().contains(pattern));
        }
        for (a, b) in [(Track, ThroughHolePad), (ThroughHolePad, Track)] {
            assert_eq!(effective.pair_clearance(1, a, 2, b, "F.Cu", None), 420_000);
            assert_eq!(
                effective.pair_hole_clearance(1, a, &q.layers, 2, b, &q.layers),
                510_000
            );
        }
        let mut dynamic_silk = effective.clone();
        dynamic_silk.dru_rules[2].condition = rs[5].condition.clone();
        assert!(dynamic_silk.validate().is_err());
        let mut bad_scope = effective.clone();
        bad_scope.dru_rules[3].condition = Some(DruExpr::MemberOfFootprint {
            side: Side::A,
            pattern: String::new(),
        });
        assert!(bad_scope.validate().is_err());
        let mut weaker = effective.clone();
        weaker.dru_rules[4].severity = DruSeverity::Error;
        assert!(weaker.validate().is_err());
        let mut raised = effective.clone();
        raised.dru_rules[5].severity = DruSeverity::Warning;
        assert!(raised.validate().is_err());
        let mut missing = effective.clone();
        missing.dru_rules[3].condition = None;
        assert!(missing.validate().is_err());
        let mut active = effective.clone();
        active.dru_rules[0].condition = rs[5].condition.clone();
        assert!(active.validate().is_err());
        let alias = BTreeMap::from([("F.Cu".to_string(), "B.Silkscreen".to_string())]);
        let mut fixed = rs.clone();
        assert!(resolve_rule_layers(&mut fixed, &q.layers, &alias).is_err());
    }

    #[test]
    fn footprint_exceptions_refuse_unscoped_or_active_rules() {
        for clauses in [
            r#"(constraint clearance)"#,
            r#"(constraint clearance) (severity ignore)"#,
            r#"(constraint hole_clearance) (severity warning) (condition "A.memberOfFootprint('U4')")"#,
            r#"(condition "A.Reference == 'C*'") (constraint silk_clearance)"#,
            r#"(constraint courtyard_clearance) (condition "A.Reference == 'R*'") (severity error)"#,
            r#"(constraint hole_size) (condition "A.Reference == 'Q*'") (severity ignore)"#,
            r#"(constraint clearance) (condition "A.Reference != 'Q*'") (severity ignore)"#,
            r#"(constraint clearance) (condition "A.Reference == B.Reference") (severity ignore)"#,
            r#"(constraint clearance) (condition "A.memberOfFootprint('')") (severity ignore)"#,
            r#"(constraint clearance) (condition "A.memberOfFootprint('D2','Q9')") (severity ignore)"#,
            r#"(constraint clearance) (condition "A.unknown('D2')") (severity ignore)"#,
            r#"(constraint clearance) (condition "A.memberOfFootprint('D2') || B.Type == 'Track'") (severity ignore)"#,
            r#"(constraint clearance) (condition "A.Reference == 'J2'") (severity ignore) (severity ignore)"#,
            r#"(constraint clearance) (condition "A.Reference == 'J2'") (severity ignore) (constraint text_height (min 0.5mm))"#,
            r#"(constraint clearance (min 0.3mm)) (condition "A.memberOfFootprint('J2')")"#,
            r#"(constraint hole_clearance (min 0.3mm)) (condition "B.Reference == 'J*'")"#,
            r#"(constraint track_width (min 0.3mm)) (condition "A.Reference != 'J*'")"#,
            r#"(constraint silk_clearance (min 0.3mm)) (condition "A.Type == 'Pad' && B.Reference == 'J*'")"#,
            r#"(constraint silk_clearance (min 0.3mm)) (condition "A.Type == 'Pad' && (B.Type == 'Via' || B.Type == 'Text') && A.Reference != 'J*'")"#,
        ] {
            let text = format!("(version 1)(rule guard {clauses})");
            assert!(parse_kicad_dru(text.as_bytes()).is_err(), "{clauses}");
        }
    }

    #[test]
    fn silk_scope_rejects_copper_aliases_and_any_branch_involving_vias() {
        let mut fixed = parse_kicad_dru(
            br#"(version 1)
            (rule fixed (condition "A.Type == 'Pad' && B.Layer == '?.Silkscreen'")
                (constraint silk_clearance (min 0.25mm)))"#,
        )
        .unwrap();
        let alias = BTreeMap::from([("F.Cu".to_owned(), "F.Silkscreen".to_owned())]);
        let layers = vec!["F.Cu".to_owned(), "B.Cu".to_owned()];
        assert_eq!(
            resolve_rule_layers(&mut fixed, &layers, &alias)
                .unwrap_err()
                .status,
            Status::Unsupported
        );
        let error = parse_kicad_dru(br#"(version 1)
            (rule mixed (condition "A.Type == 'Pad' && (B.Type == 'Text' || B.Type == 'Via')")
                (constraint silk_clearance (min 0.25mm)))
            (rule plated (condition "A.isPlated('unexpected')") (constraint hole_size (min 0.2mm)))
            (rule duplicate (constraint text_height (min 1mm)) (constraint text_height (min 2mm)))"#)
            .unwrap_err();
        assert_eq!(error.status, Status::Unsupported);
        for expected in [
            "3 of 3",
            "mixed",
            "silk_clearance",
            "plated",
            "A.isPlated",
            "duplicate",
        ] {
            assert!(error.reason.contains(expected), "{}", error.reason);
        }
    }

    fn alias_probe(aliases: serde_json::Value, selector: &str) -> Result<EffectiveRules, Failure> {
        let mut input = layer_probe_input(aliases, selector, "clearance (min 0.6mm)");
        resolve_effective_rules(&mut input)
    }

    fn layer_probe_input(aliases: serde_json::Value, selector: &str, constraint: &str) -> Input {
        serde_json::from_value(serde_json::json!({
            "version": 1,
            "source_id": "a".repeat(64),
            "layer": "F.Cu",
            "layers": ["F.Cu", "In1.Cu", "In2.Cu", "B.Cu"],
            "bounds": {"min": [0, 0], "max": [10_000_000, 10_000_000]},
            "nets": [{"id":0, "name":""}, {"id":1, "name":"top_copper"}, {"id":2, "name":"B"}],
            "pads": [],
            "tracks": [],
            "max_expansions": 100,
            "board_design_settings": {
                "layer_aliases": aliases,
                "default_clearance_nm": 150_000,
                "default_track_width_nm": 200_000,
                "default_microvia_diameter_nm": 600_000,
                "default_microvia_drill_nm": 300_000
            },
            "custom_rules": format!(r#"(version 1)
                (rule "witness" {selector} (constraint {constraint}))"#)
        }))
        .unwrap()
    }

    #[test]
    fn drilled_pad_rules_parse_without_guessing_undrilled_attributes() {
        let rule = |condition: &str| {
            let text = format!(
                r#"(version 1)(rule "gap" (condition "{condition}") (constraint hole_clearance (min 0.75mm)))"#
            );
            parse_kicad_dru(text.as_bytes())
        };
        for condition in [
            "A.Pad_Type == 'Through-hole' && B.Type == 'Track'",
            "B.Pad_Type != 'NPTH, mechanical'",
            "'through-HOLE' == A.Pad_Type",
        ] {
            assert_eq!(rule(condition).unwrap().len(), 1);
        }
        for condition in [
            "A.Pad_Type == 'SMD'",
            "A.Pad_Type != 'Connector'",
            "A.Pad_Type == 'NPTH*'",
            "A.Pad_Type == B.Pad_Type",
            "A.Pad_Type == B.Type",
            "A.Type == 'Via' || !(B.Pad_Type == 'unknown')",
        ] {
            assert_eq!(
                rule(condition).unwrap_err().status,
                Status::Unsupported,
                "{condition}"
            );
        }
    }

    #[test]
    fn plating_is_true_only_for_plated_holes_and_vias_in_either_position() {
        use DruItemKind::*;
        let item = |kind| DruItem {
            net_id: 1,
            net_name: "signal",
            net_class: "Default",
            class_members: &[],
            kind,
            layers: &[],
        };
        let front = parse_dru_condition("A.isPlated()").unwrap();
        let other = parse_dru_condition("B.isPlated()").unwrap();
        let opposite = parse_dru_condition("!A.isPlated() && B.isPlated()").unwrap();
        for kind in [
            Via,
            ThroughHolePad,
            MechanicalPad,
            Pad,
            Hole,
            Track,
            Graphic,
            Zone,
        ] {
            let plated = matches!(kind, Via | ThroughHolePad);
            assert_eq!(eval_dru_expr(&front, &item(kind), None), plated);
            assert_eq!(
                eval_dru_expr(&other, &item(Track), Some(&item(kind))),
                plated
            );
            assert_eq!(
                eval_dru_expr(&opposite, &item(kind), Some(&item(Via))),
                !plated
            );
        }
        assert!(!eval_dru_expr(&other, &item(Via), None));
        for bad in [
            "A.isPlated",
            "isPlated()",
            "A.isPlated('yes')",
            "C.isPlated()",
        ] {
            assert!(parse_dru_condition(bad).is_err(), "{bad}");
        }
        assert!(parse_kicad_dru(
            br#"(version 1)
            (rule test (condition "B.isPlated()") (constraint hole_size (min 0.3mm)))"#
        )
        .is_err());
    }

    #[test]
    fn plated_geometry_respects_both_hole_clearances_and_fixed_drill_scope() {
        use DruItemKind::{Hole, ThroughHolePad, Track, Via};
        let mut q = layer_probe_input(serde_json::json!({}), "", "hole_clearance (min 0.1mm)");
        q.custom_rules = Some(r#"(version 1)
            (rule plated (condition "A.isPlated() && B.Type == 'Track' && A.Net != B.Net")
                (constraint hole_clearance (min 0.91mm)))
            (rule unplated (condition "!B.isPlated() && A.Type == 'Track' && A.Net != B.Net")
                (constraint hole_clearance (min 0.73mm)))
            (rule spacing (condition "A.isPlated() && B.isPlated() && A.Net != B.Net")
                (constraint clearance (min 0.82mm)))
            (rule drill (condition "A.isPlated()") (constraint hole_size (min 0.63mm)))
            (rule mechanical (condition "!A.isPlated()") (constraint hole_size (min 1.15mm)))
            (rule ring (condition "A.isPlated()") (constraint annular_width (min 0.28mm)))
            (rule castellated (condition "A.Type == 'Pad' && A.Fabrication_Property == 'Castellated pad'")
                (constraint hole_size (min 1.8mm)))"#.into());
        let e = resolve_effective_rules(&mut q).unwrap();
        e.validate().unwrap();
        let all = &q.layers;
        for (net, kind, clearance) in [
            (1, ThroughHolePad, 910_000),
            (1, Via, 910_000),
            (0, Hole, 730_000),
        ] {
            assert_eq!(
                e.pair_hole_clearance(net, kind, all, 2, Track, all),
                clearance
            );
            assert_eq!(
                e.pair_hole_clearance(2, Track, all, net, kind, all),
                clearance
            );
        }
        assert_eq!(
            e.pair_clearance(1, Via, 2, ThroughHolePad, "F.Cu", None),
            820_000
        );
        assert!(e.pair_clearance(1, Track, 2, ThroughHolePad, "F.Cu", None) < 820_000);
        let (diam, drill) = e.via_dims_for(1, false, all).unwrap();
        assert_eq!(drill, 630_000);
        assert!(diam >= drill + 560_000);
        let fixed = e.dru_rules.last().unwrap();
        assert!(matches!(
            fixed.constraint,
            DruConstraint::PadDrill {
                min_nm: 1_800_000,
                ..
            }
        ));
        assert!(fixed.constraint.native_grade_only());
        let mut broken = e.clone();
        broken.dru_rules.last_mut().unwrap().condition = None;
        assert!(broken.validate().is_err());
        let mut broken = e.clone();
        broken.dru_rules.last_mut().unwrap().constraint = DruConstraint::ViaDrill {
            min_nm: 300_000,
            max_nm: None,
        };
        assert!(broken.validate().is_err());
    }

    #[test]
    fn pad_fabrication_checks_never_admit_a_branch_that_can_affect_routing() {
        let prop = "A.Fabrication_Property == 'Castellated pad'";
        let pad = "A.Type == 'Pad'";
        let hole = "hole_size";
        for (condition, kind) in [
            (prop.to_owned(), hole),
            (format!("{pad} || {prop}"), hole),
            (format!("({pad} || A.isPlated()) && {prop}"), hole),
            (format!("!({pad} && {prop})"), hole),
            (format!("A.Type == 'P*' && {prop}"), hole),
            (format!("{pad} && {prop}"), "clearance"),
            (format!("{pad} && {prop}"), "hole_clearance"),
            (format!("{pad} && A.Fabrication_Property == ''"), hole),
        ] {
            let raw = format!(
                r#"(version 1) (rule probe (condition "{condition}") (constraint {kind} (min 0.65mm)))"#
            );
            let err = parse_kicad_dru(raw.as_bytes()).unwrap_err();
            assert_eq!(err.status, Status::Unsupported, "{raw}");
            assert!(
                err.reason.contains("Fabrication_Property"),
                "{}",
                err.reason
            );
        }
        let mixed = parse_kicad_dru(
            br#"(version 1)
            (rule probe (condition "A.Type == 'Pad' && A.Fabrication_Property == A.Type")
                (constraint hole_size (min 0.65mm)))"#,
        )
        .unwrap_err();
        assert_eq!(mixed.status, Status::Unsupported);
        assert!(mixed
            .reason
            .contains("comparison between different KiCad item properties"));
    }

    #[test]
    fn drilled_pad_clearance_observes_item_order_layer_and_hole_kind() {
        use DruItemKind::{Hole, Pad, ThroughHolePad, Track, Via};
        let mut q = layer_probe_input(serde_json::json!({}), "", "hole_clearance (min 0.1mm)");
        q.custom_rules=Some(r#"(version 1)
            (rule "through" (condition "B.Type == 'Pad' && B.Pad_Type == 'through-HOLE' && A.Type == 'Track'")
                (constraint hole_clearance (min 0.75mm)))
            (rule "mount" (condition "A.Type == 'Pad' && 'NPTH, mechanical' == A.Pad_Type && B.Type == 'Track'")
                (constraint hole_clearance (min 0.6mm)))
            (rule "inner" (layer inner) (severity warning)
                (condition "A.Pad_Type == 'Through-hole' && A.Net != B.Net")
                (constraint hole_clearance (min 0.85mm)))
            (rule "drill" (condition "A.Pad_Type == 'Through-hole' && B.Pad_Type == 'Through-hole'")
                (constraint hole_to_hole (min 1.2mm)))"#.into());
        let e = resolve_effective_rules(&mut q).unwrap();
        let front = &q.layers[..1];
        let inner = &q.layers[1..2];
        let all = &q.layers;
        for (id, kind, outer_gap, inner_gap) in [
            (1, ThroughHolePad, 750_000, 850_000),
            (0, Hole, 600_000, 600_000),
        ] {
            for (layers, expected) in [(front, outer_gap), (inner, inner_gap)] {
                assert_eq!(
                    e.pair_hole_clearance(id, kind, all, 2, Track, layers),
                    expected
                );
                assert_eq!(
                    e.pair_hole_clearance(2, Track, layers, id, kind, all),
                    expected
                );
            }
        }
        for kind in [Pad, Via, Hole] {
            assert!(e.pair_hole_clearance(1, kind, all, 2, Track, front) < 600_000);
        }
        assert_eq!(
            e.pair_hole_to_hole(1, ThroughHolePad, all, 2, ThroughHolePad, all),
            1_200_000
        );
        assert!(e.pair_hole_to_hole(1, ThroughHolePad, all, 0, Hole, all) < 1_200_000);
    }

    #[test]
    fn drilled_pad_inequality_requires_a_defined_attribute() {
        use DruItemKind::{Hole, Pad, ThroughHolePad, Track, Via};
        let mut q = layer_probe_input(
            serde_json::json!({}),
            r#"(condition "A.Pad_Type != 'Through-hole'")"#,
            "hole_clearance (min 0.75mm)",
        );
        let mut e = resolve_effective_rules(&mut q).unwrap();
        let cond = e.dru_rules[0].condition.as_ref().unwrap();
        for (kind, applies) in [
            (ThroughHolePad, false),
            (Hole, true),
            (Pad, true),
            (Via, false),
            (Track, false),
        ] {
            let item = e.make_item(0, kind, &q.layers);
            assert_eq!(eval_dru_expr(cond, &item, None), applies, "{kind:?}");
        }
        let p = e.make_item(1, ThroughHolePad, &q.layers);
        let n = e.make_item(0, Hole, &q.layers);
        assert!(eval_dru_expr(
            &parse_dru_condition("A.Type == B.Type").unwrap(),
            &p,
            Some(&n)
        ));
        assert!(!eval_dru_expr(
            &parse_dru_condition("A.Type == 'Hole'").unwrap(),
            &n,
            None
        ));
        // Direct effective-rule input must obey the same restrictions.
        e.dru_rules[0].condition = Some(DruExpr::Eq(
            DruValueExpr::Prop(Side::A, DruProp::PadType),
            DruValueExpr::StrLit("SMD".into()),
        ));
        assert_eq!(e.validate().unwrap_err().status, Status::Unsupported);
    }

    fn check_layer_clearances(aliases: &serde_json::Value, selector: &str, expected: [i64; 3]) {
        let eff = alias_probe(aliases.clone(), selector).unwrap();
        let clearance = |rules: &EffectiveRules| {
            ["F.Cu", "In1.Cu", "B.Cu"].map(|layer| {
                rules.pair_clearance(1, DruItemKind::Track, 2, DruItemKind::Track, layer, None)
            })
        };
        assert_eq!(clearance(&eff), expected, "{selector}");
        let reread = serde_json::from_slice(&serde_json::to_vec(&eff).unwrap()).unwrap();
        assert_eq!(clearance(&reread), expected, "{selector} after round trip");
    }

    #[test]
    fn native_layer_selectors_match_physical_and_display_names() {
        let aliases = serde_json::json!({"F.Cu":"top_copper", "B.Cu":"bottom_copper"});
        let on = 600_000;
        let off = 150_000;
        for (pattern, expected) in [
            ("F.Cu", [on, off, off]),
            ("top_copper", [on, off, off]),
            ("top_*", [on, off, off]),
            ("B.Cu", [off, off, on]),
            ("bottom?copper", [off, off, on]),
            ("*.Cu", [on, on, on]),
            ("*_copper", [on, off, on]),
            ("Top_copper", [off, off, off]),
            ("unknown", [off, off, off]),
        ] {
            for selector in [
                format!(r#"(layer "{pattern}")"#),
                format!(r#"(condition "A.Layer == '{pattern}'")"#),
                format!(r#"(condition "A.existsOnLayer('{pattern}')")"#),
                format!(r#"(condition "B.existsOnLayer('{pattern}')")"#),
            ] {
                check_layer_clearances(&aliases, &selector, expected);
            }
            let reversed = format!(r#"(condition "'{pattern}' == B.Layer")"#);
            let literal = if pattern.contains(['*', '?']) {
                [off; 3]
            } else {
                expected
            };
            check_layer_clearances(&aliases, &reversed, literal);
        }
        check_layer_clearances(
            &aliases,
            r#"(condition "A.NetName == 'top_copper' && (A.Layer != 'top_*' || B.existsOnLayer('top?copper'))")"#,
            [on, on, on],
        );
        check_layer_clearances(&serde_json::json!({}), r#"(layer "F.Cu")"#, [on, off, off]);
    }

    #[test]
    fn layer_alias_collisions_and_quoted_group_names() {
        let on = 600_000;
        let off = 150_000;
        let aliases = serde_json::json!({"F.Cu":"outer", "B.Cu":"In1.Cu"});
        for (selector, expected) in [
            ("(layer outer)", [on, off, on]),
            ("(layer inner)", [off, on, off]),
            (r#"(layer "outer")"#, [on, off, off]),
            (r#"(condition "A.existsOnLayer('outer')")"#, [on, off, off]),
            (r#"(condition "B.Layer == 'outer'")"#, [on, off, off]),
            (r#"(layer "inner")"#, [off, off, off]),
            (r#"(layer "In1.Cu")"#, [off, on, on]),
            (r#"(condition "B.Layer == 'In1.Cu'")"#, [off, on, on]),
        ] {
            check_layer_clearances(&aliases, selector, expected);
        }
        check_layer_clearances(
            &serde_json::json!({"F.Cu":"plane", "B.Cu":"plane"}),
            r#"(condition "A.existsOnLayer('plane')")"#,
            [on, off, on],
        );
    }

    #[test]
    fn native_via_layer_property_span_and_padstack_rules() {
        let aliases = serde_json::json!({"F.Cu":"top", "B.Cu":"bottom"});
        let stack = ["F.Cu", "In1.Cu", "In2.Cu", "B.Cu"].map(String::from);
        let spans = [
            &stack[..],
            &stack[..2],
            &stack[1..3],
            &stack[2..],
            &stack[..2],
        ];
        let all = [true; 5];
        let none = [false; 5];
        let top = [true, true, false, false, true];
        let bottom = [true, false, false, true, false];
        for (selector, sizes, disallowed) in [
            (r#"(layer "top")"#, all, top),
            (r#"(layer "bottom")"#, none, bottom),
            (r#"(condition "A.Type == 'Via'")"#, all, all),
            (r#"(condition "A.Layer == 'top'")"#, none, none),
            (r#"(condition "A.Layer != 'top'")"#, none, none),
            (r#"(condition "!(A.Layer == 'top')")"#, all, all),
            (r#"(condition "!(A.Layer != 'top')")"#, all, all),
            (r#"(condition "A.existsOnLayer('top')")"#, top, top),
            (r#"(condition "A.existsOnLayer('bottom')")"#, bottom, bottom),
            (r#"(condition "A.Layer == A.Layer")"#, none, none),
        ] {
            let mut input =
                layer_probe_input(aliases.clone(), selector, "via_diameter (min 1.0mm)");
            let diameter = resolve_effective_rules(&mut input).unwrap();
            let mut input =
                layer_probe_input(aliases.clone(), selector, "annular_width (min 0.35mm)");
            let annulus = resolve_effective_rules(&mut input).unwrap();
            let mut input = layer_probe_input(aliases.clone(), selector, "disallow via");
            let disallow = resolve_effective_rules(&mut input).unwrap();
            for (index, span) in spans.iter().enumerate() {
                let expected = if sizes[index] { 1_000_000 } else { 600_000 };
                for rules in [&diameter, &annulus] {
                    assert_eq!(
                        rules.via_dims_for(1, index == 4, span).unwrap().0,
                        expected,
                        "{selector}, {span:?}"
                    );
                }
                assert_eq!(
                    disallow.disallow_via_on(1, span),
                    disallowed[index],
                    "{selector}, {span:?}"
                );
            }
        }
    }

    #[test]
    fn copper_clearance_uses_via_span_on_encounter_layer() {
        use crate::{Engine, Via, ViaKind};
        let aliases = serde_json::json!({"F.Cu":"top", "B.Cu":"bottom"});
        let selector =
            r#"(layer "bottom") (condition "A.Type == 'Via' && A.existsOnLayer('top')")"#;
        let mut input = layer_probe_input(aliases, selector, "clearance (min 0.6mm)");
        let mut via = Via {
            id: "0f422dfe-1ecc-4bf8-8624-b6a9175d1af7".into(),
            net: 1,
            at: [5_000_000, 5_000_000],
            diameter_nm: 600_000,
            drill_nm: 300_000,
            start_layer: "F.Cu".into(),
            end_layer: "B.Cu".into(),
            kind: ViaKind::Through,
            locked: true,
        };
        for (kind, start, legal) in [
            (ViaKind::Through, "F.Cu", false),
            (ViaKind::BlindBuried, "In2.Cu", true),
        ] {
            via.kind = kind;
            via.start_layer = start.into();
            input.vias = vec![via.clone()];
            let engine = Engine::new(input.clone()).unwrap();
            assert_eq!(
                engine
                    .legal_edge_on_layer(2, "B.Cu", [4_000_000, 5_700_000], [6_000_000, 5_700_000])
                    .unwrap(),
                legal
            );
        }
    }

    #[test]
    fn mask_membership_requires_per_item_solder_openings() {
        let aliases = serde_json::json!({"F.Mask":"solder_front"});
        for pattern in ["F.Mask", "*.Mask", "solder_front"] {
            let expr = format!(r#"(condition "A.existsOnLayer('{pattern}')")"#);
            let error = alias_probe(aliases.clone(), &expr).unwrap_err();
            assert_eq!(error.status, Status::Unsupported, "{pattern}");
            let clause = format!(r#"(layer "{pattern}")"#);
            let mut input = layer_probe_input(aliases.clone(), &clause, "disallow via");
            let eff = resolve_effective_rules(&mut input).unwrap();
            let span = ["F.Cu".into(), "B.Cu".into()];
            assert!(!eff.disallow_via_on(1, &span));
            let mut input = layer_probe_input(aliases.clone(), &clause, "disallow track");
            assert_eq!(
                resolve_effective_rules(&mut input).unwrap_err().status,
                Status::Unsupported
            );
            let expr = format!(r#"(condition "A.Type == 'Via' && !A.existsOnLayer('{pattern}')")"#);
            let eff = alias_probe(aliases.clone(), &expr).unwrap();
            assert_eq!(
                eff.pair_clearance_on_layer(
                    (1, DruItemKind::Via, &span),
                    (2, DruItemKind::Track, &span[1..]),
                    "B.Cu",
                    None
                ),
                600_000
            );
        }
        let mut input =
            layer_probe_input(aliases.clone(), r#"(layer "F.Cu")"#, "via_count (max 2)");
        assert_eq!(
            resolve_effective_rules(&mut input).unwrap_err().status,
            Status::Unsupported
        );
        let expr = r#"(condition "A.existsOnLayer('F.*')")"#;
        check_layer_clearances(&aliases, expr, [600_000, 150_000, 150_000]);
    }

    #[test]
    fn reject_invalid_layer_alias_map() {
        for aliases in [
            serde_json::json!({"F.Cu":""}),
            serde_json::json!({"In3.Cu":"power"}),
        ] {
            assert_eq!(
                alias_probe(aliases, "").unwrap_err().status,
                Status::Invalid
            );
        }
    }

    #[test]
    fn caller_effective_rules_missing_net0_or_invalid_bounds_returns_invalid() {
        let mut inp: Input = serde_json::from_value(serde_json::json!({
            "version": 1,
            "source_id": "a".repeat(64),
            "layer": "F.Cu",
            "bounds": {"min": [0, 0], "max": [1_000_000, 1_000_000]},
            "nets": [{"id": 0, "name": ""}, {"id": 1, "name": "N"}],
            "pads": [],
            "tracks": [],
            "max_expansions": 100
        }))
        .unwrap();
        let base_rules = Rules {
            width_nm: 200_000,
            clearance_nm: 200_000,
            grid_nm: 100_000,
            edge_clearance_nm: 200_000,
            hole_clearance_nm: 0,
            same_net_hole_clearance_nm: 0,
            solder_mask_expansion_nm: 0,
            solder_mask_min_width_nm: 0,
            solder_mask_to_copper_clearance_nm: 0,
        };
        let mut eff = EffectiveRules::from_uniform_rules(base_rules, &inp.nets);
        eff.net_rules.remove(&0);
        inp.effective_rules = Some(eff);
        let err = resolve_effective_rules(&mut inp).unwrap_err();
        assert_eq!(err.status, Status::Invalid);

        let mut eff2 = EffectiveRules::from_uniform_rules(base_rules, &inp.nets);
        eff2.net_rules.get_mut(&0).unwrap().width_nm = 0;
        inp.effective_rules = Some(eff2);
        let err2 = resolve_effective_rules(&mut inp).unwrap_err();
        assert_eq!(err2.status, Status::Invalid);

        let mut eff3 = EffectiveRules::from_uniform_rules(base_rules, &inp.nets);
        eff3.max_pair_clearance_nm = -1;
        inp.effective_rules = Some(eff3);
        let err3 = resolve_effective_rules(&mut inp).unwrap_err();
        assert_eq!(err3.status, Status::Invalid);
    }

    #[test]
    fn effective_rules_max_via_diameter_includes_layer_scoped_annular_and_drill() {
        let mut inp: Input = serde_json::from_value(serde_json::json!({
            "version": 1,
            "source_id": "b".repeat(64),
            "layer": "F.Cu",
            "layers": ["F.Cu", "B.Cu"],
            "bounds": {"min": [0, 0], "max": [10_000_000, 10_000_000]},
            "rules": {
                "width_nm": 100_000,
                "clearance_nm": 100_000,
                "grid_nm": 100_000,
                "edge_clearance_nm": 100_000,
                "hole_clearance_nm": 0,
                "same_net_hole_clearance_nm": 0,
                "solder_mask_expansion_nm": 0,
                "solder_mask_min_width_nm": 0,
                "solder_mask_to_copper_clearance_nm": 0
            },
            "nets": [{"id": 0, "name": ""}, {"id": 1, "name": "N"}],
            "pads": [],
            "tracks": [],
            "max_expansions": 100
        }))
        .unwrap();
        inp.project_rules = Some(
            serde_json::json!({
                "meta": {"version": 3},
                "board": {"design_settings": {"rules": {"allow_microvias": false}}},
                "net_settings": {"classes": [{
                    "name": "Default",
                    "track_width": 0.1,
                    "clearance": 0.1,
                    "via_diameter": 0.2,
                    "via_drill": 0.2
                }]}
            })
            .to_string(),
        );
        inp.custom_rules = Some(
            "(version 1)\n(rule \"ann\" (layer \"F.Cu\") (constraint annular_width (min 1.0mm)))"
                .into(),
        );
        let eff = resolve_effective_rules(&mut inp).unwrap();
        assert!(
            eff.max_via_diameter_nm >= 2_200_000,
            "got {}",
            eff.max_via_diameter_nm
        );

        inp.custom_rules = Some(
            "(version 1)\n(rule \"drl\" (layer \"B.Cu\") (constraint hole_size (min 0.9mm)))"
                .into(),
        );
        let eff2 = resolve_effective_rules(&mut inp).unwrap();
        assert!(
            eff2.max_via_diameter_nm >= 900_000,
            "got {}",
            eff2.max_via_diameter_nm
        );
    }

    #[test]
    fn effective_rules_validate_rejects_understated_max_bounds_and_invalid_dru_rules() {
        let base_inp = || -> Input {
            serde_json::from_value(serde_json::json!({
                "version": 1,
                "source_id": "c".repeat(64),
                "layer": "F.Cu",
                "layers": ["F.Cu", "B.Cu"],
                "bounds": {"min": [0, 0], "max": [10_000_000, 10_000_000]},
                "nets": [{"id": 0, "name": ""}, {"id": 1, "name": "SIG"}],
                "pads": [],
                "tracks": [],
                "max_expansions": 100
            }))
            .unwrap()
        };
        let base_rules = Rules {
            width_nm: 200_000,
            clearance_nm: 200_000,
            grid_nm: 100_000,
            edge_clearance_nm: 200_000,
            hole_clearance_nm: 100_000,
            same_net_hole_clearance_nm: 0,
            solder_mask_expansion_nm: 0,
            solder_mask_min_width_nm: 0,
            solder_mask_to_copper_clearance_nm: 0,
        };
        let valid_eff = EffectiveRules::from_uniform_rules(base_rules, &base_inp().nets);
        valid_eff.validate().unwrap();

        // Challenger 2 probes: understated max_pair_clearance_nm, max_hole_to_hole_nm, max_hole_clearance_nm
        let mut e1 = valid_eff.clone();
        e1.net_rules.get_mut(&1).unwrap().clearance_nm = 400_000;
        e1.max_pair_clearance_nm = 0;
        assert_eq!(e1.validate().unwrap_err().status, Status::Invalid);

        let mut e2 = valid_eff.clone();
        e2.minimums.min_hole_to_hole_nm = 1_500_000;
        e2.net_rules.get_mut(&1).unwrap().hole_to_hole_nm = 1_500_000;
        e2.max_hole_to_hole_nm = 0;
        assert_eq!(e2.validate().unwrap_err().status, Status::Invalid);

        let mut e3 = valid_eff.clone();
        e3.minimums.min_hole_clearance_nm = 500_000;
        e3.net_rules.get_mut(&1).unwrap().hole_clearance_nm = 500_000;
        e3.max_hole_clearance_nm = 0;
        assert_eq!(e3.validate().unwrap_err().status, Status::Invalid);

        // max_edge_clearance_nm, max_track_width_nm, max_via_diameter_nm
        let mut e4 = valid_eff.clone();
        e4.net_rules.get_mut(&1).unwrap().edge_clearance_nm = 300_000;
        assert_eq!(e4.validate().unwrap_err().status, Status::Invalid);

        let mut e5 = valid_eff.clone();
        e5.net_rules.get_mut(&1).unwrap().width_nm = 350_000;
        assert_eq!(e5.validate().unwrap_err().status, Status::Invalid);

        let mut e6 = valid_eff.clone();
        e6.net_rules.get_mut(&1).unwrap().via_diameter_nm = 900_000;
        assert_eq!(e6.validate().unwrap_err().status, Status::Invalid);

        // Layer-scoped DRU annular_width inflating required via diameter
        let mut e6_dru = valid_eff.clone();
        e6_dru.dru_rules.push(DruRule {
            name: "ann".into(),
            layer: Some("F.Cu".into()),
            condition: None,
            constraint: DruConstraint::AnnularWidth { min_nm: 500_000 },
            severity: DruSeverity::Error,
        });
        assert_eq!(e6_dru.validate().unwrap_err().status, Status::Invalid);

        // Invalid dru_rules values (negative or min > max)
        let mut e_neg_dru = valid_eff.clone();
        e_neg_dru.dru_rules.push(DruRule {
            name: "neg".into(),
            layer: None,
            condition: None,
            constraint: DruConstraint::Clearance { min_nm: -1 },
            severity: DruSeverity::Ignore,
        });
        assert_eq!(e_neg_dru.validate().unwrap_err().status, Status::Invalid);

        let mut e_bad_range = valid_eff.clone();
        e_bad_range.dru_rules.push(DruRule {
            name: "range".into(),
            layer: None,
            condition: None,
            constraint: DruConstraint::TrackWidth {
                min_nm: 400_000,
                max_nm: Some(200_000),
            },
            severity: DruSeverity::Error,
        });
        e_bad_range.max_track_width_nm = 400_000;
        assert_eq!(e_bad_range.validate().unwrap_err().status, Status::Invalid);

        // Positive controls:
        // 1) DruSeverity::Ignore does not require max_pair_clearance_nm bump
        let mut e_ign = valid_eff.clone();
        e_ign.dru_rules.push(DruRule {
            name: "ign".into(),
            layer: None,
            condition: None,
            constraint: DruConstraint::Clearance { min_nm: 5_000_000 },
            severity: DruSeverity::Ignore,
        });
        e_ign.validate().unwrap();

        // 2) allow_microvias=false with larger microvia_diameter_nm still passes validate()
        let mut e_no_micro = valid_eff.clone();
        e_no_micro.allow_microvias = false;
        e_no_micro.max_via_diameter_nm = 200_000;
        for nr in e_no_micro.net_rules.values_mut() {
            nr.via_diameter_nm = 200_000;
            nr.via_drill_nm = 100_000;
            nr.microvia_diameter_nm = 1_000_000;
            nr.microvia_drill_nm = 500_000;
        }
        e_no_micro.validate().unwrap();

        // 3) hole_to_hole_active=false does not require min_hole_to_hole_nm bump
        let mut e_h2h_off = valid_eff.clone();
        e_h2h_off.minimums.hole_to_hole_active = false;
        e_h2h_off.minimums.min_hole_to_hole_nm = 2_000_000;
        e_h2h_off.max_hole_to_hole_nm = 0;
        e_h2h_off.validate().unwrap();

        // Task 3: via_drill_nm == 0, via_drill_nm >= via_diameter_nm, allow_microvias=true invalid microvia dims,
        // width_nm > MAX_NM, and > 2*MAX_NM upper bounds.
        let mut e_zero_drill = valid_eff.clone();
        e_zero_drill.net_rules.get_mut(&1).unwrap().via_drill_nm = 0;
        assert_eq!(e_zero_drill.validate().unwrap_err().status, Status::Invalid);

        let mut e_drill_eq_diam = valid_eff.clone();
        e_drill_eq_diam.net_rules.get_mut(&1).unwrap().via_drill_nm = 600_000;
        e_drill_eq_diam
            .net_rules
            .get_mut(&1)
            .unwrap()
            .via_diameter_nm = 600_000;
        assert_eq!(
            e_drill_eq_diam.validate().unwrap_err().status,
            Status::Invalid
        );

        let mut e_zero_micro = valid_eff.clone();
        e_zero_micro.allow_microvias = true;
        e_zero_micro
            .net_rules
            .get_mut(&1)
            .unwrap()
            .microvia_diameter_nm = 0;
        e_zero_micro
            .net_rules
            .get_mut(&1)
            .unwrap()
            .microvia_drill_nm = 0;
        assert_eq!(e_zero_micro.validate().unwrap_err().status, Status::Invalid);

        let mut e_micro_eq = valid_eff.clone();
        e_micro_eq.allow_microvias = true;
        e_micro_eq
            .net_rules
            .get_mut(&1)
            .unwrap()
            .microvia_diameter_nm = 300_000;
        e_micro_eq.net_rules.get_mut(&1).unwrap().microvia_drill_nm = 300_000;
        assert_eq!(e_micro_eq.validate().unwrap_err().status, Status::Invalid);

        let mut e_wide_track = valid_eff.clone();
        e_wide_track.net_rules.get_mut(&1).unwrap().width_nm = MAX_NM + 1;
        e_wide_track.max_track_width_nm = MAX_NM + 1;
        assert_eq!(e_wide_track.validate().unwrap_err().status, Status::Invalid);

        let mut e_huge_max = valid_eff.clone();
        e_huge_max.max_pair_clearance_nm = 2 * MAX_NM + 1;
        assert_eq!(e_huge_max.validate().unwrap_err().status, Status::Invalid);

        let mut e_via_drill_dru = valid_eff;
        e_via_drill_dru.dru_rules.push(DruRule {
            name: "big_drill".into(),
            layer: None,
            condition: None,
            constraint: DruConstraint::ViaDrill {
                min_nm: 600_000,
                max_nm: None,
            },
            severity: DruSeverity::Error,
        });
        assert_eq!(
            e_via_drill_dru
                .via_dims_for(1, false, &["F.Cu".into(), "B.Cu".into()])
                .unwrap_err()
                .status,
            Status::Unroutable
        );
    }

    #[test]
    fn use_height_precedence_and_board_thickness_validation() {
        let mut inp: Input = serde_json::from_value(serde_json::json!({
            "version": 1,
            "source_id": "d".repeat(64),
            "layer": "F.Cu",
            "layers": ["F.Cu", "B.Cu"],
            "bounds": {"min": [0, 0], "max": [10_000_000, 10_000_000]},
            "nets": [{"id": 0, "name": ""}, {"id": 1, "name": "SIG"}],
            "pads": [],
            "tracks": [],
            "board_design_settings": {
                "use_height_for_length_calcs": true,
                "board_thickness_nm": 1_600_000,
                "outer_solder_mask_thickness_nm": 20_000
            },
            "max_expansions": 100
        }))
        .unwrap();
        // Omitted in .kicad_pro -> falls back to board_design_settings (true)
        inp.project_rules = Some(
            serde_json::json!({
                "meta": {"version": 3},
                "board": {"design_settings": {"rules": {}}}
            })
            .to_string(),
        );
        let eff_omit = resolve_effective_rules(&mut inp).unwrap();
        assert!(eff_omit.use_height_for_length_calcs);
        assert_eq!(eff_omit.board_thickness_nm, Some(1_600_000));
        assert_eq!(eff_omit.outer_solder_mask_thickness_nm, Some(20_000));

        // Explicit false in .kicad_pro design_settings.rules overrides board_design_settings true
        inp.project_rules = Some(
            serde_json::json!({
                "meta": {"version": 3},
                "board": {"design_settings": {"rules": {"use_height_for_length_calcs": false}}}
            })
            .to_string(),
        );
        let eff_false = resolve_effective_rules(&mut inp).unwrap();
        assert!(!eff_false.use_height_for_length_calcs);

        // use_height_for_length_calcs outside .rules is ignored by KiCad 10.0.8
        inp.project_rules = Some(
            serde_json::json!({
                "meta": {"version": 3},
                "board": {
                    "design_settings": {
                        "use_height_for_length_calcs": false,
                        "rules": {}
                    }
                }
            })
            .to_string(),
        );
        let eff_ds_ignored = resolve_effective_rules(&mut inp).unwrap();
        assert!(eff_ds_ignored.use_height_for_length_calcs);

        // Invalid board_thickness_nm (0) and mask > board_thickness fail closed
        inp.board_design_settings
            .as_mut()
            .unwrap()
            .board_thickness_nm = Some(0);
        assert_eq!(
            resolve_effective_rules(&mut inp).unwrap_err().status,
            Status::Invalid
        );
        inp.board_design_settings
            .as_mut()
            .unwrap()
            .board_thickness_nm = Some(10_000);
        inp.board_design_settings
            .as_mut()
            .unwrap()
            .outer_solder_mask_thickness_nm = Some(20_000);
        assert_eq!(
            resolve_effective_rules(&mut inp).unwrap_err().status,
            Status::Invalid
        );
    }

    #[test]
    fn via_overrides_strict_signal_layer_parsing() {
        let pro = serde_json::json!({
            "meta": {"version": 3},
            "tuning_profiles": {
                "tuning_profiles_impedance_geometric": [{
                    "profile_name": "P1",
                    "type": 0,
                    "target_impedance": 50,
                    "enable_time_domain_tuning": true,
                    "via_prop_delay": 7_500_000,
                    "layer_entries": [{"signal_layer": "F.Cu", "width": 250_000, "delay": 6_000_000}],
                    "via_overrides": [{
                        "start_layer": "F.Cu",
                        "end_layer": "In2.Cu",
                        "via_layer_from": "F.Cu",
                        "via_layer_to": "B.Cu",
                        "via_diameter": 500_000,
                        "delay": 90_000_000
                    }]
                }]
            }
        })
        .to_string();
        let parsed = parse_kicad_pro(pro.as_bytes()).unwrap();
        let ov = &parsed.tuning_profiles[0].via_overrides[0];
        assert_eq!(ov.signal_layer_from, "");
        assert_eq!(ov.signal_layer_to, "");
        assert_eq!(ov.via_layer_from, "F.Cu");
        assert_eq!(ov.via_layer_to, "B.Cu");
        assert_eq!(ov.via_diameter_nm, 500_000);
        assert_eq!(ov.delay_as, 90_000_000);
    }

    #[test]
    fn tuning_profiles_float_and_malformed_numeric_fields() {
        let mk_pro =
            |via_prop_delay: serde_json::Value, le: serde_json::Value, vo: serde_json::Value| {
                serde_json::json!({
                    "meta": {"version": 3},
                    "tuning_profiles": {
                        "tuning_profiles_impedance_geometric": [{
                            "profile_name": "P1",
                            "type": 0.0,
                            "target_impedance": 50.0,
                            "enable_time_domain_tuning": true,
                            "via_prop_delay": via_prop_delay,
                            "layer_entries": [le],
                            "via_overrides": [vo]
                        }]
                    }
                })
                .to_string()
            };
        let valid = mk_pro(
            serde_json::json!(9e7),
            serde_json::json!({
                "signal_layer": "F.Cu",
                "width": 250_000.0,
                "diff_pair_gap": 150_000.0,
                "delay": 6_000_000.6
            }),
            serde_json::json!({
                "signal_layer_from": "F.Cu",
                "signal_layer_to": "In2.Cu",
                "via_layer_from": "F.Cu",
                "via_layer_to": "B.Cu",
                "via_diameter": 600_000.0,
                "delay": 90_000_000.6
            }),
        );
        let parsed = parse_kicad_pro(valid.as_bytes()).unwrap();
        let prof = &parsed.tuning_profiles[0];
        assert_eq!(prof.target_impedance_ohm, 50);
        assert_eq!(prof.via_prop_delay_as_per_mm, 90_000_000);
        assert_eq!(prof.layer_entries[0].width_nm, 250_000);
        assert_eq!(prof.layer_entries[0].diff_pair_gap_nm, 150_000);
        assert_eq!(prof.layer_entries[0].delay_as_per_mm, 6_000_001);
        assert_eq!(prof.via_overrides[0].via_diameter_nm, 600_000);
        assert_eq!(prof.via_overrides[0].delay_as, 90_000_001);

        let ok_le =
            serde_json::json!({"signal_layer": "F.Cu", "width": 250_000, "delay": 6_000_000});
        let ok_vo = serde_json::json!({
            "signal_layer_from": "F.Cu",
            "signal_layer_to": "B.Cu",
            "via_layer_from": "F.Cu",
            "via_layer_to": "B.Cu",
            "delay": 90_000_000
        });
        for bad_delay in [
            serde_json::json!(-1.0),
            serde_json::json!(-0.4),
            serde_json::json!("90000000"),
            serde_json::Value::Null,
            serde_json::json!(true),
        ] {
            let bad_vo = serde_json::json!({
                "signal_layer_from": "F.Cu",
                "signal_layer_to": "B.Cu",
                "via_layer_from": "F.Cu",
                "via_layer_to": "B.Cu",
                "delay": bad_delay
            });
            let s = mk_pro(serde_json::json!(7_500_000), ok_le.clone(), bad_vo);
            assert_eq!(
                parse_kicad_pro(s.as_bytes()).unwrap_err().status,
                Status::Invalid
            );
        }
        // Omitted via_overrides[].delay must fail closed Invalid
        let missing_delay_vo = serde_json::json!({
            "signal_layer_from": "F.Cu",
            "signal_layer_to": "B.Cu",
            "via_layer_from": "F.Cu",
            "via_layer_to": "B.Cu"
        });
        let s_missing = mk_pro(
            serde_json::json!(7_500_000),
            ok_le.clone(),
            missing_delay_vo,
        );
        assert_eq!(
            parse_kicad_pro(s_missing.as_bytes()).unwrap_err().status,
            Status::Invalid
        );
        // Negative float on via_prop_delay and layer_entries[].delay must also fail Invalid
        let s_bad_vp = mk_pro(serde_json::json!(-0.4), ok_le, ok_vo.clone());
        assert_eq!(
            parse_kicad_pro(s_bad_vp.as_bytes()).unwrap_err().status,
            Status::Invalid
        );
        let bad_le = serde_json::json!({"signal_layer": "F.Cu", "width": 250_000, "delay": -0.4});
        let s_bad_le = mk_pro(serde_json::json!(7_500_000), bad_le, ok_vo);
        assert_eq!(
            parse_kicad_pro(s_bad_le.as_bytes()).unwrap_err().status,
            Status::Invalid
        );
    }
}
