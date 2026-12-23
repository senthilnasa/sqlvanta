//! Scripted input for trying the interface in debug builds.
//!
//! `SQLVANTA_DEV_SCRIPT=<file>` holds one step per line; clicks, drags and
//! keys go to egui directly, so the real mouse is not used. A target is a
//! text on screen (the last one drawn wins, so menus come first) or `@x,y` in
//! points. Results go to `<file>.log`, screenshots next to it.
//!
//! ```text
//! click Tables (2)        rclick users       dclick users
//! ctrl+click teams        drag users -> @700,300
//! key Ctrl+Shift+M        type select 1      wait 500
//! expect Truncate         absent Error       shot menu       dump
//! size 1000,650           font 18            audit
//! ```
//!
//! `audit` reports text that is cut off, shortened or drawn over other text.

use std::collections::VecDeque;
use std::fs::File;
use std::io::Write;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use egui::{Event, Key, Modifiers, PointerButton, Pos2, Rect, Shape};

const PATIENCE: Duration = Duration::from_secs(4);

pub struct Script {
    path: PathBuf,
    log: File,
    steps: VecDeque<String>,
    frames: VecDeque<(Modifiers, Vec<Event>)>,
    texts: Vec<(String, Rect)>,
    /// Text on screen with its clip rectangle and whether it was shortened.
    placed: Vec<(String, Rect, Rect, bool)>,
    resume: Instant,
    /// When the current step was first tried.
    tried: Option<Instant>,
    failures: usize,
    closing: bool,
    /// Font size asked for by the script, for the app to apply.
    pub font: Option<f32>,
}

fn collect(shape: &Shape, clip: Rect, out: &mut Vec<(String, Rect)>) {
    match shape {
        Shape::Text(t) => {
            let r = t.visual_bounding_rect();
            if clip.contains(r.center()) && !t.galley.text().trim().is_empty() {
                out.push((t.galley.text().to_string(), r));
            }
        }
        Shape::Vec(v) => v.iter().for_each(|s| collect(s, clip, out)),
        _ => {}
    }
}

fn place(shape: &Shape, clip: Rect, out: &mut Vec<(String, Rect, Rect, bool)>) {
    match shape {
        Shape::Text(t) => {
            let r = t.visual_bounding_rect();
            if clip.intersects(r) && !t.galley.text().trim().is_empty() {
                out.push((t.galley.text().to_string(), r, clip, t.galley.elided));
            }
        }
        Shape::Vec(v) => v.iter().for_each(|s| place(s, clip, out)),
        _ => {}
    }
}

/// Texts that cannot be read in full where they are drawn.
fn audit(placed: &[(String, Rect, Rect, bool)], screen: Rect) -> Vec<String> {
    let short = |s: &str| s.chars().take(60).collect::<String>().replace('\n', " / ");
    let mut out = Vec::new();
    for (i, (text, r, clip, elided)) in placed.iter().enumerate() {
        let area = clip.intersect(screen);
        let at = format!("{:.0},{:.0}", r.left(), r.top());
        if r.right() > area.right() + 2.0 || r.left() < area.left() - 2.0 {
            out.push(format!("  CUT      {at} {:?} by {:.0}", short(text), (r.right() - area.right()).max(area.left() - r.left())));
        }
        if *elided {
            out.push(format!("  SHORT    {at} {:?}", short(text)));
        }
        for (other, o, c, _) in &placed[..i] {
            let x = r.intersect(*o);
            if c == clip && other != text && x.width() > 2.0 && x.height() > 3.0 && x.intersects(*clip) {
                out.push(format!("  OVERLAP  {at} {:?} on {:?}", short(text), short(other)));
            }
        }
    }
    out
}

fn parse_key(text: &str) -> Option<(Modifiers, Key)> {
    let mut m = Modifiers::NONE;
    let mut parts: Vec<&str> = text.split('+').collect();
    let key = Key::from_name(parts.pop()?)?;
    for p in parts {
        match p.to_ascii_lowercase().as_str() {
            "ctrl" => (m.ctrl, m.command) = (true, true),
            "shift" => m.shift = true,
            "alt" => m.alt = true,
            _ => return None,
        }
    }
    Some((m, key))
}

impl Script {
    pub fn from_env() -> Option<Self> {
        let path = PathBuf::from(crate::devshot::dev_var("SQLVANTA_DEV_SCRIPT")?);
        let text = std::fs::read_to_string(&path).ok()?;
        let steps = text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')).map(String::from).collect();
        let log = File::create(path.with_extension("log")).ok()?;
        let resume = Instant::now() + Duration::from_secs(4);
        let (frames, texts, placed) = (VecDeque::new(), Vec::new(), Vec::new());
        Some(Self { path, log, steps, frames, texts, placed, resume, tried: None, failures: 0, closing: false, font: None })
    }

    fn say(&mut self, line: &str) {
        let _ = writeln!(self.log, "{line}");
    }

    fn find(&self, target: &str) -> Option<Pos2> {
        if let Some(at) = target.strip_prefix('@') {
            let (x, y) = at.split_once(',')?;
            return Some(Pos2::new(x.trim().parse().ok()?, y.trim().parse().ok()?));
        }
        let exact = self.texts.iter().rev().find(|t| t.0.trim() == target);
        exact.or_else(|| self.texts.iter().rev().find(|t| t.0.contains(target))).map(|t| t.1.center())
    }

