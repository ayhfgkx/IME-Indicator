//! 文本 caret 交互预览：顶部语言切换、彩点预览与相对拖拽偏移

use std::collections::HashMap;

use cpui::{Color, CursorIcon, Font, Painter, Rect, Response, Sizing, Ui};

use crate::config::{format_f32, Config, OFFSET_RANGE};

use super::components::pointer_on_hover;
use super::locale::{preset_lang_name, GuiStrings};
use super::theme::argb_to_cpui;

/// 固定顺序的核心状态语言键
pub const CORE_LANGS: &[&str] = &["caps", "en", "zh", "ja", "ko"];

const STAGE_HEIGHT: f32 = 136.0;
const PREVIEW_SCALE: f32 = 2.0;
const DRAG_STEP: f32 = 0.5;
const DISABLED_ALPHA: f32 = 0.35;

/// 舞台本帧拖拽修改结果
#[derive(Debug, Clone, Copy, Default)]
pub struct StageDrag {
    pub caret: bool,
}

#[derive(Debug, Clone, Copy, Default)]
enum DragSession {
    #[default]
    Idle,
    /// 在禁用的预览区按下后锁定本次手势，避免拖动期间误改偏移
    Blocked,
    Active {
        last_pos: (f32, f32),
        acc_x: f32,
        acc_y: f32,
    },
}

struct CaretPreview<'a> {
    title: &'a str,
    enabled: bool,
    offset: (f32, f32),
    size: f32,
    active_color: Option<Color>,
    popup_offset: (i32, i32),
    popup_label: &'a str,
}

/// 汇总实际存在的状态键（colors ∪ 缓存，含已暂时停用但仍在缓存中的键）：
/// 核心五键按固定顺序在前，其余键排序在后；被移除的键不再凭空补回
pub fn collect_lang_keys(
    colors: &HashMap<String, u32>,
    color_cache: &HashMap<String, u32>,
) -> Vec<String> {
    let mut keys: Vec<String> = CORE_LANGS
        .iter()
        .copied()
        .filter(|k| colors.contains_key(*k) || color_cache.contains_key(*k))
        .map(|s| s.to_string())
        .collect();
    let mut extras: Vec<String> = colors
        .keys()
        .chain(color_cache.keys())
        .filter(|k| !CORE_LANGS.contains(&k.as_str()))
        .cloned()
        .collect();
    extras.sort();
    extras.dedup();
    keys.extend(extras);
    keys
}

/// 渲染双路实时交互舞台（状态胶囊栏 + 左右独立裁切的可拖拽预览画布）
pub fn render(
    ui: &mut Ui<'_>,
    draft: &mut Config,
    color_cache: &HashMap<String, u32>,
    preview_lang: &mut String,
    strings: &GuiStrings,
) -> StageDrag {
    let lang_keys = collect_lang_keys(&draft.colors, color_cache);
    if !lang_keys.iter().any(|k| k == preview_lang) {
        // 全部移除后列表为空、预览胶囊栏消失，属既有边界语义
        if let Some(first) = lang_keys.first() {
            *preview_lang = first.clone();
        }
    }

    render_lang_capsules(ui, draft, preview_lang, &lang_keys, strings);

    let active_color = draft.colors.get(preview_lang.as_str()).copied().map(argb_to_cpui);
    let popup_label = match preview_lang.as_str() {
        "caps" => "A",
        "zh" => "中",
        "en" => "英",
        "ja" => "日",
        "ko" => "한",
        other => other,
    };
    let caret_cfg = draft.caret.clone();
    let t = ui.theme();
    let stage_bg = t.muted.mix(t.surface, 0.45);

    let caret_resp = ui
        .row()
        .w_fill()
        .p(1)
        .bg(stage_bg)
        .bordered()
        .rounded_lg()
        .overflow_hidden()
        .children(|ui| {
            ui.column()
                .w_fill()
                .h(STAGE_HEIGHT)
                .overflow_hidden()
                .children(|ui| {
                    ui.canvas(Sizing::FILL, STAGE_HEIGHT).paint(|p| {
                        let view = CaretPreview {
                            title: strings.card_caret,
                            enabled: caret_cfg.enable,
                            offset: (caret_cfg.offset_x, caret_cfg.offset_y),
                            size: caret_cfg.size,
                            active_color,
                            popup_offset: (draft.text_popup.offset_x, draft.text_popup.offset_y),
                            popup_label,
                        };
                        paint_caret_preview(p, &view, paint_caret_subject);
                    })
                })
        });

    StageDrag {
        caret: handle_caret_drag(
            ui,
            &caret_resp,
            draft.caret.enable,
            &mut draft.caret.offset_x,
            &mut draft.caret.offset_y,
            "stage_drag_caret",
        ),
    }
}

