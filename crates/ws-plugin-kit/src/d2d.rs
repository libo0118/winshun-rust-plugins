//! Low-memory Direct2D + DirectWrite UI rendering engine for WinShun Rust plugins.
//!
//! Uses `ID2D1Factory::CreateDCRenderTarget` + 32-bit top-down `CreateDIBSection`
//! + `DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)` so resident taskbar widgets
//! avoid permanent D3D11 VRAM allocations, while also supporting `ID2D1HwndRenderTarget`
//! for Win11 native Acrylic (`DWMSBT_TRANSIENTWINDOW`) popup surfaces.

#![cfg(windows)]

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ffi::c_void;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::mem::size_of;

use windows::core::{w, Interface, Result, BOOL, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HWND, POINT, RECT, SIZE};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_BEZIER_SEGMENT, D2D1_COLOR_F, D2D1_FIGURE_BEGIN_FILLED,
    D2D1_FIGURE_BEGIN_HOLLOW, D2D1_FIGURE_END_CLOSED, D2D1_FIGURE_END_OPEN, D2D1_GRADIENT_STOP,
    D2D1_PIXEL_FORMAT, D2D_RECT_F, D2D_SIZE_F,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1CreateFactory, ID2D1Brush, ID2D1DCRenderTarget, ID2D1Factory, ID2D1Geometry, ID2D1Layer,
    ID2D1RenderTarget, ID2D1SolidColorBrush, ID2D1StrokeStyle, D2D1_ANTIALIAS_MODE_ALIASED,
    D2D1_ANTIALIAS_MODE_PER_PRIMITIVE, D2D1_ARC_SEGMENT, D2D1_ARC_SIZE_LARGE, D2D1_ARC_SIZE_SMALL, D2D1_CAP_STYLE_FLAT,
    D2D1_CAP_STYLE_ROUND, D2D1_DASH_STYLE_CUSTOM, D2D1_DRAW_TEXT_OPTIONS_CLIP,
    D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT, D2D1_DRAW_TEXT_OPTIONS_NONE, D2D1_ELLIPSE,
    D2D1_EXTEND_MODE_CLAMP, D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_GAMMA_2_2,
    D2D1_LAYER_OPTIONS_NONE, D2D1_LAYER_PARAMETERS, D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES,
    D2D1_LINE_JOIN_ROUND, D2D1_QUADRATIC_BEZIER_SEGMENT, D2D1_RADIAL_GRADIENT_BRUSH_PROPERTIES,
    D2D1_RENDER_TARGET_PROPERTIES, D2D1_RENDER_TARGET_TYPE_SOFTWARE, D2D1_ROUNDED_RECT,
    D2D1_STROKE_STYLE_PROPERTIES, D2D1_SWEEP_DIRECTION_CLOCKWISE,
    D2D1_SWEEP_DIRECTION_COUNTER_CLOCKWISE, D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE,
};
use windows::Win32::Graphics::DirectWrite::{
    DWriteCreateFactory, IDWriteFactory, IDWriteFontCollection, IDWriteRenderingParams,
    IDWriteTextFormat, DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL,
    DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT, DWRITE_MEASURING_MODE_NATURAL,
    DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_PIXEL_GEOMETRY_FLAT,
    DWRITE_RENDERING_MODE_NATURAL_SYMMETRIC, DWRITE_TEXT_ALIGNMENT_CENTER,
    DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_TEXT_ALIGNMENT_TRAILING, DWRITE_TEXT_METRICS,
    DWRITE_TRIMMING, DWRITE_TRIMMING_GRANULARITY_CHARACTER, DWRITE_WORD_WRAPPING_NO_WRAP,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GdiFlush, SelectObject,
    AC_SRC_ALPHA, AC_SRC_OVER, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION, DIB_RGB_COLORS,
    HBITMAP, HDC, HGDIOBJ, SRCCOPY,
};
use windows::Win32::UI::WindowsAndMessaging::{UpdateLayeredWindow, ULW_ALPHA};
use windows_numerics::{Matrix3x2, Vector2};

/// A single geometry command for [`Canvas::draw_path_ops`] (absolute coordinates).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PathOp {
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

/// 2D affine transform helpers for Direct2D (`Matrix3x2` row-vector convention).
pub struct Transform2D;

impl Transform2D {
    #[inline]
    pub const fn identity() -> Matrix3x2 {
        Matrix3x2 {
            M11: 1.0,
            M12: 0.0,
            M21: 0.0,
            M22: 1.0,
            M31: 0.0,
            M32: 0.0,
        }
    }

    #[inline]
    pub const fn from_affine(m: [f32; 6]) -> Matrix3x2 {
        Matrix3x2 {
            M11: m[0],
            M12: m[1],
            M21: m[2],
            M22: m[3],
            M31: m[4],
            M32: m[5],
        }
    }

    #[inline]
    pub const fn translate(dx: f32, dy: f32) -> Matrix3x2 {
        Matrix3x2 {
            M11: 1.0,
            M12: 0.0,
            M21: 0.0,
            M22: 1.0,
            M31: dx,
            M32: dy,
        }
    }

    #[inline]
    pub const fn scale(sx: f32, sy: f32) -> Matrix3x2 {
        Matrix3x2 {
            M11: sx,
            M12: 0.0,
            M21: 0.0,
            M22: sy,
            M31: 0.0,
            M32: 0.0,
        }
    }

    #[inline]
    pub fn rotate_around_deg(deg: f32, cx: f32, cy: f32) -> Matrix3x2 {
        let r = deg.to_radians();
        let (s, c) = r.sin_cos();
        Matrix3x2 {
            M11: c,
            M12: s,
            M21: -s,
            M22: c,
            M31: cx - cx * c + cy * s,
            M32: cy - cx * s - cy * c,
        }
    }

    /// Compose `a` followed by `b` (`v' = (v * a) * b`).
    #[inline]
    pub fn mul(a: Matrix3x2, b: Matrix3x2) -> Matrix3x2 {
        Matrix3x2 {
            M11: a.M11 * b.M11 + a.M12 * b.M21,
            M12: a.M11 * b.M12 + a.M12 * b.M22,
            M21: a.M21 * b.M11 + a.M22 * b.M21,
            M22: a.M21 * b.M12 + a.M22 * b.M22,
            M31: a.M31 * b.M11 + a.M32 * b.M21 + b.M31,
            M32: a.M31 * b.M12 + a.M32 * b.M22 + b.M32,
        }
    }
}

/// Logical DIP rectangle.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    #[inline]
    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }

    #[inline]
    pub fn from_ltrb(l: f32, t: f32, r: f32, b: f32) -> Self {
        Self {
            x: l,
            y: t,
            w: (r - l).max(0.0),
            h: (b - t).max(0.0),
        }
    }

    #[inline]
    pub fn right(&self) -> f32 {
        self.x + self.w
    }

    #[inline]
    pub fn bottom(&self) -> f32 {
        self.y + self.h
    }

    #[inline]
    pub fn center(&self) -> (f32, f32) {
        (self.x + self.w * 0.5, self.y + self.h * 0.5)
    }

    #[inline]
    pub fn contains(&self, px: f32, py: f32) -> bool {
        px >= self.x && py >= self.y && px < self.x + self.w && py < self.y + self.h
    }

    #[inline]
    pub fn inset(&self, d: f32) -> Self {
        self.inset_xy(d, d)
    }

    #[inline]
    pub fn inset_xy(&self, dx: f32, dy: f32) -> Self {
        Self {
            x: self.x + dx,
            y: self.y + dy,
            w: (self.w - 2.0 * dx).max(0.0),
            h: (self.h - 2.0 * dy).max(0.0),
        }
    }

    #[inline]
    pub fn offset(&self, dx: f32, dy: f32) -> Self {
        Self {
            x: self.x + dx,
            y: self.y + dy,
            w: self.w,
            h: self.h,
        }
    }

    #[inline]
    pub(crate) fn to_d2d(self) -> D2D_RECT_F {
        D2D_RECT_F {
            left: self.x,
            top: self.y,
            right: self.x + self.w,
            bottom: self.y + self.h,
        }
    }
}

/// Direct2D RGBA color (`0.0..=1.0`).
pub type Color = D2D1_COLOR_F;

/// Build a `Color` from `0xRRGGBB` and alpha `0.0..=1.0`.
#[inline]
pub const fn rgba(hex: u32, a: f32) -> Color {
    Color {
        r: ((hex >> 16) & 0xFF) as f32 / 255.0,
        g: ((hex >> 8) & 0xFF) as f32 / 255.0,
        b: (hex & 0xFF) as f32 / 255.0,
        a,
    }
}

/// Build an opaque `Color` from `0xRRGGBB`.
#[inline]
pub const fn rgb(hex: u32) -> Color {
    rgba(hex, 1.0)
}

/// Return a copy of `c` with alpha replaced by `a`.
#[inline]
pub const fn with_alpha(c: Color, a: f32) -> Color {
    Color { a, ..c }
}

/// Horizontal text alignment.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Align {
    Left,
    Center,
    Right,
}

/// High-craft Win11 frosted-glass color palette (auto light/dark).
#[derive(Clone, Copy, Debug)]
pub struct Theme {
    pub dark: bool,
    /// Translucent tint painted over native Win11 Acrylic backdrop.
    pub surface_tint: Color,
    /// Opaque fallback surface when DWM Acrylic is unavailable.
    pub surface_fallback: Color,
    /// Outer subtle border on popup window.
    pub window_border: Color,
    /// Frosted card background.
    pub card_bg: Color,
    /// Frosted card hover background.
    pub card_hover: Color,
    /// 1px subtle card border.
    pub card_border: Color,
    /// Subtle top/inner specular edge highlight.
    pub card_highlight: Color,
    /// Hairline divider color.
    pub divider: Color,
    /// Progress bar / segmented control / gauge track background.
    pub track_bg: Color,
    /// Active segment pill background.
    pub segment_active_bg: Color,
    /// Taskbar capsule idle background (very subtle or transparent).
    pub pill_bg: Color,
    /// Taskbar capsule hover background.
    pub pill_hover: Color,
    /// Taskbar capsule subtle hover border.
    pub pill_border: Color,
    /// Primary text color.
    pub text_primary: Color,
    /// Secondary text color.
    pub text_secondary: Color,
    /// Muted/tertiary text color.
    pub text_muted: Color,
    /// Accent blue (`#0078D4` light / `#389BFF` dark).
    pub accent: Color,
    /// Soft translucent accent fill.
    pub accent_soft: Color,
    /// Apple green (`#34C759`).
    pub green: Color,
    /// Amber (`#FF9F0A`).
    pub amber: Color,
    /// Red (`#FF453A`).
    pub red: Color,
    /// Cyan start for sparkline gradient (`#22D3EE`).
    pub cyan: Color,
    /// Purple end for sparkline gradient (`#A855F7`).
    pub purple: Color,
    /// Pink active indicator (`#EC4899`).
    pub pink: Color,
}

impl Theme {
    /// Construct a light or dark Win11 palette.
    pub const fn for_mode(dark: bool) -> Self {
        if dark {
            Self {
                dark: true,
                surface_tint: rgba(0x181A20, 0.72),
                surface_fallback: rgba(0x1E2028, 0.98),
                window_border: rgba(0xFFFFFF, 0.12),
                card_bg: rgba(0xFFFFFF, 0.068),
                card_hover: rgba(0xFFFFFF, 0.115),
                card_border: rgba(0xFFFFFF, 0.11),
                card_highlight: rgba(0xFFFFFF, 0.16),
                divider: rgba(0xFFFFFF, 0.10),
                track_bg: rgba(0xFFFFFF, 0.11),
                segment_active_bg: rgba(0xFFFFFF, 0.16),
                pill_bg: rgba(0xFFFFFF, 0.0),
                pill_hover: rgba(0xFFFFFF, 0.11),
                pill_border: rgba(0xFFFFFF, 0.14),
                text_primary: rgb(0xF3F4F6),
                text_secondary: rgba(0xF3F4F6, 0.72),
                text_muted: rgba(0xF3F4F6, 0.48),
                accent: rgb(0x389BFF),
                accent_soft: rgba(0x389BFF, 0.20),
                green: rgb(0x34C759),
                amber: rgb(0xFF9F0A),
                red: rgb(0xFF453A),
                cyan: rgb(0x22D3EE),
                purple: rgb(0xA855F7),
                pink: rgb(0xEC4899),
            }
        } else {
            Self {
                dark: false,
                surface_tint: rgba(0xF6F8FC, 0.70),
                surface_fallback: rgba(0xF5F7FB, 0.98),
                window_border: rgba(0x000000, 0.09),
                card_bg: rgba(0xFFFFFF, 0.68),
                card_hover: rgba(0xFFFFFF, 0.88),
                card_border: rgba(0x000000, 0.075),
                card_highlight: rgba(0xFFFFFF, 0.82),
                divider: rgba(0x000000, 0.085),
                track_bg: rgba(0x000000, 0.075),
                segment_active_bg: rgba(0xFFFFFF, 0.92),
                pill_bg: rgba(0x000000, 0.0),
                pill_hover: rgba(0x000000, 0.065),
                pill_border: rgba(0x000000, 0.08),
                text_primary: rgb(0x181A1F),
                text_secondary: rgba(0x181A1F, 0.68),
                text_muted: rgba(0x181A1F, 0.46),
                accent: rgb(0x0078D4),
                accent_soft: rgba(0x0078D4, 0.13),
                green: rgb(0x34C759),
                amber: rgb(0xFF9F0A),
                red: rgb(0xFF453A),
                cyan: rgb(0x06B6D4),
                purple: rgb(0x9333EA),
                pink: rgb(0xEC4899),
            }
        }
    }

