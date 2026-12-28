//! Win11 Fluent Acrylic 3-tab popup panel renderer for `cpe-traffic`.
//!
//! Layout width: 372 DIP (inner card width 344 DIP, 14 DIP outer padding).
//! All drawing uses `ws_plugin_kit::d2d` (Direct2D + DirectWrite, grayscale AA)
//! and registers hit-test regions via `PopupFrame::add_hit` for crisp hover & click feedback.

#![cfg(windows)]

use ws_plugin_kit::d2d::{with_alpha, Align, BarItem, Canvas, Rect, Theme};
use ws_plugin_kit::popup::{ActionId, PopupFrame};

use crate::data::{
    fmt_bytes, fmt_speed, host_icon_glyph, short_access, short_time, signal_glyph, trim_chars,
    SmsRecord,
};
use crate::maofan::{HostRange, MaofanHost};
use crate::state::{ActiveTab, AppState, SmsFilter};

pub const PANEL_WIDTH: f32 = 372.0;
const PAD: f32 = 14.0;
const CARD_W: f32 = PANEL_WIDTH - PAD * 2.0;
const GAP: f32 = 8.0;
const CARD_PAD: f32 = 12.0;
const CARD_RAD: f32 = 10.0;
const BTN_RAD: f32 = 7.0;

// Interactive hit-test action IDs.
pub const ACT_COPY_PHONE: ActionId = 1;
pub const ACT_TAB_OVERVIEW: ActionId = 2;
pub const ACT_TAB_HOSTS: ActionId = 3;
pub const ACT_TAB_SMS: ActionId = 4;
pub const ACT_COPY_ACTIVE_OTP: ActionId = 5;
pub const ACT_REFRESH: ActionId = 6;
pub const ACT_OPEN_CPE: ActionId = 7;
pub const ACT_OPEN_ROUTER: ActionId = 8;
pub const ACT_HOST_RANGE_TODAY: ActionId = 9;
pub const ACT_HOST_RANGE_WEEK: ActionId = 10;
pub const ACT_SMS_FILTER_OTP: ActionId = 11;
pub const ACT_SMS_FILTER_ALL: ActionId = 12;

pub const ACT_HOST_ROW_BASE: ActionId = 100;
pub const MAX_HOST_ROWS: usize = 8;
pub const ACT_SMS_ROW_BASE: ActionId = 200;
pub const MAX_SMS_ROWS: usize = 6;

/// Returns a tight estimated height in DIPs before the first paint pass so the popup
/// opens near its final size without jumping.
pub fn estimated_height(state: &AppState, now_sec: i64) -> f32 {
    let header_and_tabs = PAD + 26.0 + GAP + 54.0 + GAP + 32.0 + 10.0;
    let body = match state.active_tab {
        ActiveTab::Overview => {
            let otp_h = if state.is_otp_active(now_sec) {
                76.0 + GAP
            } else {
                0.0
            };
            let quota_h = 86.0 + GAP;
            let dual_h = 64.0 + GAP;
            let chart_h = 132.0 + 10.0;
            let btns_h = 32.0;
            otp_h + quota_h + dual_h + chart_h + btns_h
        }
        ActiveTab::Hosts => {
            let top_h = 28.0 + GAP;
            let count = state
                .maofan
                .as_ref()
                .map(|m| m.active_hosts(state.host_range, MAX_HOST_ROWS).len())
                .unwrap_or(0);
            let rows_h = if count == 0 {
                72.0
            } else {
                count as f32 * 50.0 + (count.saturating_sub(1) as f32) * 6.0
            };
            top_h + rows_h + 10.0 + 32.0
        }
        ActiveTab::Sms => {
            let top_h = 28.0 + GAP;
            let count = filtered_sms_records(state).len();
            let rows_h = if count == 0 {
                72.0
            } else {
                let mut total = 0.0;
                for (i, m) in filtered_sms_records(state).iter().enumerate() {
                    total += if m.has_otp() { 64.0 } else { 52.0 };
                    if i > 0 {
                        total += 6.0;
                    }
                }
                total
            };
            top_h + rows_h + 10.0 + 32.0
        }
    };
    header_and_tabs + body + PAD
}

/// Renders the entire popup panel and returns total unscrolled logical content height in DIPs.
pub fn paint_panel(frame: &mut PopupFrame<'_>, state: &AppState, now_sec: i64) -> f32 {
    let theme = frame.theme;
    let x = PAD;
    let mut y = PAD - frame.scroll_y;

    // 1. Top title bar
    y = draw_header(frame, x, y, CARD_W, state, &theme);
    y += GAP;

    // 2. Current SIM phone card (click to copy)
    y = draw_phone_card(frame, x, y, CARD_W, state, now_sec, &theme);
    y += GAP;

    // 3. Native-feel segmented tab bar
    let tab_rect = Rect::new(x, y, CARD_W, 30.0);
    let active_idx = match state.active_tab {
        ActiveTab::Overview => 0,
        ActiveTab::Hosts => 1,
        ActiveTab::Sms => 2,
    };
    let hover_idx = match frame.hover_action {
        Some(ACT_TAB_OVERVIEW) => Some(0),
        Some(ACT_TAB_HOSTS) => Some(1),
        Some(ACT_TAB_SMS) => Some(2),
        _ => None,
    };
    let tab_rects = frame.canvas.segmented_control(
        tab_rect,
        &["概览", "主机流量", "验证码"],
        active_idx,
        hover_idx,
        &theme,
    );
    if tab_rects.len() == 3 {
        frame.add_hit(tab_rects[0], ACT_TAB_OVERVIEW);
        frame.add_hit(tab_rects[1], ACT_TAB_HOSTS);
        frame.add_hit(tab_rects[2], ACT_TAB_SMS);
    }
    y += 30.0 + 10.0;

    // 4. Tab content
    y = match state.active_tab {
        ActiveTab::Overview => draw_overview_tab(frame, x, y, CARD_W, state, now_sec, &theme),
        ActiveTab::Hosts => draw_hosts_tab(frame, x, y, CARD_W, state, &theme),
        ActiveTab::Sms => draw_sms_tab(frame, x, y, CARD_W, state, now_sec, &theme),
    };

    y + frame.scroll_y + PAD
}

