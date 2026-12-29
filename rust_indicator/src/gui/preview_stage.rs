//! 文本 caret 交互预览：顶部语言切换、彩点预览与相对拖拽偏移

use std::collections::HashMap;

use cpui::{Color, CursorIcon, Font, Painter, Rect, Response, Sizing, Ui};

use crate::config::{format_f32, Config, OFFSET_RANGE};
use crate::popup_visual;

use super::components::pointer_on_hover;
use super::locale::{preset_lang_name, GuiStrings};
use super::theme::argb_to_cpui;

/// 固定顺序的核心状态语言键
pub const CORE_LANGS: &[&str] = &["caps", "en", "zh", "ja", "ko"];

const STAGE_HEIGHT: f32 = 136.0;
const PREVIEW_SCALE: f32 = 2.0;
const DRAG_STEP: f32 = 0.5;
const DISABLED_ALPHA: f32 = 0.35;
const DRAG_THRESHOLD: f32 = 4.0;
const CARET_HIT_RADIUS: f32 = 16.0;
const POPUP_HIT_PADDING: f32 = 4.0;


/// 舞台本帧拖拽修改结果
#[derive(Debug, Clone, Copy, Default)]
pub struct StageDrag {
    pub caret: bool,
    pub popup: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum DragTarget {
    #[default]
    None,
    Caret,
    Popup,
    Blocked,
}

#[derive(Debug, Clone, Copy, Default)]
enum DragSession {
    #[default]
    Idle,
    Pending { target: DragTarget, start: (f32, f32) },
    Active { target: DragTarget, last_pos: (f32, f32), acc_x: f32, acc_y: f32 },
}

struct CaretPreview<'a> {
    title: &'a str,
    popup_title: &'a str,
    enabled: bool,
    offset: (f32, f32),
    size: f32,
    active_color: Option<Color>,
    active_argb: Option<u32>,
    popup_offset: (i32, i32),
    popup_label: &'a str,
    popup_enabled: bool,
    popup_font_size: u32,
    popup_padding: (u32, u32),
    popup_opacity: u32,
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