    fn click(&mut self, at: Pos2, button: PointerButton, modifiers: Modifiers, count: usize) {
        let press = |pressed| Event::PointerButton { pos: at, button, pressed, modifiers };
        self.frames.push_back((modifiers, vec![Event::PointerMoved(at)]));
        for _ in 0..count {
            self.frames.push_back((modifiers, vec![press(true)]));
            self.frames.push_back((modifiers, vec![press(false)]));
        }
    }

    /// Run one step; `Err` = the target is not there (yet).
    fn step(&mut self, line: &str, ctx: &egui::Context) -> Result<u64, String> {
        let (verb, arg) = line.split_once(' ').unwrap_or((line, ""));
        let arg = arg.trim();
        let missing = || format!("'{arg}' is not on screen");
        let (modifiers, verb) = match verb.rsplit_once('+') {
            Some((m, v)) => (parse_key(&format!("{m}+A")).ok_or("unknown modifier")?.0, v),
            None => (Modifiers::NONE, verb),
        };
        match verb {
            "click" => self.click(self.find(arg).ok_or_else(missing)?, PointerButton::Primary, modifiers, 1),
            "dclick" => self.click(self.find(arg).ok_or_else(missing)?, PointerButton::Primary, modifiers, 2),
            "rclick" => self.click(self.find(arg).ok_or_else(missing)?, PointerButton::Secondary, modifiers, 1),
            "move" => {
                let at = self.find(arg).ok_or_else(missing)?;
                self.frames.push_back((modifiers, vec![Event::PointerMoved(at)]));
            }
            "drag" => {
                let (a, b) = arg.split_once(" -> ").ok_or("drag needs 'a -> b'")?;
                let (a, b) = (self.find(a).ok_or_else(missing)?, self.find(b).ok_or_else(missing)?);
                let button = |pos, pressed| Event::PointerButton { pos, button: PointerButton::Primary, pressed, modifiers };
                self.frames.push_back((modifiers, vec![Event::PointerMoved(a)]));
                self.frames.push_back((modifiers, vec![button(a, true)]));
                for i in 1..=10 {
                    self.frames.push_back((modifiers, vec![Event::PointerMoved(a + (b - a) * (i as f32 / 10.0))]));
                }
                self.frames.push_back((modifiers, vec![button(b, false)]));
            }
            "key" => {
                let (m, key) = parse_key(arg).ok_or("unknown key")?;
                let press = |pressed| Event::Key { key, physical_key: None, pressed, repeat: false, modifiers: m };
                self.frames.push_back((m, vec![press(true)]));
                self.frames.push_back((m, vec![press(false)]));
            }
            "type" => self.frames.push_back((modifiers, vec![Event::Text(arg.into())])),
            "wait" => return arg.parse().map_err(|_| "wait needs milliseconds".into()),
            "expect" => {
                self.find(arg).ok_or_else(missing)?;
            }
            "absent" => {
                if self.find(arg).is_some() {
                    return Err(format!("'{arg}' is on screen"));
                }
            }
            "size" => {
                let (w, h) = arg.split_once(',').ok_or("size needs w,h")?;
                let size = egui::vec2(w.trim().parse().map_err(|_| "bad size")?, h.trim().parse().map_err(|_| "bad size")?);
                ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(size));
                return Ok(700);
            }
            "font" => {
                self.font = Some(arg.parse().map_err(|_| "font needs a size")?);
                return Ok(500);
            }
            "audit" => {
                let found = audit(&self.placed, ctx.content_rect());
                self.say(&format!("== {arg}: {}", found.len()));
                if !found.is_empty() {
                    self.say(&found.join("\n"));
                }
            }
            "dump" => {
                let all: Vec<String> = self.texts.iter().map(|t| format!("  {:?} {:?}", t.1.center(), t.0)).collect();
                self.say(&all.join("\n"));
            }
            "shot" => {
                let file = self.path.with_file_name(format!("{arg}.png"));
                let repaint = ctx.clone();
                ctx.request_screenshot(move |img| {
                    let rgba: Vec<u8> = img.pixels().iter().flat_map(|p| p.to_array()).collect();
                    let _ = crate::devshot::write_png(&file, img.resolution()[0] as u32, img.resolution()[1] as u32, &rgba);
                    repaint.request_repaint();
                });
                return Ok(700);
            }
            _ => return Err("unknown step".into()),
        }
        Ok(150)
    }

    pub fn input(&mut self, ctx: &egui::Context, raw: &mut egui::RawInput) {
        ctx.request_repaint();
        raw.focused = true;
        raw.events.clear();
        if let Some((modifiers, events)) = self.frames.pop_front() {
            raw.events.push(Event::ModifiersChanged(modifiers));
            raw.events.extend(events);
            return;
        }
        raw.events.push(Event::ModifiersChanged(Modifiers::NONE));
        if self.closing || Instant::now() < self.resume {
            return;
        }
        let Some(line) = self.steps.pop_front() else {
            let n = self.failures;
            self.say(&format!("DONE, {n} failed"));
            self.closing = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        };
        match self.step(&line, ctx) {
            Ok(ms) => {
                self.say(&format!("ok    {line}"));
                self.tried = None;
                self.resume = Instant::now() + Duration::from_millis(ms);
            }
            Err(e) if self.tried.get_or_insert_with(Instant::now).elapsed() > PATIENCE => {
                self.say(&format!("FAIL  {line}: {e}"));
                self.failures += 1;
                self.tried = None;
            }
            Err(_) => self.steps.push_front(line),
        }
    }

    pub fn output(&mut self, output: &egui::FullOutput) {
        self.texts.clear();
        self.placed.clear();
        for s in &output.shapes {
            collect(&s.shape, s.clip_rect, &mut self.texts);
            place(&s.shape, s.clip_rect, &mut self.placed);
        }
    }
}
