pub mod blob;
pub mod cells;
pub mod chart;
pub mod data;
pub mod editor;
pub mod fk;
pub mod grid;
pub mod highlight;
pub mod prefs;
pub mod strip;

/// Ask for the Tab key in the next frame. A grid reads the keys without
/// holding the focus, so egui would give the focus to the first button of the
/// window, the File menu, and the grid would lose the keyboard.
pub fn want_tab(ctx: &egui::Context) {
    ctx.data_mut(|d| d.insert_temp(egui::Id::unique("grid-wants-tab"), true));
}

/// Leave Tab to the grid that asked for it. Call before any widget is drawn.
pub fn keep_tab(ctx: &egui::Context) {
    let wanted = ctx.data_mut(|d| d.remove_temp::<bool>(egui::Id::unique("grid-wants-tab"))).is_some();
    if wanted && ctx.input(|i| i.key_pressed(egui::Key::Tab)) {
        ctx.memory_mut(|m| m.move_focus(egui::FocusDirection::None));
    }
}

/// Scroll a tree along one axis at a time, so that a slightly slanted swipe
/// on a trackpad does not push the names sideways. Call before its scroll area.
pub fn scroll_straight(ui: &egui::Ui) {
    if ui.rect_contains_pointer(ui.available_rect_before_wrap()) {
        ui.input_mut(|i| i.smooth_scroll_delta = main_axis(i.smooth_scroll_delta));
    }
}

fn main_axis(d: egui::Vec2) -> egui::Vec2 {
    if d.x.abs() > d.y.abs() {
        egui::vec2(d.x, 0.0)
    } else {
        egui::vec2(0.0, d.y)
    }
}

#[cfg(test)]
mod tests {
    use super::main_axis;
    use egui::vec2;

    #[test]
    fn slanted_swipes_go_straight() {
        assert_eq!(main_axis(vec2(3.0, -20.0)), vec2(0.0, -20.0));
        assert_eq!(main_axis(vec2(-20.0, 3.0)), vec2(-20.0, 0.0));
    }
}
