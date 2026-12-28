//! Lightweight zero-extra-dependency SVG vector parser, `vehicles.json` animation
//! catalog, and pure-software Direct2D (`DcCanvas`) renderer for WinShun Rust plugins.
//!
//! - Parses full SVG path commands (`M/m/L/l/H/h/V/v/C/c/S/s/Q/q/T/t/A/a/Z/z`),
//!   shapes (`path`, `circle`, `ellipse`, `line`, `rect`, `polyline`, `polygon`),
//!   recursive `<g>` groups with inherited `transform` / `stroke` / `fill` / `opacity` /
//!   `id` / `data-role` / `role`.
//! - Parses upstream MIT `vehicles.json` (`zoefix/agent-speed`) so all 14 official
//!   vehicles can be rendered with exact wheel/crank `spin.pivot` rotation, `sprung`
//!   body suspension bob/float/hover, nozzle `flame`/`flameCore` pulse, `shock`/`light`
//!   accents, and optional clipped scenery motion.
//! - Parsing & unit tests compile on both Linux and Windows; Direct2D rendering compiles
//!   under `#[cfg(windows)]` with zero GPU driver load.

use std::collections::HashMap;

use serde::Deserialize;

/// 2D affine matrix `[m11, m12, m21, m22, m31, m32]` (matches SVG `matrix(a,b,c,d,e,f)`
/// and Direct2D row-vector `Matrix3x2`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Affine2D(pub [f32; 6]);

impl Default for Affine2D {
    fn default() -> Self {
        Self::identity()
    }
}

impl Affine2D {
    #[inline]
    pub const fn identity() -> Self {
        Self([1.0, 0.0, 0.0, 1.0, 0.0, 0.0])
    }

    #[inline]
    pub const fn translate(dx: f32, dy: f32) -> Self {
        Self([1.0, 0.0, 0.0, 1.0, dx, dy])
    }

    #[inline]
    pub const fn scale(sx: f32, sy: f32) -> Self {
        Self([sx, 0.0, 0.0, sy, 0.0, 0.0])
    }

    #[inline]
    pub fn rotate_deg(deg: f32) -> Self {
        let r = deg.to_radians();
        let (s, c) = r.sin_cos();
        Self([c, s, -s, c, 0.0, 0.0])
    }

    #[inline]
    pub fn rotate_around_deg(deg: f32, cx: f32, cy: f32) -> Self {
        let r = deg.to_radians();
        let (s, c) = r.sin_cos();
        Self([c, s, -s, c, cx - cx * c + cy * s, cy - cx * s - cy * c])
    }

    /// Compose `self` followed by `next` (`v' = (v * self) * next`).
    #[inline]
    pub fn then(self, next: Self) -> Self {
        let a = self.0;
        let b = next.0;
        Self([
            a[0] * b[0] + a[1] * b[2],
            a[0] * b[1] + a[1] * b[3],
            a[2] * b[0] + a[3] * b[2],
            a[2] * b[1] + a[3] * b[3],
            a[4] * b[0] + a[5] * b[2] + b[4],
            a[4] * b[1] + a[5] * b[3] + b[5],
        ])
    }

    /// Transform a 2D point `(x, y)`.
    #[inline]
    pub fn apply(self, x: f32, y: f32) -> (f32, f32) {
        let m = self.0;
        (x * m[0] + y * m[2] + m[4], x * m[1] + y * m[3] + m[5])
    }
}

/// Platform-neutral absolute path command (maps 1:1 to `d2d::PathOp` on Windows).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SvgPathOp {
    MoveTo(f32, f32),
    LineTo(f32, f32),
    CubicTo {
        x1: f32,
        y1: f32,
        x2: f32,
        y2: f32,
        x: f32,
        y: f32,
    },
    QuadTo {
        x1: f32,
        y1: f32,
        x: f32,
        y: f32,
    },
    ArcTo {
        rx: f32,
        ry: f32,
        x_rot_deg: f32,
        large_arc: bool,
        sweep_cw: bool,
        x: f32,
        y: f32,
    },
    Close,
}

/// Parsed SVG paint value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SvgPaint {
    None,
    CurrentColor,
    Rgb(u32),
}

/// Geometry primitive inside an [`SvgElement`].
#[derive(Clone, Debug, PartialEq)]
pub enum SvgShape {
    Path(Vec<SvgPathOp>),
    Circle { cx: f32, cy: f32, r: f32 },
    Ellipse { cx: f32, cy: f32, rx: f32, ry: f32 },
    Line { x1: f32, y1: f32, x2: f32, y2: f32 },
    Rect { x: f32, y: f32, w: f32, h: f32, rx: f32, ry: f32 },
}

/// One flattened drawable element in an [`SvgDocument`].
#[derive(Clone, Debug, PartialEq)]
pub struct SvgElement {
    pub id: Option<String>,
    pub role: Option<String>,
    pub group_id: Option<String>,
    pub shape: SvgShape,
    pub transform: Affine2D,
    pub stroke: SvgPaint,
    pub stroke_width: f32,
    pub stroke_opacity: f32,
    pub stroke_dashed: bool,
    pub fill: SvgPaint,
    pub fill_opacity: f32,
    pub opacity: f32,
}

/// Parsed vector SVG document.
#[derive(Clone, Debug, PartialEq)]
pub struct SvgDocument {
    pub view_x: f32,
    pub view_y: f32,
    pub view_w: f32,
    pub view_h: f32,
    pub elements: Vec<SvgElement>,
}

#[derive(Clone)]
struct GroupStyle {
    transform: Affine2D,
    stroke: SvgPaint,
    stroke_width: f32,
    stroke_opacity: f32,
    stroke_dashed: bool,
    fill: SvgPaint,
    fill_opacity: f32,
    opacity: f32,
    group_id: Option<String>,
    role: Option<String>,
}

impl Default for GroupStyle {
    fn default() -> Self {
        Self {
            transform: Affine2D::identity(),
            stroke: SvgPaint::None,
            stroke_width: 1.0,
            stroke_opacity: 1.0,
            stroke_dashed: false,
            fill: SvgPaint::Rgb(0x000000),
            fill_opacity: 1.0,
            opacity: 1.0,
            group_id: None,
            role: None,
        }
    }
}

impl SvgDocument {
    /// Parse an SVG XML document into flattened drawable primitives.
    pub fn parse(xml: &str) -> Result<Self, String> {
        let mut doc = SvgDocument {
            view_x: 0.0,
            view_y: 0.0,
            view_w: 100.0,
            view_h: 100.0,
            elements: Vec::new(),
        };
        let mut stack: Vec<GroupStyle> = vec![GroupStyle::default()];
        let bytes = xml.as_bytes();
        let mut pos = 0usize;
        let mut saw_svg = false;

        while pos < bytes.len() {
            let Some(lt) = xml[pos..].find('<') else {
                break;
            };
            pos += lt;
            if xml[pos..].starts_with("<!--") {
                if let Some(end) = xml[pos + 4..].find("-->") {
                    pos += 4 + end + 3;
                    continue;
                } else {
                    return Err("unterminated XML comment".into());
                }
            }
            if xml[pos..].starts_with("<?") {
                if let Some(end) = xml[pos + 2..].find("?>") {
                    pos += 2 + end + 2;
                    continue;
                } else {
                    break;
                }
            }
            if xml[pos..].starts_with("<!") {
                if let Some(end) = xml[pos + 2..].find('>') {
                    pos += 2 + end + 1;
                    continue;
                } else {
                    break;
                }
            }

            let Some(gt_rel) = find_tag_end(&xml[pos..]) else {
                return Err("unterminated XML tag".into());
            };
            let tag_inner = xml[pos + 1..pos + gt_rel].trim();
            pos += gt_rel + 1;

            if let Some(closing) = tag_inner.strip_prefix('/') {
                let tag_name = closing.trim();
                let local = tag_name.rsplit(':').next().unwrap_or(tag_name);
                if (local == "g" || local == "svg") && stack.len() > 1 {
                    stack.pop();
                }
                continue;
            }

            let self_closing = tag_inner.ends_with('/');
            let body = if self_closing {
                tag_inner[..tag_inner.len() - 1].trim()
            } else {
                tag_inner
            };

            let name_end = body
                .find(|c: char| c.is_ascii_whitespace())
                .unwrap_or(body.len());
            let raw_tag = &body[..name_end];
            let tag = raw_tag.rsplit(':').next().unwrap_or(raw_tag);
            let attrs = parse_attrs(&body[name_end..]);

            let parent = stack.last().cloned().unwrap_or_default();
            let style = merge_style(&parent, &attrs);

            match tag {
                "svg" => {
                    saw_svg = true;
                    if let Some(vb) = attrs.get("viewBox").or_else(|| attrs.get("viewbox")) {
                        let nums = parse_number_list(vb);
                        if nums.len() >= 4 && nums[2] > 0.0 && nums[3] > 0.0 {
                            doc.view_x = nums[0];
                            doc.view_y = nums[1];
                            doc.view_w = nums[2];
                            doc.view_h = nums[3];
                        }
                    } else {
                        if let Some(w) = attrs.get("width").and_then(|s| parse_len(s)) {
                            if w > 0.0 {
                                doc.view_w = w;
                            }
                        }
                        if let Some(h) = attrs.get("height").and_then(|s| parse_len(s)) {
                            if h > 0.0 {
                                doc.view_h = h;
                            }
                        }
                    }
                    if !self_closing {
                        stack.push(style);
                    }
                }
                "g" => {
                    if !self_closing {
                        let mut gstyle = style;
                        if let Some(id) = attrs.get("id") {
                            gstyle.group_id = Some(id.clone());
                        }
                        stack.push(gstyle);
                    }
                }
                "path" => {
                    if let Some(d) = attrs.get("d") {
                        let ops = parse_svg_path(d)?;
                        if !ops.is_empty() {
                            doc.elements
                                .push(build_element(&attrs, &style, SvgShape::Path(ops)));
                        }
                    }
                }
                "circle" => {
                    let cx = attr_f32(&attrs, "cx", 0.0);
                    let cy = attr_f32(&attrs, "cy", 0.0);
                    let r = attr_f32(&attrs, "r", 0.0);
                    if r > 0.0 {
                        doc.elements.push(build_element(
                            &attrs,
                            &style,
                            SvgShape::Circle { cx, cy, r },
                        ));
                    }
                }
                "ellipse" => {
                    let cx = attr_f32(&attrs, "cx", 0.0);
                    let cy = attr_f32(&attrs, "cy", 0.0);
                    let rx = attr_f32(&attrs, "rx", 0.0);
                    let ry = attr_f32(&attrs, "ry", 0.0);
                    if rx > 0.0 && ry > 0.0 {
                        doc.elements.push(build_element(
                            &attrs,
                            &style,
                            SvgShape::Ellipse { cx, cy, rx, ry },
                        ));
                    }
                }
                "line" => {
                    let x1 = attr_f32(&attrs, "x1", 0.0);
                    let y1 = attr_f32(&attrs, "y1", 0.0);
                    let x2 = attr_f32(&attrs, "x2", 0.0);
                    let y2 = attr_f32(&attrs, "y2", 0.0);
                    doc.elements.push(build_element(
                        &attrs,
                        &style,
                        SvgShape::Line { x1, y1, x2, y2 },
                    ));
                }
                "rect" => {
                    let x = attr_f32(&attrs, "x", 0.0);
                    let y = attr_f32(&attrs, "y", 0.0);
                    let w = attr_f32(&attrs, "width", 0.0);
                    let h = attr_f32(&attrs, "height", 0.0);
                    let rx = attr_f32(&attrs, "rx", attr_f32(&attrs, "ry", 0.0));
                    let ry = attr_f32(&attrs, "ry", rx);
                    if w > 0.0 && h > 0.0 {
                        doc.elements.push(build_element(
                            &attrs,
                            &style,
                            SvgShape::Rect { x, y, w, h, rx, ry },
                        ));
                    }
                }
                "polyline" | "polygon" => {
                    if let Some(pts_str) = attrs.get("points") {
                        let nums = parse_number_list(pts_str);
                        if nums.len() >= 4 {
                            let mut ops = Vec::with_capacity(nums.len() / 2 + 1);
                            ops.push(SvgPathOp::MoveTo(nums[0], nums[1]));
                            for pair in nums[2..].chunks_exact(2) {
                                ops.push(SvgPathOp::LineTo(pair[0], pair[1]));
                            }
                            if tag == "polygon" {
                                ops.push(SvgPathOp::Close);
                            }
                            doc.elements
                                .push(build_element(&attrs, &style, SvgShape::Path(ops)));
                        }
                    }
                }
                _ => {}
            }
        }

        if !saw_svg {
            return Err("missing <svg> root element".into());
        }
        Ok(doc)
    }
}

