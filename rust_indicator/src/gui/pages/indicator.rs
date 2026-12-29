//! 「指示器」设置页：文本 caret 预览、参数与状态颜色卡

use std::collections::HashMap;

use cpui::{IconName, Ui};

use crate::config::{Config, OFFSET_RANGE, SIZE_RANGE};

use super::super::components::{clickable_button, remove_button, render_add_popover, AddPopover};
use super::super::locale::{preset_lang_name, GuiStrings};
use super::super::preview_stage::{self, collect_lang_keys, CORE_LANGS};
use super::super::theme::{argb_to_cpui, cpui_to_argb};
use super::PageChange;

const DEFAULT_CUSTOM_COLOR: u32 = 0xDD8B_5CF6;
/// 「指示器」页持久状态（切换标签页保留，点还原时重置缓存）
pub struct State {
    pub preview_lang: String,
    pub color_cache: HashMap<String, u32>,
}

impl State {
    pub fn from_config(cfg: &Config) -> Self {
        let preview_lang = if cfg.colors.contains_key("zh") {
            "zh"
        } else if cfg.colors.contains_key("en") {
            "en"
        } else {
            CORE_LANGS[0]
        }
        .to_string();
        Self {
            preview_lang,
            color_cache: HashMap::new(),
        }
    }

    pub fn clear_cache(&mut self) {
        self.color_cache.clear();
    }
}

struct IndicatorMetrics<'a> {
    title: &'a str,
    enable: &'a mut bool,
    size: &'a mut f32,
    offset_x: &'a mut f32,
    offset_y: &'a mut f32,
}

