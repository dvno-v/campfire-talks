//! Headless Campfire server for a VPS or an always-on machine. The server
//! manager app embeds the same library instead of running this binary.

use std::net::SocketAddr;
use std::path::PathBuf;

use campfire_server::proto::encode_fingerprint;
use campfire_server::{Config, DEFAULT_PORT};
use clap::Parser;

#[derive(Parser)]
#[command(
    name = "campfire-server",
    version,
    about = "Run a Campfire chat server"
)]
struct Args {
    /// Directory for the database and the server's identity.
    #[arg(long, default_value = "campfire-data")]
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

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt().with_target(false).init();
    let args = Args::parse();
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
