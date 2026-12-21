//! Transient notifications in the bottom-right corner.

use std::time::{Duration, Instant};

use egui::{Align2, Color32, RichText};

use crate::theme;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Info,
    Success,
    Warning,
    Error,
}

struct Toast {
    level: Level,
    text: String,
    at: Instant,
}

#[derive(Default)]
pub struct Toasts {
    items: Vec<Toast>,
}

impl Toasts {
    pub fn push(&mut self, level: Level, text: impl Into<String>) {
        let text = text.into();
        match level {
            Level::Error => tracing::warn!("{text}"),
            _ => tracing::info!("{text}"),
        }
        self.items.push(Toast {
            level,
            text,
            at: Instant::now(),
        });
        if self.items.len() > 6 {
            self.items.remove(0);
        }
    }
    pub fn info(&mut self, t: impl Into<String>) {
        self.push(Level::Info, t)
    }
    pub fn success(&mut self, t: impl Into<String>) {
        self.push(Level::Success, t)
    }
    pub fn warn(&mut self, t: impl Into<String>) {
        self.push(Level::Warning, t)
    }
    pub fn error(&mut self, t: impl Into<String>) {
        self.push(Level::Error, t)
    }

    pub fn show(&mut self, ctx: &egui::Context) {
        let ttl = |l: Level| match l {
            Level::Error => Duration::from_secs(10),
            Level::Warning => Duration::from_secs(7),
            _ => Duration::from_secs(4),
        };
        self.items.retain(|t| t.at.elapsed() < ttl(t.level));
        if self.items.is_empty() {
            return;
        }
        let mut dismiss = None;
        egui::Area::new(egui::Id::unique("toasts"))
            .anchor(Align2::RIGHT_BOTTOM, egui::vec2(-12.0, -34.0))
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                ui.set_max_width(420.0);
                for (i, t) in self.items.iter().enumerate() {
                    let (c, icon) = match t.level {
                        Level::Info => (theme::ACCENT, "ℹ"),
                        Level::Success => (theme::SUCCESS, "✔"),
                        Level::Warning => (theme::WARNING, "⚠"),
                        Level::Error => (theme::DANGER, "✖"),
                    };
                    let r = egui::Frame::popup(ui.style())
                        .stroke(egui::Stroke::new(1.0, c))
                        .show(ui, |ui| {
                            ui.horizontal_wrapped(|ui| {
                                ui.label(RichText::new(icon).color(c).strong());
                                ui.label(&t.text);
                            });
                        })
                        .response;
                    if r.interact(egui::Sense::click()).clicked() {
                        dismiss = Some(i);
                    }
                    ui.add_space(4.0);
                }
            });
        if let Some(i) = dismiss {
            self.items.remove(i);
        }
        ctx.request_repaint_after(Duration::from_millis(500));
        let _ = Color32::WHITE;
    }
}