fn draw_header(
    frame: &mut PopupFrame<'_>,
    x: f32,
    y: f32,
    w: f32,
    state: &AppState,
    theme: &Theme,
) -> f32 {
    let h = 24.0;
    let c = frame.canvas;

    let (glyph, glyph_color, badge_text, badge_bg, badge_fg) = if !state.in_office {
        (
            0xE870,
            theme.text_muted,
            "非办公网段".to_string(),
            theme.track_bg,
            theme.text_muted,
        )
    } else if let Some(ref s) = state.summary {
        let nb = s.net_badge();
        let label = if nb.is_empty() {
            if s.state == "watching" {
                "5G 在线".to_string()
            } else {
                "已连接".to_string()
            }
        } else {
            trim_chars(&nb, 22)
        };
        let fg = if s.quota_exceeded {
            theme.red
        } else if s.reserve_warn || (s.quota_bytes > 0 && s.used_pct >= 85.0) {
            theme.amber
        } else {
            theme.accent
        };
        let bg = with_alpha(fg, if theme.dark { 0.20 } else { 0.13 });
        (signal_glyph(&s.signal_level), fg, label, bg, fg)
    } else {
        (
            0xE870,
            theme.text_muted,
            "连接中…".to_string(),
            theme.track_bg,
            theme.text_secondary,
        )
    };

    c.glyph(glyph, Rect::new(x, y, 18.0, h), 14.0, glyph_color);

    let badge_w = (c.measure_text_width(&badge_text, 10.5, true) + 16.0).clamp(52.0, 168.0);
    let badge_rect = Rect::new(x + w - badge_w, y + 2.0, badge_w, h - 4.0);
    c.badge(&badge_text, badge_rect, badge_bg, badge_fg, 10.5);

    let title_w = (w - 24.0 - badge_w - 8.0).max(80.0);
    c.text_weighted(
        "5G CPE · 局域网流量",
        Rect::new(x + 22.0, y, title_w, h),
        13.5,
        700,
        Align::Left,
        theme.text_primary,
    );

    y + h
}

fn draw_phone_card(
    frame: &mut PopupFrame<'_>,
    x: f32,
    y: f32,
    w: f32,
    state: &AppState,
    now_sec: i64,
    theme: &Theme,
) -> f32 {
    let h = 54.0;
    let rect = Rect::new(x, y, w, h);
    let hovered = frame.is_hovered(ACT_COPY_PHONE);
    let copied = state.active_copied_tag(now_sec) == Some("phone");
    let has_phone = state
        .summary
        .as_ref()
        .is_some_and(|s| !s.copy_phone().is_empty());

    let c = frame.canvas;
    let bg = if copied {
        with_alpha(theme.green, if theme.dark { 0.16 } else { 0.11 })
    } else if hovered && has_phone {
        theme.card_hover
    } else {
        theme.card_bg
    };
    let border = if copied {
        with_alpha(theme.green, 0.45)
    } else if hovered && has_phone {
        with_alpha(theme.accent, 0.35)
    } else {
        theme.card_border
    };
    c.card_colored(rect, CARD_RAD, bg, border);

    // Icon badge
    let icon_rect = Rect::new(x + 11.0, y + (h - 32.0) * 0.5, 32.0, 32.0);
    c.fill_round_rect(icon_rect, 8.0, theme.accent_soft);
    c.glyph(0xE8EA, icon_rect, 15.0, theme.accent);

    // Right copy pill
    let (pill_label, pill_w, pill_bg, pill_fg) = if copied {
        (
            "✓ 已复制",
            66.0,
            with_alpha(theme.green, if theme.dark { 0.25 } else { 0.16 }),
            theme.green,
        )
    } else if has_phone {
        (
            "复制",
            48.0,
            if hovered {
                with_alpha(theme.accent, 0.24)
            } else {
                theme.track_bg
            },
            if hovered {
                theme.accent
            } else {
                theme.text_secondary
            },
        )
    } else {
        ("—", 36.0, theme.track_bg, theme.text_muted)
    };
    let pill_rect = Rect::new(x + w - 12.0 - pill_w, y + (h - 24.0) * 0.5, pill_w, 24.0);
    c.badge(pill_label, pill_rect, pill_bg, pill_fg, 10.5);

    let text_x = x + 52.0;
    let text_w = (pill_rect.x - text_x - 8.0).max(80.0);

    let (title, sub) = if let Some(ref s) = state.summary {
        let disp = s.display_phone(state.settings.mask_phone);
        let phone = if !disp.is_empty() { disp } else { "—" };
        let rf = s.rf_summary();
        let sub_line = if !rf.is_empty() {
            if c.measure_text_width(&rf, 9.8, false) <= text_w {
                rf
            } else {
                let mut compact = Vec::with_capacity(3);
                if !s.alias.trim().is_empty() {
                    compact.push(s.alias.trim().to_string());
                }
                if s.has_rsrp {
                    compact.push(format!("{}dBm", s.rsrp.round() as i64));
                }
                if s.has_sinr {
                    compact.push(format!("SINR {}dB", s.sinr.round() as i64));
                }
                compact.join(" · ")
            }
        } else if !s.last_error.trim().is_empty() {
            trim_chars(&s.last_error, 34)
        } else if s.state == "watching" {
            "CPE 实时长轮询已连接".to_string()
        } else {
            "正在同步 CPE 射频信息…".to_string()
        };
        (format!("当前卡号  {phone}"), sub_line)
    } else if !state.in_office {
        (
            "当前卡号  —".to_string(),
            "未接入目标局域网段，已休眠省流量".to_string(),
        )
    } else {
        (
            "当前卡号  —".to_string(),
            "正在连接 CPE Monitor…".to_string(),
        )
    };

    c.text_weighted(
        &title,
        Rect::new(text_x, y + 9.0, text_w, 19.0),
        12.5,
        600,
        Align::Left,
        theme.text_primary,
    );
    c.text(
        &sub,
        Rect::new(text_x, y + 29.0, text_w, 16.0),
        9.8,
        false,
        Align::Left,
        theme.text_secondary,
    );

    if has_phone {
        frame.add_hit(rect, ACT_COPY_PHONE);
    }
    y + h
}

