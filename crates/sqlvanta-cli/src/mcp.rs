//! `sqlvanta-cli mcp`: the server for AI apps over standard input and output,
//! and the commands that say which connections they may use.

use std::io::{self, BufRead, Read, Write};
use std::path::Path;

use anyhow::Result;
use clap::Subcommand;
use sqlvanta_core::config;
use sqlvanta_core::mcp::{access, activity, server};
use tokio::sync::mpsc;

/// Longest accepted message.
const LINE_LIMIT: u64 = 4 << 20;

#[derive(Subcommand)]
pub enum McpCommand {
    /// Let AI apps use a connection: read only, unless --write.
    Allow {
        connection: String,
        /// Also let them change data and schema.
        #[arg(long)]
        write: bool,
    },
    /// Take a connection away from AI apps.
    Deny { connection: String },
    /// List the connections and what AI apps may do with them.
    List,
    /// Print what to add to the configuration of AI apps.
    Config,
}

pub async fn run(command: Option<McpCommand>) -> Result<()> {
    let dir = config::data_dir()?;
    match command {
        None => serve(&dir).await?,
        Some(McpCommand::Allow { connection, write }) => {
            let p = access::allow(&dir, &connection, write)?;
            let what = if write { "read and change" } else { "read" };
            println!("AI apps may now {what} '{}' ({}).", p.name, p.engine.label());
            println!("What the database user may do, they may do: a user with few rights is the safest.");
        }
        Some(McpCommand::Deny { connection }) => {
            access::deny(&dir, &connection)?;
            println!("AI apps may no longer use '{connection}'.");
        }
        Some(McpCommand::List) => {
            let allowed = access::allowed(&dir)?;
            for c in access::candidates(&dir)? {
                let level = match allowed.iter().find(|a| a.0.profile.id == c.profile.id) {
                    None => "off",
                    Some((_, true)) => "read and write",
                    Some(_) => "read only",
                };
                let origin = if c.origin.is_empty() { String::new() } else { format!(" ({})", c.origin) };
                println!("{:<24} {:<10} {level}{origin}", c.profile.name, c.profile.engine.label());
            }
            println!("Activity log: {}", activity::path(&dir).display());
        }
        Some(McpCommand::Config) => {
            let cli = std::env::current_exe().map(|e| access::cli_path(&e)).unwrap_or_else(|_| "sqlvanta-cli".into());
            let variable = std::env::var(config::ENV_DATA_DIR).ok().filter(|v| !v.trim().is_empty());
            for (app, text) in access::client_configs(&cli, variable.as_deref()) {
                println!("# {app}\n{text}\n");
            }
        }
    }
    Ok(())
}

/// One line without its end; `None` at the end of the input.
fn read_line(input: &mut impl BufRead) -> io::Result<Option<Result<String, String>>> {
    let mut line = Vec::new();
    if input.by_ref().take(LINE_LIMIT).read_until(b'\n', &mut line)? == 0 {
        return Ok(None);
    }
    if line.len() as u64 == LINE_LIMIT && line.last() != Some(&b'\n') {
        // Skip the rest of it.
        let mut rest = Vec::new();
        while rest.last() != Some(&b'\n') {
            rest.clear();
            if input.by_ref().take(LINE_LIMIT).read_until(b'\n', &mut rest)? == 0 {
                break;
            }
        }
        return Ok(Some(Err("The message is too long".into())));
    }
    Ok(Some(String::from_utf8(line).map(|l| l.trim_end().to_string()).map_err(|_| "The message is not UTF-8".into())))
}

async fn serve(dir: &Path) -> Result<()> {
    let (lines, input) = mpsc::channel(64);
    let (out, mut messages) = mpsc::unbounded_channel::<String>();
    // Threads of their own: reading the standard input cannot be interrupted.
    std::thread::spawn(move || {
        let mut stdin = io::stdin().lock();
        while let Ok(Some(line)) = read_line(&mut stdin) {
            if lines.blocking_send(line).is_err() {
                break;
            }
        }
    });
    // Nothing else writes to the standard output.
    let writer = std::thread::spawn(move || {
        let mut stdout = io::stdout().lock();
        while let Some(message) = messages.blocking_recv() {
            if writeln!(stdout, "{message}").and_then(|()| stdout.flush()).is_err() {
                std::process::exit(0);
            }
        }
    });
    server::serve(dir, input, out).await;
    let _ = writer.join();
    Ok(())
}
