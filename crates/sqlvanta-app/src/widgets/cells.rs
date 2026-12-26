//! How cell values are shown and typed, and the small pop-ups that edit them:
//! the ENUM / SET list and the calendar.

use crate::i18n::tr;
use std::collections::BTreeSet;
use std::sync::Arc;

use chrono::{Datelike, Months, NaiveDate, NaiveDateTime, NaiveTime, Timelike};
use egui::{Key, RichText};
use sqlvanta_core::db::edit::EditKind;
use sqlvanta_core::db::value::Input;
use sqlvanta_core::db::Cell;
use sqlvanta_core::engine::{Dialect, Session};

use crate::runtime::{self, Task};
use crate::theme;

/// `x'0AFF'`.
pub fn hex_literal(b: &[u8]) -> String {
    format!("x'{}'", b.iter().map(|x| format!("{x:02X}")).collect::<String>())
}

/// `b'0101'` with `width` bits (at least as many as needed).
pub fn bit_literal(b: &[u8], width: u32) -> String {
    let all: String = b.iter().map(|x| format!("{x:08b}")).collect();
    let spare = all.len().saturating_sub(width.max(1) as usize);
    let cut = all.find('1').unwrap_or(all.len().saturating_sub(1)).min(spare);
    format!("b'{}'", &all[cut..])
}

/// One line of at most 300 characters for a grid cell.
fn one_line(s: &str) -> String {
    s.chars().take(300).map(|c| if matches!(c, '\n' | '\r' | '\t') { ' ' } else { c }).collect()
}

/// What a value looks like in the grid.
pub fn label(value: &Cell, kind: &EditKind) -> String {
    match (value, kind) {
        (Cell::Bytes(b), EditKind::Bit(w)) => bit_literal(b, *w),
        (Cell::Bytes(b), _) if b.len() <= 32 => hex_literal(b),
        (Cell::Bytes(b), _) => tr!("(binary, {count} bytes)", count = b.len()),
        (Cell::Text(s), EditKind::Bit(_)) => format!("b'{s}'"),
        (v, _) => one_line(&v.display()),
    }
}

/// The text a cell editor starts with; typing it back changes nothing.
pub fn edit_text(value: Option<&Cell>, kind: &EditKind) -> String {
    match value {
        None | Some(Cell::Null) => String::new(),
        Some(Cell::Bytes(b)) => match kind {
            EditKind::Bit(w) => bit_literal(b, *w),
            _ => hex_literal(b),
        },
        Some(Cell::Text(s)) if matches!(kind, EditKind::Bit(_)) => format!("b'{s}'"),
        Some(v) => v.display(),
    }
}

pub fn parse(text: &str, kind: &EditKind, dialect: Dialect, keywords: bool) -> Cell {
    let input = kind.input(dialect);
    let cell = if keywords { Cell::from_input(text, input) } else { Cell::from_literal(text, input) };
    // Other servers take bit strings as plain '0101'.
    match (&cell, kind) {
        (Cell::Text(s), EditKind::Bit(_)) if input == Input::Text => {
            let bits = s.strip_prefix("b'").or_else(|| s.strip_prefix("B'")).and_then(|s| s.strip_suffix('\''));
            bits.map(|b| Cell::Text(b.into())).unwrap_or(cell)
        }
        _ => cell,
    }
}

#[derive(Debug, PartialEq)]
pub enum PopupResult {
    Open,
    Cancel,
    Set(Cell),
}

/// A pop-up editing one cell.
pub struct Popup {
    pub row: usize,
    pub col: usize,
    anchor: egui::Rect,
    nullable: bool,
    fresh: bool,
    kind: PopupKind,
}

enum PopupKind {
    Choice { values: Vec<String>, multi: bool, picked: BTreeSet<usize>, cursor: usize },
    Calendar(Box<Calendar>),
}

struct Calendar {
    date: NaiveDate,
    time: (u32, u32, u32),
    has_time: bool,
    /// Fraction and time zone of the old value, kept as they are.
    suffix: String,
    now: Task<Result<String, String>>,
    error: String,
}