fn draw_overview_tab(
    frame: &mut PopupFrame<'_>,
    x: f32,
    mut y: f32,
    w: f32,
    state: &AppState,
    now_sec: i64,
    theme: &Theme,
) -> f32 {
    // 1. Pinned active OTP card — ONLY rendered when active_otp(now_sec) is Some!
    if let Some(otp) = state.active_otp(now_sec) {
        y = draw_active_otp_card(
            frame,
            x,
            y,
            w,
            otp.display_sender(),
            &otp.code,
            &otp.time,
            &otp.snippet,
            state.active_copied_tag(now_sec) == Some("active-otp"),
            theme,
        );
        y += GAP;
    }

    // 2. Monthly quota progress bar card
    y = draw_quota_card(frame.canvas, x, y, w, state, theme);
    y += GAP;

    // 3. Dual equal-height live cards
    y = draw_dual_live_cards(frame.canvas, x, y, w, state, theme);
    y += GAP;

    // 4. Router last 7 days LAN traffic bar chart card
    y = draw_7day_chart_card(frame.canvas, x, y, w, state, theme);
    y += 10.0;

    // 5. Bottom 3 equal-width rounded buttons
    y = draw_button_row(
        frame,
        x,
        y,
        w,
        &[
            (ACT_REFRESH, 0xE72C, "立即刷新", false),
            (ACT_OPEN_CPE, 0xE8A7, "CPE 面板", false),
            (ACT_OPEN_ROUTER, 0xE968, "路由后台", true),
        ],
        theme,
    );
    y
}

#[allow(clippy::too_many_arguments)]
fn draw_active_otp_card(
    frame: &mut PopupFrame<'_>,
    x: f32,
    y: f32,
    w: f32,
    sender: &str,
    code: &str,
    time_raw: &str,
    snippet: &str,
    copied: bool,
    theme: &Theme,
) -> f32 {
    let h = 76.0;
    let rect = Rect::new(x, y, w, h);
    let hovered = frame.is_hovered(ACT_COPY_ACTIVE_OTP);
    let c = frame.canvas;

    let bg = if hovered {
        with_alpha(theme.green, if theme.dark { 0.22 } else { 0.16 })
    } else {
        with_alpha(theme.green, if theme.dark { 0.15 } else { 0.11 })
    };
    let border = with_alpha(theme.green, if copied || hovered { 0.62 } else { 0.42 });
    c.card_colored(rect, CARD_RAD, bg, border);

    // Left accent stripe
    c.fill_round_rect(Rect::new(x + 1.0, y + 12.0, 3.0, h - 24.0), 1.5, theme.green);

    // Top row: key glyph + sender + short time
    c.glyph(0xE8D7, Rect::new(x + 12.0, y + 8.0, 16.0, 16.0), 12.5, theme.green);
    let st = short_time(time_raw);
    let meta = if st.is_empty() {
        format!("新验证码 · {sender}")
    } else {
        format!("新验证码 · {sender} · {st}")
    };
    c.text_weighted(
        &meta,
        Rect::new(x + 31.0, y + 7.5, w - 110.0, 17.0),
        10.5,
        600,
        Align::Left,
        theme.green,
    );

    // Right copy badge
    let (badge_txt, badge_w) = if copied {
        ("✓ 已复制", 68.0)
    } else {
        ("点击复制", 64.0)
    };
    let badge_rect = Rect::new(x + w - 12.0 - badge_w, y + 10.0, badge_w, 22.0);
    c.badge(
        badge_txt,
        badge_rect,
        with_alpha(theme.green, if copied { 0.30 } else { 0.18 }),
        theme.green,
        10.0,
    );

    // Big monospace OTP code
    c.text_mono(
        code,
        Rect::new(x + 14.0, y + 25.0, w - 102.0, 28.0),
        22.0,
        true,
        Align::Left,
        theme.text_primary,
    );

    // Hint / snippet line
    let snip = if copied {
        "已复制到剪贴板，即将自动收起".to_string()
    } else if snippet.trim().is_empty() {
        "点击此卡片复制验证码并自动还原胶囊".to_string()
    } else {
        trim_chars(snippet, 38)
    };
    c.text(
        &snip,
        Rect::new(x + 14.0, y + 53.0, w - 26.0, 15.0),
        10.0,
        false,
        Align::Left,
        theme.text_secondary,
    );

    frame.add_hit(rect, ACT_COPY_ACTIVE_OTP);
    y + h
}

