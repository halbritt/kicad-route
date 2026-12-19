//! Optional KiCad single-stroke labels. Read the user's exact
//! Newstroke data. Only simple centered, axis-aligned labels are eligible.
use super::*;
use std::sync::OnceLock;

// Limit glyph expansion across the whole board, including repeated labels.
pub(super) const MAX_STROKES: usize = 65_536;

pub(super) fn supported_version(root: &SexprNode<'_>) -> bool {
    root.find_child("version")
        .is_some_and(|n| n.children().len() == 1 && n.children()[0].is_atom("20260206"))
}

struct Glyph {
    advance: f64,
    lines: Vec<[[f64; 2]; 2]>,
}

fn load() -> Option<Vec<Glyph>> {
    let path = std::env::var_os("KICAD_ROUTE_STROKE_FONT")?;
    let data = read_bounded_regular(Path::new(&path), 4_000_000, "stroke definitions").ok()?;
    // KiCad 10.0.9 common/newstroke_font.cpp. The format and the metrics
    // below were checked against this exact data set.
    if sha256_hex(&data) != "dd686d654166869bad4866b107c81e538736c057721ddbf70036a50d8e844de9" {
        return None;
    }
    decode(std::str::from_utf8(&data).ok()?)
}

fn decode(source: &str) -> Option<Vec<Glyph>> {
    let mut glyphs = Vec::with_capacity(95);
    let rows = source
        .split_once("/* // BASIC LATIN")?
        .1
        .lines()
        .skip(1)
        .take(95);
    // Perform the bearing subtraction in the font's normalized space.
    // Changing the order of these operations can move endpoints by 1 nm.
    let scale = 1.0 / 21.0;
    let axis = |v: u8| (i32::from(v) - 82) as f64 * scale;
    for row in rows {
        let text = row
            .trim()
            .strip_prefix('"')?
            .split_once("\",")?
            .0
            .replace("\\\\", "\\");
        let raw = text.as_bytes();
        if raw.len() < 2 || raw.len() % 2 != 0 {
            return None;
        }
        let left = axis(raw[0]);
        let mut lines = vec![];
        let mut prev = None;
        for pair in raw[2..].chunks_exact(2) {
            if pair == b" R" {
                prev = None;
                continue;
            }
            let p = [
                axis(pair[0]) - left,
                (i32::from(pair[1]) - 90) as f64 * scale,
            ];
            if let Some(a) = prev {
                lines.push([a, p]);
            }
            prev = Some(p);
        }
        glyphs.push(Glyph {
            advance: axis(raw[1]) - left,
            lines,
        });
    }
    (glyphs.len() == 95).then_some(glyphs)
}

pub(super) struct Label<'a> {
    font: &'a [Glyph],
    text: &'a str,
    layer: &'a str,
    id: [u8; 16],
    pos: Point,
    angle: i64,
    mirror: bool,
    size: Point,
    pen: i64,
    pub(super) count: usize,
}

fn exact_pair(node: &SexprNode<'_>) -> Option<Point> {
    let [x, y] = node.children() else { return None };
    Some([
        parse_mm_to_nm(x.as_str()?, true).ok()?,
        parse_mm_to_nm(y.as_str()?, true).ok()?,
    ])
}

impl<'a> Label<'a> {
    pub(super) fn parse(node: &'a SexprNode<'_>) -> Option<Self> {
        // Each route-native process uses a single, explicitly selected font.
        static FONT: OnceLock<Option<Vec<Glyph>>> = OnceLock::new();
        Self::with_font(node, FONT.get_or_init(load).as_deref()?)
    }

