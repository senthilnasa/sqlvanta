//! `sqlvanta-cli mcp`: the server for AI apps over standard input and output,
//! and the commands that say which connections they may use.

use std::io::{self, BufRead, Read, Write};
use std::path::Path;

use anyhow::{anyhow, Result};
use clap::Subcommand;
use sqlvanta_core::config;
use sqlvanta_core::mcp::access::Rights;
use sqlvanta_core::mcp::connect::{App, Places, Server};
use sqlvanta_core::mcp::{access, activity, server};
use tokio::sync::mpsc;

/// Longest accepted message.
const LINE_LIMIT: u64 = 4 << 20;

#[derive(Subcommand)]
pub enum McpCommand {
    /// Let AI apps use a connection: read only, unless --write.
    Allow {
        connection: String,
        /// Also let them change everything: edit, delete, create and drop.
        #[arg(long)]
        write: bool,
        /// Also let them do some of it, for example --can edit,create.
        #[arg(long, value_name = "WHAT", conflicts_with = "write", value_parser = Rights::parse)]
        can: Option<Rights>,
    },
    /// Take a connection away from AI apps.
    Deny { connection: String },
    /// List the connections and what AI apps may do with them.
    List,
    /// Add SQLvanta to an AI app on this computer. No API key is needed.
    Connect {
        /// claude-desktop, claude-code, chatgpt (also Codex), cursor or vscode.
        #[arg(value_parser = app)]
        app: App,
    },
    /// Take SQLvanta away from an AI app.
    Disconnect {
        #[arg(value_parser = app)]
        app: App,
    },
    /// Print what to add to the configuration of AI apps.
    Config,
}

fn app(name: &str) -> Result<App, String> {
    App::from_name(name).ok_or_else(|| "use claude-desktop, claude-code, chatgpt, cursor or vscode".into())
}

pub async fn run(command: Option<McpCommand>) -> Result<()> {
    let dir = config::data_dir()?;
    match command {
        None => serve(&dir).await?,
        Some(McpCommand::Allow { connection, write, can }) => {
            let rights = if write { Rights::ALL } else { can.unwrap_or_default() };
            let p = access::allow(&dir, &connection, rights)?;
            println!("AI apps now have this access to '{}' ({}): {}.", p.name, p.engine.label(), rights.describe());
            println!("What the database user may do, they may do: a user with few rights is the safest.");
        }
        Some(McpCommand::Deny { connection }) => {
            access::deny(&dir, &connection)?;
            println!("AI apps may no longer use '{connection}'.");
        }
        Some(McpCommand::List) => {
            let allowed = access::allowed(&dir)?;
            for c in access::candidates(&dir)? {
                let level = allowed.iter().find(|a| a.0.profile.id == c.profile.id).map_or("off".into(), |a| a.1.describe());
                let origin = if c.origin.is_empty() { String::new() } else { format!(" ({})", c.origin) };
                println!("{:<24} {:<10} {level}{origin}", c.profile.name, c.profile.engine.label());
            }
            println!("Activity log: {}", activity::path(&dir).display());
        }
        Some(McpCommand::Connect { app }) => {
            let places = Places::current().ok_or_else(|| anyhow!("there is no home folder"))?;
            app.connect(&places, &Server::current())?;
            println!("{} is connected. Close it completely and start it again.", app.label());
            if access::allowed(&dir)?.is_empty() {
                println!("It cannot use any connection yet: sqlvanta-cli mcp allow \"name of a connection\"");
            }
        }
        Some(McpCommand::Disconnect { app }) => {
            let places = Places::current().ok_or_else(|| anyhow!("there is no home folder"))?;
            app.disconnect(&places)?;
            println!("{} is disconnected. It notices this after a restart.", app.label());
        }
        Some(McpCommand::Config) => {
            let Server { cli, data_dir } = Server::current();
            for (app, text) in access::client_configs(&cli, data_dir.as_deref()) {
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