fn draw_quota_card(
    c: &Canvas<'_>,
    x: f32,
    y: f32,
    w: f32,
    state: &AppState,
    theme: &Theme,
) -> f32 {
    let h = 86.0;
    let rect = Rect::new(x, y, w, h);
    c.card(rect, CARD_RAD, theme);

    let ix = x + CARD_PAD;
    let iw = w - CARD_PAD * 2.0;

    let Some(ref s) = state.summary else {
        c.text(
            "本月套餐余量",
            Rect::new(ix, y + 12.0, iw, 16.0),
            11.0,
            false,
            Align::Left,
            theme.text_secondary,
        );
        c.text_weighted(
            if state.in_office {
                "等待同步…"
            } else {
                "离线休眠"
            },
            Rect::new(ix, y + 32.0, iw, 26.0),
            18.0,
            700,
            Align::Left,
            theme.text_muted,
        );
        c.progress_bar(Rect::new(ix, y + 64.0, iw, 7.0), 0.0, theme.accent, theme.track_bg);
        return y + h;
    };

    let is_exceeded = s.quota_exceeded;
    let is_warn = !is_exceeded && (s.reserve_warn || (s.quota_bytes > 0 && s.used_pct >= 85.0));
    let bar_color = if is_exceeded {
        theme.red
    } else if is_warn {
        theme.amber
    } else {
        theme.accent
    };

    let headline = if s.quota_bytes > 0 {
        if is_exceeded && s.remain_bytes < 0 {
            format!("超额 {}", fmt_bytes(s.remain_bytes.saturating_abs(), false))
        } else {
            format!("剩余 {}", fmt_bytes(s.remain_bytes.max(0), false))
        }
    } else {
        format!("今日 {}", fmt_bytes(s.today_bytes, false))
    };

    let right_note = if s.quota_bytes > 0 {
        let pct = s.used_pct.clamp(0.0, 999.9);
        if s.days_left >= 0 {
            format!("已用 {pct:.1}% · 剩{}天", s.days_left)
        } else {
            format!("已用 {pct:.1}%")
        }
    } else {
        "未配置套餐上限".to_string()
    };

    let note_w = (c.measure_text_width(&right_note, 10.5, true) + 12.0).clamp(64.0, 152.0);
    c.text_weighted(
        &headline,
        Rect::new(ix, y + 11.0, (iw - note_w - 6.0).max(100.0), 26.0),
        19.0,
        700,
        Align::Left,
        if is_exceeded {
            theme.red
        } else {
            theme.text_primary
        },
    );
    let note_color = if is_exceeded {
        theme.red
    } else if is_warn {
        theme.amber
    } else {
        theme.text_secondary
    };
    c.text_weighted(
        &right_note,
        Rect::new(ix + iw - note_w, y + 16.0, note_w, 18.0),
        10.5,
        600,
        Align::Right,
        note_color,
    );

    let ratio = if s.quota_bytes > 0 {
        if s.used_pct > 0.0 {
            (s.used_pct / 100.0) as f32
        } else {
            (s.used_bytes.max(0) as f64 / s.quota_bytes as f64) as f32
        }
    } else {
        0.0
    };
    c.progress_bar(
        Rect::new(ix, y + 44.0, iw, 8.0),
        ratio,
        bar_color,
        theme.track_bg,
    );

    let mut sub_parts = Vec::with_capacity(3);
    if s.quota_bytes > 0 {
        sub_parts.push(format!(
            "已用 {} / {}",
            fmt_bytes(s.used_bytes, true),
            fmt_bytes(s.quota_bytes, true)
        ));
    }
    if s.daily_avg > 0 {
        sub_parts.push(format!("日均 {}", fmt_bytes(s.daily_avg, true)));
    }
    let reset = format_reset_label(&s.next_reset);
    if !reset.is_empty() {
        sub_parts.push(reset);
    }
    let sub_line = if sub_parts.is_empty() {
        "正在统计周期流量…".to_string()
    } else {
        sub_parts.join(" · ")
    };
    c.text(
        &sub_line,
        Rect::new(ix, y + 59.0, iw, 16.0),
        10.5,
        false,
        Align::Left,
        theme.text_secondary,
    );

    y + h
}