    /// Read current Windows taskbar light/dark theme (`SystemUsesLightTheme`).
    pub fn current_system() -> Self {
        Self::for_mode(!crate::win32::system_uses_light_theme())
    }
}

/// One bar in [`Canvas::bar_chart`].
#[derive(Clone, Copy, Debug)]
pub struct BarItem<'a> {
    pub label: &'a str,
    pub value: f64,
    pub value_label: &'a str,
    pub color: Color,
}

/// Configuration for [`Canvas::area_sparkline`] (used by Phase 2 `agent-speed`).
#[derive(Clone, Copy, Debug)]
pub struct SparklineSpec<'a> {
    /// Solid historical samples ordered oldest -> newest.
    pub points: &'a [f32],
    /// Optional trailing in-flight estimated points drawn as a dashed continuation.
    pub tail_points: &'a [f32],
    /// Optional explicit Y-axis maximum (auto-computed from data & peak when `None`).
    pub y_max: Option<f32>,
    /// Optional horizontal red dashed peak reference value (e.g. today's peak).
    pub peak_value: Option<f32>,
    /// Optional label for the peak line (e.g. `"峰值 1.46k"`).
    pub peak_label: Option<&'a str>,
    /// Gradient start color (defaults to cyan).
    pub start_color: Color,
    /// Gradient end color (defaults to purple).
    pub end_color: Color,
}

impl<'a> SparklineSpec<'a> {
    pub fn new(points: &'a [f32], theme: &Theme) -> Self {
        Self {
            points,
            tail_points: &[],
            y_max: None,
            peak_value: None,
            peak_label: None,
            start_color: theme.cyan,
            end_color: theme.purple,
        }
    }
}

/// RAII wrapper around a memory `HDC` + 32-bit top-down premultiplied BGRA `HBITMAP`.
pub struct DibSurface {
    hdc: HDC,
    hbm: HBITMAP,
    old_bm: HGDIOBJ,
    bits: *mut u8,
    width: i32,
    height: i32,
}

impl DibSurface {
    /// Create a new empty surface (allocates DIB on first [`resize`](Self::resize)).
    pub fn new() -> Result<Self> {
        let hdc = unsafe { CreateCompatibleDC(None) };
        if hdc.is_invalid() {
            return Err(windows::core::Error::from_thread());
        }
        Ok(Self {
            hdc,
            hbm: HBITMAP::default(),
            old_bm: HGDIOBJ::default(),
            bits: std::ptr::null_mut(),
            width: 0,
            height: 0,
        })
    }

    /// Ensure the backing 32-bit top-down DIB matches `w x h` physical pixels.
    pub fn resize(&mut self, w: i32, h: i32) -> Result<()> {
        let w = w.max(1);
        let h = h.max(1);
        if self.width == w && self.height == h && !self.hbm.is_invalid() {
            return Ok(());
        }
        self.release_bitmap();

        let bi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h, // top-down
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };

        let mut bits: *mut c_void = std::ptr::null_mut();
        let hbm = unsafe { CreateDIBSection(Some(self.hdc), &bi, DIB_RGB_COLORS, &mut bits, None, 0) }?;
        let old_bm = unsafe { SelectObject(self.hdc, hbm.into()) };
        self.hbm = hbm;
        self.old_bm = old_bm;
        self.bits = bits as *mut u8;
        self.width = w;
        self.height = h;
        Ok(())
    }

    #[inline]
    pub fn hdc(&self) -> HDC {
        self.hdc
    }

    #[inline]
    pub fn width(&self) -> i32 {
        self.width
    }

    #[inline]
    pub fn height(&self) -> i32 {
        self.height
    }

    /// Zero all pixels (transparent premultiplied black).
    pub fn clear_pixels(&mut self) {
        if !self.bits.is_null() && self.width > 0 && self.height > 0 {
            let len = (self.width as usize) * (self.height as usize) * 4;
            unsafe {
                let _ = GdiFlush();
                std::ptr::write_bytes(self.bits, 0, len);
            }
        }
    }

    /// Zero only the clamped physical pixel rectangle `px_rect` in the top-down 32-bit DIB,
    /// leaving all pixels outside `px_rect` untouched (zero ghosting + zero lower-half redraw).
    pub fn clear_pixels_rect(&mut self, px_rect: RECT) {
        if self.bits.is_null() || self.width <= 0 || self.height <= 0 {
            return;
        }
        let l = px_rect.left.clamp(0, self.width);
        let t = px_rect.top.clamp(0, self.height);
        let r = px_rect.right.clamp(0, self.width);
        let b = px_rect.bottom.clamp(0, self.height);
        if r <= l || b <= t {
            return;
        }
        let stride = (self.width as usize) * 4;
        let row_bytes = ((r - l) as usize) * 4;
        let x_off = (l as usize) * 4;
        unsafe {
            let _ = GdiFlush();
            for y in t..b {
                let row_ptr = self.bits.add((y as usize) * stride + x_off);
                std::ptr::write_bytes(row_ptr, 0, row_bytes);
            }
        }
    }

    /// Ensure every pixel has `alpha >= min_alpha` (e.g. `1`) in the premultiplied BGRA DIB
    /// so Win32 `UpdateLayeredWindow(..., ULW_ALPHA)` hit-tests the entire window rectangle
    /// instead of treating transparent pixels as click-through.
    pub fn ensure_min_alpha(&mut self, min_alpha: u8) {
        if self.bits.is_null() || self.width <= 0 || self.height <= 0 || min_alpha == 0 {
            return;
        }
        let byte_len = (self.width as usize)
            .saturating_mul(self.height as usize)
            .saturating_mul(4);
        unsafe {
            let _ = GdiFlush();
            let slice = std::slice::from_raw_parts_mut(self.bits, byte_len);
            crate::win32::clamp_bgra_min_alpha(slice, min_alpha);
        }
    }

    /// Commit this premultiplied BGRA surface to a `WS_EX_LAYERED` window via `UpdateLayeredWindow`.
    ///
    /// Pass `pos: Some((x, y))` to move & commit atomically, or `None` to keep current position.
    pub fn commit_layered(&self, hwnd: HWND, pos: Option<(i32, i32)>, alpha: u8) -> Result<()> {
        if self.width <= 0 || self.height <= 0 || self.hbm.is_invalid() {
            return Ok(());
        }
        commit_layered_dc(hwnd, self.hdc, pos, self.width, self.height, alpha)
    }

    fn release_bitmap(&mut self) {
        if !self.hbm.is_invalid() {
            unsafe {
                if !self.old_bm.is_invalid() {
                    let _ = SelectObject(self.hdc, self.old_bm);
                }
                let _ = DeleteObject(self.hbm.into());
            }
            self.hbm = HBITMAP::default();
            self.old_bm = HGDIOBJ::default();
            self.bits = std::ptr::null_mut();
            self.width = 0;
            self.height = 0;
        }
    }
}

impl Drop for DibSurface {
    fn drop(&mut self) {
        self.release_bitmap();
        if !self.hdc.is_invalid() {
            unsafe {
                let _ = DeleteDC(self.hdc);
            }
            self.hdc = HDC::default();
        }
    }
}

/// Low-level `UpdateLayeredWindow(..., ULW_ALPHA)` commit helper with premultiplied alpha.
pub fn commit_layered_dc(
    hwnd: HWND,
    src_dc: HDC,
    pos: Option<(i32, i32)>,
    w: i32,
    h: i32,
    alpha: u8,
) -> Result<()> {
    let pt_dst = pos.map(|(x, y)| POINT { x, y });
    let size = SIZE { cx: w, cy: h };
    let pt_src = POINT { x: 0, y: 0 };
    let blend = BLENDFUNCTION {
        BlendOp: AC_SRC_OVER as u8,
        BlendFlags: 0,
        SourceConstantAlpha: alpha,
        AlphaFormat: AC_SRC_ALPHA as u8,
    };
    unsafe {
        UpdateLayeredWindow(
            hwnd,
            None,
            pt_dst.as_ref().map(|p| p as *const POINT),
            Some(&size),
            Some(src_dc),
            Some(&pt_src),
            COLORREF(0),
            Some(&blend),
            ULW_ALPHA,
        )
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum FontKind {
    Ui,
    Mono,
    Icon,
}

/// Shared Direct2D & DirectWrite factory, font caches, and stroke styles.
///
/// One `D2dContext` can be reused across both the taskbar capsule (`DcCanvas`)
/// and popup windows (`PopupWindow`) on the UI thread.
pub struct D2dContext {
    pub(crate) d2d: ID2D1Factory,
    pub(crate) dw: IDWriteFactory,
    ui_font: PCWSTR,
    mono_font: PCWSTR,
    icon_font: PCWSTR,
    old_icons: bool,
    round_stroke: Option<ID2D1StrokeStyle>,
    dash_stroke: Option<ID2D1StrokeStyle>,
    p_text: IDWriteRenderingParams,
    p_bold: IDWriteRenderingParams,
    p_smooth: IDWriteRenderingParams,
    fmts: RefCell<HashMap<(u32, u32, FontKind, Align), IDWriteTextFormat>>,
    widths: RefCell<HashMap<u64, f32>>,
}

impl D2dContext {
    /// Initialize single-threaded Direct2D factory + shared DirectWrite factory.
    pub fn new() -> Result<Self> {
        unsafe {
            let d2d: ID2D1Factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
            let dw: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;

            let p_smooth = dw.CreateRenderingParams()?;
            let p_text = dw.CreateCustomRenderingParams(
                2.2,
                1.0,
                0.0,
                DWRITE_PIXEL_GEOMETRY_FLAT,
                DWRITE_RENDERING_MODE_NATURAL_SYMMETRIC,
            )?;
            let p_bold = dw.CreateCustomRenderingParams(
                2.2,
                0.85,
                0.0,
                DWRITE_PIXEL_GEOMETRY_FLAT,
                DWRITE_RENDERING_MODE_NATURAL_SYMMETRIC,
            )?;

            let round_stroke = d2d
                .CreateStrokeStyle(
                    &D2D1_STROKE_STYLE_PROPERTIES {
                        startCap: D2D1_CAP_STYLE_ROUND,
                        endCap: D2D1_CAP_STYLE_ROUND,
                        dashCap: D2D1_CAP_STYLE_ROUND,
                        lineJoin: D2D1_LINE_JOIN_ROUND,
                        miterLimit: 10.0,
                        ..Default::default()
                    },
                    None,
                )
                .ok();

            let dash_stroke = d2d
                .CreateStrokeStyle(
                    &D2D1_STROKE_STYLE_PROPERTIES {
                        startCap: D2D1_CAP_STYLE_FLAT,
                        endCap: D2D1_CAP_STYLE_FLAT,
                        dashCap: D2D1_CAP_STYLE_FLAT,
                        lineJoin: D2D1_LINE_JOIN_ROUND,
                        miterLimit: 10.0,
                        dashStyle: D2D1_DASH_STYLE_CUSTOM,
                        dashOffset: 0.0,
                    },
                    Some(&[4.0, 3.0]),
                )
                .ok();

            let mut collection: Option<IDWriteFontCollection> = None;
            let _ = dw.GetSystemFontCollection(&mut collection, false);
            let has_font = |fam: PCWSTR| -> bool {
                let Some(ref col) = collection else {
                    return false;
                };
                let mut idx = 0u32;
                let mut exists = BOOL(0);
                col.FindFamilyName(fam, &mut idx, &mut exists).is_ok() && exists.as_bool()
            };

            let ui_font = if has_font(w!("PingFang SC")) {
                w!("PingFang SC")
            } else if has_font(w!("Segoe UI Variable Text")) {
                w!("Segoe UI Variable Text")
            } else if has_font(w!("Microsoft YaHei UI")) {
                w!("Microsoft YaHei UI")
            } else {
                w!("Segoe UI")
            };

            let mono_font = if has_font(w!("Cascadia Mono")) {
                w!("Cascadia Mono")
            } else if has_font(w!("Consolas")) {
                w!("Consolas")
            } else {
                ui_font
            };

            let has_fluent = has_font(w!("Segoe Fluent Icons"));
            let icon_font = if has_fluent {
                w!("Segoe Fluent Icons")
            } else {
                w!("Segoe MDL2 Assets")
            };

            Ok(Self {
                d2d,
                dw,
                ui_font,
                mono_font,
                icon_font,
                old_icons: !has_fluent,
                round_stroke,
                dash_stroke,
                p_text,
                p_bold,
                p_smooth,
                fmts: RefCell::new(HashMap::new()),
                widths: RefCell::new(HashMap::new()),
            })
        }
    }

    pub fn factory(&self) -> &ID2D1Factory {
        &self.d2d
    }

    pub fn dwrite(&self) -> &IDWriteFactory {
        &self.dw
    }

    /// Create a software `ID2D1DCRenderTarget` configured for premultiplied BGRA.
    pub fn create_dc_target(&self) -> Result<ID2D1DCRenderTarget> {
        let props = D2D1_RENDER_TARGET_PROPERTIES {
            r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0,
            dpiY: 96.0,
            ..Default::default()
        };
        let dc_rt = unsafe { self.d2d.CreateDCRenderTarget(&props) }?;
        unsafe {
            dc_rt.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            dc_rt.SetTextRenderingParams(Some(&self.p_text));
        }
        Ok(dc_rt)
    }

    /// Measure single-line text width in logical DIPs (cached).
    pub fn measure_text_width(&self, s: &str, size: f32, bold: bool) -> f32 {
        self.measure_text_width_kind(s, size, if bold { 600 } else { 400 }, FontKind::Ui)
    }

    /// Measure single-line monospace text width in logical DIPs (cached).
    pub fn measure_mono_width(&self, s: &str, size: f32, bold: bool) -> f32 {
        self.measure_text_width_kind(s, size, if bold { 600 } else { 400 }, FontKind::Mono)
    }

    fn measure_text_width_kind(&self, s: &str, size: f32, weight: u32, kind: FontKind) -> f32 {
        if s.is_empty() {
            return 0.0;
        }
        let mut h = DefaultHasher::new();
        (s, size.to_bits(), weight, kind).hash(&mut h);
        let key = h.finish();
        if let Some(&w) = self.widths.borrow().get(&key) {
            return w;
        }
        let Some(fmt) = self.text_format(size, weight, kind, Align::Left) else {
            return 0.0;
        };
        let wide: Vec<u16> = s.encode_utf16().collect();
        let w = unsafe {
            match self.dw.CreateTextLayout(&wide, &fmt, 4096.0, 200.0) {
                Ok(layout) => {
                    let mut m = DWRITE_TEXT_METRICS::default();
                    let _ = layout.GetMetrics(&mut m);
                    m.widthIncludingTrailingWhitespace
                }
                Err(_) => 0.0,
            }
        };
        let mut cache = self.widths.borrow_mut();
        if cache.len() > 2048 {
            cache.clear();
        }
        cache.insert(key, w);
        w
    }

    fn text_format(
        &self,
        size: f32,
        weight: u32,
        kind: FontKind,
        align: Align,
    ) -> Option<IDWriteTextFormat> {
        let key = ((size * 4.0).round() as u32, weight, kind, align);
        if let Some(f) = self.fmts.borrow().get(&key) {
            return Some(f.clone());
        }
        let fam = match kind {
            FontKind::Ui => self.ui_font,
            FontKind::Mono => self.mono_font,
            FontKind::Icon => self.icon_font,
        };
        unsafe {
            let fmt = self
                .dw
                .CreateTextFormat(
                    fam,
                    None,
                    DWRITE_FONT_WEIGHT(weight as i32),
                    DWRITE_FONT_STYLE_NORMAL,
                    DWRITE_FONT_STRETCH_NORMAL,
                    size.max(1.0),
                    w!("zh-CN"),
                )
                .ok()?;
            let _ = fmt.SetTextAlignment(match align {
                Align::Left => DWRITE_TEXT_ALIGNMENT_LEADING,
                Align::Center => DWRITE_TEXT_ALIGNMENT_CENTER,
                Align::Right => DWRITE_TEXT_ALIGNMENT_TRAILING,
            });
            let _ = fmt.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
            let _ = fmt.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);
            if kind != FontKind::Icon {
                if let Ok(sign) = self.dw.CreateEllipsisTrimmingSign(&fmt) {
                    let _ = fmt.SetTrimming(
                        &DWRITE_TRIMMING {
                            granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER,
                            delimiter: 0,
                            delimiterCount: 0,
                        },
                        &sign,
                    );
                }
            }
            self.fmts.borrow_mut().insert(key, fmt.clone());
            Some(fmt)
        }
    }
}

/// Active frame drawing canvas bound to any `ID2D1RenderTarget` (DC or Hwnd).
pub struct Canvas<'a> {
    ctx: &'a D2dContext,
    rt: &'a ID2D1RenderTarget,
    brush: &'a ID2D1SolidColorBrush,
    dpi: f32,
    width: f32,
    height: f32,
    rmode: Cell<u8>,
}

