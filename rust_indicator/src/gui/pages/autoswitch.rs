//! 自动切换设置：启用开关、默认状态和反向例外程序名单

use cpui::Ui;

use crate::config::Config;

use super::super::components::{render_process_match, FilterInputs};
use super::super::locale::GuiStrings;
use super::super::picker::Picker;
use super::super::Destination;
use super::{PageChange, PageOutcome};

#[derive(Clone, Copy, PartialEq)]
enum State { Zh, En }

pub fn render(
    ui: &mut Ui<'_>,
    draft: &mut Config,
    inputs: &mut FilterInputs,
    picker: &mut Picker,
    strings: &GuiStrings,
) -> PageOutcome {
    let mut change = PageChange::default();
    ui.card().children(|ui| {
        ui.row().w_fill().items_center().gap(8).children(|ui| {
            ui.text(strings.autoswitch_enabled);
            ui.spacer();
            if ui.switch(&mut draft.autoswitch.enable, "").aria_label(strings.autoswitch_enabled).changed() {
                change.discrete = true;
            }
        });
    });

    ui.card().disabled(!draft.autoswitch.enable).children(|ui| {
        let row_h = ui.theme().control_height;
        ui.row().w_fill().h(row_h).items_center().gap(8).children(|ui| {
            ui.text(strings.default_state);
            ui.spacer();
            let mut state = if draft.autoswitch.default_is_zh() { State::Zh } else { State::En };
            if ui.segmented(&mut state).children(|group| {
                group.item(State::Zh, strings.lang_zh);
                group.item(State::En, strings.lang_en);
            }) {
                draft.autoswitch.default_state = if state == State::Zh { "zh" } else { "en" }.to_string();
                change.discrete = true;
            }
        });
    });

    ui.card().disabled(!draft.autoswitch.enable).children(|ui| {
        let title = if draft.autoswitch.default_is_zh() { strings.exception_en } else { strings.exception_zh };
        let edit = render_process_match(ui, &mut draft.autoswitch.match_list, &mut inputs.match_input, title, strings);
        if edit.changed { change.discrete = true; }
        if edit.pick.is_some() { picker.start(ui, Destination::AutoswitchMatch); }
    });

    PageOutcome { change, ..Default::default() }
}