fn draw_dual_live_cards(
    c: &Canvas<'_>,
    x: f32,
    y: f32,
    w: f32,
    state: &AppState,
    theme: &Theme,
) -> f32 {
    let h = 62.0;
    let half_w = (w - GAP) * 0.5;
    let left_rect = Rect::new(x, y, half_w, h);
    let right_rect = Rect::new(x + half_w + GAP, y, half_w, h);

    c.card(left_rect, CARD_RAD, theme);
    c.card(right_rect, CARD_RAD, theme);

    // Left card: CPE today + live speeds
    let lx = left_rect.x + 11.0;
    let lw = half_w - 22.0;
    c.text(
        "CPE 今日",
        Rect::new(lx, y + 10.0, lw * 0.5, 16.0),
        10.5,
        false,
        Align::Left,
        theme.text_secondary,
    );
    let (today_txt, speed_txt) = if let Some(ref s) = state.summary {
        (
            fmt_bytes(s.today_bytes, true),
            format!(
                "↓{}  ↑{}",
                fmt_speed(s.speed_rx, true),
                fmt_speed(s.speed_tx, true)
            ),
        )
    } else {
        ("—".to_string(), "↓—  ↑—".to_string())
    };
    c.text_mono(
        &today_txt,
        Rect::new(lx + lw * 0.42, y + 9.0, lw * 0.58, 18.0),
        13.5,
        true,
        Align::Right,
        theme.text_primary,
    );
    c.text_mono(
        &speed_txt,
        Rect::new(lx, y + 34.0, lw, 18.0),
        11.0,
        false,
        Align::Left,
        theme.accent,
    );

    // Right card: router online hosts + conns/temp/cpu (single line, no wrap)
    let rx = right_rect.x + 11.0;
    let rw = half_w - 22.0;
    if let Some(ref m) = state.maofan {
        c.text(
            "路由主机",
            Rect::new(rx, y + 10.0, 52.0, 16.0),
            10.5,
            false,
            Align::Left,
            theme.text_secondary,
        );
        let online_txt = format!("{} 台在线", m.online);
        c.text_weighted(
            &online_txt,
            Rect::new(rx + 48.0, y + 9.5, rw - 48.0, 17.0),
            11.5,
            600,
            Align::Right,
            theme.green,
        );
        let temp_str = if m.temp > 0.0 {
            format!("{:.0}°", m.temp)
        } else {
            "—".to_string()
        };
        let cpu_str = format!("{:.0}%", m.cpu.max(0.0));
        let metrics = format!("{} 连接 · {} · {}", m.conns, temp_str, cpu_str);
        c.text_mono(
            &metrics,
            Rect::new(rx, y + 34.0, rw, 18.0),
            10.5,
            false,
            Align::Left,
            theme.text_secondary,
        );
    } else {
        c.text(
            "路由主机",
            Rect::new(rx, y + 10.0, rw, 16.0),
            10.5,
            false,
            Align::Left,
            theme.text_secondary,
        );
        let status = if state.maofan_busy {
            "采集中…"
        } else if !state.maofan_err.is_empty() {
            "暂不可用"
        } else {
            "待打开刷新"
        };
        c.text(
            status,
            Rect::new(rx, y + 34.0, rw, 18.0),
            11.0,
            false,
            Align::Left,
            theme.text_muted,
        );
    }

    y + h
}

fn draw_7day_chart_card(
    c: &Canvas<'_>,
    x: f32,
    y: f32,
    w: f32,
    state: &AppState,
    theme: &Theme,
) -> f32 {
    let h = 132.0;
    let rect = Rect::new(x, y, w, h);
    c.card(rect, CARD_RAD, theme);

    let ix = x + CARD_PAD;
    let iw = w - CARD_PAD * 2.0;

    let raw_daily = state
        .maofan
        .as_ref()
        .map(|m| m.daily_totals())
        .unwrap_or_default();
    let slice_start = raw_daily.len().saturating_sub(7);
    let points = &raw_daily[slice_start..];
    let total_week: i64 = points.iter().map(|(_, v)| *v).sum();

    c.text_weighted(
        "近 7 天全网流量",
        Rect::new(ix, y + 9.0, iw * 0.65, 17.0),
        11.5,
        600,
        Align::Left,
        theme.text_primary,
    );
    let right_txt = if !points.is_empty() {
        format!("合计 {}", fmt_bytes(total_week, true))
    } else if state.maofan_busy {
        "采集中…".to_string()
    } else {
        "暂无数据".to_string()
    };
    c.text(
        &right_txt,
        Rect::new(ix + iw * 0.55, y + 9.5, iw * 0.45, 16.0),
        10.5,
        false,
        Align::Right,
        theme.text_secondary,
    );

    let chart_rect = Rect::new(ix, y + 32.0, iw, h - 42.0);
    if points.is_empty() {
        let msg = if !state.maofan_err.is_empty() {
            trim_chars(&state.maofan_err, 42)
        } else if state.maofan_busy {
            "正在从路由器拉取近 7 天统计…".to_string()
        } else {
            "点击「立即刷新」获取近 7 天流量".to_string()
        };
        c.text(
            &msg,
            chart_rect,
            10.5,
            false,
            Align::Center,
            theme.text_muted,
        );
    } else {
        let labels_buf: Vec<String> = points.iter().map(|(_, v)| fmt_bytes(*v, true)).collect();
        let last_idx = points.len().saturating_sub(1);
        let older_color = with_alpha(theme.accent, if theme.dark { 0.46 } else { 0.36 });
        let bars: Vec<BarItem<'_>> = points
            .iter()
            .zip(labels_buf.iter())
            .enumerate()
            .map(|(i, ((day, val), vlabel))| BarItem {
                label: day.as_str(),
                value: (*val).max(0) as f64,
                value_label: vlabel.as_str(),
                color: if i == last_idx {
                    theme.accent
                } else {
                    older_color
                },
            })
            .collect();
        c.bar_chart(chart_rect, &bars, theme);
    }

    y + h
}