impl<'a> Canvas<'a> {
    pub(crate) fn new(
        ctx: &'a D2dContext,
        rt: &'a ID2D1RenderTarget,
        brush: &'a ID2D1SolidColorBrush,
        dpi: f32,
        width: f32,
        height: f32,
    ) -> Self {
        Self {
            ctx,
            rt,
            brush,
            dpi: dpi.max(96.0),
            width,
            height,
            rmode: Cell::new(1),
        }
    }

    #[inline]
    pub fn dpi(&self) -> f32 {
        self.dpi
    }

    #[inline]
    pub fn scale(&self) -> f32 {
        self.dpi / 96.0
    }

    #[inline]
    pub fn width(&self) -> f32 {
        self.width
    }

    #[inline]
    pub fn height(&self) -> f32 {
        self.height
    }

    #[inline]
    pub fn context(&self) -> &'a D2dContext {
        self.ctx
    }

    #[inline]
    fn br(&self, c: Color) -> &ID2D1SolidColorBrush {
        unsafe { self.brush.SetColor(&c) };
        self.brush
    }

    fn set_rmode(&self, mode: u8) {
        if self.rmode.replace(mode) != mode {
            let p = match mode {
                1 => &self.ctx.p_text,
                2 => &self.ctx.p_bold,
                _ => &self.ctx.p_smooth,
            };
            unsafe {
                self.rt.SetTextRenderingParams(Some(p));
            }
        }
    }

    /// Clear the entire target with `c` (use `rgba(0, 0.0)` for transparent layers).
    pub fn clear(&self, c: Color) {
        unsafe { self.rt.Clear(Some(&c)) };
    }

    /// Push an axis-aligned clip rectangle (must be paired with [`pop_clip`](Self::pop_clip)).
    pub fn push_clip(&self, rect: Rect) {
        unsafe {
            self.rt
                .PushAxisAlignedClip(&rect.to_d2d(), D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
        }
    }

    /// Pop the most recent clip rectangle.
    pub fn pop_clip(&self) {
        unsafe { self.rt.PopAxisAlignedClip() };
    }

    /// Push a pixel-snapped aliased clip rectangle for partial dirty-region updates
    /// (must be paired with [`end_draw_clip`](Self::end_draw_clip)).
    pub fn begin_draw_clip(&self, clip_dip: Rect) {
        unsafe {
            self.rt
                .PushAxisAlignedClip(&clip_dip.to_d2d(), D2D1_ANTIALIAS_MODE_ALIASED);
        }
    }

    /// Pop the partial dirty-region clip pushed by [`begin_draw_clip`](Self::begin_draw_clip).
    pub fn end_draw_clip(&self) {
        unsafe { self.rt.PopAxisAlignedClip() };
    }

    /// Fill an unrounded rectangle.
    pub fn fill_rect(&self, rect: Rect, c: Color) {
        if rect.w <= 0.0 || rect.h <= 0.0 || c.a <= 0.0 {
            return;
        }
        unsafe { self.rt.FillRectangle(&rect.to_d2d(), self.br(c)) };
    }

    /// Fill a rounded rectangle (radius clamped to half the shorter side).
    pub fn fill_round_rect(&self, rect: Rect, rad: f32, c: Color) {
        if rect.w <= 0.0 || rect.h <= 0.0 || c.a <= 0.0 {
            return;
        }
        let rad = rad.min(rect.w * 0.5).min(rect.h * 0.5).max(0.0);
        unsafe {
            if rad <= 0.01 {
                self.rt.FillRectangle(&rect.to_d2d(), self.br(c));
            } else {
                let rr = D2D1_ROUNDED_RECT {
                    rect: rect.to_d2d(),
                    radiusX: rad,
                    radiusY: rad,
                };
                self.rt.FillRoundedRectangle(&rr, self.br(c));
            }
        }
    }

    /// Stroke a rounded rectangle outline.
    pub fn stroke_round_rect(&self, rect: Rect, rad: f32, c: Color, stroke_width: f32) {
        if rect.w <= 0.0 || rect.h <= 0.0 || stroke_width <= 0.0 || c.a <= 0.0 {
            return;
        }
        let rad = rad.min(rect.w * 0.5).min(rect.h * 0.5).max(0.0);
        unsafe {
            let rr = D2D1_ROUNDED_RECT {
                rect: rect.to_d2d(),
                radiusX: rad,
                radiusY: rad,
            };
            self.rt
                .DrawRoundedRectangle(&rr, self.br(c), stroke_width, None);
        }
    }

    /// Fill a circle centered at `(cx, cy)`.
    pub fn fill_circle(&self, cx: f32, cy: f32, r: f32, c: Color) {
        if r <= 0.0 || c.a <= 0.0 {
            return;
        }
        let e = D2D1_ELLIPSE {
            point: Vector2 { X: cx, Y: cy },
            radiusX: r,
            radiusY: r,
        };
        unsafe { self.rt.FillEllipse(&e, self.br(c)) };
    }

    /// Stroke a circle centered at `(cx, cy)`.
    pub fn stroke_circle(&self, cx: f32, cy: f32, r: f32, c: Color, stroke_width: f32) {
        self.stroke_ellipse(cx, cy, r, r, c, stroke_width);
    }

    /// Fill an ellipse centered at `(cx, cy)` with radii `(rx, ry)`.
    pub fn fill_ellipse(&self, cx: f32, cy: f32, rx: f32, ry: f32, c: Color) {
        if rx <= 0.0 || ry <= 0.0 || c.a <= 0.0 {
            return;
        }
        let e = D2D1_ELLIPSE {
            point: Vector2 { X: cx, Y: cy },
            radiusX: rx,
            radiusY: ry,
        };
        unsafe { self.rt.FillEllipse(&e, self.br(c)) };
    }

    /// Stroke an ellipse centered at `(cx, cy)` with radii `(rx, ry)`.
    pub fn stroke_ellipse(&self, cx: f32, cy: f32, rx: f32, ry: f32, c: Color, stroke_width: f32) {
        if rx <= 0.0 || ry <= 0.0 || stroke_width <= 0.0 || c.a <= 0.0 {
            return;
        }
        let e = D2D1_ELLIPSE {
            point: Vector2 { X: cx, Y: cy },
            radiusX: rx,
            radiusY: ry,
        };
        unsafe {
            self.rt
                .DrawEllipse(&e, self.br(c), stroke_width, self.ctx.round_stroke.as_ref());
        }
    }

    /// Temporarily compose `local` transform before the current render-target transform,
    /// invoke `f`, and restore the previous transform.
    pub fn with_transform(&self, local: Matrix3x2, f: impl FnOnce()) {
        let mut old = Transform2D::identity();
        unsafe {
            self.rt.GetTransform(&mut old);
            let combined = Transform2D::mul(local, old);
            self.rt.SetTransform(&combined);
        }
        f();
        unsafe {
            self.rt.SetTransform(&old);
        }
    }

    /// Build an `ID2D1PathGeometry` from absolute [`PathOp`] commands and fill and/or stroke it.
    ///
    /// Uses rounded caps & joins (or dashed stroke when `dashed == true`).
    pub fn draw_path_ops(
        &self,
        ops: &[PathOp],
        fill: Option<Color>,
        stroke: Option<(Color, f32, bool)>,
    ) {
        let do_fill = fill.is_some_and(|c| c.a > 0.0);
        let do_stroke = stroke.is_some_and(|(c, w, _)| c.a > 0.0 && w > 0.0);
        if ops.is_empty() || (!do_fill && !do_stroke) {
            return;
        }
        let begin_mode = if do_fill {
            D2D1_FIGURE_BEGIN_FILLED
        } else {
            D2D1_FIGURE_BEGIN_HOLLOW
        };
        unsafe {
            let Ok(path) = self.ctx.d2d.CreatePathGeometry() else {
                return;
            };
            let Ok(sink) = path.Open() else { return };
            let mut in_figure = false;
            for &op in ops {
                match op {
                    PathOp::MoveTo(x, y) => {
                        if in_figure {
                            sink.EndFigure(D2D1_FIGURE_END_OPEN);
                        }
                        sink.BeginFigure(Vector2 { X: x, Y: y }, begin_mode);
                        in_figure = true;
                    }
                    PathOp::LineTo(x, y) => {
                        if !in_figure {
                            sink.BeginFigure(Vector2 { X: x, Y: y }, begin_mode);
                            in_figure = true;
                        } else {
                            sink.AddLine(Vector2 { X: x, Y: y });
                        }
                    }
                    PathOp::CubicTo {
                        x1,
                        y1,
                        x2,
                        y2,
                        x,
                        y,
                    } => {
                        if !in_figure {
                            sink.BeginFigure(Vector2 { X: x, Y: y }, begin_mode);
                            in_figure = true;
                        } else {
                            sink.AddBezier(&D2D1_BEZIER_SEGMENT {
                                point1: Vector2 { X: x1, Y: y1 },
                                point2: Vector2 { X: x2, Y: y2 },
                                point3: Vector2 { X: x, Y: y },
                            });
                        }
                    }
                    PathOp::QuadTo { x1, y1, x, y } => {
                        if !in_figure {
                            sink.BeginFigure(Vector2 { X: x, Y: y }, begin_mode);
                            in_figure = true;
                        } else {
                            sink.AddQuadraticBezier(&D2D1_QUADRATIC_BEZIER_SEGMENT {
                                point1: Vector2 { X: x1, Y: y1 },
                                point2: Vector2 { X: x, Y: y },
                            });
                        }
                    }
                    PathOp::ArcTo {
                        rx,
                        ry,
                        x_rot_deg,
                        large_arc,
                        sweep_cw,
                        x,
                        y,
                    } => {
                        if !in_figure {
                            sink.BeginFigure(Vector2 { X: x, Y: y }, begin_mode);
                            in_figure = true;
                        } else if rx.abs() < 1e-4 || ry.abs() < 1e-4 {
                            sink.AddLine(Vector2 { X: x, Y: y });
                        } else {
                            sink.AddArc(&D2D1_ARC_SEGMENT {
                                point: Vector2 { X: x, Y: y },
                                size: D2D_SIZE_F {
                                    width: rx.abs(),
                                    height: ry.abs(),
                                },
                                rotationAngle: x_rot_deg,
                                sweepDirection: if sweep_cw {
                                    D2D1_SWEEP_DIRECTION_CLOCKWISE
                                } else {
                                    D2D1_SWEEP_DIRECTION_COUNTER_CLOCKWISE
                                },
                                arcSize: if large_arc {
                                    D2D1_ARC_SIZE_LARGE
                                } else {
                                    D2D1_ARC_SIZE_SMALL
                                },
                            });
                        }
                    }
                    PathOp::Close => {
                        if in_figure {
                            sink.EndFigure(D2D1_FIGURE_END_CLOSED);
                            in_figure = false;
                        }
                    }
                }
            }
            if in_figure {
                sink.EndFigure(D2D1_FIGURE_END_OPEN);
            }
            if sink.Close().is_ok() {
                if let Ok(geo) = path.cast::<ID2D1Geometry>() {
                    if let Some(fc) = fill {
                        if fc.a > 0.0 {
                            self.rt.FillGeometry(&geo, self.br(fc), None);
                        }
                    }
                    if let Some((sc, sw, dashed)) = stroke {
                        if sc.a > 0.0 && sw > 0.0 {
                            let style = if dashed {
                                self.ctx.dash_stroke.as_ref()
                            } else {
                                self.ctx.round_stroke.as_ref()
                            };
                            self.rt.DrawGeometry(&geo, self.br(sc), sw, style);
                        }
                    }
                }
            }
        }
    }

    /// Draw a solid line with rounded caps.
    pub fn line(&self, x0: f32, y0: f32, x1: f32, y1: f32, c: Color, width: f32) {
        if width <= 0.0 || c.a <= 0.0 {
            return;
        }
        unsafe {
            self.rt.DrawLine(
                Vector2 { X: x0, Y: y0 },
                Vector2 { X: x1, Y: y1 },
                self.br(c),
                width,
                self.ctx.round_stroke.as_ref(),
            );
        }
    }

    /// Draw a dashed line (e.g. peak reference line or secondary gridline).
    pub fn dashed_line(&self, x0: f32, y0: f32, x1: f32, y1: f32, c: Color, width: f32) {
        if width <= 0.0 || c.a <= 0.0 {
            return;
        }
        unsafe {
            self.rt.DrawLine(
                Vector2 { X: x0, Y: y0 },
                Vector2 { X: x1, Y: y1 },
                self.br(c),
                width,
                self.ctx.dash_stroke.as_ref(),
            );
        }
    }

    /// Measure single-line UI text width in DIPs.
    pub fn measure_text_width(&self, s: &str, size: f32, bold: bool) -> f32 {
        self.ctx.measure_text_width(s, size, bold)
    }

    /// Draw single-line UI text with automatic ellipsis trimming and grayscale AA.
    pub fn text(&self, s: &str, rect: Rect, size: f32, bold: bool, align: Align, c: Color) {
        self.draw_text_internal(s, rect, size, if bold { 600 } else { 400 }, FontKind::Ui, align, c);
    }

    /// Draw single-line UI text with an explicit DirectWrite font weight (e.g. 400/500/600/700).
    pub fn text_weighted(
        &self,
        s: &str,
        rect: Rect,
        size: f32,
        weight: u32,
        align: Align,
        c: Color,
    ) {
        self.draw_text_internal(s, rect, size, weight, FontKind::Ui, align, c);
    }

    /// Draw single-line monospace/tabular numeric text (great for speeds, counters, scores).
    pub fn text_mono(&self, s: &str, rect: Rect, size: f32, bold: bool, align: Align, c: Color) {
        self.draw_text_internal(
            s,
            rect,
            size,
            if bold { 600 } else { 400 },
            FontKind::Mono,
            align,
            c,
        );
    }

    fn draw_text_internal(
        &self,
        s: &str,
        rect: Rect,
        size: f32,
        weight: u32,
        kind: FontKind,
        align: Align,
        c: Color,
    ) {
        if s.is_empty() || rect.w <= 0.0 || rect.h <= 0.0 || c.a <= 0.0 {
            return;
        }
        let Some(fmt) = self.ctx.text_format(size, weight, kind, align) else {
            return;
        };
        let wide: Vec<u16> = s.encode_utf16().collect();
        let Ok(layout) = (unsafe { self.ctx.dw.CreateTextLayout(&wide, &fmt, rect.w, rect.h) })
        else {
            return;
        };
        let mode = if size > 19.0 {
            0
        } else if weight >= 600 {
            2
        } else {
            1
        };
        self.set_rmode(mode);
        let scale = self.scale();
        let sx = (rect.x * scale).round() / scale;
        let sy = (rect.y * scale).round() / scale;
        unsafe {
            self.rt.DrawTextLayout(
                Vector2 { X: sx, Y: sy },
                &layout,
                self.br(c),
                D2D1_DRAW_TEXT_OPTIONS_CLIP | D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT,
            );
        }
    }

    /// Draw a `Segoe Fluent Icons` (fallback `Segoe MDL2 Assets`) icon glyph centered in `rect`.
    pub fn glyph(&self, codepoint: u32, rect: Rect, size: f32, c: Color) {
        if rect.w <= 0.0 || rect.h <= 0.0 || c.a <= 0.0 {
            return;
        }
        let cp = if codepoint == 0xED1A && self.ctx.old_icons {
            0xE72E
        } else {
            codepoint
        };
        let Some(fmt) = self.ctx.text_format(size, 400, FontKind::Icon, Align::Center) else {
            return;
        };
        self.set_rmode(0);
        let mut buf = [0u16; 2];
        let encoded = char::from_u32(cp).unwrap_or(' ').encode_utf16(&mut buf);
        unsafe {
            self.rt.DrawText(
                encoded,
                &fmt,
                &rect.to_d2d(),
                self.br(c),
                D2D1_DRAW_TEXT_OPTIONS_NONE,
                DWRITE_MEASURING_MODE_NATURAL,
            );
        }
    }

    /// Draw a frosted Win11 card with soft fill + 1px highlight stroke.
    pub fn card(&self, rect: Rect, rad: f32, theme: &Theme) {
        self.card_colored(rect, rad, theme.card_bg, theme.card_border);
    }

    /// Draw a custom-tinted card with 1px crisp border.
    pub fn card_colored(&self, rect: Rect, rad: f32, bg: Color, border: Color) {
        self.fill_round_rect(rect, rad, bg);
        self.stroke_round_rect(rect.inset(0.5), (rad - 0.5).max(0.0), border, 1.0);
    }

    /// Draw a compact rounded badge / tag pill (e.g. effort badge `high`, status pill).
    pub fn badge(&self, label: &str, rect: Rect, bg: Color, fg: Color, size: f32) {
        let rad = (rect.h * 0.5).min(6.0);
        self.fill_round_rect(rect, rad, bg);
        self.text(label, rect, size, true, Align::Center, fg);
    }

    /// Draw a Win11 segmented tab control (`Styles.xaml`: outer `r=6`, `pad=2`, active card `r=4.5`
    /// with hairline border & subtle bottom elevation) and return each segment's [`Rect`].
    pub fn segmented_control(
        &self,
        rect: Rect,
        labels: &[&str],
        active_idx: usize,
        hover_idx: Option<usize>,
        theme: &Theme,
    ) -> Vec<Rect> {
        let n = labels.len();
        if n == 0 {
            return Vec::new();
        }
        let rad = 6.0_f32.min(rect.h * 0.45);
        self.fill_round_rect(rect, rad, theme.track_bg);
        self.stroke_round_rect(rect.inset(0.5), (rad - 0.5).max(0.0), theme.card_border, 1.0);

        let pad = 2.0;
        let inner_w = (rect.w - pad * 2.0).max(0.0);
        let seg_w = inner_w / n as f32;
        let seg_h = (rect.h - pad * 2.0).max(0.0);
        let seg_rad = (rad - 1.5).max(3.5);

        let mut rects = Vec::with_capacity(n);
        for (i, label) in labels.iter().enumerate() {
            let r = Rect::new(rect.x + pad + seg_w * i as f32, rect.y + pad, seg_w, seg_h);
            let is_active = i == active_idx;
            let is_hover = hover_idx == Some(i);
            if is_active {
                if !theme.dark {
                    self.fill_round_rect(
                        Rect::new(r.x, r.y + 0.8, r.w, r.h),
                        seg_rad,
                        rgba(0x000000, 0.06),
                    );
                }
                self.fill_round_rect(r, seg_rad, theme.segment_active_bg);
                self.stroke_round_rect(r.inset(0.5), (seg_rad - 0.5).max(0.0), theme.card_border, 1.0);
            } else if is_hover {
                self.fill_round_rect(r, seg_rad, theme.pill_hover);
            }
            let fg = if is_active {
                theme.text_primary
            } else {
                theme.text_secondary
            };
            self.text(label, r, 11.5, is_active, Align::Center, fg);
            rects.push(r);
        }
        rects
    }

    /// Draw a smooth pill-shaped horizontal progress bar (`ratio` clamped to `0.0..=1.0`).
    pub fn progress_bar(&self, rect: Rect, ratio: f32, fill: Color, track: Color) {
        if rect.w <= 0.0 || rect.h <= 0.0 {
            return;
        }
        let rad = rect.h * 0.5;
        self.fill_round_rect(rect, rad, track);
        let r = ratio.clamp(0.0, 1.0);
        if r > 0.001 {
            let fw = (rect.w * r).max(rect.h.min(rect.w));
            self.fill_round_rect(Rect::new(rect.x, rect.y, fw, rect.h), rad, fill);
        }
    }

    /// Draw a vertical bar chart with value labels rendered above EVERY bar and axis labels below.
    pub fn bar_chart(&self, rect: Rect, bars: &[BarItem<'_>], theme: &Theme) {
        let n = bars.len();
        if n == 0 || rect.w <= 8.0 || rect.h <= 28.0 {
            return;
        }
        let top_label_h = 16.0;
        let bottom_label_h = 16.0;
        let plot_y = rect.y + top_label_h;
        let plot_h = (rect.h - top_label_h - bottom_label_h).max(10.0);

        let max_val = bars
            .iter()
            .map(|b| b.value.max(0.0))
            .fold(0.0_f64, f64::max)
            .max(1e-9);

        // Baseline hairline
        self.line(
            rect.x,
            plot_y + plot_h,
            rect.right(),
            plot_y + plot_h,
            theme.divider,
            1.0,
        );

        let slot_w = rect.w / n as f32;
        let bar_w = (slot_w * 0.54).clamp(8.0, 26.0);

        for (i, item) in bars.iter().enumerate() {
            let slot_x = rect.x + i as f32 * slot_w;
            let bar_x = slot_x + (slot_w - bar_w) * 0.5;
            let norm = (item.value.max(0.0) / max_val) as f32;
            let h = if item.value > 0.0 {
                (norm * (plot_h - 4.0)).max(3.0)
            } else {
                2.0
            };
            let bar_y = plot_y + plot_h - h;
            let bar_color = if item.value > 0.0 {
                item.color
            } else {
                theme.track_bg
            };
            self.fill_round_rect(
                Rect::new(bar_x, bar_y, bar_w, h),
                (bar_w * 0.25).min(4.0),
                bar_color,
            );

            // Value label on top of EVERY bar
            if !item.value_label.is_empty() {
                let lbl_rect = Rect::new(slot_x - 4.0, (bar_y - 15.0).max(rect.y), slot_w + 8.0, 14.0);
                self.text(
                    item.value_label,
                    lbl_rect,
                    9.5,
                    false,
                    Align::Center,
                    if item.value > 0.0 {
                        theme.text_secondary
                    } else {
                        theme.text_muted
                    },
                );
            }

            // Axis label below baseline
            if !item.label.is_empty() {
                let axis_rect = Rect::new(slot_x - 2.0, plot_y + plot_h + 2.0, slot_w + 4.0, 14.0);
                self.text(item.label, axis_rect, 9.5, false, Align::Center, theme.text_muted);
            }
        }
    }

    /// Draw a cyan-to-purple gradient area sparkline with optional dashed trailing estimate
    /// and horizontal red dashed peak marker (designed for Phase 2 `agent-speed`).
    pub fn area_sparkline(&self, rect: Rect, spec: &SparklineSpec<'_>, theme: &Theme) {
        if rect.w <= 8.0 || rect.h <= 12.0 {
            return;
        }
        let total_pts = spec.points.len() + spec.tail_points.len();

        // Subtle baseline & midpoint guides
        self.line(rect.x, rect.bottom(), rect.right(), rect.bottom(), theme.divider, 1.0);
        self.dashed_line(
            rect.x,
            rect.y + rect.h * 0.5,
            rect.right(),
            rect.y + rect.h * 0.5,
            with_alpha(theme.divider, 0.5),
            0.75,
        );

        let mut max_y = spec.y_max.unwrap_or(0.0);
        for &v in spec.points.iter().chain(spec.tail_points.iter()) {
            if v.is_finite() && v > max_y {
                max_y = v;
            }
        }
        if let Some(pk) = spec.peak_value {
            if pk.is_finite() && pk > max_y {
                max_y = pk;
            }
        }
        let max_y = (max_y * 1.12).max(1.0);

        let map_y = |v: f32| -> f32 {
            let norm = (v.max(0.0) / max_y).clamp(0.0, 1.0);
            rect.bottom() - norm * (rect.h - 4.0) - 1.0
        };

        // Draw horizontal red dashed peak marker first (under curve or over fill)
        if let Some(pk) = spec.peak_value {
            if pk > 0.0 && pk.is_finite() {
                let py = map_y(pk);
                self.dashed_line(rect.x, py, rect.right(), py, with_alpha(theme.red, 0.85), 1.0);
                if let Some(lbl) = spec.peak_label {
                    let lw = (self.measure_text_width(lbl, 9.5, true) + 8.0).min(rect.w * 0.6);
                    let ly = if py - 15.0 >= rect.y { py - 15.0 } else { py + 2.0 };
                    let badge_r = Rect::new(rect.right() - lw, ly, lw, 13.0);
                    self.fill_round_rect(badge_r, 3.0, with_alpha(theme.red, 0.16));
                    self.text(lbl, badge_r, 9.5, true, Align::Center, theme.red);
                }
            }
        }

        if total_pts < 2 {
            return;
        }

        let step_x = rect.w / (total_pts - 1) as f32;
        let solid_coords: Vec<Vector2> = spec
            .points
            .iter()
            .enumerate()
            .map(|(i, &v)| Vector2 {
                X: rect.x + i as f32 * step_x,
                Y: map_y(v),
            })
            .collect();

        // Gradient area fill + stroke for solid historical curve
        if solid_coords.len() >= 2 {
            unsafe {
                // Area polygon
                if let Ok(area_geo) = self.ctx.d2d.CreatePathGeometry() {
                    if let Ok(sink) = area_geo.Open() {
                        let first = solid_coords[0];
                        let last = solid_coords[solid_coords.len() - 1];
                        sink.BeginFigure(
                            Vector2 {
                                X: first.X,
                                Y: rect.bottom(),
                            },
                            D2D1_FIGURE_BEGIN_FILLED,
                        );
                        for &p in &solid_coords {
                            sink.AddLine(p);
                        }
                        sink.AddLine(Vector2 {
                            X: last.X,
                            Y: rect.bottom(),
                        });
                        sink.EndFigure(D2D1_FIGURE_END_CLOSED);
                        if sink.Close().is_ok() {
                            let stops = [
                                D2D1_GRADIENT_STOP {
                                    position: 0.0,
                                    color: with_alpha(spec.start_color, 0.34),
                                },
                                D2D1_GRADIENT_STOP {
                                    position: 0.55,
                                    color: with_alpha(spec.end_color, 0.22),
                                },
                                D2D1_GRADIENT_STOP {
                                    position: 1.0,
                                    color: with_alpha(spec.end_color, 0.02),
                                },
                            ];
                            let props = D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES {
                                startPoint: Vector2 {
                                    X: rect.x,
                                    Y: rect.y,
                                },
                                endPoint: Vector2 {
                                    X: rect.right(),
                                    Y: rect.bottom(),
                                },
                            };
                            if let Ok(brush) = self
                                .rt
                                .CreateGradientStopCollection(
                                    &stops,
                                    D2D1_GAMMA_2_2,
                                    D2D1_EXTEND_MODE_CLAMP,
                                )
                                .and_then(|sc| self.rt.CreateLinearGradientBrush(&props, None, &sc))
                            {
                                if let Ok(geo) = area_geo.cast::<ID2D1Geometry>() {
                                    self.rt.FillGeometry(&geo, &brush, None);
                                }
                            }
                        }
                    }
                }

                // Stroke line with horizontal cyan -> purple gradient
                if let Ok(line_geo) = self.ctx.d2d.CreatePathGeometry() {
                    if let Ok(sink) = line_geo.Open() {
                        sink.BeginFigure(solid_coords[0], D2D1_FIGURE_BEGIN_HOLLOW);
                        for &p in &solid_coords[1..] {
                            sink.AddLine(p);
                        }
                        sink.EndFigure(D2D1_FIGURE_END_OPEN);
                        if sink.Close().is_ok() {
                            let stops = [
                                D2D1_GRADIENT_STOP {
                                    position: 0.0,
                                    color: spec.start_color,
                                },
                                D2D1_GRADIENT_STOP {
                                    position: 1.0,
                                    color: spec.end_color,
                                },
                            ];
                            let props = D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES {
                                startPoint: Vector2 {
                                    X: rect.x,
                                    Y: rect.y,
                                },
                                endPoint: Vector2 {
                                    X: rect.right(),
                                    Y: rect.y,
                                },
                            };
                            if let Ok(brush) = self
                                .rt
                                .CreateGradientStopCollection(
                                    &stops,
                                    D2D1_GAMMA_2_2,
                                    D2D1_EXTEND_MODE_CLAMP,
                                )
                                .and_then(|sc| self.rt.CreateLinearGradientBrush(&props, None, &sc))
                            {
                                if let Ok(geo) = line_geo.cast::<ID2D1Geometry>() {
                                    self.rt.DrawGeometry(
                                        &geo,
                                        &brush,
                                        1.8,
                                        self.ctx.round_stroke.as_ref(),
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }

        // Dashed trailing estimated segment (for in-flight streaming requests)
        if !spec.tail_points.is_empty() {
            let mut tail_coords = Vec::with_capacity(spec.tail_points.len() + 1);
            if let Some(&last_solid) = solid_coords.last() {
                tail_coords.push(last_solid);
            }
            let base_idx = spec.points.len();
            for (j, &v) in spec.tail_points.iter().enumerate() {
                tail_coords.push(Vector2 {
                    X: rect.x + (base_idx + j) as f32 * step_x,
                    Y: map_y(v),
                });
            }
            if tail_coords.len() >= 2 {
                unsafe {
                    if let Ok(tail_geo) = self.ctx.d2d.CreatePathGeometry() {
                        if let Ok(sink) = tail_geo.Open() {
                            sink.BeginFigure(tail_coords[0], D2D1_FIGURE_BEGIN_HOLLOW);
                            for &p in &tail_coords[1..] {
                                sink.AddLine(p);
                            }
                            sink.EndFigure(D2D1_FIGURE_END_OPEN);
                            if sink.Close().is_ok() {
                                if let Ok(geo) = tail_geo.cast::<ID2D1Geometry>() {
                                    self.rt.DrawGeometry(
                                        &geo,
                                        self.br(with_alpha(spec.end_color, 0.9)),
                                        1.8,
                                        self.ctx.dash_stroke.as_ref(),
                                    );
                                }
                            }
                        }
                    }
                }
                if let Some(&end_pt) = tail_coords.last() {
                    self.fill_circle(end_pt.X, end_pt.Y, 2.8, spec.end_color);
                }
            }
        }
    }

    /// Draw a segmented open-bottom speedometer ring gauge (240° sweep from 150° to 390°).
    ///
    /// Designed for Phase 2 `agent-speed` hero dashboard.
    pub fn gauge_ring(
        &self,
        cx: f32,
        cy: f32,
        radius: f32,
        thickness: f32,
        ratio: f32,
        segments: usize,
        active_color: Color,
        track_color: Color,
    ) {
        if radius <= 2.0 || thickness <= 0.5 {
            return;
        }
        let segs = segments.clamp(4, 36);
        let start_deg = 150.0_f32;
        let total_sweep = 240.0_f32;
        let gap_deg = (3.6_f32).min(total_sweep / (segs as f32 * 3.0));
        let seg_sweep = (total_sweep - gap_deg * (segs - 1) as f32) / segs as f32;
        let lit_f = ratio.clamp(0.0, 1.0) * segs as f32;

        for i in 0..segs {
            let a0 = start_deg + i as f32 * (seg_sweep + gap_deg);
            let a1 = a0 + seg_sweep;
            let color = if (i as f32 + 0.5) <= lit_f {
                active_color
            } else if (i as f32) < lit_f {
                let frac = (lit_f - i as f32).clamp(0.0, 1.0);
                with_alpha(active_color, (0.35 + 0.65 * frac).min(1.0))
            } else {
                track_color
            };
            self.arc_round(cx, cy, radius, a0, a1, color, thickness);
        }
    }

    /// Fill a crisp annular sector (flat radial ends, concentric inner/outer arcs — 1:1 `OrbBrushes.AnnularSector`).
    pub fn fill_annular_sector(
        &self,
        cx: f32,
        cy: f32,
        inner_r: f32,
        outer_r: f32,
        start_deg: f32,
        end_deg: f32,
        c: Color,
    ) {
        if outer_r <= inner_r || inner_r <= 0.1 || (end_deg - start_deg).abs() < 0.05 || c.a <= 0.001
        {
            return;
        }
        let a0 = start_deg.to_radians();
        let a1 = end_deg.to_radians();
        let large = (end_deg - start_deg).abs() > 180.0;
        let arc_size = if large {
            D2D1_ARC_SIZE_LARGE
        } else {
            D2D1_ARC_SIZE_SMALL
        };
        let p_out0 = Vector2 {
            X: cx + outer_r * a0.cos(),
            Y: cy + outer_r * a0.sin(),
        };
        let p_out1 = Vector2 {
            X: cx + outer_r * a1.cos(),
            Y: cy + outer_r * a1.sin(),
        };
        let p_in1 = Vector2 {
            X: cx + inner_r * a1.cos(),
            Y: cy + inner_r * a1.sin(),
        };
        let p_in0 = Vector2 {
            X: cx + inner_r * a0.cos(),
            Y: cy + inner_r * a0.sin(),
        };
        unsafe {
            let Ok(path) = self.ctx.d2d.CreatePathGeometry() else {
                return;
            };
            let Ok(sink) = path.Open() else { return };
            sink.BeginFigure(p_out0, D2D1_FIGURE_BEGIN_FILLED);
            sink.AddArc(&D2D1_ARC_SEGMENT {
                point: p_out1,
                size: D2D_SIZE_F {
                    width: outer_r,
                    height: outer_r,
                },
                rotationAngle: 0.0,
                sweepDirection: D2D1_SWEEP_DIRECTION_CLOCKWISE,
                arcSize: arc_size,
            });
            sink.AddLine(p_in1);
            sink.AddArc(&D2D1_ARC_SEGMENT {
                point: p_in0,
                size: D2D_SIZE_F {
                    width: inner_r,
                    height: inner_r,
                },
                rotationAngle: 0.0,
                sweepDirection: D2D1_SWEEP_DIRECTION_COUNTER_CLOCKWISE,
                arcSize: arc_size,
            });
            sink.EndFigure(D2D1_FIGURE_END_CLOSED);
            if sink.Close().is_ok() {
                if let Ok(geo) = path.cast::<ID2D1Geometry>() {
                    self.rt.FillGeometry(&geo, self.br(c), None);
                }
            }
        }
    }

    /// Fill an ellipse with a multi-stop radial gradient (`ID2D1RadialGradientBrush`).
    pub fn fill_radial_gradient_ellipse(
        &self,
        cx: f32,
        cy: f32,
        rx: f32,
        ry: f32,
        origin_offset: (f32, f32),
        stops: &[(f32, Color)],
    ) {
        if rx <= 0.1 || ry <= 0.1 || stops.is_empty() {
            return;
        }
        let d2d_stops: Vec<D2D1_GRADIENT_STOP> = stops
            .iter()
            .map(|&(position, color)| D2D1_GRADIENT_STOP { position, color })
            .collect();
        let props = D2D1_RADIAL_GRADIENT_BRUSH_PROPERTIES {
            center: Vector2 { X: cx, Y: cy },
            gradientOriginOffset: Vector2 {
                X: origin_offset.0,
                Y: origin_offset.1,
            },
            radiusX: rx,
            radiusY: ry,
        };
        let ellipse = D2D1_ELLIPSE {
            point: Vector2 { X: cx, Y: cy },
            radiusX: rx,
            radiusY: ry,
        };
        unsafe {
            if let Ok(brush) = self
                .rt
                .CreateGradientStopCollection(&d2d_stops, D2D1_GAMMA_2_2, D2D1_EXTEND_MODE_CLAMP)
                .and_then(|sc| self.rt.CreateRadialGradientBrush(&props, None, &sc))
            {
                self.rt.FillEllipse(&ellipse, &brush);
            }
        }
    }

    /// Fill an ellipse with a vertical top-to-bottom linear gradient.
    pub fn fill_linear_gradient_ellipse(
        &self,
        cx: f32,
        cy: f32,
        rx: f32,
        ry: f32,
        top_color: Color,
        bottom_color: Color,
    ) {
        if rx <= 0.1 || ry <= 0.1 {
            return;
        }
        let stops = [
            D2D1_GRADIENT_STOP {
                position: 0.0,
                color: top_color,
            },
            D2D1_GRADIENT_STOP {
                position: 1.0,
                color: bottom_color,
            },
        ];
        let props = D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES {
            startPoint: Vector2 { X: cx, Y: cy - ry },
            endPoint: Vector2 { X: cx, Y: cy + ry },
        };
        let ellipse = D2D1_ELLIPSE {
            point: Vector2 { X: cx, Y: cy },
            radiusX: rx,
            radiusY: ry,
        };
        unsafe {
            if let Ok(brush) = self
                .rt
                .CreateGradientStopCollection(&stops, D2D1_GAMMA_2_2, D2D1_EXTEND_MODE_CLAMP)
                .and_then(|sc| self.rt.CreateLinearGradientBrush(&props, None, &sc))
            {
                self.rt.FillEllipse(&ellipse, &brush);
            }
        }
    }

    /// Stroke a circle with a vertical top-to-bottom linear gradient (e.g. orb top specular rim).
    pub fn stroke_linear_gradient_circle(
        &self,
        cx: f32,
        cy: f32,
        r: f32,
        top_color: Color,
        bottom_color: Color,
        stroke_width: f32,
    ) {
        if r <= 0.1 || stroke_width <= 0.0 {
            return;
        }
        let stops = [
            D2D1_GRADIENT_STOP {
                position: 0.0,
                color: top_color,
            },
            D2D1_GRADIENT_STOP {
                position: 1.0,
                color: bottom_color,
            },
        ];
        let props = D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES {
            startPoint: Vector2 { X: cx, Y: cy - r },
            endPoint: Vector2 { X: cx, Y: cy + r },
        };
        let ellipse = D2D1_ELLIPSE {
            point: Vector2 { X: cx, Y: cy },
            radiusX: r,
            radiusY: r,
        };
        unsafe {
            if let Ok(brush) = self
                .rt
                .CreateGradientStopCollection(&stops, D2D1_GAMMA_2_2, D2D1_EXTEND_MODE_CLAMP)
                .and_then(|sc| self.rt.CreateLinearGradientBrush(&props, None, &sc))
            {
                self.rt.DrawEllipse(&ellipse, &brush, stroke_width, None);
            }
        }
    }

    /// Render `f` inside a circular radial-feathering opacity mask (`alpha = 1.0` inside
    /// `solid_r`, smoothly fading to `0.0` at `clear_r` — 1:1 `HeroLayer.cs` `safeCircle` mask).
    pub fn with_radial_mask(
        &self,
        cx: f32,
        cy: f32,
        solid_r: f32,
        clear_r: f32,
        f: impl FnOnce(),
    ) {
        if clear_r <= 0.5 {
            f();
            return;
        }
        let solid_stop = (solid_r / clear_r).clamp(0.0, 0.99);
        let stops = [
            D2D1_GRADIENT_STOP {
                position: 0.0,
                color: rgba(0x000000, 1.0),
            },
            D2D1_GRADIENT_STOP {
                position: solid_stop,
                color: rgba(0x000000, 1.0),
            },
            D2D1_GRADIENT_STOP {
                position: 1.0,
                color: rgba(0x000000, 0.0),
            },
        ];
        let rad_props = D2D1_RADIAL_GRADIENT_BRUSH_PROPERTIES {
            center: Vector2 { X: cx, Y: cy },
            gradientOriginOffset: Vector2 { X: 0.0, Y: 0.0 },
            radiusX: clear_r,
            radiusY: clear_r,
        };
        let clip_ellipse = D2D1_ELLIPSE {
            point: Vector2 { X: cx, Y: cy },
            radiusX: clear_r + 0.5,
            radiusY: clear_r + 0.5,
        };
        let pushed = unsafe {
            let geo_opt = self
                .ctx
                .d2d
                .CreateEllipseGeometry(&clip_ellipse)
                .ok()
                .and_then(|e| e.cast::<ID2D1Geometry>().ok());
            let brush_opt = self
                .rt
                .CreateGradientStopCollection(&stops, D2D1_GAMMA_2_2, D2D1_EXTEND_MODE_CLAMP)
                .and_then(|sc| self.rt.CreateRadialGradientBrush(&rad_props, None, &sc))
                .ok()
                .and_then(|b| b.cast::<ID2D1Brush>().ok());
            if geo_opt.is_some() || brush_opt.is_some() {
                let mut params = D2D1_LAYER_PARAMETERS {
                    contentBounds: Rect::new(
                        cx - clear_r - 1.0,
                        cy - clear_r - 1.0,
                        (clear_r + 1.0) * 2.0,
                        (clear_r + 1.0) * 2.0,
                    )
                    .to_d2d(),
                    geometricMask: std::mem::ManuallyDrop::new(geo_opt),
                    maskAntialiasMode: D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
                    maskTransform: Transform2D::identity(),
                    opacity: 1.0,
                    opacityBrush: std::mem::ManuallyDrop::new(brush_opt),
                    layerOptions: D2D1_LAYER_OPTIONS_NONE,
                };
                self.rt.PushLayer(&params, None::<&ID2D1Layer>);
                std::mem::ManuallyDrop::drop(&mut params.geometricMask);
                std::mem::ManuallyDrop::drop(&mut params.opacityBrush);
                true
            } else {
                false
            }
        };
        f();
        if pushed {
            unsafe {
                self.rt.PopLayer();
            }
        }
    }

    /// Draw the 1:1 upstream 3D pearl-white / dark obsidian Hero orb chrome (`OrbChrome.cs` +
    /// `OrbBrushes.Aura` + `OrbTokens.cs`): colored outer ambient aura, drop shadow, vertical
    /// gradient body disc, bottom inner shadow, top-left specular lens, top rim & light outer stroke.
    pub fn draw_orb_chrome(
        &self,
        cx: f32,
        cy: f32,
        diameter: f32,
        heat: f32,
        heat_color: Color,
        dark: bool,
    ) {
        let s = diameter;
        let r = s * 0.5;
        if r <= 2.0 {
            return;
        }
        let h = heat.clamp(0.0, 1.0);

        // 1. Colored ambient outer Aura (OrbBrushes.Aura + OrbTokens.AuraOpacityScale)
        if h > 0.015 {
            let aura_scale = if dark { 0.55 } else { 0.32 };
            let aura_alpha = (aura_scale * (0.35 + 0.65 * h)).clamp(0.0, 0.85);
            let aura_r = r + 0.17 * s;
            self.fill_radial_gradient_ellipse(
                cx,
                cy,
                aura_r,
                aura_r,
                (0.0, 0.0),
                &[
                    (0.0, with_alpha(heat_color, aura_alpha)),
                    (0.60, with_alpha(heat_color, aura_alpha)),
                    (0.74, with_alpha(heat_color, aura_alpha * 0.55)),
                    (0.88, with_alpha(heat_color, aura_alpha * 0.18)),
                    (1.0, with_alpha(heat_color, 0.0)),
                ],
            );
        }

        // 2. Soft drop shadow (OrbChrome.DrawBody)
        let (shadow_off, shadow_blur, shadow_a) = if dark {
            (0.03 * s, 0.10 * s, 0.45_f32)
        } else {
            (0.04 * s, 0.12 * s, 0.16_f32)
        };
        let sr = r + shadow_blur;
        self.fill_radial_gradient_ellipse(
            cx,
            cy + shadow_off,
            sr,
            sr,
            (0.0, 0.0),
            &[
                (0.0, rgba(0x000000, shadow_a)),
                (((r - shadow_blur * 0.5) / sr).clamp(0.1, 0.9), rgba(0x000000, shadow_a)),
                ((r / sr).clamp(0.15, 0.95), rgba(0x000000, shadow_a * 0.45)),
                (((r + shadow_blur * 0.5) / sr).clamp(0.2, 0.98), rgba(0x000000, shadow_a * 0.12)),
                (1.0, rgba(0x000000, 0.0)),
            ],
        );

        // 3. Body disc vertical gradient (porcelain light / obsidian dark)
        let (body_top, body_bot) = if dark {
            (rgba(0x1B2030, 0.88), rgba(0x090B10, 0.88))
        } else {
            (rgba(0xFFFFFF, 0.96), rgba(0xE7EBF3, 0.96))
        };
        self.fill_linear_gradient_ellipse(cx, cy, r, r, body_top, body_bot);

        // 4. Bottom inner depth shadow
        let inner_a = if dark { 70.0 / 255.0 } else { 22.0 / 255.0 };
        self.fill_radial_gradient_ellipse(
            cx,
            cy + 0.06 * r,
            r,
            r,
            (0.0, 0.06 * r),
            &[
                (0.0, rgba(0x000000, 0.0)),
                (0.78, rgba(0x000000, 0.0)),
                (1.0, rgba(0x000000, inner_a)),
            ],
        );

        // 5. Top-left specular porcelain lens highlight
        let lens_a = if dark { 16.0 / 255.0 } else { 90.0 / 255.0 };
        self.fill_radial_gradient_ellipse(
            cx - 0.17 * s,
            cy - 0.19 * s,
            0.30 * s,
            0.24 * s,
            (0.0, 0.0),
            &[
                (0.0, rgba(0xFFFFFF, lens_a)),
                (1.0, rgba(0xFFFFFF, 0.0)),
            ],
        );

        // 6. Top specular rim + light-mode crisp outer hairline
        let rim_a = if dark { 0.14 } else { 0.95 };
        self.stroke_linear_gradient_circle(
            cx,
            cy,
            r - 0.5,
            rgba(0xFFFFFF, rim_a),
            rgba(0xFFFFFF, 0.0),
            1.0,
        );
        if !dark {
            self.stroke_circle(cx, cy, r + 0.3, rgba(0x000000, 0.08), 0.9);
        }
    }

    /// Draw the 1:1 upstream 36-segment LED annular-sector gauge (`GaugeLayout.cs` + `LedRenderer.cs`):
    /// - 36 flat-ended annular wedges (`StartDegrees=135`, `SweepDegrees=270`, `GapDegrees=2.2`,
    ///   `InnerRadius=0.3875*S`, `OuterRadius=0.4325*S`)
    /// - Leading lit segment bloom + subtle outer edge glow arc + optional rotating comet arc
    /// - Tier threshold benchmark dots at `TickRadius=0.452*S` (`radius=max(0.9, 0.0085*S)`)
    pub fn draw_led_gauge_ring(
        &self,
        cx: f32,
        cy: f32,
        diameter: f32,
        heat: f32,
        heat_color: Color,
        dark: bool,
        time_sec: f32,
        comet_deg: Option<f32>,
        tick_fractions: &[f32],
        mut sample_heat: impl FnMut(f32) -> Color,
    ) {
        let s = diameter;
        if s <= 8.0 {
            return;
        }
        const SEGS: usize = 36;
        const START: f32 = 135.0;
        const SWEEP: f32 = 270.0;
        const GAP: f32 = 2.2;
        let seg_span = (SWEEP - GAP * (SEGS - 1) as f32) / SEGS as f32;
        let inner_r = 0.3875 * s;
        let outer_r = 0.4325 * s;
        let mid_r = 0.41 * s;
        let h = heat.clamp(0.0, 1.0);
        let lit_f = h * SEGS as f32;
        let leading: Option<usize> = if lit_f >= 0.05 {
            Some(((lit_f - 1e-6).ceil() as usize).saturating_sub(1).min(SEGS - 1))
        } else {
            None
        };

        let unlit = if dark {
            rgba(0xFFFFFF, 0.07)
        } else {
            rgba(0x000000, 0.08)
        };
        let secondary = if dark {
            rgba(0xFFFFFF, 0.55)
        } else {
            rgba(0x000000, 0.50)
        };

        // Idle sweep subtle pulse across unlit blocks when resting
        let idle_sweep_pos = if h < 0.01 {
            let phase = (time_sec % 6.0) / 0.9;
            if phase <= 1.0 {
                Some(phase * 1.3 - 0.15)
            } else {
                None
            }
        } else {
            None
        };

        for i in 0..SEGS {
            let a0 = START + i as f32 * (seg_span + GAP);
            let a1 = a0 + seg_span;
            let unlit_mul = if let Some(pos) = idle_sweep_pos {
                let d = i as f32 / (SEGS - 1) as f32 - pos;
                1.0 + 1.6 * (-d * d * 90.0).exp()
            } else {
                1.0
            };
            self.fill_annular_sector(
                cx,
                cy,
                inner_r,
                outer_r,
                a0,
                a1,
                with_alpha(unlit, (unlit.a * unlit_mul).min(0.45)),
            );

            let fill = (lit_f - i as f32).clamp(0.0, 1.0);
            if fill <= 0.002 {
                continue;
            }
            let seg_heat = i as f32 / (SEGS - 1) as f32;
            let mut col = if Some(i) == leading && dark {
                rgb(0xFFF6D6)
            } else {
                sample_heat(seg_heat)
            };
            // Subtle redline shimmer when pegged at >= 98%
            let shimmer = if h >= 0.98 {
                0.86 + 0.14 * (time_sec * 12.0 + i as f32 * 0.7).sin()
            } else {
                1.0
            };
            col = with_alpha(col, (col.a * fill * shimmer).clamp(0.0, 1.0));
            self.fill_annular_sector(cx, cy, inner_r, outer_r, a0, a1, col);
        }

        // Leading segment radial bloom (LedRenderer.DrawGauge)
        if let Some(lead) = leading {
            let a0 = START + lead as f32 * (seg_span + GAP);
            let mid_deg = (a0 + seg_span * 0.5).to_radians();
            let bx = cx + mid_r * mid_deg.cos();
            let by = cy + mid_r * mid_deg.sin();
            let bloom_r = (0.045 * 0.5 + 0.03) * s;
            let lead_fill = (lit_f - lead as f32).clamp(0.0, 1.0);
            let op = (0.55 + 0.45 * lead_fill).clamp(0.0, 1.0) * (0.6 + 0.4 * h);
            self.fill_radial_gradient_ellipse(
                bx,
                by,
                bloom_r,
                bloom_r,
                (0.0, 0.0),
                &[
                    (0.0, with_alpha(heat_color, 0.75 * op)),
                    (0.45, with_alpha(heat_color, 0.30 * op)),
                    (1.0, with_alpha(heat_color, 0.0)),
                ],
            );
        }

        // Outer edge glow arc (LedRenderer.RenderEdge)
        if h > 0.03 {
            let edge_r = outer_r + 0.012 * s;
            let edge_op = ((h - 0.03) / 0.97).clamp(0.0, 1.0) * if dark { 0.85 } else { 0.45 };
            self.draw_arc(
                cx,
                cy,
                edge_r,
                START,
                SWEEP * h,
                with_alpha(heat_color, 0.22 * edge_op),
                0.040 * s,
            );
            self.draw_arc(
                cx,
                cy,
                edge_r,
                START,
                SWEEP * h,
                with_alpha(heat_color, 0.48 * edge_op),
                0.014 * s,
            );
        }

        // Optional rotating outer comet arc (CometRadius = 0.468*S)
        if let Some(head_deg) = comet_deg {
            if h > 0.04 {
                let comet_r = 0.468 * s;
                let norm_a = (head_deg - 6.0).rem_euclid(360.0);
                // Smoothly fade comet across bottom 90° gap
                let gap_dist = (norm_a - 90.0).abs();
                let gap_fade = ((gap_dist - 38.0) / 24.0).clamp(0.0, 1.0);
                let gap_smooth = gap_fade * gap_fade * (3.0 - 2.0 * gap_fade);
                let c_op = gap_smooth * (0.45 + 0.45 * h);
                if c_op > 0.01 {
                    let tail = 24.0 + 18.0 * h;
                    self.draw_arc(
                        cx,
                        cy,
                        comet_r,
                        head_deg - tail,
                        tail,
                        with_alpha(heat_color, 0.25 * c_op),
                        0.022 * s,
                    );
                    self.draw_arc(
                        cx,
                        cy,
                        comet_r,
                        head_deg - tail * 0.45,
                        tail * 0.45,
                        with_alpha(heat_color, 0.72 * c_op),
                        0.014 * s,
                    );
                    let hr = head_deg.to_radians();
                    self.fill_circle(
                        cx + comet_r * hr.cos(),
                        cy + comet_r * hr.sin(),
                        (0.013 * s).max(1.2),
                        with_alpha(if dark { rgb(0xFFFFFF) } else { heat_color }, 0.92 * c_op),
                    );
                }
            }
        }

        // Tier benchmark tick dots at TickRadius = 0.452*S
        let tick_r = 0.452 * s;
        let dot_r = (0.0085 * s).max(0.9);
        for &frac in tick_fractions {
            let f = frac.clamp(0.0, 1.0);
            let deg = (START + SWEEP * f).to_radians();
            let px = cx + tick_r * deg.cos();
            let py = cy + tick_r * deg.sin();
            let lit = h >= f - 0.0001;
            let col = if lit {
                with_alpha(sample_heat(f), 0.95)
            } else {
                with_alpha(secondary, 0.55)
            };
            self.fill_circle(px, py, dot_r, col);
        }
    }

    /// Draw clean, crisp, non-overlapping bottom active-agent dots (`OrbView.DrawAgentDots`:
    /// `radius = max(1.5, 2*s/148)`, `spacing = 8*s/148`, `y = cy + 0.355*s`, no sticky halo,
    /// optional `+N` overflow text).
    pub fn draw_agent_dots(
        &self,
        cx: f32,
        cy: f32,
        diameter: f32,
        dot_colors: &[Color],
        overflow: usize,
        time_sec: f32,
        secondary_text: Color,
    ) {
        if dot_colors.is_empty() && overflow == 0 {
            return;
        }
        let s = diameter;
        let unit = s / 148.0;
        let radius = (2.0 * unit).max(1.5);
        let spacing = 8.0 * unit;
        let count = dot_colors.len() + usize::from(overflow > 0);
        let start_x = cx - (count.saturating_sub(1) as f32) * spacing * 0.5;
        let y = cy + 0.355 * s;

        for (i, &base_col) in dot_colors.iter().enumerate() {
            let alpha = 0.62 + 0.38 * (0.5 + 0.5 * (time_sec * 4.2 + i as f32 * 1.3).sin());
            self.fill_circle(
                start_x + i as f32 * spacing,
                y,
                radius,
                with_alpha(base_col, (base_col.a * alpha).clamp(0.0, 1.0)),
            );
        }

        if overflow > 0 {
            let lbl = format!("+{overflow}");
            let font_sz = (0.065 * s).max(7.5);
            let tx = start_x + dot_colors.len() as f32 * spacing - radius;
            self.text(
                &lbl,
                Rect::new(tx, y - font_sz * 0.7, 24.0, font_sz * 1.4),
                font_sz,
                false,
                Align::Left,
                secondary_text,
            );
        }
    }

    /// Draw a 1:1 upstream `LiveChart.cs` dual-layer sparkline:
    /// - Solid measured area (`0.42` heat gradient) + crisp `1.5` DIP solid stroke
    /// - Optional overlaid `total_with_est` (= measured + estimated) translucent fill (`0.45`×)
    ///   + `1.5` DIP dashed (`2, 2`) stroke starting from `estimated_from - 1`
    /// - Top-left scale max label + horizontal dashed peak marker line & label
    pub fn area_sparkline_live(
        &self,
        rect: Rect,
        measured: &[f32],
        total_with_est: &[f32],
        estimated_from: Option<usize>,
        peak_value: Option<f32>,
        peak_label: Option<&str>,
        scale_max_label: Option<&str>,
        start_color: Color,
        end_color: Color,
        peak_color: Color,
        theme: &Theme,
    ) {
        if rect.w <= 8.0 || rect.h <= 18.0 {
            return;
        }
        let top_pad = 13.0_f32.min(rect.h * 0.25);
        let plot_y = rect.y + top_pad;
        let plot_h = (rect.h - top_pad).max(8.0);
        let baseline = rect.bottom() - 0.5;

        self.line(rect.x, baseline, rect.right(), baseline, theme.divider, 1.0);

        let mut max_y = 0.0_f32;
        for &v in measured.iter().chain(total_with_est.iter()) {
            if v.is_finite() && v > max_y {
                max_y = v;
            }
        }
        if let Some(pk) = peak_value {
            if pk.is_finite() && pk > max_y {
                max_y = pk;
            }
        }
        let max_y = (max_y * 1.08).max(1.0);
        let map_y = |v: f32| -> f32 {
            let norm = (v.max(0.0) / max_y).clamp(0.0, 1.0);
            baseline - norm * (plot_h - 2.0)
        };

        let n = measured.len().max(total_with_est.len());
        if n >= 2 {
            let step_x = rect.w / (n - 1) as f32;
            let project = |vals: &[f32]| -> Vec<Vector2> {
                vals.iter()
                    .enumerate()
                    .map(|(i, &v)| Vector2 {
                        X: rect.x + i as f32 * step_x,
                        Y: map_y(v),
                    })
                    .collect()
            };

            let fill_area = |pts: &[Vector2], alpha_scale: f32| {
                if pts.len() < 2 {
                    return;
                }
                unsafe {
                    if let Ok(geo) = self.ctx.d2d.CreatePathGeometry() {
                        if let Ok(sink) = geo.Open() {
                            sink.BeginFigure(
                                Vector2 { X: pts[0].X, Y: baseline },
                                D2D1_FIGURE_BEGIN_FILLED,
                            );
                            for &p in pts {
                                sink.AddLine(p);
                            }
                            sink.AddLine(Vector2 {
                                X: pts[pts.len() - 1].X,
                                Y: baseline,
                            });
                            sink.EndFigure(D2D1_FIGURE_END_CLOSED);
                            if sink.Close().is_ok() {
                                let stops = [
                                    D2D1_GRADIENT_STOP {
                                        position: 0.0,
                                        color: with_alpha(end_color, 0.40 * alpha_scale),
                                    },
                                    D2D1_GRADIENT_STOP {
                                        position: 0.65,
                                        color: with_alpha(start_color, 0.24 * alpha_scale),
                                    },
                                    D2D1_GRADIENT_STOP {
                                        position: 1.0,
                                        color: with_alpha(start_color, 0.03 * alpha_scale),
                                    },
                                ];
                                let props = D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES {
                                    startPoint: Vector2 { X: rect.x, Y: plot_y },
                                    endPoint: Vector2 { X: rect.x, Y: baseline },
                                };
                                if let Ok(brush) = self
                                    .rt
                                    .CreateGradientStopCollection(
                                        &stops,
                                        D2D1_GAMMA_2_2,
                                        D2D1_EXTEND_MODE_CLAMP,
                                    )
                                    .and_then(|sc| self.rt.CreateLinearGradientBrush(&props, None, &sc))
                                {
                                    if let Ok(g) = geo.cast::<ID2D1Geometry>() {
                                        self.rt.FillGeometry(&g, &brush, None);
                                    }
                                }
                            }
                        }
                    }
                }
            };

            let stroke_curve = |pts: &[Vector2], dashed: bool, alpha_scale: f32| {
                if pts.len() < 2 {
                    return;
                }
                unsafe {
                    if let Ok(geo) = self.ctx.d2d.CreatePathGeometry() {
                        if let Ok(sink) = geo.Open() {
                            sink.BeginFigure(pts[0], D2D1_FIGURE_BEGIN_HOLLOW);
                            for &p in &pts[1..] {
                                sink.AddLine(p);
                            }
                            sink.EndFigure(D2D1_FIGURE_END_OPEN);
                            if sink.Close().is_ok() {
                                let stops = [
                                    D2D1_GRADIENT_STOP {
                                        position: 0.0,
                                        color: with_alpha(end_color, alpha_scale),
                                    },
                                    D2D1_GRADIENT_STOP {
                                        position: 1.0,
                                        color: with_alpha(start_color, alpha_scale),
                                    },
                                ];
                                let props = D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES {
                                    startPoint: Vector2 { X: rect.x, Y: plot_y },
                                    endPoint: Vector2 { X: rect.x, Y: baseline },
                                };
                                if let Ok(brush) = self
                                    .rt
                                    .CreateGradientStopCollection(
                                        &stops,
                                        D2D1_GAMMA_2_2,
                                        D2D1_EXTEND_MODE_CLAMP,
                                    )
                                    .and_then(|sc| self.rt.CreateLinearGradientBrush(&props, None, &sc))
                                {
                                    if let Ok(g) = geo.cast::<ID2D1Geometry>() {
                                        let style = if dashed {
                                            self.ctx.dash_stroke.as_ref()
                                        } else {
                                            self.ctx.round_stroke.as_ref()
                                        };
                                        self.rt.DrawGeometry(&g, &brush, 1.5, style);
                                    }
                                }
                            }
                        }
                    }
                }
            };

            let meas_pts = project(measured);
            if let Some(est_idx) = estimated_from {
                let tot_pts = project(total_with_est);
                fill_area(&tot_pts, 0.45);
                fill_area(&meas_pts, 1.0);
                stroke_curve(&meas_pts, false, 1.0);
                let start_i = est_idx.saturating_sub(1).min(tot_pts.len().saturating_sub(2));
                stroke_curve(&tot_pts[start_i..], true, 0.80);
            } else {
                fill_area(&meas_pts, 1.0);
                stroke_curve(&meas_pts, false, 1.0);
            }
        }

        if let Some(max_lbl) = scale_max_label {
            self.text(
                max_lbl,
                Rect::new(rect.x, rect.y, rect.w * 0.45, 12.0),
                9.5,
                false,
                Align::Left,
                theme.text_muted,
            );
        }

        if let Some(pk) = peak_value {
            if pk > 0.0 && pk.is_finite() {
                let py = map_y(pk);
                self.dashed_line(rect.x, py, rect.right(), py, with_alpha(peak_color, 0.80), 1.0);
                if let Some(lbl) = peak_label {
                    let lw = (self.measure_text_width(lbl, 9.5, false) + 6.0).min(rect.w * 0.55);
                    let ly = if py - 13.0 >= rect.y { py - 13.0 } else { py + 2.0 };
                    self.text(
                        lbl,
                        Rect::new(rect.right() - lw, ly, lw, 12.0),
                        9.5,
                        false,
                        Align::Right,
                        theme.text_secondary,
                    );
                }
            }
        }
    }

    /// Draw a customizable segmented open-bottom speedometer ring gauge.
    ///
    /// For upstream `GaugeLayout.cs` 1:1 fidelity use `start_deg = 135.0`,
    /// `sweep_deg = 270.0`, `segments = 36`, `gap_deg = 2.2`.
    pub fn gauge_ring_custom(
        &self,
        cx: f32,
        cy: f32,
        radius: f32,
        thickness: f32,
        start_deg: f32,
        sweep_deg: f32,
        segments: usize,
        gap_deg: f32,
        ratio: f32,
        track_color: Color,
        mut segment_color: impl FnMut(usize, usize, f32) -> Color,
    ) {
        if radius <= 2.0 || thickness <= 0.5 {
            return;
        }
        let segs = segments.clamp(4, 64);
        let gap = gap_deg.clamp(0.0, sweep_deg / (segs as f32 * 2.5));
        let seg_sweep = (sweep_deg - gap * (segs - 1) as f32) / segs as f32;
        let lit_f = ratio.clamp(0.0, 1.0) * segs as f32;

        for i in 0..segs {
            let a0 = start_deg + i as f32 * (seg_sweep + gap);
            let a1 = a0 + seg_sweep;
            let fill_frac = (lit_f - i as f32).clamp(0.0, 1.0);
            if fill_frac <= 0.001 {
                self.arc_round(cx, cy, radius, a0, a1, track_color, thickness);
            } else {
                let c = segment_color(i, segs, fill_frac);
                let col = if fill_frac >= 0.999 {
                    c
                } else {
                    with_alpha(c, (c.a * (0.25 + 0.75 * fill_frac)).min(1.0))
                };
                if fill_frac < 0.999 {
                    self.arc_round(cx, cy, radius, a0, a1, track_color, thickness);
                }
                self.arc_round(cx, cy, radius, a0, a1, col, thickness);
            }
        }
    }

    /// Draw a 270° open-bottom speed-gauge glyph (1:1 aligned with upstream `GaugeGlyphPainter.cs`).
    ///
    /// - Optical center offset: `cy + radius * 0.1464`
    /// - Resting (`resting || heat < 0.004`): 40% alpha track + 75% alpha needle at `135°` + hub dot
    /// - Active (`heat >= 0.004`): 25% alpha track + subtle glow + heat arc (`135°` .. `135° + 270° * heat`)
    pub fn draw_gauge_glyph(
        &self,
        bounds: Rect,
        heat: f32,
        label_color: Color,
        fill_color: Color,
        resting: bool,
    ) {
        let size = bounds.w.min(bounds.h);
        if size <= 2.0 {
            return;
        }
        let stroke = (size / 8.0).max(1.5);
        let radius = ((size - stroke) * 0.5).max(1.0);
        let cx = bounds.x + bounds.w * 0.5;
        let cy = bounds.y + bounds.h * 0.5 + radius * 0.1464;
        let start_deg = 135.0_f32;
        let sweep_deg = 270.0_f32;
        let h = heat.clamp(0.0, 1.0);

        if resting || h < 0.004 {
            let track = with_alpha(label_color, label_color.a * 0.40);
            self.draw_arc(cx, cy, radius, start_deg, sweep_deg, track, stroke);
            let ink = with_alpha(label_color, label_color.a * 0.75);
            let rad = start_deg.to_radians();
            let tip_x = cx + radius * 0.62 * rad.cos();
            let tip_y = cy + radius * 0.62 * rad.sin();
            self.line(cx, cy, tip_x, tip_y, ink, stroke * 0.85);
            self.fill_circle(cx, cy, stroke * 0.95, ink);
            return;
        }

        let track = with_alpha(label_color, label_color.a * 0.25);
        self.draw_arc(cx, cy, radius, start_deg, sweep_deg, track, stroke);
        let active_sweep = sweep_deg * h;
        // Subtle 2-pass outer glow
        self.draw_arc(
            cx,
            cy,
            radius,
            start_deg,
            active_sweep,
            with_alpha(fill_color, 0.14),
            stroke * 2.2,
        );
        self.draw_arc(
            cx,
            cy,
            radius,
            start_deg,
            active_sweep,
            fill_color,
            stroke,
        );
    }

    /// Draw a compact 135°/270° open-bottom speed arc for taskbar capsules (aligned with
    /// upstream `GaugeGlyphPainter.cs`: resting needle+hub when `ratio < 0.004`, active heat arc
    /// when `ratio >= 0.004`).
    pub fn mini_ring(
        &self,
        cx: f32,
        cy: f32,
        radius: f32,
        thickness: f32,
        ratio: f32,
        active_color: Color,
        track_color: Color,
    ) {
        if radius <= 1.0 || thickness <= 0.5 {
            return;
        }
        let cy_opt = cy + radius * 0.1464;
        let start_deg = 135.0_f32;
        let sweep_deg = 270.0_f32;
        let r = ratio.clamp(0.0, 1.0);

        if r < 0.004 {
            let resting_track = with_alpha(active_color, (active_color.a * 0.40).max(0.28));
            self.draw_arc(cx, cy_opt, radius, start_deg, sweep_deg, resting_track, thickness);
            let ink = with_alpha(active_color, active_color.a * 0.75);
            let a = start_deg.to_radians();
            let tip_x = cx + radius * 0.62 * a.cos();
            let tip_y = cy_opt + radius * 0.62 * a.sin();
            self.line(cx, cy_opt, tip_x, tip_y, ink, thickness * 0.85);
            self.fill_circle(cx, cy_opt, thickness * 0.90, ink);
            return;
        }

        let tr = with_alpha(track_color, track_color.a.max(0.25));
        self.draw_arc(cx, cy_opt, radius, start_deg, sweep_deg, tr, thickness);
        let active_sweep = (sweep_deg * r).max(4.0);
        self.draw_arc(
            cx,
            cy_opt,
            radius,
            start_deg,
            active_sweep,
            with_alpha(active_color, 0.18),
            thickness * 1.9,
        );
        self.draw_arc(cx, cy_opt, radius, start_deg, active_sweep, active_color, thickness);
    }

    /// Draw a rounded-cap circular arc starting at `start_deg` sweeping `sweep_deg` clockwise
    /// (0° = 3 o'clock, 90° = 6 o'clock, 135° = bottom-left, 270° = 12 o'clock).
    pub fn draw_arc(
        &self,
        cx: f32,
        cy: f32,
        radius: f32,
        start_deg: f32,
        sweep_deg: f32,
        c: Color,
        stroke_width: f32,
    ) {
        let clamped = sweep_deg.clamp(-359.9, 359.9);
        if clamped.abs() < 0.1 {
            return;
        }
        self.arc_round(cx, cy, radius, start_deg, start_deg + clamped, c, stroke_width);
    }

    /// Draw a rounded-cap circular arc between `a0_deg` and `a1_deg` (0° = 3 o'clock, clockwise).
    pub fn arc_round(
        &self,
        cx: f32,
        cy: f32,
        radius: f32,
        a0_deg: f32,
        a1_deg: f32,
        c: Color,
        stroke_width: f32,
    ) {
        if radius <= 0.5 || stroke_width <= 0.0 || (a1_deg - a0_deg).abs() < 0.1 || c.a <= 0.0 {
            return;
        }
        let a0 = a0_deg.to_radians();
        let a1 = a1_deg.to_radians();
        let p0 = Vector2 {
            X: cx + radius * a0.cos(),
            Y: cy + radius * a0.sin(),
        };
        let p1 = Vector2 {
            X: cx + radius * a1.cos(),
            Y: cy + radius * a1.sin(),
        };
        let large = (a1_deg - a0_deg).abs() > 180.0;
        let sweep = if a1_deg >= a0_deg {
            D2D1_SWEEP_DIRECTION_CLOCKWISE
        } else {
            D2D1_SWEEP_DIRECTION_COUNTER_CLOCKWISE
        };
        unsafe {
            let Ok(path) = self.ctx.d2d.CreatePathGeometry() else {
                return;
            };
            let Ok(sink) = path.Open() else { return };
            sink.BeginFigure(p0, D2D1_FIGURE_BEGIN_HOLLOW);
            sink.AddArc(&D2D1_ARC_SEGMENT {
                point: p1,
                size: D2D_SIZE_F {
                    width: radius,
                    height: radius,
                },
                rotationAngle: 0.0,
                sweepDirection: sweep,
                arcSize: if large {
                    D2D1_ARC_SIZE_LARGE
                } else {
                    D2D1_ARC_SIZE_SMALL
                },
            });
            sink.EndFigure(D2D1_FIGURE_END_OPEN);
            if sink.Close().is_ok() {
                if let Ok(geo) = path.cast::<ID2D1Geometry>() {
                    self.rt.DrawGeometry(
                        &geo,
                        self.br(c),
                        stroke_width,
                        self.ctx.round_stroke.as_ref(),
                    );
                }
            }
        }
    }
}

/// Self-contained software DC renderer (`ID2D1DCRenderTarget` + `DibSurface`).
///
/// Used by taskbar layered capsules and as the software fallback for popups.
pub struct DcCanvas {
    dc_rt: ID2D1DCRenderTarget,
    rt: ID2D1RenderTarget,
    brush: ID2D1SolidColorBrush,
    surface: DibSurface,
}

impl DcCanvas {
    pub fn new(ctx: &D2dContext) -> Result<Self> {
        let dc_rt = ctx.create_dc_target()?;
        let rt: ID2D1RenderTarget = dc_rt.cast()?;
        let brush = unsafe { rt.CreateSolidColorBrush(&rgba(0, 1.0), None) }?;
        let surface = DibSurface::new()?;
        Ok(Self {
            dc_rt,
            rt,
            brush,
            surface,
        })
    }

    /// Resize internal DIB, draw a frame in DIPs scaled by `dpi`, and leave pixels ready in `surface`.
    pub fn render<R>(
        &mut self,
        ctx: &D2dContext,
        phys_w: i32,
        phys_h: i32,
        dpi: f32,
        draw: impl FnOnce(&Canvas<'_>) -> R,
    ) -> Result<R> {
        let w = phys_w.max(1);
        let h = phys_h.max(1);
        self.surface.resize(w, h)?;
        self.surface.clear_pixels();

        let dpi = dpi.max(96.0);
        let scale = dpi / 96.0;
        let bind_rect = RECT {
            left: 0,
            top: 0,
            right: w,
            bottom: h,
        };
        unsafe {
            self.dc_rt.BindDC(self.surface.hdc(), &bind_rect)?;
            self.rt.SetDpi(dpi, dpi);
            self.rt.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            self.rt.BeginDraw();
            self.rt.Clear(Some(&rgba(0, 0.0)));
        }

        let canvas = Canvas::new(
            ctx,
            &self.rt,
            &self.brush,
            dpi,
            w as f32 / scale,
            h as f32 / scale,
        );
        let out = draw(&canvas);

        unsafe {
            self.rt.EndDraw(None, None)?;
        }
        Ok(out)
    }

    /// Partially re-render ONLY `clip_dip` into the existing persistent 32-bit DIB surface
    /// without clearing or touching pixels outside the dirty region (`+0 MB` memory).
    ///
    /// Returns `Ok(Some((result, dirty_px_rect)))` when the surface already matches `(phys_w, phys_h)`
    /// and the clipped pixel rect is non-empty, or `Ok(None)` if a full render is required first.
    pub fn render_region<R>(
        &mut self,
        ctx: &D2dContext,
        phys_w: i32,
        phys_h: i32,
        dpi: f32,
        clip_dip: Rect,
        draw: impl FnOnce(&Canvas<'_>, Rect) -> R,
    ) -> Result<Option<(R, RECT)>> {
        let w = phys_w.max(1);
        let h = phys_h.max(1);
        if self.surface.width() != w || self.surface.height() != h {
            return Ok(None);
        }
        let dpi = dpi.max(96.0);
        let scale = dpi / 96.0;
        let px_l = (clip_dip.x * scale).floor().clamp(0.0, w as f32) as i32;
        let px_t = (clip_dip.y * scale).floor().clamp(0.0, h as f32) as i32;
        let px_r = ((clip_dip.x + clip_dip.w) * scale)
            .ceil()
            .clamp(0.0, w as f32) as i32;
        let px_b = ((clip_dip.y + clip_dip.h) * scale)
            .ceil()
            .clamp(0.0, h as f32) as i32;
        if px_r <= px_l || px_b <= px_t {
            return Ok(None);
        }

        let px_rect = RECT {
            left: px_l,
            top: px_t,
            right: px_r,
            bottom: px_b,
        };
        let exact_clip_dip = Rect::from_ltrb(
            px_l as f32 / scale,
            px_t as f32 / scale,
            px_r as f32 / scale,
            px_b as f32 / scale,
        );

        // Zero ONLY the dirty pixel rect so transparent premultiplied BGRA starts clean
        // while lower-half DIB pixels remain 100% bit-for-bit untouched.
        self.surface.clear_pixels_rect(px_rect);

        let full_rect = RECT {
            left: 0,
            top: 0,
            right: w,
            bottom: h,
        };
        unsafe {
            self.dc_rt.BindDC(self.surface.hdc(), &full_rect)?;
            self.rt.SetDpi(dpi, dpi);
            self.rt
                .SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            self.rt.BeginDraw();
        }

        let canvas = Canvas::new(
            ctx,
            &self.rt,
            &self.brush,
            dpi,
            w as f32 / scale,
            h as f32 / scale,
        );
        canvas.begin_draw_clip(exact_clip_dip);
        let out = draw(&canvas, exact_clip_dip);
        canvas.end_draw_clip();

        unsafe {
            self.rt.EndDraw(None, None)?;
        }
        Ok(Some((out, px_rect)))
    }

    /// Blit only `px_rect` from the persistent 32-bit DIB to `dst_hdc` (`BitBlt(SRCCOPY)`),
    /// preserving premultiplied alpha into DWM Acrylic without transferring untouched pixels.
    pub fn blit_region(&self, dst_hdc: HDC, px_rect: RECT) -> Result<()> {
        let l = px_rect.left.clamp(0, self.surface.width());
        let t = px_rect.top.clamp(0, self.surface.height());
        let r = px_rect.right.clamp(0, self.surface.width());
        let b = px_rect.bottom.clamp(0, self.surface.height());
        let w = r - l;
        let h = b - t;
        if w <= 0 || h <= 0 {
            return Ok(());
        }
        unsafe {
            BitBlt(
                dst_hdc,
                l,
                t,
                w,
                h,
                Some(self.surface.hdc()),
                l,
                t,
                SRCCOPY,
            )
        }
    }

    /// Commit the rendered premultiplied DIB to a `WS_EX_LAYERED` window.
    pub fn commit_layered(&self, hwnd: HWND, x: i32, y: i32, w: i32, h: i32) -> Result<()> {
        commit_layered_dc(hwnd, self.surface.hdc(), Some((x, y)), w, h, 255)
    }

    /// Clamp all pixels in the backing premultiplied DIB to `alpha >= min_alpha` for full-rect
    /// `WS_EX_LAYERED` hit-testing.
    pub fn ensure_min_alpha(&mut self, min_alpha: u8) {
        self.surface.ensure_min_alpha(min_alpha);
    }

    /// Commit the rendered premultiplied DIB without moving the window.
    pub fn commit_layered_in_place(&self, hwnd: HWND, alpha: u8) -> Result<()> {
        self.surface.commit_layered(hwnd, None, alpha)
    }

    pub fn surface(&self) -> &DibSurface {
        &self.surface
    }
}