fn find_tag_end(s: &str) -> Option<usize> {
    let mut quote: Option<u8> = None;
    for (i, &b) in s.as_bytes().iter().enumerate() {
        match quote {
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None if b == b'"' || b == b'\'' => quote = Some(b),
            None if b == b'>' => return Some(i),
            None => {}
        }
    }
    None
}

fn parse_attrs(s: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let key_start = i;
        while i < bytes.len() && bytes[i] != b'=' && !bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if key_start == i {
            break;
        }
        let key = &s[key_start..i];
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            continue;
        }
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let quote = bytes[i];
        if quote == b'"' || quote == b'\'' {
            i += 1;
            let val_start = i;
            while i < bytes.len() && bytes[i] != quote {
                i += 1;
            }
            let val = &s[val_start..i];
            map.insert(key.to_string(), val.to_string());
            if i < bytes.len() {
                i += 1;
            }
        } else {
            let val_start = i;
            while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            map.insert(key.to_string(), s[val_start..i].to_string());
        }
    }
    map
}

fn merge_style(parent: &GroupStyle, attrs: &HashMap<String, String>) -> GroupStyle {
    let mut st = parent.clone();
    if let Some(t) = attrs.get("transform") {
        let local = parse_transform(t);
        // SVG applies child transform before parent transform
        st.transform = local.then(parent.transform);
    }
    if let Some(v) = attrs.get("stroke") {
        st.stroke = parse_paint(v);
    }
    if let Some(v) = attrs.get("stroke-width").and_then(|s| parse_len(s)) {
        st.stroke_width = v.max(0.0);
    }
    if let Some(v) = attrs.get("stroke-opacity").and_then(|s| s.trim().parse::<f32>().ok()) {
        st.stroke_opacity = v.clamp(0.0, 1.0);
    }
    if let Some(v) = attrs.get("stroke-dasharray") {
        let trimmed = v.trim();
        st.stroke_dashed = !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("none");
    }
    if let Some(v) = attrs.get("fill") {
        st.fill = parse_paint(v);
    }
    if let Some(v) = attrs.get("fill-opacity").and_then(|s| s.trim().parse::<f32>().ok()) {
        st.fill_opacity = v.clamp(0.0, 1.0);
    }
    if let Some(v) = attrs.get("opacity").and_then(|s| s.trim().parse::<f32>().ok()) {
        st.opacity = (parent.opacity * v.clamp(0.0, 1.0)).clamp(0.0, 1.0);
    }
    if let Some(r) = attrs.get("data-role").or_else(|| attrs.get("role")) {
        st.role = Some(r.clone());
    }
    st
}

fn build_element(attrs: &HashMap<String, String>, style: &GroupStyle, shape: SvgShape) -> SvgElement {
    SvgElement {
        id: attrs.get("id").cloned(),
        role: style.role.clone(),
        group_id: style.group_id.clone(),
        shape,
        transform: style.transform,
        stroke: style.stroke,
        stroke_width: style.stroke_width,
        stroke_opacity: style.stroke_opacity,
        stroke_dashed: style.stroke_dashed,
        fill: style.fill,
        fill_opacity: style.fill_opacity,
        opacity: style.opacity,
    }
}

fn attr_f32(attrs: &HashMap<String, String>, key: &str, default: f32) -> f32 {
    attrs
        .get(key)
        .and_then(|s| parse_len(s))
        .unwrap_or(default)
}

fn parse_len(s: &str) -> Option<f32> {
    let t = s
        .trim()
        .trim_end_matches("px")
        .trim_end_matches("pt")
        .trim();
    t.parse::<f32>().ok().filter(|v| v.is_finite())
}

/// Parse an SVG paint string (`none`, `currentColor`, `#RGB`, `#RRGGBB`).
pub fn parse_paint(s: &str) -> SvgPaint {
    let t = s.trim();
    if t.is_empty() || t.eq_ignore_ascii_case("none") || t.eq_ignore_ascii_case("transparent") {
        return SvgPaint::None;
    }
    if t.eq_ignore_ascii_case("currentColor") {
        return SvgPaint::CurrentColor;
    }
    if let Some(hex) = t.strip_prefix('#') {
        if hex.len() == 6 {
            if let Ok(v) = u32::from_str_radix(hex, 16) {
                return SvgPaint::Rgb(v);
            }
        } else if hex.len() == 3 {
            let cs: Vec<u32> = hex
                .chars()
                .filter_map(|c| c.to_digit(16))
                .map(|d| d * 17)
                .collect();
            if cs.len() == 3 {
                return SvgPaint::Rgb((cs[0] << 16) | (cs[1] << 8) | cs[2]);
            }
        }
    }
    match t.to_ascii_lowercase().as_str() {
        "white" => SvgPaint::Rgb(0xFFFFFF),
        "black" => SvgPaint::Rgb(0x000000),
        _ => SvgPaint::CurrentColor,
    }
}

/// Parse an SVG `transform="..."` attribute list (`translate`, `scale`, `rotate`, `matrix`).
pub fn parse_transform(s: &str) -> Affine2D {
    let mut ops: Vec<Affine2D> = Vec::new();
    let mut rest = s.trim();
    while !rest.is_empty() {
        let Some(open) = rest.find('(') else { break };
        let kind = rest[..open].trim().trim_start_matches(',').trim();
        let after_open = &rest[open + 1..];
        let Some(close) = after_open.find(')') else {
            break;
        };
        let args = parse_number_list(&after_open[..close]);
        let m = match kind {
            "translate" if !args.is_empty() => {
                Affine2D::translate(args[0], *args.get(1).unwrap_or(&0.0))
            }
            "scale" if !args.is_empty() => {
                let sx = args[0];
                let sy = *args.get(1).unwrap_or(&sx);
                Affine2D::scale(sx, sy)
            }
            "rotate" if !args.is_empty() => {
                let deg = args[0];
                if args.len() >= 3 {
                    Affine2D::rotate_around_deg(deg, args[1], args[2])
                } else {
                    Affine2D::rotate_deg(deg)
                }
            }
            "matrix" if args.len() >= 6 => {
                Affine2D([args[0], args[1], args[2], args[3], args[4], args[5]])
            }
            _ => Affine2D::identity(),
        };
        ops.push(m);
        rest = after_open[close + 1..].trim();
    }
    // SVG transform list `T1 T2` applies `T2` first, then `T1` (`T2.then(T1)`).
    let mut acc = Affine2D::identity();
    for m in ops.into_iter().rev() {
        acc = acc.then(m);
    }
    acc
}

fn parse_number_list(s: &str) -> Vec<f32> {
    let mut cur = PathCursor::new(s);
    let mut out = Vec::new();
    while let Some(v) = cur.next_number() {
        out.push(v);
    }
    out
}