    let active_argb = draft.colors.get(preview_lang.as_str()).copied();
    let popup_offset = (draft.text_popup.offset_x, draft.text_popup.offset_y);
    let mut popup_size = (0.0, 0.0);
    let mut canvas_resp = None;
    ui.row()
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
                    canvas_resp = Some(ui.canvas(Sizing::FILL, STAGE_HEIGHT).paint(|p| {
                        let view = CaretPreview {
                            title: strings.card_caret,
                            popup_title: strings.card_text_popup,
                            enabled: caret_cfg.enable,
                            offset: (caret_cfg.offset_x, caret_cfg.offset_y),
                            size: caret_cfg.size,
                            active_color,
                            active_argb,
                            popup_offset,
                            popup_label,
                            popup_enabled: draft.text_popup.enable,
                            popup_font_size: draft.text_popup.font_size,
                            popup_padding: (draft.text_popup.padding_x, draft.text_popup.padding_y),
                            popup_opacity: draft.text_popup.opacity_percent,
                        };
                        popup_size = paint_caret_preview(p, &view, paint_caret_subject);
                    }));
                });
        });
    let canvas_resp = canvas_resp.expect("caret preview canvas response");

    let rect = canvas_resp.rect();
    let (ax, ay) = subject_anchor(rect.w, rect.h);
    let caret_center = (rect.x + ax + caret_cfg.offset_x * PREVIEW_SCALE, rect.y + ay + caret_cfg.offset_y * PREVIEW_SCALE);
    let popup_rect = Rect::new(rect.x + ax + draft.text_popup.offset_x as f32, rect.y + ay + draft.text_popup.offset_y as f32, popup_size.0, popup_size.1);
    let pointer = ui.pointer();
    let inside_stage = pointer.is_some_and(|pt| rect_contains(rect, pt, 0.0));
    let popup_hit = draft.text_popup.enable
        && draft.text_popup.opacity_percent > 0
        && inside_stage
        && pointer.is_some_and(|pt| rect_contains(popup_rect, pt, POPUP_HIT_PADDING));
    let caret_hit_radius = CARET_HIT_RADIUS.max(caret_cfg.size.max(1.0) + 8.0);
    let caret_hit = inside_stage && pointer.is_some_and(|pt| (pt.0 - caret_center.0).powi(2) + (pt.1 - caret_center.1).powi(2) <= caret_hit_radius.powi(2));
    let target = if popup_hit { DragTarget::Popup } else if caret_hit { DragTarget::Caret } else { DragTarget::None };
    let (drag_target, step) = handle_stage_drag(ui, &canvas_resp, target, caret_cfg.enable, pointer, "stage_drag_targets");

    StageDrag {
        caret: drag_target == DragTarget::Caret && apply_offset_step(&mut draft.caret.offset_x, &mut draft.caret.offset_y, step),
        popup: drag_target == DragTarget::Popup
            && apply_popup_offset_step(&mut draft.text_popup.offset_x, &mut draft.text_popup.offset_y, step),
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
) -> (f32, f32) {
    let (w, h) = p.size();
    if w <= 0.0 || h <= 0.0 {
        return (0.0, 0.0);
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
    let popup_font = Font::ui(view.popup_font_size as f32);
    let popup_text_width = p.measure(popup_font, view.popup_label);
    let popup_line_height = popup_visual::line_height(view.popup_font_size);
    let spec = popup_visual::visual_spec(popup_text_width, popup_line_height, view.popup_padding.0, view.popup_padding.1, view.popup_opacity);
    let popup = Rect::new(ax + view.popup_offset.0 as f32, ay + view.popup_offset.1 as f32, spec.width, spec.height);
    if view.popup_enabled {
        let popup_bg = argb_to_cpui(popup_visual::background(view.active_argb.unwrap_or(0)));
        p.rounded(popup, popup_visual::RADIUS.min(spec.width.min(spec.height) * 0.5), popup_bg.alpha(spec.opacity));
        let popup_color = if view.popup_label == "A" { Color::hex(popup_visual::CAPS_TEXT) } else { Color::hex(popup_visual::TEXT) };
        p.text(
            popup_font,
            (popup.x + (popup.w - popup_text_width) * 0.5, popup.y + (popup.h - popup_line_height) * 0.5),
            view.popup_label,
            popup_color.alpha(spec.opacity),
        );
    }

    paint_named_offset(p, view.title, view.offset, 12.0, h - 30.0, label_color);
    paint_named_offset(
        p,
        view.popup_title,
        (view.popup_offset.0 as f32, view.popup_offset.1 as f32),
        12.0,
        h - 16.0,
        label_color,
    );
    (spec.width, spec.height)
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

fn paint_named_offset(p: &mut Painter<'_>, name: &str, offset: (f32, f32), x: f32, y: f32, color: Color) {
    let text = format!("{name}  ({}, {})", format_f32(offset.0), format_f32(offset.1));
    p.text(Font::mono(11.0), (x, y), &text, color);
}

fn update_drag_session(
    session: &mut DragSession,
    pressed: bool,
    hovered_target: DragTarget,
    caret_enabled: bool,
    pointer: Option<(f32, f32)>,
) -> (DragTarget, (f32, f32)) {
    if !pressed {
        *session = DragSession::Idle;
        return (DragTarget::None, (0.0, 0.0));
    }

    match session {
        DragSession::Idle => {
            let target = match hovered_target {
                DragTarget::Caret if !caret_enabled => DragTarget::Blocked,
                target => target,
            };
            if let Some(start) = pointer {
                *session = DragSession::Pending { target, start };
            }
            (target, (0.0, 0.0))
        }
        DragSession::Pending { target, start } => {
            let Some(ptr) = pointer else {
                return (*target, (0.0, 0.0));
            };
            let active_target = *target;
            let dx = ptr.0 - start.0;
            let dy = ptr.1 - start.1;
            if dx * dx + dy * dy < DRAG_THRESHOLD * DRAG_THRESHOLD {
                return (active_target, (0.0, 0.0));
            }
            *session = DragSession::Active {
                target: active_target,
                last_pos: ptr,
                acc_x: 0.0,
                acc_y: 0.0,
            };
            let scale = if active_target == DragTarget::Popup {
                1.0
            } else {
                PREVIEW_SCALE
            };
            (active_target, (dx / scale, dy / scale))
        }
        DragSession::Active {
            target,
            last_pos,
            acc_x,
            acc_y,
        } => {
            let Some(ptr) = pointer else {
                return (*target, (0.0, 0.0));
            };
            let scale = if *target == DragTarget::Popup {
                1.0
            } else {
                PREVIEW_SCALE
            };
            *acc_x += (ptr.0 - last_pos.0) / scale;
            *acc_y += (ptr.1 - last_pos.1) / scale;
            *last_pos = ptr;
            let grid = if *target == DragTarget::Popup {
                1.0
            } else {
                DRAG_STEP
            };
            let sx = (*acc_x / grid).trunc() * grid;
            let sy = (*acc_y / grid).trunc() * grid;
            *acc_x -= sx;
            *acc_y -= sy;
            (*target, (sx, sy))
        }
    }
}

fn handle_stage_drag(
    ui: &mut Ui<'_>,
    resp: &Response,
    hovered_target: DragTarget,
    caret_enabled: bool,
    pointer: Option<(f32, f32)>,
    local_key: &str,
) -> (DragTarget, (f32, f32)) {
    let (target, step) = ui.local_mut(local_key, DragSession::default, |session| {
        update_drag_session(session, resp.pressed(), hovered_target, caret_enabled, pointer)
    });
    ui.grab(resp);
    if target == DragTarget::Caret || target == DragTarget::Popup {
        ui.set_cursor(if resp.pressed() { CursorIcon::Grabbing } else { CursorIcon::Grab });
    } else if hovered_target == DragTarget::Popup
        || (hovered_target == DragTarget::Caret && caret_enabled)
    {
        ui.set_cursor(CursorIcon::Grab);
    }
    (target, step)
}

fn rect_contains(rect: Rect, point: (f32, f32), padding: f32) -> bool {
    point.0 >= rect.x - padding && point.0 <= rect.x + rect.w + padding
        && point.1 >= rect.y - padding && point.1 <= rect.y + rect.h + padding
}

fn subject_anchor(width: f32, height: f32) -> (f32, f32) {
    let bar_w = (width - 44.0).clamp(112.0, 224.0);
    let bar_x = (width - bar_w) * 0.5;
    let bar_y = (height - 44.0) * 0.5 - 2.0;
    ((bar_x + bar_w * 0.52).round(), bar_y + 34.0)
}

fn apply_popup_offset_step(offset_x: &mut i32, offset_y: &mut i32, step: (f32, f32)) -> bool {
    if step.0 == 0.0 && step.1 == 0.0 {
        return false;
    }
    let advance = |current: i32, delta: f32| {
        (current as f32 + delta).clamp(-4096.0, 4096.0).round() as i32
    };
    let next_x = advance(*offset_x, step.0);
    let next_y = advance(*offset_y, step.1);
    let changed = next_x != *offset_x || next_y != *offset_y;
    *offset_x = next_x;
    *offset_y = next_y;
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn popup_drag_locks_target_and_does_not_double_apply_threshold_move() {
        let mut session = DragSession::Idle;
        let (target, step) = update_drag_session(
            &mut session,
            true,
            DragTarget::Popup,
            false,
            Some((10.0, 10.0)),
        );
        assert_eq!(target, DragTarget::Popup);
        assert_eq!(step, (0.0, 0.0));

        let (target, step) = update_drag_session(
            &mut session,
            true,
            DragTarget::Caret,
            false,
            Some((13.0, 10.0)),
        );
        assert_eq!(target, DragTarget::Popup);
        assert_eq!(step, (0.0, 0.0));

        let (target, step) = update_drag_session(
            &mut session,
            true,
            DragTarget::Caret,
            false,
            Some((14.0, 10.0)),
        );
        assert_eq!(target, DragTarget::Popup);
        assert_eq!(step, (4.0, 0.0));

        let (target, step) = update_drag_session(
            &mut session,
            true,
            DragTarget::Caret,
            false,
            Some((16.0, 10.0)),
        );
        assert_eq!(target, DragTarget::Popup);
        assert_eq!(step, (2.0, 0.0));

        let (target, _) = update_drag_session(&mut session, false, DragTarget::None, false, None);
        assert_eq!(target, DragTarget::None);
        assert!(matches!(session, DragSession::Idle));
    }

    #[test]
    fn disabled_caret_drag_stays_blocked_even_when_pointer_crosses_popup() {
        let mut session = DragSession::Idle;
        let (target, _) = update_drag_session(
            &mut session,
            true,
            DragTarget::Caret,
            false,
            Some((0.0, 0.0)),
        );
        assert_eq!(target, DragTarget::Blocked);
        let (target, _) = update_drag_session(
            &mut session,
            true,
            DragTarget::Popup,
            false,
            Some((8.0, 0.0)),
        );
        assert_eq!(target, DragTarget::Blocked);
    }

    #[test]
    fn caret_drag_uses_scaled_preview_offset_after_threshold() {
        let mut session = DragSession::Idle;
        update_drag_session(
            &mut session,
            true,
            DragTarget::Caret,
            true,
            Some((0.0, 0.0)),
        );
        let (target, step) = update_drag_session(
            &mut session,
            true,
            DragTarget::None,
            true,
            Some((3.0, 0.0)),
        );
        assert_eq!(target, DragTarget::Caret);
        assert_eq!(step, (0.0, 0.0));

        let (target, step) = update_drag_session(
            &mut session,
            true,
            DragTarget::None,
            true,
            Some((4.0, 0.0)),
        );
        assert_eq!(target, DragTarget::Caret);
        assert_eq!(step, (2.0, 0.0));
    }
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