/// Date, time and what follows them in a server's date string.
fn parse_temporal(s: &str) -> Option<(NaiveDate, (u32, u32, u32), String)> {
    let date = NaiveDate::parse_from_str(s.get(..10)?, "%Y-%m-%d").ok()?;
    let rest = &s[10..];
    let time = rest.get(1..9).and_then(|t| NaiveTime::parse_from_str(t, "%H:%M:%S").ok());
    Some(match time {
        Some(t) => (date, (t.hour(), t.minute(), t.second()), rest[9..].to_string()),
        None => (date, (0, 0, 0), String::new()),
    })
}

fn today() -> NaiveDateTime {
    chrono::Local::now().naive_local()
}

impl Popup {
    /// The list of an ENUM (one value) or SET (several) column.
    pub fn choice(at: (usize, usize), anchor: egui::Rect, nullable: bool, kind: &EditKind, value: Option<&Cell>) -> Option<Popup> {
        let (values, multi) = match kind {
            EditKind::Enum(v) => (v.clone(), false),
            EditKind::Set(v) => (v.clone(), true),
            _ => return None,
        };
        let now = value.and_then(Cell::as_text);
        let picked: BTreeSet<usize> = match &now {
            Some(s) if multi => s.split(',').filter_map(|x| values.iter().position(|v| v == x)).collect(),
            Some(s) => values.iter().position(|v| v == s).into_iter().collect(),
            None => BTreeSet::new(),
        };
        let cursor = picked.first().copied().unwrap_or(0);
        let kind = PopupKind::Choice { values, multi, picked, cursor };
        Some(Popup { row: at.0, col: at.1, anchor, nullable, fresh: true, kind })
    }

    pub fn calendar(at: (usize, usize), anchor: egui::Rect, nullable: bool, kind: &EditKind, value: Option<&Cell>) -> Popup {
        let has_time = *kind == EditKind::DateTime;
        let parsed = value.and_then(Cell::as_text).and_then(|s| parse_temporal(&s));
        let (date, time, suffix) = parsed.unwrap_or_else(|| {
            let t = today();
            (t.date(), (t.hour(), t.minute(), t.second()), String::new())
        });
        let c = Calendar { date, time, has_time, suffix, now: Task::idle(), error: String::new() };
        Popup { row: at.0, col: at.1, anchor, nullable, fresh: true, kind: PopupKind::Calendar(Box::new(c)) }
    }

    pub fn show(&mut self, ctx: &egui::Context, session: Option<&Arc<Session>>) -> PopupResult {
        let mut out = PopupResult::Open;
        let nullable = self.nullable;
        let area = egui::Area::new(egui::Id::unique("cell-popup"))
            .order(egui::Order::Foreground)
            .fixed_pos(self.anchor.left_bottom())
            .constrain(true)
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| match &mut self.kind {
                    PopupKind::Choice { values, multi, picked, cursor } => {
                        out = choice_ui(ui, values, *multi, picked, cursor, nullable);
                    }
                    PopupKind::Calendar(c) => out = c.ui(ui, session, nullable),
                });
            });
        let clicked_outside = !self.fresh
            && ctx.input(|i| i.pointer.any_pressed() && i.pointer.interact_pos().is_some_and(|p| !area.response.rect.contains(p)));
        self.fresh = false;
        if ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Escape)) || (clicked_outside && out == PopupResult::Open) {
            out = PopupResult::Cancel;
        }
        out
    }
}

