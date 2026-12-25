//! E-mail notifications of jobs (SMTP with TLS and login).

use lettre::message::header::ContentType;
use lettre::message::{Attachment as MimeAttachment, Mailbox, MultiPart, SinglePart};
use lettre::transport::smtp::authentication::Credentials;
use lettre::{AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor};
use serde::{Deserialize, Serialize};

use crate::{Error, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotifyWhen {
    #[default]
    Never,
    OnError,
    Always,
    /// For queries: when they return rows. A failed run is mailed too.
    OnRows,
}

impl NotifyWhen {
    pub const ALL: [NotifyWhen; 4] = [NotifyWhen::Never, NotifyWhen::OnError, NotifyWhen::Always, NotifyWhen::OnRows];
    pub fn label(self) -> &'static str {
        match self {
            NotifyWhen::Never => "Never",
            NotifyWhen::OnError => "Only on error",
            NotifyWhen::Always => "Always",
            NotifyWhen::OnRows => "Only when the query returns rows",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Security {
    /// No encryption (port 25, local relays).
    None,
    #[default]
    StartTls,
    /// TLS from the first byte (port 465).
    Tls,
}

impl Security {
    pub const ALL: [Security; 3] = [Security::StartTls, Security::Tls, Security::None];
    pub fn label(self) -> &'static str {
        match self {
            Security::StartTls => "STARTTLS",
            Security::Tls => "SSL / TLS",
            Security::None => "None",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubjectDate {
    #[default]
    None,
    Date,
    DateTime,
}

impl SubjectDate {
    pub const ALL: [SubjectDate; 3] = [SubjectDate::None, SubjectDate::Date, SubjectDate::DateTime];
    pub fn label(self) -> &'static str {
        match self {
            SubjectDate::None => "No date",
            SubjectDate::Date => "YYYY-MM-DD",
            SubjectDate::DateTime => "YYYY-MM-DD HH:MM:SS",
        }
    }
}

/// Where and when to send mail. The password is not part of it: it comes from
/// `password_env` or the operating system's credential store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MailSettings {
    pub when: NotifyWhen,
    pub host: String,
    pub port: u16,
    pub security: Security,
    /// Empty = the server needs no login.
    pub user: String,
    /// Environment variable holding the password (optional).
    pub password_env: String,
    pub from_name: String,
    pub from_email: String,
    pub reply_to: String,
    /// Several addresses are separated by commas or semicolons.
    pub to: String,
    pub cc: String,
    pub bcc: String,
    pub subject: String,
    pub subject_date: SubjectDate,
}

impl Default for MailSettings {
    fn default() -> Self {
        Self {
            when: NotifyWhen::Never,
            host: String::new(),
            port: 587,
            security: Security::StartTls,
            user: String::new(),
            password_env: String::new(),
            from_name: String::new(),
            from_email: String::new(),
            reply_to: String::new(),
            to: String::new(),
            cc: String::new(),
            bcc: String::new(),
            subject: String::new(),
            subject_date: SubjectDate::None,
        }
    }
}

impl MailSettings {
    /// Is a mail due for a run that did or did not fail, and whose queries
    /// returned this many rows?
    pub fn wants(&self, failed: bool, rows: usize) -> bool {
        match self.when {
            NotifyWhen::Never => false,
            NotifyWhen::OnError => failed,
            NotifyWhen::Always => true,
            NotifyWhen::OnRows => failed || rows > 0,
        }
    }

    /// Key of the SMTP password in the credential store.
    pub fn secret_key(&self) -> String {
        format!("smtp:{}@{}", self.user, self.host)
    }

    /// The subject, with `fallback` when empty and the date when asked for.
    pub fn full_subject(&self, fallback: &str) -> String {
        let base = if self.subject.trim().is_empty() { fallback } else { self.subject.trim() };
        let now = chrono::Local::now();
        match self.subject_date {
            SubjectDate::None => base.to_string(),
            SubjectDate::Date => format!("{base} {}", now.format("%Y-%m-%d")),
            SubjectDate::DateTime => format!("{base} {}", now.format("%Y-%m-%d %H:%M:%S")),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Attachment {
    pub name: String,
    pub mime: &'static str,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, Default)]
pub struct Mail {
    pub subject: String,
    pub text: String,
    pub html: Option<String>,
    pub attachments: Vec<Attachment>,
}

fn mailbox(address: &str) -> Result<Mailbox> {
    address.trim().parse().map_err(|_| Error::invalid(format!("'{}' is not an e-mail address", address.trim())))
}

fn mailboxes(list: &str) -> Result<Vec<Mailbox>> {
    list.split([',', ';']).map(str::trim).filter(|a| !a.is_empty()).map(mailbox).collect()
}

fn build(s: &MailSettings, mail: &Mail) -> Result<Message> {
    let mut from = mailbox(&s.from_email)?;
    if !s.from_name.trim().is_empty() {
        from.name = Some(s.from_name.trim().to_string());
    }
    let mut b = Message::builder().from(from).subject(mail.subject.replace(['\r', '\n'], " "));
    if !s.reply_to.trim().is_empty() {
        b = b.reply_to(mailbox(&s.reply_to)?);
    }
    let (to, cc, bcc) = (mailboxes(&s.to)?, mailboxes(&s.cc)?, mailboxes(&s.bcc)?);
    if to.is_empty() && cc.is_empty() && bcc.is_empty() {
        return Err(Error::invalid("Give at least one recipient"));
    }
    for m in to {
        b = b.to(m);
    }
    for m in cc {
        b = b.cc(m);
    }
    for m in bcc {
        b = b.bcc(m);
    }
    let text = SinglePart::plain(mail.text.clone());
    let body = match &mail.html {
        Some(html) => MultiPart::alternative().singlepart(text).singlepart(SinglePart::html(html.clone())),
        None => MultiPart::mixed().singlepart(text),
    };
    let mut all = MultiPart::mixed().multipart(body);
    for a in &mail.attachments {
        let mime = ContentType::parse(a.mime).map_err(|e| Error::invalid(e.to_string()))?;
        all = all.singlepart(MimeAttachment::new(a.name.clone()).body(a.data.clone(), mime));
    }
    b.multipart(all).map_err(|e| Error::invalid(format!("Cannot build the mail: {e}")))
}

/// Send `mail`. `password` is used when a user name is set.
pub async fn send(s: &MailSettings, password: Option<&str>, mail: &Mail) -> Result<()> {
    let host = s.host.trim();
    if host.is_empty() {
        return Err(Error::invalid("Give the SMTP server"));
    }
    let message = build(s, mail)?;
    let smtp = |e: lettre::transport::smtp::Error| Error::invalid(format!("SMTP: {e}"));
    let mut t = match s.security {
        Security::Tls => AsyncSmtpTransport::<Tokio1Executor>::relay(host).map_err(smtp)?,
        Security::StartTls => AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(host).map_err(smtp)?,
        Security::None => {
            if !s.user.is_empty() && !matches!(host, "localhost" | "127.0.0.1" | "::1") {
                return Err(Error::invalid(
                    "A login without encryption would send the password in clear text: choose STARTTLS or SSL / TLS",
                ));
            }
            AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(host)
        }
    }
    .port(s.port)
    .timeout(Some(std::time::Duration::from_secs(60)));
    if !s.user.is_empty() {
        let password = password.ok_or_else(|| Error::invalid(format!("No password for the SMTP user {}", s.user)))?;
        t = t.credentials(Credentials::new(s.user.clone(), password.to_string()));
    }
    t.build().send(message).await.map_err(smtp)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recipients_and_subject() {
        assert_eq!(mailboxes("a@x.org, b@x.org; Cee <c@x.org>;").unwrap().len(), 3);
        assert!(mailboxes("nobody").is_err());
        let s = MailSettings { subject_date: SubjectDate::Date, ..Default::default() };
        let full = s.full_subject("Job x");
        assert!(full.starts_with("Job x 2") && full.len() == "Job x ".len() + 10, "{full}");
        assert!(build(&MailSettings { from_email: "a@x.org".into(), ..Default::default() }, &Mail::default()).is_err());
    }

    #[test]
    fn when_to_send() {
        let mut s = MailSettings::default();
        assert!(!s.wants(true, 1));
        s.when = NotifyWhen::OnError;
        assert!(s.wants(true, 0) && !s.wants(false, 1));
        s.when = NotifyWhen::Always;
        assert!(s.wants(false, 0));
        s.when = NotifyWhen::OnRows;
        assert!(s.wants(false, 1) && s.wants(true, 0) && !s.wants(false, 0));
    }
}