struct PathCursor<'a> {
    s: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> PathCursor<'a> {
    fn new(s: &'a str) -> Self {
        Self {
            s,
            bytes: s.as_bytes(),
            pos: 0,
        }
    }

    fn skip_ws_comma(&mut self) {
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b.is_ascii_whitespace() || b == b',' {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn peek(&mut self) -> Option<u8> {
        self.skip_ws_comma();
        self.bytes.get(self.pos).copied()
    }

    fn next_command(&mut self) -> Option<u8> {
        let b = self.peek()?;
        if b.is_ascii_alphabetic() {
            self.pos += 1;
            Some(b)
        } else {
            None
        }
    }

    fn next_flag(&mut self) -> Option<bool> {
        self.skip_ws_comma();
        let b = *self.bytes.get(self.pos)?;
        if b == b'0' || b == b'1' {
            self.pos += 1;
            Some(b == b'1')
        } else {
            None
        }
    }

    fn next_number(&mut self) -> Option<f32> {
        self.skip_ws_comma();
        let start = self.pos;
        if start >= self.bytes.len() {
            return None;
        }
        let mut i = start;
        if self.bytes[i] == b'+' || self.bytes[i] == b'-' {
            i += 1;
        }
        let mut saw_digit = false;
        while i < self.bytes.len() && self.bytes[i].is_ascii_digit() {
            saw_digit = true;
            i += 1;
        }
        if i < self.bytes.len() && self.bytes[i] == b'.' {
            i += 1;
            while i < self.bytes.len() && self.bytes[i].is_ascii_digit() {
                saw_digit = true;
                i += 1;
            }
        }
        if !saw_digit {
            return None;
        }
        if i < self.bytes.len() && (self.bytes[i] == b'e' || self.bytes[i] == b'E') {
            let exp_start = i;
            i += 1;
            if i < self.bytes.len() && (self.bytes[i] == b'+' || self.bytes[i] == b'-') {
                i += 1;
            }
            let mut exp_digits = false;
            while i < self.bytes.len() && self.bytes[i].is_ascii_digit() {
                exp_digits = true;
                i += 1;
            }
            if !exp_digits {
                i = exp_start;
            }
        }
        self.pos = i;
        self.s[start..i].parse::<f32>().ok().filter(|v| v.is_finite())
    }
}

/// Parse an SVG `d="..."` path string supporting all 20 SVG path commands:
/// `M/m/L/l/H/h/V/v/C/c/S/s/Q/q/T/t/A/a/Z/z`.
pub fn parse_svg_path(d: &str) -> Result<Vec<SvgPathOp>, String> {
    let mut cur = PathCursor::new(d);
    let mut ops = Vec::new();
    let mut cx = 0.0_f32;
    let mut cy = 0.0_f32;
    let mut sx = 0.0_f32;
    let mut sy = 0.0_f32;
    let mut last_cubic_ctrl: Option<(f32, f32)> = None;
    let mut last_quad_ctrl: Option<(f32, f32)> = None;
    let mut cmd: Option<u8> = None;

    while let Some(peek) = cur.peek() {
        if peek.is_ascii_alphabetic() {
            cmd = cur.next_command();
        } else if cmd.is_none() {
            return Err(format!("unexpected path token at byte {}", cur.pos));
        }
        let Some(c) = cmd else { break };

        match c {
            b'M' | b'm' => {
                let rel = c == b'm';
                let x = cur.next_number().ok_or("M missing x")?;
                let y = cur.next_number().ok_or("M missing y")?;
                cx = if rel { cx + x } else { x };
                cy = if rel { cy + y } else { y };
                sx = cx;
                sy = cy;
                ops.push(SvgPathOp::MoveTo(cx, cy));
                last_cubic_ctrl = None;
                last_quad_ctrl = None;
                // Subsequent implicit coordinate pairs act as LineTo
                cmd = Some(if rel { b'l' } else { b'L' });
            }
            b'L' | b'l' => {
                let rel = c == b'l';
                let x = cur.next_number().ok_or("L missing x")?;
                let y = cur.next_number().ok_or("L missing y")?;
                cx = if rel { cx + x } else { x };
                cy = if rel { cy + y } else { y };
                ops.push(SvgPathOp::LineTo(cx, cy));
                last_cubic_ctrl = None;
                last_quad_ctrl = None;
            }
            b'H' | b'h' => {
                let rel = c == b'h';
                let x = cur.next_number().ok_or("H missing x")?;
                cx = if rel { cx + x } else { x };
                ops.push(SvgPathOp::LineTo(cx, cy));
                last_cubic_ctrl = None;
                last_quad_ctrl = None;
            }
            b'V' | b'v' => {
                let rel = c == b'v';
                let y = cur.next_number().ok_or("V missing y")?;
                cy = if rel { cy + y } else { y };
                ops.push(SvgPathOp::LineTo(cx, cy));
                last_cubic_ctrl = None;
                last_quad_ctrl = None;
            }
            b'C' | b'c' => {
                let rel = c == b'c';
                let x1 = cur.next_number().ok_or("C missing x1")?;
                let y1 = cur.next_number().ok_or("C missing y1")?;
                let x2 = cur.next_number().ok_or("C missing x2")?;
                let y2 = cur.next_number().ok_or("C missing y2")?;
                let x = cur.next_number().ok_or("C missing x")?;
                let y = cur.next_number().ok_or("C missing y")?;
                let (ax1, ay1) = if rel { (cx + x1, cy + y1) } else { (x1, y1) };
                let (ax2, ay2) = if rel { (cx + x2, cy + y2) } else { (x2, y2) };
                let (ax, ay) = if rel { (cx + x, cy + y) } else { (x, y) };
                ops.push(SvgPathOp::CubicTo {
                    x1: ax1,
                    y1: ay1,
                    x2: ax2,
                    y2: ay2,
                    x: ax,
                    y: ay,
                });
                last_cubic_ctrl = Some((ax2, ay2));
                last_quad_ctrl = None;
                cx = ax;
                cy = ay;
            }
            b'S' | b's' => {
                let rel = c == b's';
                let (ax1, ay1) = match last_cubic_ctrl {
                    Some((px, py)) => (2.0 * cx - px, 2.0 * cy - py),
                    None => (cx, cy),
                };
                let x2 = cur.next_number().ok_or("S missing x2")?;
                let y2 = cur.next_number().ok_or("S missing y2")?;
                let x = cur.next_number().ok_or("S missing x")?;
                let y = cur.next_number().ok_or("S missing y")?;
                let (ax2, ay2) = if rel { (cx + x2, cy + y2) } else { (x2, y2) };
                let (ax, ay) = if rel { (cx + x, cy + y) } else { (x, y) };
                ops.push(SvgPathOp::CubicTo {
                    x1: ax1,
                    y1: ay1,
                    x2: ax2,
                    y2: ay2,
                    x: ax,
                    y: ay,
                });
                last_cubic_ctrl = Some((ax2, ay2));
                last_quad_ctrl = None;
                cx = ax;
                cy = ay;
            }
            b'Q' | b'q' => {
                let rel = c == b'q';
                let x1 = cur.next_number().ok_or("Q missing x1")?;
                let y1 = cur.next_number().ok_or("Q missing y1")?;
                let x = cur.next_number().ok_or("Q missing x")?;
                let y = cur.next_number().ok_or("Q missing y")?;
                let (ax1, ay1) = if rel { (cx + x1, cy + y1) } else { (x1, y1) };
                let (ax, ay) = if rel { (cx + x, cy + y) } else { (x, y) };
                ops.push(SvgPathOp::QuadTo {
                    x1: ax1,
                    y1: ay1,
                    x: ax,
                    y: ay,
                });
                last_quad_ctrl = Some((ax1, ay1));
                last_cubic_ctrl = None;
                cx = ax;
                cy = ay;
            }
            b'T' | b't' => {
                let rel = c == b't';
                let (ax1, ay1) = match last_quad_ctrl {
                    Some((px, py)) => (2.0 * cx - px, 2.0 * cy - py),
                    None => (cx, cy),
                };
                let x = cur.next_number().ok_or("T missing x")?;
                let y = cur.next_number().ok_or("T missing y")?;
                let (ax, ay) = if rel { (cx + x, cy + y) } else { (x, y) };
                ops.push(SvgPathOp::QuadTo {
                    x1: ax1,
                    y1: ay1,
                    x: ax,
                    y: ay,
                });
                last_quad_ctrl = Some((ax1, ay1));
                last_cubic_ctrl = None;
                cx = ax;
                cy = ay;
            }
            b'A' | b'a' => {
                let rel = c == b'a';
                let rx = cur.next_number().ok_or("A missing rx")?;
                let ry = cur.next_number().ok_or("A missing ry")?;
                let x_rot = cur.next_number().ok_or("A missing rotation")?;
                let large_arc = cur.next_flag().ok_or("A missing large-arc flag")?;
                let sweep_cw = cur.next_flag().ok_or("A missing sweep flag")?;
                let x = cur.next_number().ok_or("A missing x")?;
                let y = cur.next_number().ok_or("A missing y")?;
                let (ax, ay) = if rel { (cx + x, cy + y) } else { (x, y) };
                ops.push(SvgPathOp::ArcTo {
                    rx: rx.abs(),
                    ry: ry.abs(),
                    x_rot_deg: x_rot,
                    large_arc,
                    sweep_cw,
                    x: ax,
                    y: ay,
                });
                last_cubic_ctrl = None;
                last_quad_ctrl = None;
                cx = ax;
                cy = ay;
            }
            b'Z' | b'z' => {
                ops.push(SvgPathOp::Close);
                cx = sx;
                cy = sy;
                last_cubic_ctrl = None;
                last_quad_ctrl = None;
                cmd = None;
            }
            other => return Err(format!("unsupported SVG path command '{}'", other as char)),
        }
    }

    Ok(ops)
}

// ---------------------------------------------------------------------------
// Upstream `vehicles.json` semantic vehicle & animation catalog (MIT zoefix)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Deserialize)]
pub struct VehicleRoleStyle {
    #[serde(default = "default_one")]
    pub weight: f32,
    #[serde(default = "default_one")]
    pub opacity: f32,
    #[serde(default)]
    pub glow: f32,
    #[serde(default = "default_true")]
    pub sprung: bool,
    #[serde(default)]
    pub color: Option<String>,
    #[serde(default)]
    pub fill: Option<String>,
    #[serde(default, rename = "fillOpacity")]
    pub fill_opacity: f32,
}

fn default_one() -> f32 {
    1.0
}
fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, Deserialize)]
pub struct VehicleSpinSpec {
    pub pivot: [f32; 2],
    pub radius: f32,
    #[serde(default = "default_sym")]
    pub symmetry: u32,
}

fn default_sym() -> u32 {
    1
}

#[derive(Clone, Debug, Deserialize)]
pub struct VehicleNozzleSpec {
    pub at: [f32; 2],
    #[serde(rename = "dir", alias = "direction")]
    pub direction: [f32; 2],
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct VehicleMotionSpec {
    #[serde(default)]
    pub speed: [f32; 2],
    #[serde(default)]
    pub rest: f32,
    #[serde(default)]
    pub bob: f32,
    #[serde(default)]
    pub float: f32,
    #[serde(default)]
    pub hover: f32,
}

impl VehicleMotionSpec {
    #[inline]
    pub fn speed_low(&self) -> f32 {
        self.speed[0]
    }

    #[inline]
    pub fn speed_high(&self) -> f32 {
        self.speed[1]
    }
}

#[derive(Clone, Debug)]
pub struct VehiclePartSpec {
    pub id: String,
    pub role: String,
    pub ops: Option<Vec<SvgPathOp>>,
    pub circle: Option<[f32; 3]>,
    pub spin: Option<VehicleSpinSpec>,
    pub nozzle: Option<VehicleNozzleSpec>,
    pub sprung: bool,
    pub bleed: bool,
}

/// Walking/standing procedural stick-figure rig (`walk` & `idle`, 1:1 `HeroRig.cs`).
#[derive(Clone, Debug, PartialEq)]
pub struct WalkRigSpec {
    pub hip: [f32; 2],
    pub torso: [f32; 2],
    /// Head offset `[dx, dy, radius]` relative to shoulder.
    pub head: [f32; 3],
    pub thigh: f32,
    pub shin: f32,
    pub foot: f32,
    pub upper_arm: f32,
    pub forearm: f32,
    pub cycle: f32,
    pub stance: f32,
    pub lift: f32,
    pub bob: f32,
    pub arm_swing: f32,
    pub elbow: f32,
}

/// Pedaling rider procedural rig (`bicycle` & `ebike`, 1:1 `HeroRig.cs`).
#[derive(Clone, Debug, PartialEq)]
pub struct PedalRigSpec {
    pub hip: [f32; 2],
    pub crank_pivot: [f32; 2],
    pub crank_length: f32,
    pub crank_radius: f32,
    pub thigh: f32,
    pub shin: f32,
    pub pedal: f32,
    pub bob: f32,
}

/// Optional procedural limb rig attached to a vehicle in `vehicles.json`.
#[derive(Clone, Debug, PartialEq)]
pub enum VehicleRig {
    Walk(WalkRigSpec),
    Pedal(PedalRigSpec),
}

/// Limb shading/layer role (1:1 `HeroRig.LimbInk`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LimbInk {
    /// Far-side limb behind frame (`42%` rider opacity).
    Far,
    /// Near-side limb in front of frame (`100%` rider opacity).
    Near,
    /// Near pedal bar (`crank` role weight & opacity).
    Crank,
}