fn draw_hosts_tab(
    frame: &mut PopupFrame<'_>,
    x: f32,
    mut y: f32,
    w: f32,
    state: &AppState,
    theme: &Theme,
) -> f32 {
    let c = frame.canvas;

    // Inline range segmented toggle + summary stats
    let toggle_w = 138.0;
    let toggle_rect = Rect::new(x, y, toggle_w, 26.0);
    let active_idx = match state.host_range {
        HostRange::Today => 0,
        HostRange::Week => 1,
    };
    let hover_idx = match frame.hover_action {
        Some(ACT_HOST_RANGE_TODAY) => Some(0),
        Some(ACT_HOST_RANGE_WEEK) => Some(1),
        _ => None,
    };
    let segs = c.segmented_control(
        toggle_rect,
        &[HostRange::Today.label(), HostRange::Week.label()],
        active_idx,
        hover_idx,
        theme,
    );
    if segs.len() == 2 {
        frame.add_hit(segs[0], ACT_HOST_RANGE_TODAY);
        frame.add_hit(segs[1], ACT_HOST_RANGE_WEEK);
    }

    let summary_txt = if let Some(ref m) = state.maofan {
        format!(
            "{} 在线 · {} 离线 · 共 {}",
            m.online,
            m.offline,
            fmt_bytes(m.total_bytes(state.host_range), true)
        )
    } else if state.maofan_busy {
        "正在采集主机…".to_string()
    } else {
        "暂无主机快照".to_string()
    };
    c.text(
        &summary_txt,
        Rect::new(x + toggle_w + 8.0, y + 4.0, w - toggle_w - 8.0, 18.0),
        10.5,
        false,
        Align::Right,
        theme.text_secondary,
    );
    y += 26.0 + GAP;

    let hosts: Vec<&MaofanHost> = state
        .maofan
        .as_ref()
        .map(|m| m.active_hosts(state.host_range, MAX_HOST_ROWS))
        .unwrap_or_default();

    if hosts.is_empty() {
        let msg = if state.maofan_busy {
            "正在按需采集路由器主机流量…"
        } else if !state.maofan_err.is_empty() {
            &state.maofan_err
        } else {
            "当前时间范围内暂无活跃流量记录"
        };
        y = draw_empty_card(c, x, y, w, msg, theme);
    } else {
        for (idx, host) in hosts.iter().enumerate() {
            if idx > 0 {
                y += 6.0;
            }
            let action = ACT_HOST_ROW_BASE + idx as ActionId;
            y = draw_host_row(frame, x, y, w, host, state.host_range, action, theme);
        }
    }

    y += 10.0;
    y = draw_button_row(
        frame,
        x,
        y,
        w,
        &[
            (ACT_REFRESH, 0xE72C, "刷新主机", false),
            (ACT_OPEN_ROUTER, 0xE968, "打开路由器后台", true),
        ],
        theme,
    );
    y
}

#[allow(clippy::too_many_arguments)]
fn draw_host_row(
    frame: &mut PopupFrame<'_>,
    x: f32,
    y: f32,
    w: f32,
    host: &MaofanHost,
    range: HostRange,
    action: ActionId,
    theme: &Theme,
) -> f32 {
    let h = 50.0;
    let rect = Rect::new(x, y, w, h);
    let hovered = frame.is_hovered(action);
    let c = frame.canvas;

    c.card_colored(
        rect,
        9.0,
        if hovered {
            theme.card_hover
        } else {
            theme.card_bg
        },
        if hovered {
            with_alpha(theme.accent, 0.34)
        } else {
            theme.card_border
        },
    );

    // Online/offline dot + icon chip
    let dot_color = if host.online {
        theme.green
    } else {
        theme.text_muted
    };
    c.fill_circle(x + 12.0, y + h * 0.5, 3.0, dot_color);

    let icon_rect = Rect::new(x + 21.0, y + (h - 28.0) * 0.5, 28.0, 28.0);
    c.fill_round_rect(icon_rect, 7.0, theme.track_bg);
    c.glyph(
        host_icon_glyph(&host.icon),
        icon_rect,
        13.5,
        if host.online {
            theme.text_primary
        } else {
            theme.text_muted
        },
    );

    // Right bold total traffic + aligned ↓/↑ breakdown (no truncation)
    let total_bytes = match range {
        HostRange::Today => host.today_bytes(),
        HostRange::Week => host.week_bytes(),
    };
    let total_str = fmt_bytes(total_bytes, true);
    let rx_tx_str = format!(
        "↓{} ↑{}",
        fmt_bytes(host.rx_for(range), true),
        fmt_bytes(host.tx_for(range), true)
    );
    let val_w = 104.0;
    c.text_mono(
        &total_str,
        Rect::new(x + w - 12.0 - val_w, y + 8.0, val_w, 19.0),
        13.0,
        true,
        Align::Right,
        theme.text_primary,
    );
    c.text_mono(
        &rx_tx_str,
        Rect::new(x + w - 12.0 - val_w, y + 28.0, val_w, 15.0),
        9.2,
        false,
        Align::Right,
        theme.text_secondary,
    );

    let tx = x + 57.0;
    let tw = (x + w - 12.0 - val_w - tx - 6.0).max(80.0);

    let display_name = if !host.name.trim().is_empty() {
        host.name.trim()
    } else if !host.ip.trim().is_empty() {
        host.ip.trim()
    } else {
        "局域网设备"
    };
    c.text_weighted(
        display_name,
        Rect::new(tx, y + 8.0, tw, 18.0),
        12.0,
        600,
        Align::Left,
        if host.online {
            theme.text_primary
        } else {
            theme.text_secondary
        },
    );

    let mut parts = Vec::with_capacity(3);
    if !host.ip.trim().is_empty() {
        parts.push(host.ip.trim().to_string());
    }
    if !host.access.trim().is_empty() {
        parts.push(short_access(&host.access));
    }
    if host.online && host.conns > 0 {
        parts.push(format!("{}连接", host.conns));
    }
    c.text(
        &parts.join(" · "),
        Rect::new(tx, y + 27.5, tw, 15.0),
        9.6,
        false,
        Align::Left,
        theme.text_secondary,
    );

    frame.add_hit(rect, action);
    y + h
}

