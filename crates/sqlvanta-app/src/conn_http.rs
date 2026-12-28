//! The HTTP page of the connection dialog: the tunnel script's address and
//! key, and saving the script to upload.

use crate::i18n::tr;
use egui::RichText;
use sqlvanta_core::http_tunnel;
use sqlvanta_core::profile::ConnectionProfile;
use zeroize::Zeroizing;

use crate::theme;

/// What the last "Save tunnel script…" did.
pub type Saved = Option<Result<String, String>>;

/// `locked`: the address comes from a team file that is not edited here; the
/// key stays the person's own.
pub fn ui(ui: &mut egui::Ui, d: &mut ConnectionProfile, key: &mut Zeroizing<String>, saved: &mut Saved, locked: bool) {
    if ui.add_enabled(!locked, egui::Checkbox::new(&mut d.http_tunnel.enabled, tr("Use HTTP tunneling"))).changed() && d.http_tunnel.enabled
    {
        d.ssh.enabled = false;
    }
    ui.add_space(4.0);
    let note = tr("For a database whose port is closed, such as on shared web hosting: a PHP script on the web server passes the \
                connection on.");
    ui.add(egui::Label::new(RichText::new(note).small().color(theme::muted(ui))).wrap());
    if !d.http_tunnel.enabled {
        return;
    }
    ui.add_space(4.0);
    egui::Grid::new("http_form").num_columns(2).spacing([12.0, 7.0]).show(ui, |ui| {
        let label = ui.label(tr("Script address")).id;
        let edit = egui::TextEdit::singleline(&mut d.http_tunnel.url)
            .hint_text(format!("https://example.com/{}", http_tunnel::FILE_NAME))
            .desired_width(330.0);
        ui.add_enabled(!locked, edit).labelled_by(label);
        ui.end_row();
        let label = ui.label(tr("Tunnel key")).id;
        ui.add(egui::TextEdit::singleline(&mut **key).password(true).hint_text(tr("made when the script is saved")).desired_width(330.0))
            .labelled_by(label);
        ui.end_row();
        ui.label("");
        if ui.button(tr("Save tunnel script…")).clicked() {
            *saved = save(d, key);
        }
        ui.end_row();
    });
    match saved {
        Some(Ok(m)) => {
            ui.add(egui::Label::new(RichText::new(m.as_str()).color(theme::success())).wrap());
        }
        Some(Err(e)) => {
            ui.add(egui::Label::new(RichText::new(e.as_str()).color(theme::danger())).wrap());
        }
        None => {}
    }
    ui.add_space(6.0);
    for step in [
        tr("1. On the Server page, enter the database's host and port as the web server reaches it (often localhost)."),
        tr("2. Save the tunnel script and upload it to the web server."),
        tr("3. Enter its https:// address here and press Test connection."),
    ] {
        ui.add(egui::Label::new(step).wrap());
    }
    ui.add_space(4.0);
    let note = tr("The script holds the key and reaches only that host and port: keep it private, and delete it from the server when it \
                is no longer used. Each open connection occupies one PHP process of the web server. Plain http:// is accepted for \
                this computer only.");
    ui.add(egui::Label::new(RichText::new(note).small().color(theme::muted(ui))).wrap());
}

/// Ask where to save the script; `None` when the person gave up.
fn save(d: &ConnectionProfile, key: &mut Zeroizing<String>) -> Saved {
    let made = if key.trim().is_empty() { http_tunnel::new_key() } else { Zeroizing::new(key.trim().to_string()) };
    let text = match http_tunnel::script(&made, &d.host, d.port) {
        Ok(t) => t,
        Err(e) => return Some(Err(e.to_string())),
    };
    let dialog = rfd::FileDialog::new().add_filter(tr("PHP script"), &["php"]).set_file_name(http_tunnel::FILE_NAME);
    let path = crate::devshot::save_dialog(dialog, http_tunnel::FILE_NAME)?;
    if let Err(e) = std::fs::write(&path, text.as_bytes()) {
        return Some(Err(tr!("Cannot write {path}: {e}", path = path.display(), e = e)));
    }
    *key = made;
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    Some(Ok(tr!(
        "Saved {name}, for {host}:{port}. Upload it, then enter its address above.",
        name = name,
        host = d.host.trim(),
        port = d.port
    )))
}