fn choice_ui(
    ui: &mut egui::Ui,
    values: &[String],
    multi: bool,
    picked: &mut BTreeSet<usize>,
    cursor: &mut usize,
    nullable: bool,
) -> PopupResult {
    let mut out = PopupResult::Open;
    let n = values.len();
    let (up, down, enter, space) = ui.input_mut(|i| {
        let mut k = |k| i.consume_key(egui::Modifiers::NONE, k);
        (k(Key::ArrowUp), k(Key::ArrowDown), k(Key::Enter), k(Key::Space))
    });
    if n > 0 {
        *cursor = (*cursor + usize::from(down) + if up { n - 1 } else { 0 }) % n;
    }
    ui.set_min_width(180.0);
    if nullable && ui.selectable_label(false, RichText::new("(NULL)").italics()).clicked() {
        out = PopupResult::Set(Cell::Null);
    }
    egui::ScrollArea::vertical().max_height(220.0).show(ui, |ui| {
        for (i, v) in values.iter().enumerate() {
            let shown = if v.is_empty() { tr("(empty)") } else { v };
            let r = if multi {
                let mut on = picked.contains(&i);
                let text = if i == *cursor { RichText::new(shown).strong() } else { RichText::new(shown) };
                let r = ui.checkbox(&mut on, text);
                if r.changed() || (space && i == *cursor) {
                    if !picked.remove(&i) {
                        picked.insert(i);
                    }
                    *cursor = i;
                }
                r
            } else {
                let r = ui.selectable_label(i == *cursor, shown);
                if r.clicked() || (enter && i == *cursor) {
                    out = PopupResult::Set(Cell::Text(v.clone()));
                }
                r
            };
            if (up || down) && i == *cursor {
                r.scroll_to_me(None);
            }
        }
    });
    if multi {
        ui.separator();
        ui.horizontal(|ui| {
            if ui.button("OK").clicked() || enter {
                let joined: Vec<&str> = picked.iter().map(|&i| values[i].as_str()).collect();
                out = PopupResult::Set(Cell::Text(joined.join(",")));
            }
            if ui.button(tr("Cancel")).clicked() {
                out = PopupResult::Cancel;
            }
        });
    }
    out
}

impl Calendar {
    fn value(&self) -> String {
        let d = self.date.format("%Y-%m-%d");
        match self.has_time {
            true => format!("{d} {:02}:{:02}:{:02}{}", self.time.0, self.time.1, self.time.2, self.suffix),
            false => d.to_string(),
        }
    }

    fn step(&mut self, months: i32) {
        let by = Months::new(months.unsigned_abs());
        let new = if months < 0 { self.date.checked_sub_months(by) } else { self.date.checked_add_months(by) };
        self.date = new.filter(|d| (1..=9999).contains(&d.year())).unwrap_or(self.date);
    }