fn render_lang_capsules(
    ui: &mut Ui<'_>,
    draft: &Config,
    preview_lang: &mut String,
    lang_keys: &[String],
    strings: &GuiStrings,
) {
    let t = ui.theme();
    ui.flow().w_fill().gap(6).children(|ui| {
        for code in lang_keys {
            ui.key(code.as_str(), |ui| {
                let selected = *preview_lang == *code;
                let dot_color = draft.colors.get(code.as_str()).copied().map(argb_to_cpui);
                let bg = if selected {
                    t.accent.alpha(0.14)
                } else {
                    t.surface
                };
                let border_color = if selected { t.accent } else { t.border };
                let hover_bg = if selected { bg } else { t.muted };

                let row = ui
                    .row()
                    .px(10)
                    .py(4)
                    .gap(6)
                    .bg(bg)
                    .border(1, border_color)
                    .rounded_full()
                    .hover(|s| s.bg(hover_bg));
                let (_, resp) = row.children_with_response(|ui| {
                    let dot = ui.column().w(10).h(10).rounded(5);
                    if let Some(c) = dot_color {
                        dot.bg(c);
                    } else {
                        dot.border(1.5, t.border_strong);
                    }
                    let label = ui.text(code).text_sm();
                    if selected {
                        label.font_semibold().text_color(t.accent);
                    }
                });
                if let Some(name) = preset_lang_name(strings, code) {
                    ui.tooltip(&resp, name);
                }
                pointer_on_hover(ui, &resp);
                if resp.clicked() {
                    *preview_lang = code.clone();
                }
            });
        }
    });
}

