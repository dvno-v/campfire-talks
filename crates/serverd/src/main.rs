//! Headless Campfire server for a VPS or an always-on machine. The server
//! manager app embeds the same library instead of running this binary.

use std::net::SocketAddr;
use std::path::PathBuf;

use anyhow::Context;
use campfire_server::proto::encode_fingerprint;
use campfire_server::{Config, DEFAULT_PORT, backup};
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(
    name = "campfire-server",
    version,
    about = "Run a Campfire chat server"
)]
struct Args {
    #[command(subcommand)]
    command: Option<Command>,
    /// Directory for the database and the server's identity.
    #[arg(long, default_value = "campfire-data", global = true)]
    data_dir: PathBuf,
    /// UDP address to listen on.
    #[arg(long, default_value_t = SocketAddr::from(([0, 0, 0, 0], DEFAULT_PORT)))]
    listen: SocketAddr,
    /// Public host name or IP address friends will connect to.
    #[arg(long, default_value = "localhost")]
    advertise: String,
    /// Server name shown in the app. Only used when the server is created.
    #[arg(long, default_value = "Campfire")]
    name: String,
}

#[derive(Subcommand)]
enum Command {
    /// Write an encrypted backup of the server. Safe while it runs.
    Backup {
        /// Where to write the backup, e.g. friends-2026-12-05.campfire-backup
        #[arg(long)]
        to: PathBuf,
    },
    /// Replace the server's data with a backup. Stop the server first; the
    /// data it replaces is kept beside it.
    Restore {
        /// The backup file.
        backup: PathBuf,
    },
    /// Print a new invite link. Works while the server runs.
    Invite {
        /// Host name or IP address friends connect to, as for --advertise.
        #[arg(long)]
        advertise: String,
        /// The server's UDP port.
        #[arg(long, default_value_t = DEFAULT_PORT)]
        port: u16,
        /// How many people can use it.
        #[arg(long, default_value_t = 10)]
        uses: u32,
        /// How many days it works.
        #[arg(long, default_value_t = 7)]
        days: u64,
    },
}

/// From CAMPFIRE_BACKUP_PASSPHRASE, or asked for without echoing.
fn passphrase(confirm: bool) -> anyhow::Result<String> {
    if let Ok(passphrase) = std::env::var("CAMPFIRE_BACKUP_PASSPHRASE") {
        return Ok(passphrase);
    }
    let first = rpassword::prompt_password("Backup passphrase: ")?;
    if confirm && rpassword::prompt_password("Again, to be sure: ")? != first {
        anyhow::bail!("the passphrases don't match");
    }
    Ok(first)
}

fn run_command(command: Command, data_dir: &std::path::Path) -> anyhow::Result<()> {
    match command {
        Command::Backup { to } => {
            let passphrase = passphrase(true)?;
            let size = backup::create(data_dir, &to, &passphrase)?;
            println!(
                "Wrote {} ({} bytes). Keep the passphrase safe: without it the backup can't be opened.",
                to.display(),
                size
            );
        }
        Command::Restore { backup: file } => {
            let passphrase = passphrase(false)?;
            let info = backup::inspect(&file, &passphrase)?;
            let kept = backup::restore(&file, &passphrase, data_dir)
                .context("restoring; is the server stopped?")?;
            println!(
                "Restored \"{}\" into {}.",
                info.server_name,
                data_dir.display()
            );
            if let Some(kept) = kept {
                println!("The data it replaced is in {}.", kept.display());
            }
        }
        Command::Invite {
            advertise,
            port,
            uses,
            days,
        } => {
            let link = campfire_server::create_invite_offline(
                data_dir,
                &advertise,
                port,
                uses,
                std::time::Duration::from_secs(days * 24 * 60 * 60),
            )?;
            println!("{link}");
        }
    }
    Ok(())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt().with_target(false).init();
    let args = Args::parse();
    if let Some(command) = args.command {
        return run_command(command, &args.data_dir);
    }
    let server = campfire_server::start(Config {
        data_dir: args.data_dir,
        listen: args.listen,
        advertise_host: args.advertise,
        server_name: args.name,
    })
    .await?;

    println!("Campfire is running on UDP {}", server.local_addr);
    println!(
        "Server fingerprint: {}",
        encode_fingerprint(&server.fingerprint)
    );
    if let Some(invite) = &server.owner_invite {
        println!();
        println!("Create the owner account with this one-time link:");
        println!();
        println!("    {invite}");
        println!();
        println!("A new link is printed on every start until someone uses it.");
    }

    shutdown_signal().await?;
    println!("Shutting down…");
    server.shutdown().await;
    Ok(())
}

async fn shutdown_signal() -> std::io::Result<()> {
    #[cfg(unix)]
    {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result,
            _ = terminate.recv() => Ok(()),
        }
    }
    #[cfg(not(unix))]
    {
        tokio::signal::ctrl_c().await
    }
}