    fn with_font(node: &'a SexprNode<'_>, font: &'a [Glyph]) -> Option<Self> {
        // Exact field counts plus all required lookups exclude duplicate
        // properties as well as new effects whose semantics we do not know.
        if node.find_child("layer")?.children().len() != 1
            || node.find_child("uuid")?.children().len() != 1
        {
            return None;
        }
        let layer = node_layer_name(node)?;
        let fields = node.children();
        let text = match node.head()? {
            "gr_text" if is_copper_layer_name(layer) && fields.len() == 5 => fields[0].as_str()?,
            "fp_text" if is_mask_layer_name(layer) && fields.first()?.is_atom("user") => {
                let unlocked = node.find_child("unlocked");
                if fields.len() != 6 + usize::from(unlocked.is_some())
                    || unlocked.is_some_and(|v| {
                        v.children().len() != 1 || parse_yes_no_flag(v) != Some(true)
                    })
                {
                    return None;
                }
                fields[1].as_str()?
            }
            _ => return None,
        };
        if text.len() > 128
            || text.is_empty()
            || text.split('\n').any(|s| s.is_empty() || s.trim() != s)
            || !text
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b" +-./:>=\n".contains(&b))
        {
            return None;
        }
        let id = parse_uuid_bytes(&parse_uuid_node(node)?)?;
        if id == [0; 16] {
            return None;
        }
        let at = node.find_child("at")?.children();
        let angle = match at {
            [_, _] => 0,
            [_, _, a] => match a.as_str()? {
                "0" => 0,
                "90" => 90000,
                "180" => 180000,
                "270" => 270000,
                _ => return None,
            },
            _ => return None,
        };
        // Footprint labels default to keep-upright. KiCad folds the
        // two upside-down quarter turns into the range (-90, 90].
        let angle = if node.head() == Some("fp_text") && node.find_child("unlocked").is_none() {
            angle % 180_000
        } else {
            angle
        };
        let pos = [
            parse_mm_to_nm(at[0].as_str()?, true).ok()?,
            parse_mm_to_nm(at[1].as_str()?, true).ok()?,
        ];
        if pos.iter().any(|v| v.unsigned_abs() > 500_000_000) {
            return None;
        }
        let effects = node.find_child("effects")?;
        let mirror = if let Some(j) = effects.find_child("justify") {
            if j.children().len() != 1 || !j.children()[0].is_atom("mirror") {
                return None;
            }
            true
        } else {
            false
        };
        let style = effects.find_child("font")?;
        if effects.children().len() != 1 + usize::from(mirror) || style.children().len() != 2 {
            return None;
        }
        // KiCad writes (size height width), in that order.
        let [h, w] = exact_pair(style.find_child("size")?)?;
        let [stroke] = style.find_child("thickness")?.children() else {
            return None;
        };
        let pen = parse_mm_to_nm(stroke.as_str()?, true).ok()?;
        if !(100_000..=4_000_000).contains(&h)
            || !(100_000..=4_000_000).contains(&w)
            || !(1_000..=w.min(h) / 4).contains(&pen)
        {
            return None;
        }
        let count = text
            .bytes()
            .filter(|&b| b != b'\n')
            .map(|b| font[usize::from(b - 32)].lines.len())
            .sum();
        Some(Self {
            font,
            text,
            layer,
            id,
            pos,
            angle,
            mirror,
            size: [h, w],
            pen,
            count,
        })
    }

    // The label's anchor is local to the footprint. The stored text angle
    // and mirror flag already describe how KiCad draws it on the board.
    pub(super) fn on_footprint(mut self, fp: &SexprNode<'_>) -> Option<Self> {
        if !is_mask_layer_name(self.layer) || fp.find_children("at").count() != 1 {
            return None;
        }
        let at = fp.find_child("at")?.children();
        let angle = match at {
            [_, _] => 0,
            [_, _, a] => match a.as_str()? {
                "0" => 0,
                "90" => 90_000,
                "180" | "-180" => 180_000,
                "270" | "-90" => 270_000,
                _ => return None,
            },
            _ => return None,
        };
        let origin = [
            parse_mm_to_nm(at[0].as_str()?, true).ok()?,
            parse_mm_to_nm(at[1].as_str()?, true).ok()?,
        ];
        if origin.iter().any(|n| n.unsigned_abs() > 500_000_000) {
            return None;
        }
        self.pos = transform_pt(self.pos, origin, angle);
        Some(self)
    }

    pub(super) fn render(self) -> Option<Vec<CopperGraphic>> {
        let Self {
            font,
            text,
            layer,
            id,
            pos,
            angle,
            mirror,
            size: [h, w],
            pen,
            count,
        } = self;
        // Fixed single-stroke metrics and centered baseline in integer board units.
        let row = ((h as f64 * 1.68) * 0.9583) as i64;
        let height = (h as f64 * 1.17) as i64 + (text.lines().count() as i64 - 1) * row;
        let mut cursor_y = pos[1] + (h as f64 - pen as f64 * 0.052) as i64 - height / 2;
        let [ox, oy] = pos.map(|v| v as f64);
        let mut graphics = Vec::with_capacity(count);
        for line in text.split('\n') {
            let letter = |b: u8| &font[usize::from(b - 32)];
            let advance = |b: u8| (letter(b).advance * w as f64).round() as i64;
            let mut cursor_x = pos[0] - line.bytes().map(advance).sum::<i64>() / 2;
            for b in line.bytes() {
                for segment in &letter(b).lines {
                    let [start, end] = segment.map(|[u, v]| {
                        let mut x = u * w as f64 + cursor_x as f64;
                        let y = v * h as f64 + cursor_y as f64;
                        // Reflect and rotate after translation. KiCad truncates coordinates
                        // toward zero only after applying the complete transform.
                        if mirror {
                            x = ox - (x - ox);
                        }
                        match angle {
                            0 => [x, y],
                            90000 => [ox + (y - oy), oy - (x - ox)],
                            180000 => [ox - (x - ox), oy - (y - oy)],
                            _ => [ox - (y - oy), oy + (x - ox)],
                        }
                        .map(|v| v as i64)
                    });
                    if start == end {
                        return None;
                    }
                    let id = uuid_v5(&id, graphics.len().to_string().as_bytes());
                    graphics.push(CopperGraphic {
                        id,
                        net: 0,
                        layer: layer.to_owned(),
                        shape: GraphicShape::Segment {
                            start,
                            end,
                            width_nm: pen,
                        },
                    });
                }
                cursor_x += advance(b);
            }
            cursor_y += row;
        }
        Some(graphics)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LABEL: &str = r#"(gr_text "A" (at 1 2 90) (layer "B.Cu")
        (uuid "12000000-0000-4000-8000-000000000001")
        (effects (font (size 1 1.2) (thickness 0.1)) (justify mirror)))"#;

    fn synthetic_font() -> Vec<Glyph> {
        // Two perpendicular unit strokes separated by a pen lift.
        let rows = "\"RgRZgZ RgZgE\",\n".repeat(95);
        decode(&format!("/* // BASIC LATIN */\n{rows}")).unwrap()
    }

    #[test]
    fn mirrored_quarter_turn_preserves_segment_ids_and_coordinates() {
        let font = synthetic_font();
        let node = parse_single_root(LABEL, false).unwrap();
        let label = Label::with_font(&node, &font).unwrap();
        assert_eq!(label.count, 2);
        let graphics = label.render().unwrap();
        assert_eq!(graphics.len(), 2);
        let id = parse_uuid_bytes("12000000-0000-4000-8000-000000000001").unwrap();
        assert_eq!(graphics[0].id, uuid_v5(&id, b"0"));
        assert_eq!(graphics[1].id, uuid_v5(&id, b"1"));
        assert_eq!(graphics[0].layer, "B.Cu");
        assert_eq!(graphics[0].net, 0);
        let points = [
            [1_409_800, 1_400_000],
            [1_409_800, 2_600_000],
            [409_800, 2_600_000],
        ];
        for (graphic, pair) in graphics.iter().zip(points.windows(2)) {
            let GraphicShape::Segment {
                start,
                end,
                width_nm,
            } = &graphic.shape
            else {
                panic!("expected segment")
            };
            assert_eq!((*start, *end, *width_nm), (pair[0], pair[1], 100_000));
        }
    }

    #[test]
    fn footprint_mask_label_uses_local_anchor_and_absolute_rotation() {
        let font = synthetic_font();
        let source = LABEL
            .replace("gr_text", "fp_text user")
            .replace("B.Cu", "B.Mask");
        let node = parse_single_root(&source, false).unwrap();
        for (rotation, expected) in [
            (0, [11_000_000, 22_000_000]),
            (90, [12_000_000, 19_000_000]),
            (180, [9_000_000, 18_000_000]),
            (-90, [8_000_000, 21_000_000]),
        ] {
            let footprint = format!("(footprint X (at 10 20 {rotation}))");
            let fp = parse_single_root(&footprint, false).unwrap();
            let label = Label::with_font(&node, &font)
                .unwrap()
                .on_footprint(&fp)
                .unwrap();
            assert_eq!(label.pos, expected);
            assert_eq!(label.angle, 90_000);
            let shapes = label.render().unwrap();
            assert_eq!(shapes.len(), 2);
            assert!(shapes.iter().all(|g| g.layer == "B.Mask"));
        }
        for (rotation, expected) in [(180, 0), (270, 90_000)] {
            let text = source.replace("1 2 90", &format!("1 2 {rotation}"));
            let node = parse_single_root(&text, false).unwrap();
            assert_eq!(Label::with_font(&node, &font).unwrap().angle, expected);
            let unlocked = text.replace("(at", "(unlocked yes) (at");
            let node = parse_single_root(&unlocked, false).unwrap();
            assert_eq!(
                Label::with_font(&node, &font).unwrap().angle,
                rotation * 1000
            );
        }
        for at in ["(at 1 2 45)", "(at 1 2) (at 2 3)", "(at 1.0000001 2)"] {
            let footprint = format!("(footprint X {at})");
            let fp = parse_single_root(&footprint, false).unwrap();
            assert!(Label::with_font(&node, &font)
                .unwrap()
                .on_footprint(&fp)
                .is_none());
        }
        for other in [
            source.replace("user", "reference"),
            source.replace("B.Mask", "B.Cu"),
            source.replace("(at", "(unlocked no) (at"),
        ] {
            let node = parse_single_root(&other, false).unwrap();
            assert!(Label::with_font(&node, &font).is_none());
        }
    }

    #[test]
    fn unsupported_styles_and_ambiguous_fields_stay_on_the_native_font_path() {
        let font = synthetic_font();
        for (old, new) in [
            ("90)", "90.0001)"),
            ("90)", "45)"),
            ("1.2)", "1.2000001)"),
            ("mirror", "left"),
            ("(font", "(font (face \"Other\")"),
            ("(font", "(font (italic yes)"),
            ("(effects", "(effects (hide yes)"),
            ("(effects", "(effects (justify mirror)"),
            ("(at", "(at 0 0) (at"),
            ("(layer", "(knockout yes) (layer"),
            ("B.Cu", "F.Mask"),
            ("0.1)", "0.4)"),
            ("\"A\"", "\"µ\""),
            ("\"A\"", "\"~{A}\""),
            ("\"A\"", "\"A \""),
        ] {
            let text = LABEL.replace(old, new);
            let node = parse_single_root(&text, false).unwrap();
            assert!(Label::with_font(&node, &font).is_none(), "{text}");
        }
        assert!(decode("/* // BASIC LATIN */\n\"Rg\",\n").is_none());
    }
}