/// One solved procedural limb polyline (2–4 points in 100×100 canvas coordinates).
#[derive(Clone, Debug, PartialEq)]
pub struct RigLimb {
    pub ink: LimbInk,
    pub points: Vec<[f32; 2]>,
}

/// Solved single-frame rig pose in 100×100 vehicle canvas units (1:1 `HeroRig.RigPose`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RigPose {
    /// First `far_count` limbs render behind `vehicle.parts`; remaining render in front.
    pub far_count: usize,
    pub limbs: Vec<RigLimb>,
    /// Optional walker head circle `[cx, cy, radius]`.
    pub head: Option<[f32; 3]>,
    /// Hip bounce/stand-up offset applied to `rider` parts (`torso`, `arm`, `head`) on pedal rigs.
    pub rider_offset: [f32; 2],
}

#[inline]
fn smoothstep(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

#[inline]
fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

/// Two-bone inverse kinematics solver (1:1 `HeroRig.Knee`):
/// returns the knee joint lying on the `+x` (forward-facing) side of the hip→foot vector
/// (`cross < 0` in y-down screen coordinates).
pub fn solve_two_bone_knee(hip: [f32; 2], foot: [f32; 2], l1: f32, l2: f32) -> [f32; 2] {
    let dx = foot[0] - hip[0];
    let dy = foot[1] - hip[1];
    let raw_d = (dx * dx + dy * dy).sqrt();
    let min_d = (l1 - l2).abs().max(1e-3) + 1e-3;
    let max_d = (l1 + l2 - 1e-3).max(min_d);
    let d = raw_d.clamp(min_d, max_d);
    let base_angle = dy.atan2(dx);
    let cos_a = ((l1 * l1 + d * d - l2 * l2) / (2.0 * l1 * d)).clamp(-1.0, 1.0);
    let alpha = cos_a.acos();
    for sign in [1.0_f32, -1.0_f32] {
        let a = base_angle + sign * alpha;
        let kx = hip[0] + l1 * a.cos();
        let ky = hip[1] + l1 * a.sin();
        if dx * (ky - hip[1]) - dy * (kx - hip[0]) < 0.0 {
            return [kx, ky];
        }
    }
    [hip[0], hip[1] + l1]
}

impl RigPose {
    /// Solve walker/standing pose (`stand = 0.0` walking, `1.0` standing rest pose).
    pub fn walk(rig: &WalkRigSpec, distance: f32, ground: f32, stand: f32) -> Self {
        let stand = stand.clamp(0.0, 1.0);
        let cycle = rig.cycle.max(1e-3);
        let p = (distance / cycle).rem_euclid(1.0);
        let stance = rig.stance.clamp(0.05, 0.95);
        let bob = -rig.bob
            * (4.0 * std::f32::consts::PI * (p - stance * 0.5)).cos()
            * (1.0 - stand);
        let stand_hip = ground - 0.6 - (rig.thigh + rig.shin) * 0.97;
        let hip = [rig.hip[0], lerp(rig.hip[1] + bob, stand_hip, stand)];
        let shoulder = [hip[0] + rig.torso[0], hip[1] + rig.torso[1]];

        let walk_leg = |ink: LimbInk, phase: f32, spread: f32| -> RigLimb {
            let a = cycle * stance * 0.5;
            let (fx, fy) = if phase < stance {
                (hip[0] + a - 2.0 * a * (phase / stance), ground - 0.6)
            } else {
                let s = (phase - stance) / (1.0 - stance);
                (
                    hip[0] - a + 2.0 * a * smoothstep(s),
                    ground - 0.6 - rig.lift * (std::f32::consts::PI * s).sin(),
                )
            };
            let foot = [lerp(fx, hip[0] + spread, stand), lerp(fy, ground - 0.6, stand)];
            let knee = solve_two_bone_knee(hip, foot, rig.thigh, rig.shin);
            let toe = [foot[0] + rig.foot, foot[1]];
            RigLimb {
                ink,
                points: vec![hip, knee, foot, toe],
            }
        };

        let walk_arm = |ink: LimbInk, phase: f32, rest: f32| -> RigLimb {
            let swing = -rig.arm_swing * (std::f32::consts::TAU * phase).cos();
            let theta = lerp(swing, rest, stand).to_radians();
            let elbow = [
                shoulder[0] + rig.upper_arm * theta.sin(),
                shoulder[1] + rig.upper_arm * theta.cos(),
            ];
            let t2 = theta + (rig.elbow * lerp(1.0, 0.5, stand)).to_radians();
            let hand = [
                elbow[0] + rig.forearm * t2.sin(),
                elbow[1] + rig.forearm * t2.cos(),
            ];
            RigLimb {
                ink,
                points: vec![shoulder, elbow, hand],
            }
        };

        let p_opp = (p + 0.5).rem_euclid(1.0);
        let limbs = vec![
            walk_leg(LimbInk::Far, p_opp, -1.6),
            walk_arm(LimbInk::Far, p_opp, -4.0),
            RigLimb {
                ink: LimbInk::Near,
                points: vec![hip, shoulder],
            },
            walk_leg(LimbInk::Near, p, 1.6),
            walk_arm(LimbInk::Near, p, 4.0),
        ];

        Self {
            far_count: 2,
            limbs,
            head: Some([
                shoulder[0] + rig.head[0],
                shoulder[1] + rig.head[1],
                rig.head[2],
            ]),
            rider_offset: [0.0, 0.0],
        }
    }

    /// Solve pedaling rider pose (`phi = distance / crank_radius`, `lift` = startup stand-on-pedals lift).
    pub fn pedal(rig: &PedalRigSpec, distance: f32, lift: f32) -> Self {
        let phi = distance / rig.crank_radius.max(1e-3);
        let (sin, cos) = phi.sin_cos();
        let near_pedal = [
            rig.crank_pivot[0] - rig.crank_length * sin,
            rig.crank_pivot[1] + rig.crank_length * cos,
        ];
        let far_pedal = [
            rig.crank_pivot[0] + rig.crank_length * sin,
            rig.crank_pivot[1] - rig.crank_length * cos,
        ];
        let bob = rig.bob * (2.0 * phi).cos() - lift;
        let shift = lift * 0.6;
        let hip = [rig.hip[0] + shift, rig.hip[1] + bob];
        let half = rig.pedal * 0.5;

        let far_knee = solve_two_bone_knee(hip, far_pedal, rig.thigh, rig.shin);
        let near_knee = solve_two_bone_knee(hip, near_pedal, rig.thigh, rig.shin);

        let limbs = vec![
            RigLimb {
                ink: LimbInk::Far,
                points: vec![hip, far_knee, far_pedal],
            },
            RigLimb {
                ink: LimbInk::Far,
                points: vec![
                    [far_pedal[0] - half, far_pedal[1]],
                    [far_pedal[0] + half, far_pedal[1]],
                ],
            },
            RigLimb {
                ink: LimbInk::Crank,
                points: vec![
                    [near_pedal[0] - half, near_pedal[1]],
                    [near_pedal[0] + half, near_pedal[1]],
                ],
            },
            RigLimb {
                ink: LimbInk::Near,
                points: vec![hip, near_knee, near_pedal],
            },
        ];

        Self {
            far_count: 2,
            limbs,
            head: None,
            rider_offset: [shift, bob],
        }
    }
}

#[derive(Clone, Debug)]
pub struct VehicleSpec {
    pub key: String,
    pub scenery: String,
    pub ground_y: Option<f32>,
    pub heading_deg: Option<f32>,
    pub motion: VehicleMotionSpec,
    pub rig: Option<VehicleRig>,
    pub parts: Vec<VehiclePartSpec>,
}

impl VehicleSpec {
    /// Upstream world speed (canvas units/sec) for `band_or_heat` in `0.0..=1.0`.
    #[inline]
    pub fn ground_speed(&self, band_or_heat: f32) -> f32 {
        let t = band_or_heat.clamp(0.0, 1.0);
        if self.motion.speed_high() > self.motion.speed_low() {
            self.motion.speed_low() + (self.motion.speed_high() - self.motion.speed_low()) * t
        } else if self.motion.speed_low() > 0.0 {
            self.motion.speed_low()
        } else {
            30.0 + 120.0 * t
        }
    }
}

/// Parsed `vehicles.json` catalog covering all 14 official vehicles and role styles.
#[derive(Clone, Debug)]
pub struct VehicleCatalog {
    pub canvas_w: f32,
    pub canvas_h: f32,
    pub orb_fraction: f32,
    pub base_stroke_width: f32,
    pub roles: HashMap<String, VehicleRoleStyle>,
    pub vehicles: Vec<VehicleSpec>,
    by_key: HashMap<String, usize>,
}

#[derive(Deserialize)]
struct RawCatalog {
    canvas: RawCanvas,
    stroke: RawStroke,
    roles: HashMap<String, VehicleRoleStyle>,
    vehicles: Vec<RawVehicle>,
}

#[derive(Deserialize)]
struct RawCanvas {
    width: f32,
    height: f32,
    #[serde(default = "default_orb", rename = "orbFraction")]
    orb_fraction: f32,
}

fn default_orb() -> f32 {
    0.72
}

#[derive(Deserialize)]
struct RawStroke {
    width: f32,
}

#[derive(Deserialize)]
struct RawVehicle {
    key: String,
    #[serde(default)]
    scenery: String,
    #[serde(default, rename = "groundY")]
    ground_y: Option<f32>,
    #[serde(default)]
    heading: Option<f32>,
    #[serde(default)]
    motion: VehicleMotionSpec,
    #[serde(default)]
    rig: Option<RawRig>,
    #[serde(default)]
    parts: Vec<RawPart>,
}

#[derive(Deserialize)]
struct RawCrank {
    pivot: [f32; 2],
    length: f32,
    radius: f32,
}

#[derive(Deserialize)]
#[serde(tag = "type")]
enum RawRig {
    #[serde(rename = "walk")]
    Walk {
        hip: [f32; 2],
        torso: [f32; 2],
        head: [f32; 3],
        thigh: f32,
        shin: f32,
        foot: f32,
        #[serde(rename = "upperArm")]
        upper_arm: f32,
        forearm: f32,
        cycle: f32,
        stance: f32,
        lift: f32,
        bob: f32,
        #[serde(rename = "armSwing")]
        arm_swing: f32,
        elbow: f32,
    },
    #[serde(rename = "pedal")]
    Pedal {
        hip: [f32; 2],
        crank: RawCrank,
        thigh: f32,
        shin: f32,
        pedal: f32,
        bob: f32,
    },
}

#[derive(Deserialize)]
struct RawPart {
    id: String,
    role: String,
    #[serde(default, rename = "d", alias = "path")]
    d: Option<String>,
    #[serde(default)]
    circle: Option<[f32; 3]>,
    #[serde(default)]
    spin: Option<VehicleSpinSpec>,
    #[serde(default)]
    nozzle: Option<VehicleNozzleSpec>,
    #[serde(default)]
    sprung: Option<bool>,
    #[serde(default)]
    bleed: bool,
}

impl VehicleCatalog {
    /// Parse `vehicles.json` into pre-parsed SVG path operations & role/animation specs.
    pub fn parse(json: &str) -> Result<Self, String> {
        let raw: RawCatalog =
            serde_json::from_str(json).map_err(|e| format!("vehicles.json parse error: {e}"))?;
        let mut vehicles = Vec::with_capacity(raw.vehicles.len());
        let mut by_key = HashMap::with_capacity(raw.vehicles.len());

        for rv in raw.vehicles {
            let mut parts = Vec::with_capacity(rv.parts.len());
            for rp in rv.parts {
                let role_sprung = raw
                    .roles
                    .get(&rp.role)
                    .map(|r| r.sprung)
                    .unwrap_or(true);
                let ops = match rp.d {
                    Some(ref d) => Some(parse_svg_path(d)?),
                    None => None,
                };
                parts.push(VehiclePartSpec {
                    id: rp.id,
                    role: rp.role,
                    ops,
                    circle: rp.circle,
                    spin: rp.spin,
                    nozzle: rp.nozzle,
                    sprung: rp.sprung.unwrap_or(role_sprung),
                    bleed: rp.bleed,
                });
            }
            let rig = rv.rig.map(|r| match r {
                RawRig::Walk {
                    hip,
                    torso,
                    head,
                    thigh,
                    shin,
                    foot,
                    upper_arm,
                    forearm,
                    cycle,
                    stance,
                    lift,
                    bob,
                    arm_swing,
                    elbow,
                } => VehicleRig::Walk(WalkRigSpec {
                    hip,
                    torso,
                    head,
                    thigh,
                    shin,
                    foot,
                    upper_arm,
                    forearm,
                    cycle,
                    stance,
                    lift,
                    bob,
                    arm_swing,
                    elbow,
                }),
                RawRig::Pedal {
                    hip,
                    crank,
                    thigh,
                    shin,
                    pedal,
                    bob,
                } => VehicleRig::Pedal(PedalRigSpec {
                    hip,
                    crank_pivot: crank.pivot,
                    crank_length: crank.length,
                    crank_radius: crank.radius,
                    thigh,
                    shin,
                    pedal,
                    bob,
                }),
            });
            let idx = vehicles.len();
            by_key.insert(rv.key.clone(), idx);
            vehicles.push(VehicleSpec {
                key: rv.key,
                scenery: rv.scenery,
                ground_y: rv.ground_y,
                heading_deg: rv.heading,
                motion: rv.motion,
                rig,
                parts,
            });
        }

        Ok(Self {
            canvas_w: raw.canvas.width.max(1.0),
            canvas_h: raw.canvas.height.max(1.0),
            orb_fraction: raw.canvas.orb_fraction,
            base_stroke_width: raw.stroke.width.max(0.5),
            roles: raw.roles,
            vehicles,
            by_key,
        })
    }

    /// Lookup a vehicle by its upstream key (e.g. `"raceCar"`, `"rocket"`, `"fighterJet"`).
    pub fn get(&self, key: &str) -> Option<&VehicleSpec> {
        self.by_key.get(key).map(|&i| &self.vehicles[i])
    }
}

// ---------------------------------------------------------------------------
// Animation state & Direct2D rendering (Windows pure-software DcCanvas)
// ---------------------------------------------------------------------------

/// Per-element animation override for [`render_svg_animated`].
#[derive(Clone, Debug, Default)]
pub struct ElementAnim {
    pub dx: f32,
    pub dy: f32,
    pub rotate_deg: f32,
    pub pivot: (f32, f32),
    pub opacity_mul: f32,
}

impl ElementAnim {
    pub const fn new() -> Self {
        Self {
            dx: 0.0,
            dy: 0.0,
            rotate_deg: 0.0,
            pivot: (0.0, 0.0),
            opacity_mul: 1.0,
        }
    }
}

/// Animation parameters for generic SVG rendering.
#[derive(Clone, Debug, Default)]
pub struct SvgAnimState {
    /// Whole-document translation in SVG viewBox units.
    pub offset_x: f32,
    pub offset_y: f32,
    /// Whole-document rotation in degrees around viewBox center.
    pub rotate_deg: f32,
    /// Global opacity multiplier (`0.0..=1.0`, ideal for 350ms tier cross-fade).
    pub opacity: f32,
    /// Optional per-element overrides keyed by element `id`, `role`, or `group_id`.
    pub overrides: HashMap<String, ElementAnim>,
}

impl SvgAnimState {
    pub fn steady(opacity: f32) -> Self {
        Self {
            offset_x: 0.0,
            offset_y: 0.0,
            rotate_deg: 0.0,
            opacity: opacity.clamp(0.0, 1.0),
            overrides: HashMap::new(),
        }
    }
}

/// Animation frame parameters for [`render_vehicle_animated`].
#[derive(Clone, Copy, Debug)]
pub struct VehicleAnimState {
    /// Elapsed animation clock in seconds (drives wheel spin, bob, float, flame flicker).
    pub time_sec: f32,
    /// Travelled world distance in canvas units (drives wheel rotation `distance / radius`
    /// and scenery parallax; if `<= 0.0`, derived automatically from `time_sec` and `heat`).
    pub distance: f32,
    /// Normalized heat `0.0..=1.0` (0 = resting/idle, 1 = redline).
    pub heat: f32,
    /// Global opacity `0.0..=1.0` (supports 350ms cross-fade between tiers).
    pub opacity: f32,
    /// Whether to draw subtle scrolling scenery lines (road dashes / rail / stars).
    pub show_scenery: bool,
}

impl Default for VehicleAnimState {
    fn default() -> Self {
        Self {
            time_sec: 0.0,
            distance: 0.0,
            heat: 0.0,
            opacity: 1.0,
            show_scenery: true,
        }
    }
}

/// Styling options when tinting SVG / vehicle artwork into Direct2D.
#[cfg(windows)]
#[derive(Clone, Copy, Debug)]
pub struct SvgRenderStyle {
    /// Optional primary tint overriding SVG base stroke/fill colors (preserves element opacity).
    pub tint_color: Option<crate::d2d::Color>,
    /// Optional hot accent color for `light` / `glow` / `flameCore` roles (defaults to warm white-gold `#FDE9A4`).
    pub hot_color: Option<crate::d2d::Color>,
    /// Stroke width multiplier (default `1.0`).
    pub stroke_scale: f32,
}

#[cfg(windows)]
impl Default for SvgRenderStyle {
    fn default() -> Self {
        Self {
            tint_color: None,
            hot_color: Some(crate::d2d::rgb(0xFDE9A4)),
            stroke_scale: 1.0,
        }
    }
}

#[cfg(windows)]
fn to_d2d_ops(ops: &[SvgPathOp]) -> Vec<crate::d2d::PathOp> {
    ops.iter()
        .map(|&op| match op {
            SvgPathOp::MoveTo(x, y) => crate::d2d::PathOp::MoveTo(x, y),
            SvgPathOp::LineTo(x, y) => crate::d2d::PathOp::LineTo(x, y),
            SvgPathOp::CubicTo {
                x1,
                y1,
                x2,
                y2,
                x,
                y,
            } => crate::d2d::PathOp::CubicTo {
                x1,
                y1,
                x2,
                y2,
                x,
                y,
            },
            SvgPathOp::QuadTo { x1, y1, x, y } => crate::d2d::PathOp::QuadTo { x1, y1, x, y },
            SvgPathOp::ArcTo {
                rx,
                ry,
                x_rot_deg,
                large_arc,
                sweep_cw,
                x,
                y,
            } => crate::d2d::PathOp::ArcTo {
                rx,
                ry,
                x_rot_deg,
                large_arc,
                sweep_cw,
                x,
                y,
            },
            SvgPathOp::Close => crate::d2d::PathOp::Close,
        })
        .collect()
}

#[cfg(windows)]
fn fit_viewbox_transform(
    vx: f32,
    vy: f32,
    vw: f32,
    vh: f32,
    bounds: crate::d2d::Rect,
) -> Affine2D {
    let sx = bounds.w / vw.max(1e-3);
    let sy = bounds.h / vh.max(1e-3);
    let s = sx.min(sy);
    let ox = bounds.x + (bounds.w - vw * s) * 0.5 - vx * s;
    let oy = bounds.y + (bounds.h - vh * s) * 0.5 - vy * s;
    Affine2D([s, 0.0, 0.0, s, ox, oy])
}

#[cfg(windows)]
fn resolve_paint(
    paint: SvgPaint,
    alpha: f32,
    style: &SvgRenderStyle,
) -> Option<crate::d2d::Color> {
    if alpha <= 0.001 {
        return None;
    }
    let a = alpha.clamp(0.0, 1.0);
    match paint {
        SvgPaint::None => None,
        SvgPaint::CurrentColor => {
            let base = style.tint_color.unwrap_or_else(|| crate::d2d::rgb(0xFFFFFF));
            Some(crate::d2d::with_alpha(base, base.a * a))
        }
        SvgPaint::Rgb(hex) => {
            // Preserve warm hot highlights (e.g. `#FDE9A4`) when hot_color is provided
            if hex == 0xFDE9A4 {
                if let Some(hot) = style.hot_color {
                    return Some(crate::d2d::with_alpha(hot, hot.a * a));
                }
            }
            if let Some(tint) = style.tint_color {
                Some(crate::d2d::with_alpha(tint, tint.a * a))
            } else {
                Some(crate::d2d::rgba(hex, a))
            }
        }
    }
}

/// Render a parsed [`SvgDocument`] into `bounds` on a pure-software Direct2D [`Canvas`].
#[cfg(windows)]
pub fn render_svg(
    canvas: &crate::d2d::Canvas<'_>,
    doc: &SvgDocument,
    bounds: crate::d2d::Rect,
    style: &SvgRenderStyle,
) {
    render_svg_animated(canvas, doc, bounds, style, &SvgAnimState::steady(1.0));
}

/// Render a parsed [`SvgDocument`] with whole-document and per-element (`id`/`role`/`group_id`)
/// transform & opacity animations into `bounds`.
#[cfg(windows)]
pub fn render_svg_animated(
    canvas: &crate::d2d::Canvas<'_>,
    doc: &SvgDocument,
    bounds: crate::d2d::Rect,
    style: &SvgRenderStyle,
    anim: &SvgAnimState,
) {
    if doc.elements.is_empty() || bounds.w <= 0.5 || bounds.h <= 0.5 || anim.opacity <= 0.001 {
        return;
    }
    let fit = fit_viewbox_transform(doc.view_x, doc.view_y, doc.view_w, doc.view_h, bounds);
    let cx = doc.view_x + doc.view_w * 0.5;
    let cy = doc.view_y + doc.view_h * 0.5;
    let global_anim = Affine2D::rotate_around_deg(anim.rotate_deg, cx, cy)
        .then(Affine2D::translate(anim.offset_x, anim.offset_y));
    let root_m = global_anim.then(fit);

    for el in &doc.elements {
        let ov = el
            .id
            .as_deref()
            .and_then(|k| anim.overrides.get(k))
            .or_else(|| el.role.as_deref().and_then(|k| anim.overrides.get(k)))
            .or_else(|| el.group_id.as_deref().and_then(|k| anim.overrides.get(k)));

        let el_op = (el.opacity * anim.opacity * ov.map_or(1.0, |o| o.opacity_mul)).clamp(0.0, 1.0);
        if el_op <= 0.001 {
            continue;
        }
        let mut local = el.transform;
        if let Some(o) = ov {
            let anim_m = Affine2D::rotate_around_deg(o.rotate_deg, o.pivot.0, o.pivot.1)
                .then(Affine2D::translate(o.dx, o.dy));
            local = local.then(anim_m);
        }
        let full = local.then(root_m);
        let fill = resolve_paint(el.fill, el_op * el.fill_opacity, style);
        let sw = (el.stroke_width * style.stroke_scale).max(0.0);
        let stroke = resolve_paint(el.stroke, el_op * el.stroke_opacity, style)
            .filter(|_| sw > 0.0)
            .map(|c| (c, sw, el.stroke_dashed));

        canvas.with_transform(crate::d2d::Transform2D::from_affine(full.0), || match &el.shape {
            SvgShape::Path(ops) => {
                let d2d_ops = to_d2d_ops(ops);
                canvas.draw_path_ops(&d2d_ops, fill, stroke);
            }
            SvgShape::Circle { cx, cy, r } => {
                if let Some(fc) = fill {
                    canvas.fill_circle(*cx, *cy, *r, fc);
                }
                if let Some((sc, w, _)) = stroke {
                    canvas.stroke_circle(*cx, *cy, *r, sc, w);
                }
            }
            SvgShape::Ellipse { cx, cy, rx, ry } => {
                if let Some(fc) = fill {
                    canvas.fill_ellipse(*cx, *cy, *rx, *ry, fc);
                }
                if let Some((sc, w, _)) = stroke {
                    canvas.stroke_ellipse(*cx, *cy, *rx, *ry, sc, w);
                }
            }
            SvgShape::Line { x1, y1, x2, y2 } => {
                if let Some((sc, w, dashed)) = stroke {
                    if dashed {
                        canvas.dashed_line(*x1, *y1, *x2, *y2, sc, w);
                    } else {
                        canvas.line(*x1, *y1, *x2, *y2, sc, w);
                    }
                }
            }
            SvgShape::Rect {
                x,
                y,
                w,
                h,
                rx,
                ry,
            } => {
                let r = crate::d2d::Rect::new(*x, *y, *w, *h);
                let rad = rx.max(*ry);
                if let Some(fc) = fill {
                    canvas.fill_round_rect(r, rad, fc);
                }
                if let Some((sc, sw, _)) = stroke {
                    canvas.stroke_round_rect(r, rad, sc, sw);
                }
            }
        });
    }
}

/// Convenience wrapper placing the 100×100 vehicle canvas centered inside an orb of diameter
/// `orb_diameter` scaled by `catalog.orb_fraction` (`0.72` upstream) with exact `safeCircle`
/// radial feathering (`solid=42` -> `clear=49`).
///
/// Automatically drives 1:1 `HeroRig` 2-bone IK pedaling (`bicycle`/`ebike`) and walking/standing
/// (`walk`/`idle`). For custom smooth `stand` (`0.0..=1.0`) or startup `pedal_lift`, use
/// [`render_vehicle_in_orb_with_rig`].
#[cfg(windows)]
pub fn render_vehicle_in_orb(
    canvas: &crate::d2d::Canvas<'_>,
    catalog: &VehicleCatalog,
    key: &str,
    fallback_svg: Option<&SvgDocument>,
    orb_cx: f32,
    orb_cy: f32,
    orb_diameter: f32,
    style: &SvgRenderStyle,
    anim: &VehicleAnimState,
) {
    let stand = if key == "idle" || anim.heat <= 0.005 {
        1.0
    } else {
        0.0
    };
    render_vehicle_in_orb_with_rig(
        canvas,
        catalog,
        key,
        fallback_svg,
        orb_cx,
        orb_cy,
        orb_diameter,
        style,
        anim,
        stand,
        0.0,
    );
}

/// Same as [`render_vehicle_in_orb`] with explicit `stand` (`0.0` walking ↔ `1.0` standing for
/// `walk`/`idle`) and `pedal_lift` (startup stand-on-pedals hip lift for `bicycle`/`ebike`).
#[cfg(windows)]
pub fn render_vehicle_in_orb_with_rig(
    canvas: &crate::d2d::Canvas<'_>,
    catalog: &VehicleCatalog,
    key: &str,
    fallback_svg: Option<&SvgDocument>,
    orb_cx: f32,
    orb_cy: f32,
    orb_diameter: f32,
    style: &SvgRenderStyle,
    anim: &VehicleAnimState,
    stand: f32,
    pedal_lift: f32,
) {
    let side = orb_diameter * catalog.orb_fraction.clamp(0.5, 0.85);
    let bounds = crate::d2d::Rect::new(orb_cx - side * 0.5, orb_cy - side * 0.5, side, side);
    render_vehicle_animated_with_rig(
        canvas,
        catalog,
        key,
        fallback_svg,
        bounds,
        style,
        anim,
        stand,
        pedal_lift,
    );
}

/// Render one of the 14 official vehicles with full `vehicles.json` animation & 2-bone IK rig:
/// - Exact `safeCircle` radial edge feathering (`solid=42..clear=49` via `PushLayer` opacityBrush)
/// - `PedalRigSpec` (`bicycle`/`ebike`) 2-bone IK legs + pedals (far limbs at 42% behind frame,
///   near limbs & crank in front, `rider` torso/arm/head shifted by `rider_offset`)
/// - `WalkRigSpec` (`walk`/`idle`) 2-bone IK gait + arm swing + smooth standing transition
/// - Exact wheel/spoke/crank rotation around each part's `spin.pivot`
/// - Sprung body suspension bounce (`motion.bob`) / air float (`motion.float`) / maglev hover
/// - Nozzle `flame` / `flameCore` pulse and `shock` / `light` hot highlights
/// - Subtle scrolling scenery & high-speed streaks (`show_scenery`)
#[cfg(windows)]
pub fn render_vehicle_animated(
    canvas: &crate::d2d::Canvas<'_>,
    catalog: &VehicleCatalog,
    key: &str,
    fallback_svg: Option<&SvgDocument>,
    bounds: crate::d2d::Rect,
    style: &SvgRenderStyle,
    anim: &VehicleAnimState,
) {
    let stand = if key == "idle" || anim.heat <= 0.005 {
        1.0
    } else {
        0.0
    };
    render_vehicle_animated_with_rig(
        canvas,
        catalog,
        key,
        fallback_svg,
        bounds,
        style,
        anim,
        stand,
        0.0,
    );
}

/// Same as [`render_vehicle_animated`] with explicit `stand` (`0.0..=1.0`) and `pedal_lift`.
#[cfg(windows)]
pub fn render_vehicle_animated_with_rig(
    canvas: &crate::d2d::Canvas<'_>,
    catalog: &VehicleCatalog,
    key: &str,
    fallback_svg: Option<&SvgDocument>,
    bounds: crate::d2d::Rect,
    style: &SvgRenderStyle,
    anim: &VehicleAnimState,
    stand: f32,
    pedal_lift: f32,
) {
    if bounds.w <= 1.0 || bounds.h <= 1.0 || anim.opacity <= 0.001 {
        return;
    }

    let fit = fit_viewbox_transform(0.0, 0.0, catalog.canvas_w, catalog.canvas_h, bounds);
    let k = fit.0[0];
    let (mask_cx, mask_cy) = fit.apply(catalog.canvas_w * 0.5, catalog.canvas_h * 0.5);
    let solid_r = 42.0 * k;
    let clear_r = 49.0 * k;

    canvas.with_radial_mask(mask_cx, mask_cy, solid_r, clear_r, || {
        render_vehicle_unmasked(
            canvas,
            catalog,
            key,
            fallback_svg,
            bounds,
            fit,
            style,
            anim,
            stand,
            pedal_lift,
        );
    });
}

#[cfg(windows)]
fn draw_rig_limb(
    canvas: &crate::d2d::Canvas<'_>,
    catalog: &VehicleCatalog,
    limb: &RigLimb,
    base_col: crate::d2d::Color,
    opacity: f32,
    stroke_scale: f32,
) {
    if limb.points.len() < 2 {
        return;
    }
    let role_name = if limb.ink == LimbInk::Crank {
        "crank"
    } else {
        "rider"
    };
    let role = catalog.roles.get(role_name);
    let weight = role.map_or(1.0, |r| r.weight);
    let role_op = role.map_or(1.0, |r| r.opacity);
    let factor = if limb.ink == LimbInk::Far { 0.42 } else { 1.0 };
    let alpha = (role_op * factor * opacity).clamp(0.0, 1.0);
    if alpha <= 0.001 {
        return;
    }
    let sw = catalog.base_stroke_width * weight * stroke_scale;
    let mut ops = Vec::with_capacity(limb.points.len());
    ops.push(crate::d2d::PathOp::MoveTo(limb.points[0][0], limb.points[0][1]));
    for p in &limb.points[1..] {
        ops.push(crate::d2d::PathOp::LineTo(p[0], p[1]));
    }
    canvas.draw_path_ops(
        &ops,
        None,
        Some((crate::d2d::with_alpha(base_col, base_col.a * alpha), sw, false)),
    );
}

#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
fn render_vehicle_unmasked(
    canvas: &crate::d2d::Canvas<'_>,
    catalog: &VehicleCatalog,
    key: &str,
    fallback_svg: Option<&SvgDocument>,
    bounds: crate::d2d::Rect,
    fit: Affine2D,
    style: &SvgRenderStyle,
    anim: &VehicleAnimState,
    stand: f32,
    pedal_lift: f32,
) {
    // Map "idle" onto the "walk" spec so it uses the authentic WalkRig standing pose (stand = 1.0)
    let lookup_key = if key == "idle" { "walk" } else { key };
    let spec_opt = catalog.get(lookup_key);
    let has_drawable = spec_opt.is_some_and(|s| !s.parts.is_empty() || s.rig.is_some());

    if !has_drawable {
        if let Some(doc) = fallback_svg {
            render_svg_animated(canvas, doc, bounds, style, &SvgAnimState::steady(anim.opacity));
        }
        return;
    }

    let spec = spec_opt.unwrap();
    let heat = anim.heat.clamp(0.0, 1.0);
    let t = anim.time_sec;

    let speed_units = spec.ground_speed(heat);
    let dist = if anim.distance > 0.0 {
        anim.distance
    } else if heat <= 0.005 && spec.motion.rest > 0.0 {
        spec.motion.rest
    } else {
        t * speed_units
    };

    let bob_y = if spec.motion.bob > 0.0 {
        (t * (7.5 + heat * 6.0)).sin() * spec.motion.bob * (0.35 + 0.65 * heat)
    } else {
        0.0
    };
    let float_y = if spec.motion.float > 0.0 {
        (t * 2.6).sin() * spec.motion.float
    } else {
        0.0
    };
    let hover_y = if spec.motion.hover > 0.0 {
        (t * 3.8).sin() * spec.motion.hover
    } else {
        0.0
    };
    let sprung_dy = bob_y + float_y - hover_y;
    let pitch_deg = if spec.motion.bob > 0.0 {
        (t * (6.0 + heat * 4.5)).cos() * (0.4 + heat * 0.9)
    } else if spec.motion.float > 0.0 {
        (t * 1.9).cos() * 1.4
    } else {
        0.0
    };

    let base_col = style.tint_color.unwrap_or_else(|| crate::d2d::rgb(0x55B1F8));
    let hot_col = style.hot_color.unwrap_or_else(|| crate::d2d::rgb(0xFDE9A4));

    // Solve procedural rig pose (Walk / Pedal) if present
    let eff_stand = if key == "idle" { 1.0 } else { stand.clamp(0.0, 1.0) };
    let pose = match spec.rig {
        Some(VehicleRig::Walk(ref wr)) => {
            let ground = spec.ground_y.unwrap_or(79.0);
            Some(RigPose::walk(wr, dist, ground, eff_stand))
        }
        Some(VehicleRig::Pedal(ref pr)) => Some(RigPose::pedal(pr, dist, pedal_lift)),
        None => None,
    };
    let is_pedal = matches!(spec.rig, Some(VehicleRig::Pedal(_)));

    // Idle walker dims slightly like official `idle.svg` (`0.60` near, `0.25` far)
    let pose_opacity = if key == "idle" {
        anim.opacity * 0.62
    } else {
        anim.opacity
    };

    // 1. Scenery + speed streaks under vehicle (already feathered by outer safeCircle radial mask)
    if anim.show_scenery {
        canvas.with_transform(crate::d2d::Transform2D::from_affine(fit.0), || {
            draw_vehicle_scenery(canvas, spec, dist, heat, base_col, anim.opacity);
        });
    }

    // 2. Far-side limbs behind vehicle parts (`FarCount`, 42% opacity)
    if let Some(ref p) = pose {
        canvas.with_transform(crate::d2d::Transform2D::from_affine(fit.0), || {
            for limb in p.limbs.iter().take(p.far_count) {
                draw_rig_limb(canvas, catalog, limb, base_col, pose_opacity, style.stroke_scale);
            }
        });
    }

    // 3. Static / spinning / sprung vehicle parts in order
    let flame_pulse = 0.82 + 0.18 * (t * 26.0).sin();
    let flame_scale = 0.88 + 0.24 * (0.5 + 0.5 * (t * 31.0).sin()) * (0.5 + 0.5 * heat);

    for part in &spec.parts {
        let role = catalog.roles.get(&part.role);
        let weight = role.map_or(1.0, |r| r.weight);
        let role_op = role.map_or(1.0, |r| r.opacity);
        let is_hot = role.and_then(|r| r.color.as_deref()) == Some("hot");
        let fill_kind = role.and_then(|r| r.fill.as_deref());
        let fill_op = role.map_or(0.0, |r| r.fill_opacity);

        let mut part_op = (role_op * anim.opacity).clamp(0.0, 1.0);
        if part.role == "flame" || part.role == "flameCore" {
            part_op *= flame_pulse;
        } else if part.role == "shock" {
            part_op *= 0.65 + 0.35 * (t * 14.0).sin().abs();
        }
        if part_op <= 0.001 {
            continue;
        }

        let mut local = Affine2D::identity();
        if let Some(ref spin) = part.spin {
            if spin.radius.abs() > 0.01 {
                let deg = (dist / spin.radius).to_degrees();
                local = local.then(Affine2D::rotate_around_deg(deg, spin.pivot[0], spin.pivot[1]));
            }
        }
        if let Some(ref nz) = part.nozzle {
            let s = flame_scale;
            let tx = nz.at[0];
            let ty = nz.at[1];
            let pulse = Affine2D::translate(-tx, -ty)
                .then(Affine2D::scale(s, s))
                .then(Affine2D::translate(tx, ty));
            local = local.then(pulse);
        }
        // Pedal rig rider parts (torso, arm, head) follow hip bob & startup lift
        if is_pedal && part.role == "rider" {
            if let Some(ref p) = pose {
                local = local.then(Affine2D::translate(p.rider_offset[0], p.rider_offset[1]));
            }
        }
        if part.sprung {
            local = local
                .then(Affine2D::rotate_around_deg(pitch_deg, 50.0, 50.0))
                .then(Affine2D::translate(0.0, sprung_dy));
        }

        let full = local.then(fit);
        let stroke_col = if is_hot { hot_col } else { base_col };
        let sw = catalog.base_stroke_width * weight * style.stroke_scale;
        let stroke = if sw > 0.01 {
            Some((crate::d2d::with_alpha(stroke_col, stroke_col.a * part_op), sw, false))
        } else {
            None
        };
        let fill = match fill_kind {
            Some("heat") => Some(crate::d2d::with_alpha(
                base_col,
                base_col.a * part_op * fill_op,
            )),
            Some("hot") => Some(crate::d2d::with_alpha(
                hot_col,
                hot_col.a * part_op * fill_op,
            )),
            _ => None,
        };

        canvas.with_transform(crate::d2d::Transform2D::from_affine(full.0), || {
            if let Some(ref ops) = part.ops {
                let d2d_ops = to_d2d_ops(ops);
                canvas.draw_path_ops(&d2d_ops, fill, stroke);
            } else if let Some([cx, cy, r]) = part.circle {
                if let Some(fc) = fill {
                    canvas.fill_circle(cx, cy, r, fc);
                }
                if let Some((sc, w, _)) = stroke {
                    canvas.stroke_circle(cx, cy, r, sc, w);
                }
            }
        });
    }

    // 4. Near-side limbs + near pedal + walker head in front of vehicle parts
    if let Some(ref p) = pose {
        canvas.with_transform(crate::d2d::Transform2D::from_affine(fit.0), || {
            for limb in p.limbs.iter().skip(p.far_count) {
                draw_rig_limb(canvas, catalog, limb, base_col, pose_opacity, style.stroke_scale);
            }
            if let Some([hx, hy, hr]) = p.head {
                let rider = catalog.roles.get("rider");
                let weight = rider.map_or(1.0, |r| r.weight);
                let role_op = rider.map_or(1.0, |r| r.opacity);
                let alpha = (role_op * pose_opacity).clamp(0.0, 1.0);
                if alpha > 0.001 {
                    let sw = catalog.base_stroke_width * weight * style.stroke_scale;
                    canvas.stroke_circle(
                        hx,
                        hy,
                        hr,
                        crate::d2d::with_alpha(base_col, base_col.a * alpha),
                        sw,
                    );
                }
            }
        });
    }
}

#[cfg(windows)]
fn draw_vehicle_scenery(
    canvas: &crate::d2d::Canvas<'_>,
    spec: &VehicleSpec,
    dist: f32,
    heat: f32,
    base_col: crate::d2d::Color,
    opacity: f32,
) {
    let col = crate::d2d::with_alpha(base_col, base_col.a * opacity * 0.28);
    // Subtle high-speed air streaks across the orb when moving fast
    if heat > 0.25 {
        let streak_a = ((heat - 0.25) / 0.75).clamp(0.0, 1.0) * opacity * 0.22;
        let sc = crate::d2d::with_alpha(base_col, base_col.a * streak_a);
        for (i, &(y, len, spd)) in [
            (27.0_f32, 16.0_f32, 1.35_f32),
            (36.0, 12.0, 1.05),
            (72.0, 14.0, 1.2),
        ]
        .iter()
        .enumerate()
        {
            let period = 86.0 + i as f32 * 13.0;
            let shift = (dist * spd + i as f32 * 29.0).rem_euclid(period);
            let x = 96.0 - shift;
            canvas.line(x, y, x + len, y, sc, 0.9);
        }
    }
    match spec.scenery.as_str() {
        "road" => {
            if let Some(gy) = spec.ground_y {
                let period = 12.0_f32;
                let shift = dist.rem_euclid(period);
                let mut x = 10.0 - shift;
                while x < 92.0 {
                    let x0 = x.max(10.0);
                    let x1 = (x + 7.0).min(90.0);
                    if x1 > x0 {
                        canvas.line(x0, gy, x1, gy, col, 1.3);
                    }
                    x += period;
                }
            }
        }
        "rail" => {
            if let Some(gy) = spec.ground_y {
                canvas.line(10.0, gy, 90.0, gy, col, 1.2);
                let spacing = 9.0_f32;
                let shift = dist.rem_euclid(spacing);
                let mut x = 12.0 - shift;
                while x < 90.0 {
                    if x >= 10.0 {
                        canvas.line(x, gy, x - 1.5, gy + 2.6, col, 1.1);
                    }
                    x += spacing;
                }
            }
        }
        "guideway" => {
            if let Some(gy) = spec.ground_y {
                canvas.line(10.0, gy, 90.0, gy, col, 1.4);
                canvas.line(10.0, gy + 3.4, 90.0, gy + 3.4, crate::d2d::with_alpha(col, col.a * 0.6), 1.0);
                let spacing = 38.0_f32;
                let shift = dist.rem_euclid(spacing);
                let mut x = 14.0 - shift;
                while x < 90.0 {
                    if x >= 12.0 {
                        canvas.line(x, gy + 3.4, x, gy + 11.0, col, 1.5);
                    }
                    x += spacing;
                }
            }
        }
        "sky" | "stratosphere" => {
            let line_col = crate::d2d::with_alpha(base_col, base_col.a * opacity * 0.22);
            for (i, y) in [24.0_f32, 74.0, 82.0].iter().enumerate() {
                let p = 36.0 + i as f32 * 14.0;
                let shift = (dist * (0.25 + i as f32 * 0.1)).rem_euclid(p);
                let x = 92.0 - shift;
                canvas.line(x.max(12.0), *y, (x + 12.0).min(88.0), *y, line_col, 1.0);
            }
        }
        "space" => {
            let star_col = crate::d2d::with_alpha(base_col, base_col.a * opacity * 0.38);
            const SEEDS: [(f32, f32); 8] = [
                (18.0, 22.0),
                (34.0, 16.0),
                (62.0, 18.0),
                (82.0, 32.0),
                (22.0, 48.0),
                (78.0, 62.0),
                (64.0, 80.0),
                (42.0, 84.0),
            ];
            let shift = (dist * 0.35).rem_euclid(76.0);
            for &(sx, sy) in &SEEDS {
                let x = 12.0 + (sx - 12.0 - shift * 0.65).rem_euclid(76.0);
                let y = 12.0 + (sy - 12.0 + shift * 0.72).rem_euclid(76.0);
                canvas.fill_circle(x, y, 0.9, star_col);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn vehicles_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("agent-speed")
            .join("assets")
            .join("vehicles")
    }

    #[test]
    fn parses_all_14_official_vehicle_svgs() {
        let dir = vehicles_dir();
        let expected = [
            "idle.svg",
            "walk.svg",
            "bicycle.svg",
            "ebike.svg",
            "motorcycle.svg",
            "car.svg",
            "sportsCar.svg",
            "bulletTrain.svg",
            "raceCar.svg",
            "maglev.svg",
            "jetliner.svg",
            "fighterJet.svg",
            "hypersonic.svg",
            "rocket.svg",
        ];
        for name in expected {
            let path = dir.join(name);
            let xml = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("failed reading {}: {e}", path.display()));
            let doc = SvgDocument::parse(&xml)
                .unwrap_or_else(|e| panic!("failed parsing {name}: {e}"));
            assert_eq!(doc.view_w, 100.0, "{name} viewBox width");
            assert_eq!(doc.view_h, 100.0, "{name} viewBox height");
            assert!(!doc.elements.is_empty(), "{name} should have geometry");
            for el in &doc.elements {
                match &el.shape {
                    SvgShape::Path(ops) => assert!(!ops.is_empty(), "{name} empty path"),
                    SvgShape::Circle { r, .. } => assert!(*r > 0.0),
                    _ => {}
                }
            }
        }
    }

    #[test]
    fn parses_vehicles_json_catalog() {
        let path = vehicles_dir().join("vehicles.json");
        let raw = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("failed reading {}: {e}", path.display()));
        let cat = VehicleCatalog::parse(&raw).expect("vehicles.json parse");
        assert_eq!(cat.canvas_w, 100.0);
        assert_eq!(cat.canvas_h, 100.0);
        assert_eq!(cat.vehicles.len(), 13);
        assert!(cat.roles.contains_key("body"));
        assert!(cat.roles.contains_key("spoke"));
        assert!(cat.roles.contains_key("flameCore"));

        let race = cat.get("raceCar").expect("raceCar");
        assert_eq!(race.scenery, "road");
        assert!(race.motion.speed_high() > race.motion.speed_low());
        assert!(race.parts.iter().any(|p| p.spin.is_some()));
        assert!(race.parts.iter().any(|p| p.ops.as_ref().is_some_and(|o| !o.is_empty())));

        let rocket = cat.get("rocket").expect("rocket");
        assert_eq!(rocket.scenery, "space");
        assert!(rocket.parts.iter().any(|p| p.nozzle.is_some()));
        assert!(rocket.parts.iter().any(|p| p.role == "flameCore"));
        for v in &cat.vehicles {
            for p in &v.parts {
                assert!(
                    p.ops.as_ref().is_some_and(|o| !o.is_empty()) || p.circle.is_some(),
                    "{}.{} missing geometry",
                    v.key,
                    p.id
                );
            }
        }
    }

    #[test]
    fn parses_all_20_svg_path_commands_and_compact_syntax() {
        let d = "M10-5 20,10 m5 5 5-5 L30 40 l-2 3 H50 h-5 V60 v-4 \
                 C55 56 60 50 65 55 c2 2 4 4 6 0 S75 45 80 50 s4-4 6 0 \
                 Q88 40 90 50 q2 5 4 0 T98 50 t2-2 \
                 A5 5 0 01100 55 a4,6 30 10-5,5 Z z";
        let ops = parse_svg_path(d).expect("all 20 commands");
        assert!(ops.iter().any(|o| matches!(o, SvgPathOp::MoveTo(_, _))));
        assert!(ops.iter().any(|o| matches!(o, SvgPathOp::LineTo(_, _))));
        assert!(ops.iter().any(|o| matches!(o, SvgPathOp::CubicTo { .. })));
        assert!(ops.iter().any(|o| matches!(o, SvgPathOp::QuadTo { .. })));
        assert!(ops.iter().any(|o| matches!(o, SvgPathOp::ArcTo { large_arc: false, sweep_cw: true, .. })));
        assert!(ops.iter().any(|o| matches!(o, SvgPathOp::ArcTo { large_arc: true, sweep_cw: false, .. })));
        assert_eq!(ops.iter().filter(|o| matches!(o, SvgPathOp::Close)).count(), 2);
    }

    #[test]
    fn parses_shapes_groups_and_transforms() {
        let xml = r##"
        <svg viewBox="0 0 100 100">
          <g id="wheel" data-role="spoke" transform="translate(10, 20) scale(2)" opacity="0.5" stroke="#389BFF">
            <circle cx="5" cy="5" r="3" fill="none" stroke-width="2"/>
            <ellipse cx="10" cy="10" rx="4" ry="2"/>
            <line x1="0" y1="0" x2="10" y2="10" stroke-dasharray="3 2"/>
            <rect x="1" y="2" width="8" height="6" rx="1"/>
            <polyline points="0,0 5,5 10,0"/>
            <polygon points="0,0 10,0 5,10" transform="rotate(90 5 5)"/>
          </g>
        </svg>
        "##;
        let doc = SvgDocument::parse(xml).expect("parse shapes");
        assert_eq!(doc.elements.len(), 6);
        assert_eq!(doc.elements[0].group_id.as_deref(), Some("wheel"));
        assert_eq!(doc.elements[0].role.as_deref(), Some("spoke"));
        assert!((doc.elements[0].opacity - 0.5).abs() < 1e-4);
        assert!(doc.elements[2].stroke_dashed);
        // Verify translate(10, 20) scale(2) maps (5, 5) -> (20, 30)
        let (tx, ty) = doc.elements[0].transform.apply(5.0, 5.0);
        assert!((tx - 20.0).abs() < 1e-4);
        assert!((ty - 30.0).abs() < 1e-4);
    }

    #[test]
    fn parses_and_solves_walk_and_pedal_rigs_full_cycle() {
        let path = vehicles_dir().join("vehicles.json");
        let raw = std::fs::read_to_string(&path).expect("read vehicles.json");
        let cat = VehicleCatalog::parse(&raw).expect("parse catalog");

        // 1. Walk rig (walk & idle transition)
        let walk = cat.get("walk").expect("walk");
        let walk_rig = match walk.rig {
            Some(VehicleRig::Walk(ref w)) => w,
            _ => panic!("walk missing WalkRigSpec"),
        };
        let ground = walk.ground_y.unwrap_or(79.0);
        for &stand in &[0.0_f32, 0.5, 1.0] {
            for step in 0..24 {
                let d = walk_rig.cycle * (step as f32 / 24.0);
                let pose = RigPose::walk(walk_rig, d, ground, stand);
                assert_eq!(pose.far_count, 2);
                assert_eq!(pose.limbs.len(), 5);
                assert!(pose.head.is_some());
                for limb in &pose.limbs {
                    for &[x, y] in &limb.points {
                        assert!(x.is_finite() && y.is_finite());
                        assert!((0.0..=100.0).contains(&x), "x={x} out of canvas");
                        assert!((0.0..=100.0).contains(&y), "y={y} out of canvas");
                    }
                }
            }
        }
        // Standing pose (stand = 1.0) is invariant to distance
        let s0 = RigPose::walk(walk_rig, 0.0, ground, 1.0);
        let s1 = RigPose::walk(walk_rig, 19.2, ground, 1.0);
        assert_eq!(s0.limbs[3].points[2], s1.limbs[3].points[2]);

        // 2. Pedal rigs (bicycle & ebike) across full 0..2π crank rotation
        for key in ["bicycle", "ebike"] {
            let v = cat.get(key).unwrap_or_else(|| panic!("{key} missing"));
            let pr = match v.rig {
                Some(VehicleRig::Pedal(ref p)) => p,
                _ => panic!("{key} missing PedalRigSpec"),
            };
            for step in 0..36 {
                let phi = std::f32::consts::TAU * (step as f32 / 36.0);
                let dist = phi * pr.crank_radius;
                let pose = RigPose::pedal(pr, dist, 0.0);
                assert_eq!(pose.far_count, 2);
                assert_eq!(pose.limbs.len(), 4);
                assert_eq!(pose.limbs[0].ink, LimbInk::Far);
                assert_eq!(pose.limbs[1].ink, LimbInk::Far);
                assert_eq!(pose.limbs[2].ink, LimbInk::Crank);
                assert_eq!(pose.limbs[3].ink, LimbInk::Near);

                // Near leg IK bone lengths & forward knee bend
                let hip = pose.limbs[3].points[0];
                let knee = pose.limbs[3].points[1];
                let foot = pose.limbs[3].points[2];
                let d_thigh = ((knee[0] - hip[0]).powi(2) + (knee[1] - hip[1]).powi(2)).sqrt();
                let d_shin = ((foot[0] - knee[0]).powi(2) + (foot[1] - knee[1]).powi(2)).sqrt();
                assert!((d_thigh - pr.thigh).abs() < 0.05, "{key} thigh={d_thigh} vs {}", pr.thigh);
                assert!((d_shin - pr.shin).abs() < 0.05, "{key} shin={d_shin} vs {}", pr.shin);
                let cross = (foot[0] - hip[0]) * (knee[1] - hip[1])
                    - (foot[1] - hip[1]) * (knee[0] - hip[0]);
                assert!(cross < 0.0, "{key} knee must bend forward (+x), cross={cross}");

                // Pedal stays locked to crank pivot at exact crank_length
                let d_crank = ((foot[0] - pr.crank_pivot[0]).powi(2)
                    + (foot[1] - pr.crank_pivot[1]).powi(2))
                .sqrt();
                assert!(
                    (d_crank - pr.crank_length).abs() < 0.02,
                    "{key} crank radius mismatch: {d_crank} vs {}",
                    pr.crank_length
                );
            }
        }
    }
}
