//! Optional KiCad single-stroke labels. Read the user's exact
//! Newstroke data. Only simple axis-aligned labels are eligible.
use super::*;
use std::sync::OnceLock;

// Limit glyph expansion across the whole board, including repeated labels.
pub(super) const MAX_STROKES: usize = 65_536;

pub(super) fn supported_version(root: &SexprNode<'_>, footprint: bool) -> bool {
    let Some(version) = root.find_child("version") else {
        return false;
    };
    let [v] = version.children() else {
        return false;
    };
    // KiCad 9 board labels share the simple stroke syntax. Do not
    // extend the footprint transform to another format implicitly.
    v.is_atom("20260206") || (!footprint && v.is_atom("20241229"))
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

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Align {
    Start,
    #[default]
    Center,
    End,
}

impl Align {
    fn offset(self, extent: i64, margin: i64) -> i64 {
        match self {
            Self::Start => margin,
            Self::Center => -(extent / 2),
            Self::End => -(extent + margin),
        }
    }
}

pub(super) struct Label<'a> {
    font: &'a [Glyph],
    text: &'a str,
    layer: &'a str,
    id: [u8; 16],
    pos: Point,
    angle: i64,
    mirror: bool,
    align: [Align; 2],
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

    pub(super) fn parse_board(
        node: &'a SexprNode<'_>,
        titles: &BTreeMap<&str, &str>,
    ) -> Option<Self> {
        // Only a whole, static board title token can render as empty.
        // Still validate every field, including the layer and font style.
        if node.head() == Some("gr_text")
            && !titles.is_empty()
            && titles.get(Self::content(node)?) == Some(&"")
        {
            return Self::layout(node, "", &[]);
        }
        Self::parse(node)
    }

    fn content(node: &'a SexprNode<'_>) -> Option<&'a str> {
        let fields = node.children();
        let text = match node.head()? {
            "gr_text" if fields.len() == 5 => fields[0].as_str()?,
            "fp_text" if fields.first()?.is_atom("user") => {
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
        Some(text)
    }

    fn with_font(node: &'a SexprNode<'_>, font: &'a [Glyph]) -> Option<Self> {
        let text = Self::content(node)?;
        if text.len() > 128
            || text.is_empty()
            || text.split('\n').any(|s| s.is_empty() || s.trim() != s)
            || !text
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b" +-./:>=\n".contains(&b))
        {
            return None;
        }
        Self::layout(node, text, font)
    }

    fn layout(node: &'a SexprNode<'_>, text: &'a str, font: &'a [Glyph]) -> Option<Self> {
        // Exact field counts plus all required lookups exclude duplicate
        // properties as well as new effects whose semantics we do not know.
        if node.find_child("layer")?.children().len() != 1
            || node.find_child("uuid")?.children().len() != 1
        {
            return None;
        }
        let layer = node_layer_name(node)?;
        if !is_copper_layer_name(layer) && !is_mask_layer_name(layer) {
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
        let justify = effects.find_child("justify");
        let (mut horizontal, mut vertical, mut mirror) = (Align::Center, Align::Center, false);
        if let Some(j) = justify {
            if j.children().is_empty() {
                return None;
            }
            for flag in j.children() {
                let token = flag.as_str()?;
                if !flag.is_atom(token) {
                    return None;
                }
                match token {
                    "left" if horizontal == Align::Center => horizontal = Align::Start,
                    "right" if horizontal == Align::Center => horizontal = Align::End,
                    "top" if vertical == Align::Center => vertical = Align::Start,
                    "bottom" if vertical == Align::Center => vertical = Align::End,
                    "mirror" if !mirror => mirror = true,
                    _ => return None,
                }
            }
        }
        let style = effects.find_child("font")?;
        if effects.children().len() != 1 + usize::from(justify.is_some())
            || style.children().len() != 2
        {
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
            align: [horizontal, vertical],
            size: [h, w],
            pen,
            count,
        })
    }

    // The label's anchor is local to the footprint. The stored text angle
    // and mirror flag already describe how KiCad draws it on the board.
    pub(super) fn on_footprint(mut self, fp: &SexprNode<'_>) -> Option<Self> {
        if fp.find_children("at").count() != 1 {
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

    /// Text on copper is unconnected. A mask label has no expansion
    /// and inherits a net only from a single-net footprint.
    pub(super) fn append(
        self,
        graphics: &mut Vec<CopperGraphic>,
        apertures: &mut Vec<MaskAperture>,
        footprint_net: Option<u32>,
    ) -> Option<()> {
        let mask = is_mask_layer_name(self.layer);
        let id = self.id;
        let strokes = self.render()?;
        if mask {
            let group_id = (strokes.len() > 1).then(|| crate::kicad_format::format_uuid_bytes(&id));
            apertures.extend(strokes.into_iter().map(|stroke| MaskAperture {
                id: stroke.id,
                net: footprint_net,
                group_id: group_id.clone(),
                layer: stroke.layer,
                shape: stroke.shape,
                expansion_nm: 0,
            }));
        } else {
            graphics.extend(strokes);
        }
        Some(())
    }

    fn render(self) -> Option<Vec<CopperGraphic>> {
        if self.text.is_empty() {
            return Some(Vec::new());
        }
        let Self {
            font,
            text,
            layer,
            id,
            pos,
            angle,
            mirror,
            align: [horizontal, vertical],
            size: [h, w],
            pen,
            count,
        } = self;
        // Fixed single-stroke metrics and baseline in integer board units.
        let row = ((h as f64 * 1.68) * 0.9583) as i64;
        let height = (h as f64 * 1.17) as i64 + (text.lines().count() as i64 - 1) * row;
        let mut cursor_y =
            pos[1] + (h as f64 - pen as f64 * 0.052) as i64 + vertical.offset(height, 0);
        let [ox, oy] = pos.map(|v| v as f64);
        let mut graphics = Vec::with_capacity(count);
        for line in text.split('\n') {
            let letter = |b: u8| &font[usize::from(b - 32)];
            let advance = |b: u8| (letter(b).advance * w as f64).round() as i64;
            let mut cursor_x = pos[0]
                + horizontal.offset(line.bytes().map(advance).sum(), (pen as f64 / 1.52) as i64);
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
    fn legacy_strokes_are_limited_to_board_labels() {
        for (version, board, footprint) in [
            ("20260206", true, true),
            ("20241229", true, false),
            ("20240201", false, false),
            ("20241229 extra", false, false),
            ("", false, false),
        ] {
            let text = format!("(kicad_pcb (version {version}))");
            let root = parse_single_root(&text, false).unwrap();
            assert_eq!(supported_version(&root, false), board, "{version}");
            assert_eq!(supported_version(&root, true), footprint, "{version}");
        }
    }

    #[test]
    fn refilled_label_board_keeps_legacy_net_ids_and_numeric_names() {
        // Only the original table and the type of drawing are needed
        // from the legacy source. Exercise the normalized copper without
        // requiring the external font in this test.
        let source = parse_single_root(
            r#"(kicad_pcb (version 20241229)
                (net 1 "GND") (net 7 "1")
                (gr_text "A" (at 1 1) (layer "F.Cu")))"#,
            false,
        )
        .unwrap();
        let saved = br#"(kicad_pcb (version 20260206) (generator "pcbnew")
            (general (thickness 1.6))
            (layers (0 "F.Cu" signal) (2 "B.Cu" signal) (25 "Edge.Cuts" user))
            (net "GND") (net "1")
            (gr_rect (start 0 0) (end 20 20) (stroke (width 0.1) (type solid))
                (fill no) (layer "Edge.Cuts") (uuid "12000000-0000-4000-8000-000000000001"))
            (segment (start 4 4) (end 6 4) (width 0.25) (layer "F.Cu") (net "1")
                (uuid "12000000-0000-4000-8000-000000000002")))"#;
        let result = export_with_original(
            saved,
            None,
            None,
            ExportOptions {
                zones_refilled: true,
                ..Default::default()
            },
            Some(&source),
        )
        .unwrap();
        assert_eq!(result.input.tracks[0].net, 7);
        assert!(result.input.nets.iter().any(|n| n.id == 7 && n.name == "1"));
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
            source.replace("B.Mask", "B.SilkS"),
            source.replace("(at", "(unlocked no) (at"),
        ] {
            let node = parse_single_root(&other, false).unwrap();
            assert!(Label::with_font(&node, &font).is_none());
        }
    }

    #[test]
    fn board_mask_strokes_share_a_group_only_when_needed() {
        let mut font = synthetic_font();
        let source = LABEL.replace("B.Cu", "F.Mask");
        let node = parse_single_root(&source, false).unwrap();
        let mut graphics = Vec::new();
        let mut apertures = Vec::new();
        for count in [2, 1] {
            font[usize::from(b'A' - 32)].lines.truncate(count);
            let label = Label::with_font(&node, &font).unwrap();
            let id = label.id;
            label.append(&mut graphics, &mut apertures, None).unwrap();
            assert!(graphics.is_empty());
            assert_eq!(apertures.len(), count);
            for (i, a) in apertures.drain(..).enumerate() {
                assert_eq!(a.id, uuid_v5(&id, i.to_string().as_bytes()));
                assert_eq!(a.layer, "F.Mask");
                assert_eq!(a.net, None);
                assert_eq!(a.expansion_nm, 0);
                assert_eq!(
                    a.group_id,
                    if count > 1 {
                        parse_uuid_node(&node)
                    } else {
                        None
                    }
                );
            }
        }
    }

    #[test]
    fn footprint_copper_uses_the_rotated_anchor_but_never_a_pad_net() {
        let font = synthetic_font();
        let source = LABEL.replace("gr_text", "fp_text user");
        let fp = parse_single_root("(footprint X (at 10 20 90))", false).unwrap();
        let mut graphics = Vec::new();
        let mut apertures = Vec::new();
        for layer in ["B.Cu", "B.Mask"] {
            let text = source.replace("B.Cu", layer);
            let node = parse_single_root(&text, false).unwrap();
            Label::with_font(&node, &font)
                .unwrap()
                .on_footprint(&fp)
                .unwrap()
                .append(&mut graphics, &mut apertures, Some(23))
                .unwrap();
        }
        assert_eq!((graphics.len(), apertures.len()), (2, 2));
        for (copper, mask) in graphics.iter().zip(apertures) {
            assert_eq!((copper.layer.as_str(), copper.net), ("B.Cu", 0));
            assert_eq!(
                (mask.layer.as_str(), mask.net, mask.expansion_nm),
                ("B.Mask", Some(23), 0)
            );
            assert_eq!(mask.id, copper.id);
            assert_eq!(mask.shape, copper.shape);
        }
        assert!(matches!(
            graphics[0].shape,
            GraphicShape::Segment {
                start: [12_409_800, 18_400_000],
                end: [12_409_800, 19_600_000],
                width_nm: 100_000
            }
        ));
    }

    #[test]
    fn align_each_line_before_mirroring_and_rotating() {
        let font = synthetic_font();
        for (justify, x, y) in [
            ("left top", 1_065_789, 2_994_800),
            ("right", -265_789, 2_409_800),
            ("bottom", 400_000, 1_824_800),
            ("right bottom mirror", 2_265_789, 1_824_800),
        ] {
            let text = LABEL.replace("mirror", justify).replace("1 2 90", "1 2");
            let node = parse_single_root(&text, false).unwrap();
            let strokes = Label::with_font(&node, &font).unwrap().render().unwrap();
            let GraphicShape::Segment { start, .. } = strokes[0].shape else {
                panic!("expected segment")
            };
            assert_eq!(start, [x, y], "{justify}");
        }
        let text = LABEL
            .replace("mirror", "right top")
            .replace("\"A\"", "\"AA\\nA\"");
        let node = parse_single_root(&text, false).unwrap();
        let strokes = Label::with_font(&node, &font).unwrap().render().unwrap();
        // Two strokes per A, two letters on the first line and one on the second.
        assert_eq!(strokes.len(), 6);
        let start = |i: usize| match strokes[i].shape {
            GraphicShape::Segment { start, .. } => start,
            _ => panic!("expected segment"),
        };
        assert_eq!(start(0), [1_994_800, 4_465_789]);
        assert_eq!(start(2), [1_994_800, 3_265_789]);
        assert_eq!(start(4), [1_994_800 + 1_609_944, 3_265_789]);
    }

    #[test]
    fn unsupported_styles_and_ambiguous_fields_stay_on_the_native_font_path() {
        let font = synthetic_font();
        for (old, new) in [
            ("90)", "90.0001)"),
            ("90)", "45)"),
            ("1.2)", "1.2000001)"),
            ("mirror", "left right"),
            ("mirror", "left left"),
            ("mirror", "top bottom"),
            ("mirror", "mirror mirror"),
            ("mirror", "center"),
            ("mirror", "\"left\""),
            ("mirror", ""),
            ("(font", "(font (face \"Other\")"),
            ("(font", "(font (italic yes)"),
            ("(effects", "(effects (hide yes)"),
            ("(effects", "(effects (justify mirror)"),
            ("(at", "(at 0 0) (at"),
            ("(layer", "(knockout yes) (layer"),
            ("B.Cu", "F.SilkS"),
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