/// 渲染「指示器」页面
pub fn render(
    ui: &mut Ui<'_>,
    draft: &mut Config,
    state: &mut State,
    strings: &GuiStrings,
) -> PageChange {
    let mut change = PageChange::default();

    let drag = preview_stage::render(
        ui,
        draft,
        &state.color_cache,
        &mut state.preview_lang,
        strings,
    );
    if drag.caret || drag.popup {
        change.continuous = true;
    }

    ui.row().w_fill().gap(10).items_stretch().children(|ui| {
        ui.card().w_fill().children(|ui| {
            let metrics = IndicatorMetrics {
                title: strings.card_caret,
                enable: &mut draft.caret.enable,
                size: &mut draft.caret.size,
                offset_x: &mut draft.caret.offset_x,
                offset_y: &mut draft.caret.offset_y,
            };
            change.merge(render_indicator_metrics(ui, metrics, strings));
        });

        ui.card().w_fill().children(|ui| {
            ui.row().w_fill().items_center().children(|ui| {
                ui.heading(strings.card_text_popup);
                ui.spacer();
                if ui.switch(&mut draft.text_popup.enable, "").aria_label(strings.field_popup_enabled).changed() {
                    change.discrete = true;
                }
            });
            ui.column().w_fill().gap(6).disabled(!draft.text_popup.enable).children(|ui| {
                ui.row().w_fill().items_center().children(|ui| {
                    ui.text(strings.field_popup_repeat_on_focus).text_sm().muted();
                    ui.spacer();
                    if ui.switch(&mut draft.text_popup.repeat_on_focus, "").aria_label(strings.field_popup_repeat_on_focus).changed() {
                        change.discrete = true;
                    }
                });
                for (label, value) in [(strings.field_popup_x, &mut draft.text_popup.offset_x), (strings.field_popup_y, &mut draft.text_popup.offset_y)] {
                    ui.row().w_fill().gap(6).children(|ui| {
                        ui.text(label).text_sm().muted().w(62);
                        if ui.number_input(value, -4096..=4096).small().w(74).changed() { change.continuous = true; }
                    });
                }
                ui.row().w_fill().gap(6).children(|ui| {
                    ui.text(strings.field_popup_duration).text_sm().muted().w(62);
                    if ui.number_input(&mut draft.text_popup.duration_ms, 100u64..=10_000).step(100).small().w(74).changed() { change.continuous = true; }
                });
                ui.row().w_fill().gap(6).children(|ui| {
                    ui.text(strings.field_popup_font_size).text_sm().muted().w(62);
                    if ui.number_input(&mut draft.text_popup.font_size, 8u32..=48).small().w(74).changed() { change.continuous = true; }
                });
                for (label, value) in [
                    (strings.field_popup_padding_x, &mut draft.text_popup.padding_x),
                    (strings.field_popup_padding_y, &mut draft.text_popup.padding_y),
                ] {
                    ui.row().w_fill().gap(6).children(|ui| {
                        ui.text(label).text_sm().muted().w(62);
                        if ui.number_input(value, 0u32..=256).small().w(74).changed() { change.continuous = true; }
                    });
                }
                ui.row().w_fill().gap(6).children(|ui| {
                    ui.text(strings.field_popup_opacity).text_sm().muted().w(62);
                    if ui.number_input(&mut draft.text_popup.opacity_percent, 0u32..=100).step(5).small().w(74).changed() {
                        change.continuous = true;
                    }
                });
            });
        });
    });

    // 底部状态颜色卡片
    change.merge(render_colors_card(ui, draft, state, strings));

    // 仅测试用：IME_SCROLL_STRESS=<数量> 时追加占位卡片撑高页面，便于测量滚动帧率
    if let Some(count) = std::env::var("IME_SCROLL_STRESS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
    {
        for i in 0..count {
            let mut enabled = i % 2 == 0;
            let mut level = (i % 10) as f32;
            ui.card().w_fill().children(|ui| {
                ui.heading(format_args!("占位区块 {i}"));
                ui.text("滚动压力测试内容，仅用于测量滚动帧率。");
                ui.row().w_fill().gap(12).items_center().children(|ui| {
                    ui.text("占位滑块").text_sm().muted().w(72);
                    ui.slider(&mut level, 0.0..=10.0).step(0.5).w_fill();
                    ui.switch(&mut enabled, "");
                });
            });
        }
    }

    change
}

/// 共用参数区块：头部启用开关 + 大小和 X/Y 偏移数值输入
fn render_indicator_metrics(
    ui: &mut Ui<'_>,
    metrics: IndicatorMetrics<'_>,
    strings: &GuiStrings,
) -> PageChange {
    let mut change = PageChange::default();

    ui.row().w_fill().children(|ui| {
        ui.heading(metrics.title);
        ui.spacer();
        if ui.switch(metrics.enable, "").aria_label(metrics.title).changed() {
            change.discrete = true;
        }
    });

    ui.column()
        .w_fill()
        .gap(8)
        .disabled(!*metrics.enable)
        .children(|ui| {
            ui.row().w_fill().gap(8).children(|ui| {
                ui.text(strings.field_size).text_sm().muted().w(56);
                if ui.number_input(metrics.size, SIZE_RANGE).step(0.5).decimals(2).small().w(68).changed() {
                    change.continuous = true;
                }
            });
            for (label, value) in [
                (strings.field_offset_x, metrics.offset_x),
                (strings.field_offset_y, metrics.offset_y),
            ] {
                ui.row().w_fill().gap(8).children(|ui| {
                    ui.text(label).text_sm().muted().w(56);
                    if ui.number_input(value, OFFSET_RANGE).step(0.5).decimals(2).small().w(68).changed() {
                        change.continuous = true;
                    }
                });
            }
        });

    change
}

fn render_colors_card(
    ui: &mut Ui<'_>,
    draft: &mut Config,
    state: &mut State,
    strings: &GuiStrings,
) -> PageChange {
    let mut change = PageChange::default();

    ui.card().children(|ui| {
        ui.row().w_fill().children(|ui| {
            ui.heading(strings.card_colors);
            ui.spacer();

            if clickable_button(ui, |ui| {
                ui.button(strings.action_restore_defaults)
                    .icon(IconName::RotateCcw)
                    .ghost()
                    .small()
                    .icon_only()
                    .tooltip(strings.action_restore_defaults)
            }) {
                draft.colors = Config::default().colors;
                change.discrete = true;
            }

            let spec = AddPopover {
                key: "add_lang_input",
                width: 196.0,
                placeholder: strings.add_lang_placeholder,
            };
            if let Some(code) = render_add_popover(ui, spec, strings, |raw| {
                normalize_custom_lang(raw, &draft.colors, &state.color_cache)
            }) {
                draft.colors.insert(code.clone(), DEFAULT_CUSTOM_COLOR);
                state.preview_lang = code;
                change.discrete = true;
            }
        });

        let keys = collect_lang_keys(&draft.colors, &state.color_cache);
        ui.flow().w_fill().gap(8).children(|ui| {
            for code in keys {
                ui.key(code.as_str(), |ui| {
                    change.merge(render_color_chip(ui, draft, state, &code, strings));
                });
            }
        });
    });

    change
}

fn render_color_chip(
    ui: &mut Ui<'_>,
    draft: &mut Config,
    state: &mut State,
    code: &str,
    strings: &GuiStrings,
) -> PageChange {
    let mut change = PageChange::default();
    let mut enabled = draft.colors.contains_key(code);

    ui.row()
        .px(10)
        .py(6)
        .gap(8)
        .bg_muted()
        .rounded_md()
        .items_center()
        .children(|ui| {
            if ui.switch(&mut enabled, "").aria_label(code).changed() {
                if enabled {
                    let restored = state
                        .color_cache
                        .remove(code)
                        .unwrap_or_else(|| default_color_for(code));
                    draft.colors.insert(code.to_string(), restored);
                    state.preview_lang = code.to_string();
                } else if let Some(prev) = draft.colors.remove(code) {
                    state.color_cache.insert(code.to_string(), prev);
                }
                change.discrete = true;
            }

            {
                let label = ui.text(code).font_medium().w(38);
                if let Some(name) = preset_lang_name(strings, code) {
                    label.tooltip(name);
                }
            }

            let raw = draft
                .colors
                .get(code)
                .or_else(|| state.color_cache.get(code))
                .copied()
                .unwrap_or(DEFAULT_CUSTOM_COLOR);
            let mut color = argb_to_cpui(raw);
            if ui.color_picker(&mut color).alpha().disabled(!enabled).changed() {
                // 保持 alpha >= 1，避免拖到 0 被 TOML 解析器视为未配置而丢弃
                let argb = cpui_to_argb(color);
                let clamped = (argb & 0x00FF_FFFF) | ((argb >> 24).max(1) << 24);
                draft.colors.insert(code.to_string(), clamped);
                state.preview_lang = code.to_string();
                change.continuous = true;
            }

            if remove_button(ui, strings, true) {
                draft.colors.remove(code);
                state.color_cache.remove(code);
                if state.preview_lang == code {
                    state.preview_lang = "zh".to_string();
                }
                change.discrete = true;
            }
        });

    change
}

fn normalize_custom_lang(
    raw: &str,
    colors: &HashMap<String, u32>,
    color_cache: &HashMap<String, u32>,
) -> Option<String> {
    let code = raw.trim().to_ascii_lowercase();
    let valid = (2..=8).contains(&code.len()) && code.bytes().all(|b| b.is_ascii_lowercase());
    let dup = CORE_LANGS.contains(&code.as_str())
        || colors.contains_key(&code)
        || color_cache.contains_key(&code);
    (valid && !dup).then_some(code)
}

fn default_color_for(code: &str) -> u32 {
    Config::default()
        .colors
        .get(code)
        .copied()
        .unwrap_or(DEFAULT_CUSTOM_COLOR)
}
