//! 自动切换设置：启用开关、默认状态和反向例外程序名单

use cpui::Ui;

use crate::config::{Config, SwitchMethod};

use super::super::components::{render_process_match, FilterInputs};
use super::super::locale::GuiStrings;
use super::super::picker::Picker;
use super::super::Destination;
use super::{PageChange, PageOutcome};

#[derive(Clone, Copy, PartialEq)]
enum State { Zh, En }

#[derive(Clone, Copy, PartialEq)]
enum Method { Ime, Nova }

impl From<SwitchMethod> for Method {
    fn from(value: SwitchMethod) -> Self {
        match value { SwitchMethod::Ime => Self::Ime, SwitchMethod::Nova => Self::Nova }
    }
}

impl From<Method> for SwitchMethod {
    fn from(value: Method) -> Self {
        match value { Method::Ime => Self::Ime, Method::Nova => Self::Nova }
    }
}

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
            ui.text(strings.switch_method);
            ui.spacer();
            let mut method = Method::from(draft.autoswitch.method);
            if ui.segmented(&mut method).children(|group| {
                group.item(Method::Ime, strings.method_ime);
                group.item(Method::Nova, strings.method_nova);
            }) {
                draft.autoswitch.method = method.into();
                change.discrete = true;
            }
        });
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

    ui.card().disabled(!draft.autoswitch.enable).children(|ui| {
        ui.text(strings.memory_title);
        let edit = render_process_match(ui, &mut draft.autoswitch.memory_match, &mut inputs.memory_input, strings.memory_apps, strings);
        if edit.changed { change.discrete = true; }
        if edit.pick.is_some() { picker.start(ui, Destination::MemoryMatch); }
        ui.row().w_fill().items_center().gap(8).children(|ui| {
            ui.text(strings.memory_ttl);
            let value = &mut draft.autoswitch.memory_minutes;
            if ui.number_input(value, 1u32..=1440).step(5).small().w(90).changed() {
                change.discrete = true;
            }
            ui.text(strings.minutes);
        });
    });

    PageOutcome { change, ..Default::default() }
}

#[cfg(test)]
mod tests {
    use super::Method;
    use crate::config::SwitchMethod;

    #[test]
    fn method_selector_roundtrips_both_switch_methods() {
        assert_eq!(SwitchMethod::ALL, [SwitchMethod::Ime, SwitchMethod::Nova]);
        for method in SwitchMethod::ALL {
            assert_eq!(SwitchMethod::from(Method::from(method)), method);
        }
    }
}