/// Returns filtered SMS records (max 6) matching the current [`SmsFilter`].
pub fn filtered_sms_records(state: &AppState) -> Vec<&SmsRecord> {
    let mut items: Vec<&SmsRecord> = state
        .sms_items
        .iter()
        .filter(|m| match state.sms_filter {
            SmsFilter::Otp => m.has_otp(),
            SmsFilter::All => true,
        })
        .collect();
    items.sort_by(|a, b| {
        b.received_at
            .cmp(&a.received_at)
            .then_with(|| b.id.cmp(&a.id))
    });
    items.truncate(MAX_SMS_ROWS);
    items
}

fn draw_sms_tab(
    frame: &mut PopupFrame<'_>,
    x: f32,
    mut y: f32,
    w: f32,
    state: &AppState,
    now_sec: i64,
    theme: &Theme,
) -> f32 {
    let c = frame.canvas;

    let toggle_w = 138.0;
    let toggle_rect = Rect::new(x, y, toggle_w, 26.0);
    let active_idx = match state.sms_filter {
        SmsFilter::Otp => 0,
        SmsFilter::All => 1,
    };
    let hover_idx = match frame.hover_action {
        Some(ACT_SMS_FILTER_OTP) => Some(0),
        Some(ACT_SMS_FILTER_ALL) => Some(1),
        _ => None,
    };
    let segs = c.segmented_control(
        toggle_rect,
        &["仅验证码", "全部短信"],
        active_idx,
        hover_idx,
        theme,
    );
    if segs.len() == 2 {
        frame.add_hit(segs[0], ACT_SMS_FILTER_OTP);
        frame.add_hit(segs[1], ACT_SMS_FILTER_ALL);
    }

    let records = filtered_sms_records(state);
    let right_summary = if let Some(ref s) = state.summary {
        match state.sms_filter {
            SmsFilter::Otp => format!("今日验证码 {} · 共 {} 条", s.sms_today_otp, s.sms_otp_count),
            SmsFilter::All => format!("总计 {} 条短信", s.sms_total),
        }
    } else if state.sms_busy {
        "正在同步短信…".to_string()
    } else {
        format!("当前 {} 条", records.len())
    };
    c.text(
        &right_summary,
        Rect::new(x + toggle_w + 8.0, y + 4.0, w - toggle_w - 8.0, 18.0),
        10.5,
        false,
        Align::Right,
        theme.text_secondary,
    );
    y += 26.0 + GAP;

    if records.is_empty() {
        let msg = if state.sms_busy {
            "正在按需拉取 CPE 短信…"
        } else if !state.sms_err.is_empty() {
            &state.sms_err
        } else {
            match state.sms_filter {
                SmsFilter::Otp => "暂无验证码短信",
                SmsFilter::All => "暂无短信记录",
            }
        };
        y = draw_empty_card(c, x, y, w, msg, theme);
    } else {
        let copied_tag = state.active_copied_tag(now_sec);
        for (idx, sms) in records.iter().enumerate() {
            if idx > 0 {
                y += 6.0;
            }
            let action = ACT_SMS_ROW_BASE + idx as ActionId;
            let expected_tag = format!("sms-{}", sms.id);
            let is_copied = copied_tag == Some(expected_tag.as_str());
            y = draw_sms_row(frame, x, y, w, sms, is_copied, action, theme);
        }
    }

    y += 10.0;
    y = draw_button_row(
        frame,
        x,
        y,
        w,
        &[
            (ACT_REFRESH, 0xE72C, "刷新短信", false),
            (ACT_OPEN_CPE, 0xE8A7, "打开 CPE 面板", true),
        ],
        theme,
    );
    y
}