fn paint_caret_preview(
    p: &mut Painter<'_>,
    view: &CaretPreview<'_>,
    draw_subject: fn(&mut Painter<'_>, Rect, f32) -> (f32, f32),
) {
    let (w, h) = p.size();
    if w <= 0.0 || h <= 0.0 {
        return;
    }

    let t = *p.theme();
    let area = Rect::new(0.0, 0.0, w, h);

    let fade = if view.enabled { 1.0 } else { DISABLED_ALPHA };
    let label_color = t.muted_foreground.alpha(t.muted_foreground.a * fade);
    p.text(Font::ui(11.0), (12.0, 10.0), view.title, label_color);

    let (ax, ay) = draw_subject(p, area, fade);
    let cx = ax + view.offset.0 * PREVIEW_SCALE;
    let cy = ay + view.offset.1 * PREVIEW_SCALE;
    paint_indicator_dot(p, (cx, cy), view.size, view.active_color, fade);
    let popup = Rect::new(
        cx + view.popup_offset.0 as f32,
        cy + view.popup_offset.1 as f32,
        36.0,
        28.0,
    );
    p.rounded(popup, 8.0, Color::hex(0x252A31).alpha(fade));
    let popup_font = Font::ui(14.0);
    let popup_width = p.measure(popup_font, view.popup_label);
    let popup_color = if view.popup_label == "A" {
        Color::hex(0xF2B84B)
    } else {
        Color::hex(0xFAF8F7)
    };
    p.text(
        popup_font,
        (
            popup.x + (popup.w - popup_width) * 0.5,
            popup.y + (popup.h - 14.0) * 0.5 - 1.0,
        ),
        view.popup_label,
        popup_color.alpha(fade),
    );

    paint_offset_badge(p, view.offset, w - 12.0, h - 22.0, label_color);
}

fn paint_caret_subject(p: &mut Painter<'_>, area: Rect, fade: f32) -> (f32, f32) {
    let t = *p.theme();

    // 模拟编辑器输入框：先绘外框圆角矩形再内缩绘底色，呈现清晰 1px 描边
    let bar_w = (area.w - 44.0).clamp(112.0, 224.0);
    let bar_h = 44.0;
    let bar_x = (area.w - bar_w) * 0.5;
    let bar_y = (area.h - bar_h) * 0.5 - 2.0;
    let editor_bg = if t.is_dark() {
        Color::hex(0x141417)
    } else {
        Color::hex(0xfafafa)
    };
    p.rounded(
        Rect::new(bar_x, bar_y, bar_w, bar_h),
        7.0,
        t.border.alpha(t.border.a * fade),
    );
    p.rounded(
        Rect::new(bar_x + 1.0, bar_y + 1.0, bar_w - 2.0, bar_h - 2.0),
        6.0,
        editor_bg.alpha(fade),
    );

    // 模拟文字骨架条与 2x 放大插入符（24px 高 = 12px * 2）
    let skeleton = t.muted_foreground.alpha(0.18 * fade);
    let caret_x = (bar_x + bar_w * 0.52).round();
    let caret_top = bar_y + 10.0;
    let caret_bot = caret_top + 24.0;
    let left_len = (caret_x - (bar_x + 14.0) - 8.0).max(18.0);
    p.rounded(Rect::new(bar_x + 14.0, bar_y + 18.0, left_len, 8.0), 4.0, skeleton);
    let right_x = caret_x + 8.0;
    let right_len = (bar_x + bar_w - 14.0 - right_x).max(16.0);
    p.rounded(Rect::new(right_x, bar_y + 18.0, right_len, 8.0), 4.0, skeleton);

    p.line((caret_x, caret_top), (caret_x, caret_bot), 2.0, t.accent.alpha(fade));

    // 与 overlay.rs 对齐：锚点在插入符底端
    (caret_x, caret_bot)
}

fn paint_indicator_dot(
    p: &mut Painter<'_>,
    center: (f32, f32),
    size: f32,
    active_color: Option<Color>,
    fade: f32,
) {
    let radius = size.max(1.0);
    if let Some(c) = active_color {
        let col = c.alpha(c.a * fade);
        p.rounded(
            Rect::new(center.0 - radius, center.1 - radius, radius * 2.0, radius * 2.0),
            radius,
            col,
        );
    } else {
        let ring = p.theme().muted_foreground.alpha(0.5 * fade);
        p.circle(center, radius.max(3.0), 1.5, ring);
    }
}

fn paint_offset_badge(
    p: &mut Painter<'_>,
    offset: (f32, f32),
    right_edge: f32,
    top_y: f32,
    color: Color,
) {
    let text = format!("({}, {})", format_f32(offset.0), format_f32(offset.1));
    let font = Font::mono(11.0);
    let tw = p.measure(font, &text);
    p.text(font, (right_edge - tw, top_y), &text, color);
}

fn handle_caret_drag(
    ui: &mut Ui<'_>,
    resp: &Response,
    enabled: bool,
    offset_x: &mut f32,
    offset_y: &mut f32,
    local_key: &str,
) -> bool {
    if enabled {
        ui.grab(resp);
    }
    let pointer = ui.pointer();

    let (active, step) = ui.local_mut(local_key, DragSession::default, |session| {
        if !resp.pressed() {
            *session = DragSession::Idle;
            return (false, (0.0, 0.0));
        }
        match session {
            DragSession::Idle => {
                if let Some(ptr) = pointer.filter(|_| enabled) {
                    *session = DragSession::Active {
                        last_pos: ptr,
                        acc_x: 0.0,
                        acc_y: 0.0,
                    };
                    (true, (0.0, 0.0))
                } else {
                    *session = DragSession::Blocked;
                    (false, (0.0, 0.0))
                }
            }
            DragSession::Blocked => (false, (0.0, 0.0)),
            DragSession::Active {
                last_pos,
                acc_x,
                acc_y,
            } => {
                let Some(ptr) = pointer else {
                    return (true, (0.0, 0.0));
                };
                *acc_x += (ptr.0 - last_pos.0) / PREVIEW_SCALE;
                *acc_y += (ptr.1 - last_pos.1) / PREVIEW_SCALE;
                *last_pos = ptr;

                let sx = (*acc_x / DRAG_STEP).trunc() * DRAG_STEP;
                let sy = (*acc_y / DRAG_STEP).trunc() * DRAG_STEP;
                *acc_x -= sx;
                *acc_y -= sy;
                (true, (sx, sy))
            }
        }
    });

    if active {
        ui.set_cursor(CursorIcon::Grabbing);
        return apply_offset_step(offset_x, offset_y, step);
    }
    if enabled && resp.hovered() {
        ui.set_cursor(CursorIcon::Grab);
    }
    false
}

fn apply_offset_step(offset_x: &mut f32, offset_y: &mut f32, step: (f32, f32)) -> bool {
    if step.0 == 0.0 && step.1 == 0.0 {
        return false;
    }
    let (min_off, max_off) = (*OFFSET_RANGE.start(), *OFFSET_RANGE.end());
    let advance = |cur: f32, delta: f32| -> f32 {
        if delta == 0.0 {
            return cur;
        }
        let next = ((cur + delta) * 2.0).round() * 0.5;
        let clamped = next.clamp(min_off, max_off);
        if clamped == 0.0 { 0.0 } else { clamped }
    };
    let next_x = advance(*offset_x, step.0);
    let next_y = advance(*offset_y, step.1);
    let changed = (next_x - *offset_x).abs() > 1e-4 || (next_y - *offset_y).abs() > 1e-4;
    *offset_x = next_x;
    *offset_y = next_y;
    changed
}