    fn ui(&mut self, ui: &mut egui::Ui, session: Option<&Arc<Session>>, nullable: bool) -> PopupResult {
        let mut out = PopupResult::Open;
        if let Some(r) = self.now.take() {
            match r.map(|s| parse_temporal(&s)) {
                Ok(Some((date, time, _))) => (self.date, self.time) = (date, time),
                Ok(None) => {}
                Err(e) => self.error = e,
            }
        }
        let keys = ui.input_mut(|i| {
            let mut k = |k| i.consume_key(egui::Modifiers::NONE, k);
            [k(Key::ArrowLeft), k(Key::ArrowRight), k(Key::ArrowUp), k(Key::ArrowDown), k(Key::PageUp), k(Key::PageDown), k(Key::Enter)]
        });
        for (on, days) in [(keys[0], -1), (keys[1], 1), (keys[2], -7), (keys[3], 7)] {
            if on {
                self.date = self.date.checked_add_signed(chrono::Duration::days(days)).unwrap_or(self.date);
            }
        }
        for (on, months) in [(keys[4], -1), (keys[5], 1)] {
            if on {
                self.step(months);
            }
        }
        ui.set_width(230.0);
        ui.horizontal(|ui| {
            for (label, months, tip) in [("⏮", -12, tr("Previous year")), ("◀", -1, tr("Previous month"))] {
                if ui.small_button(label).on_hover_text(tip).clicked() {
                    self.step(months);
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                for (label, months, tip) in [("⏭", 12, tr("Next year")), ("▶", 1, tr("Next month"))] {
                    if ui.small_button(label).on_hover_text(tip).clicked() {
                        self.step(months);
                    }
                }
                ui.centered_and_justified(|ui| ui.label(RichText::new(self.date.format("%B %Y").to_string()).strong()));
            });
        });
        egui::Grid::new("cal").spacing([2.0, 2.0]).min_col_width(30.0).show(ui, |ui| {
            for d in [tr("Mo"), tr("Tu"), tr("We"), tr("Th"), "Fr", tr("Sa"), tr("Su")] {
                ui.label(RichText::new(d).small().color(theme::muted(ui)));
            }
            ui.end_row();
            let first = self.date.with_day(1).unwrap_or(self.date);
            let skip = first.weekday().num_days_from_monday() as i64;
            let mut day = first - chrono::Duration::days(skip);
            for i in 0..42 {
                if day.month() == first.month() {
                    if ui.selectable_label(day == self.date, format!("{:>2}", day.day())).clicked() {
                        self.date = day;
                    }
                } else {
                    ui.label("");
                }
                day += chrono::Duration::days(1);
                if i % 7 == 6 {
                    ui.end_row();
                }
            }
        });
        if self.has_time {
            ui.horizontal(|ui| {
                ui.label(tr("Time"));
                ui.add(egui::DragValue::new(&mut self.time.0).range(0..=23));
                ui.label(":");
                ui.add(egui::DragValue::new(&mut self.time.1).range(0..=59));
                ui.label(":");
                ui.add(egui::DragValue::new(&mut self.time.2).range(0..=59));
            });
        }
        ui.label(RichText::new(self.value()).monospace());
        let what = if self.has_time { tr("Current date/time") } else { tr("Current date") };
        ui.horizontal(|ui| {
            if ui.button(what).on_hover_text(tr("As the server has it")).clicked() {
                match session {
                    Some(s) => {
                        let s = s.clone();
                        self.now = runtime::spawn(ui.ctx(), async move {
                            let mut c = s.conn().await.map_err(|e| e.to_string())?;
                            c.server_now().await.map_err(|e| e.to_string())
                        });
                    }
                    None => {
                        let t = today();
                        (self.date, self.time) = (t.date(), (t.hour(), t.minute(), t.second()));
                    }
                }
            }
            if self.now.is_running() {
                ui.spinner();
            }
        });
        if !self.error.is_empty() {
            ui.colored_label(theme::danger(), &self.error);
        }
        ui.separator();
        ui.horizontal(|ui| {
            if ui.button("OK").clicked() || keys[6] {
                out = PopupResult::Set(Cell::Text(self.value()));
            }
            if nullable && ui.button("NULL").clicked() {
                out = PopupResult::Set(Cell::Null);
            }
            if ui.button(tr("Cancel")).clicked() {
                out = PopupResult::Cancel;
            }
        });
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_and_round_trips() {
        assert_eq!(label(&Cell::Bytes(vec![0x0A, 0x01]), &EditKind::Bit(12)), "b'101000000001'");
        assert_eq!(label(&Cell::Bytes(vec![0]), &EditKind::Bit(1)), "b'0'");
        assert_eq!(label(&Cell::Bytes(vec![1, 255]), &EditKind::Binary), "x'01FF'");
        assert_eq!(label(&Cell::Bytes(vec![0; 40]), &EditKind::Blob), "(binary, 40 bytes)");
        for (v, k) in [(vec![0, 5], EditKind::Bit(16)), (vec![0, 255], EditKind::Binary)] {
            let cell = Cell::Bytes(v);
            assert_eq!(parse(&edit_text(Some(&cell), &k), &k, Dialect::MySql, true), cell);
        }
        assert_eq!(parse("b'01'", &EditKind::Bit(2), Dialect::Postgres, true), Cell::Text("01".into()));
        assert_eq!(parse("now()", &EditKind::Text, Dialect::MySql, false), Cell::Text("now()".into()));
    }

    #[test]
    fn temporal_strings() {
        let (d, t, rest) = parse_temporal("2026-02-03 04:05:06.5+02").unwrap();
        assert_eq!((d.to_string().as_str(), t, rest.as_str()), ("2026-02-03", (4, 5, 6), ".5+02"));
        assert!(parse_temporal("0000-00-00").is_none());
        assert_eq!(parse_temporal("2026-02-03").unwrap().1, (0, 0, 0));
    }
}