#[allow(clippy::too_many_arguments)]
fn draw_sms_row(
    frame: &mut PopupFrame<'_>,
    x: f32,
    y: f32,
    w: f32,
    sms: &SmsRecord,
    copied: bool,
    action: ActionId,
    theme: &Theme,
) -> f32 {
    let has_otp = sms.has_otp();
    let h = if has_otp { 64.0 } else { 52.0 };
    let rect = Rect::new(x, y, w, h);
    let hovered = frame.is_hovered(action);
    let c = frame.canvas;

    let bg = if copied {
        with_alpha(theme.green, if theme.dark { 0.16 } else { 0.11 })
    } else if hovered && has_otp {
        theme.card_hover
    } else {
        theme.card_bg
    };
    let border = if copied {
        with_alpha(theme.green, 0.48)
    } else if hovered && has_otp {
        with_alpha(theme.accent, 0.36)
    } else {
        theme.card_border
    };
    c.card_colored(rect, 9.0, bg, border);

    let sender = sms.display_sender();
    let st = short_time(&sms.sms_time);

    if has_otp {
        let code = sms.otp_code.trim();
        let (pill_label, pill_w, pill_bg, pill_fg) = if copied {
            (
                "✓ 已复制",
                64.0,
                with_alpha(theme.green, if theme.dark { 0.25 } else { 0.16 }),
                theme.green,
            )
        } else {
            (
                "复制",
                46.0,
                if hovered {
                    theme.accent_soft
                } else {
                    theme.track_bg
                },
                if hovered {
                    theme.accent
                } else {
                    theme.text_secondary
                },
            )
        };
        let pill_rect = Rect::new(x + w - 11.0 - pill_w, y + 10.0, pill_w, 22.0);
        c.badge(pill_label, pill_rect, pill_bg, pill_fg, 10.0);

        let code_color = if copied { theme.green } else { theme.accent };
        c.text_mono(
            code,
            Rect::new(x + 12.0, y + 6.0, 104.0, 26.0),
            18.0,
            true,
            Align::Left,
            code_color,
        );

        let meta = if st.is_empty() {
            sender.to_string()
        } else {
            format!("{sender} · {st}")
        };
        let meta_x = x + 112.0;
        let meta_w = (pill_rect.x - meta_x - 6.0).max(50.0);
        c.text(
            &meta,
            Rect::new(meta_x, y + 12.0, meta_w, 16.0),
            10.0,
            false,
            Align::Left,
            theme.text_secondary,
        );

        c.text(
            &trim_chars(&sms.content, 44),
            Rect::new(x + 12.0, y + 36.0, w - 24.0, 18.0),
            10.5,
            false,
            Align::Left,
            theme.text_secondary,
        );
        frame.add_hit(rect, action);
    } else {
        c.glyph(0xE715, Rect::new(x + 10.0, y + 9.0, 16.0, 16.0), 12.0, theme.text_muted);
        c.text_weighted(
            sender,
            Rect::new(x + 30.0, y + 8.0, w - 120.0, 16.0),
            11.0,
            600,
            Align::Left,
            theme.text_primary,
        );
        if !st.is_empty() {
            c.text(
                &st,
                Rect::new(x + w - 92.0, y + 8.5, 80.0, 15.0),
                10.0,
                false,
                Align::Right,
                theme.text_muted,
            );
        }
        c.text(
            &trim_chars(&sms.content, 44),
            Rect::new(x + 12.0, y + 28.0, w - 24.0, 16.0),
            10.5,
            false,
            Align::Left,
            theme.text_secondary,
        );
    }

    y + h
}

fn draw_empty_card(c: &Canvas<'_>, x: f32, y: f32, w: f32, msg: &str, theme: &Theme) -> f32 {
    let h = 72.0;
    let rect = Rect::new(x, y, w, h);
    c.card(rect, CARD_RAD, theme);
    c.text(
        &trim_chars(msg, 46),
        rect.inset(12.0),
        11.0,
        false,
        Align::Center,
        theme.text_muted,
    );
    y + h
}

fn draw_button_row(
    frame: &mut PopupFrame<'_>,
    x: f32,
    y: f32,
    w: f32,
    buttons: &[(ActionId, u32, &str, bool)],
    theme: &Theme,
) -> f32 {
    let n = buttons.len();
    if n == 0 {
        return y;
    }
    let h = 32.0;
    let gap = 7.0;
    let btn_w = (w - gap * (n as f32 - 1.0)) / n as f32;
    let c = frame.canvas;

    for (i, &(action, glyph, label, is_primary)) in buttons.iter().enumerate() {
        let bx = x + i as f32 * (btn_w + gap);
        let rect = Rect::new(bx, y, btn_w, h);
        let hovered = frame.is_hovered(action);

        let (bg, border, fg) = if is_primary {
            let alpha = if hovered {
                if theme.dark { 0.30 } else { 0.21 }
            } else if theme.dark {
                0.20
            } else {
                0.13
            };
            (
                with_alpha(theme.accent, alpha),
                with_alpha(theme.accent, if hovered { 0.55 } else { 0.32 }),
                theme.accent,
            )
        } else if hovered {
            (theme.card_hover, with_alpha(theme.accent, 0.28), theme.text_primary)
        } else {
            (theme.card_bg, theme.card_border, theme.text_primary)
        };

        c.card_colored(rect, BTN_RAD, bg, border);
        let text_w = c.measure_text_width(label, 11.2, is_primary);
        let content_w = 15.0 + 4.0 + text_w;
        let start_x = bx + (btn_w - content_w).max(6.0) * 0.5;
        c.glyph(glyph, Rect::new(start_x, y, 15.0, h), 12.0, fg);
        c.text_weighted(
            label,
            Rect::new(start_x + 19.0, y, (btn_w - (start_x - bx) - 21.0).max(20.0), h),
            11.2,
            if is_primary { 600 } else { 500 },
            Align::Left,
            fg,
        );
        frame.add_hit(rect, action);
    }

    y + h
}

/// Converts reset date strings like `"01-01"` or `"2027-01-01"` into `"1月1日重置"`.
fn format_reset_label(raw: &str) -> String {
    let t = raw.trim();
    if t.is_empty() {
        return String::new();
    }
    if t.contains('月') {
        return if t.ends_with("重置") {
            t.to_string()
        } else {
            format!("{t}重置")
        };
    }
    let date_part = t.split(' ').next().unwrap_or(t);
    let parts: Vec<&str> = date_part.split(|ch| ch == '-' || ch == '/').collect();
    if parts.len() == 2 {
        if let (Ok(m), Ok(d)) = (parts[0].parse::<u32>(), parts[1].parse::<u32>()) {
            return format!("{m}月{d}日重置");
        }
    } else if parts.len() == 3 {
        if let (Ok(m), Ok(d)) = (parts[1].parse::<u32>(), parts[2].parse::<u32>()) {
            return format!("{m}月{d}日重置");
        }
    }
    format!("{t}重置")
}
