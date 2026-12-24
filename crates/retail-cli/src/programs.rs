//! `retail server installer` and `retail server programs`: installers with an
//! invite inside, and the programs they are made of.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use clap::Subcommand;
use retail_client::server::CLIENTS;
use retail_proto::api::{ClientFiles, ServerInvite, ServerStatus};

use crate::Client;

#[derive(Subcommand)]
pub enum ProgramsCmd {
    /// Get the programs for a system from the official release now, rather
    /// than with the first installer
    Fetch { system: String },
    /// Give this server programs built elsewhere: retail-tray, retaild,
    /// retail, retail-app (and wintun.dll for Windows)
    Add {
        system: String,
        #[arg(required = true)]
        files: Vec<PathBuf>,
    },
}

/// `<os>-<arch>` for what people call it
fn variant(system: &str) -> Result<&'static str> {
    let s = system.trim().to_ascii_lowercase();
    let id = match s.as_str() {
        "windows" | "win" => "windows-x86_64",
        "linux" => "linux-x86_64",
        "linux-arm64" => "linux-aarch64",
        "mac" | "macos" => "macos-aarch64",
        "mac-intel" | "macos-intel" => "macos-x86_64",
        other => other,
    };
    (CLIENTS.iter().map(|(v, _)| *v))
        .find(|v| *v == id)
        .with_context(|| {
            let all: Vec<_> = CLIENTS.iter().map(|(v, _)| *v).collect();
            format!("no system {system}; there are {}", all.join(", "))
        })
}

/// A named invite by id or name: only those have a code to put in an installer
fn invite<'a>(st: &'a ServerStatus, which: &str) -> Result<&'a ServerInvite> {
    let named = || st.invites.iter().filter(|i| i.name.is_some());
    (named().find(|i| i.name.as_deref() == Some(which)))
        .or_else(|| named().find(|i| i.id.to_string() == which))
        .with_context(|| {
            format!("no named invite {which} (`retail server invite --name NAME` makes one)")
        })
}

pub async fn installer(
    client: &Client,
    api: &str,
    which: &str,
    system: &str,
    to: Option<PathBuf>,
) -> Result<()> {
    let variant = variant(system)?;
    let st: ServerStatus = client.get("/server").await?;
    let id = invite(&st, which)?.id;
    let api = api.parse().context("--api takes an address and port")?;
    let dir = to.unwrap_or_else(|| PathBuf::from("."));
    eprintln!("preparing the installer; the first one for another system takes a while");
    let work = move || retail_client::server::package(api, id, variant, &dir);
    let path = (tokio::task::spawn_blocking(work).await?).map_err(anyhow::Error::msg)?;
    println!("{}", path.display());
    eprintln!("Send it to the person joining; running it is all they do.");
    eprintln!("It holds the invite's code: whoever has the file can join.");
    Ok(())
}

pub async fn run(client: &Client, cmd: Option<ProgramsCmd>) -> Result<()> {
    let list: Vec<ClientFiles> = match cmd {
        None => client.get("/server/clients").await?,
        Some(ProgramsCmd::Fetch { system }) => {
            let path = format!("/server/clients/{}/fetch", variant(&system)?);
            client.post::<(), _>(&path, None).await?
        }
        Some(ProgramsCmd::Add { system, files }) => {
            let variant = variant(&system)?;
            for f in &files {
                add(client, variant, f).await?;
                println!("added {}", f.display());
            }
            client.get("/server/clients").await?
        }
    };
    for c in list {
        println!("{:<16} {:<24} {}", c.id, c.label, state(&c));
    }
    Ok(())
}

async fn add(client: &Client, variant: &str, file: &Path) -> Result<()> {
    let name = (file.file_name().and_then(|n| n.to_str())).filter(|n| {
        n.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
    });
    let Some(name) = name else {
        bail!("{} is none of the programs", file.display());
    };
    let bytes = std::fs::read(file).with_context(|| format!("reading {}", file.display()))?;
    let req = client.change::<()>(&format!("/server/clients/{variant}/{name}"), None)?;
    client.answer(req.body(bytes)).await?;
    Ok(())
}

fn state(c: &ClientFiles) -> String {
    match (c.missing.is_empty(), c.fetchable) {
        (true, _) => "ready".into(),
        (false, true) => "comes from the official release when needed".into(),
        (false, false) => format!("lacks {}", c.missing.join(", ")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn systems_go_by_their_usual_names() {
        assert_eq!(variant("Mac").unwrap(), "macos-aarch64");
        assert_eq!(variant("linux-aarch64").unwrap(), "linux-aarch64");
        assert!(variant("beos").is_err());
    }

    #[test]
    fn only_named_invites_have_installers() {
        let mut st = ServerStatus::default();
        for (id, name) in [(1, None), (2, Some("family")), (3, Some("2"))] {
            let i = serde_json::json!({"id": id, "reusable": true, "used": false,
                "expires_at": 0, "created_at": 0, "name": name, "uses": 0});
            st.invites.push(serde_json::from_value(i).unwrap());
        }
        assert_eq!(invite(&st, "family").unwrap().id, 2);
        assert_eq!(invite(&st, "2").unwrap().id, 3, "a name before a number");
        assert!(invite(&st, "1").is_err());
    }
}
