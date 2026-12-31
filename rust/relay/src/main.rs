use std::ffi::OsStr;
use std::net::SocketAddr;
use std::path::Path;

use tokio::net::TcpListener;

/// Provisions relay accounts and serves HTTP behind the configured HTTPS entry point.
#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    match args.as_slice() {
        [command, database, name] if command == "create-account" => {
            let key = opencodex_relay::create_account(Path::new(database), utf8(name)?)?;
            println!("{key}");
        }
        [command, database, origin, listen] if command == "serve" => {
            let address: SocketAddr = utf8(listen)?.parse()?;
            if !address.ip().is_loopback() {
                return Err(
                    "Bind the relay to loopback and use an HTTPS reverse proxy for remote access."
                        .into(),
                );
            }
            let router = opencodex_relay::router(Path::new(database), utf8(origin)?)?;
            let listener = TcpListener::bind(address).await?;
            eprintln!("OpenCodexUI relay listening on {}", listener.local_addr()?);
            tokio::select! {
                result = axum::serve(listener, router) => result?,
                result = tokio::signal::ctrl_c() => result?,
            }
        }
        [] => print_usage(),
        [arg] if arg == "--help" || arg == "-h" => print_usage(),
        _ => {
            print_usage();
            return Err("Invalid relay command.".into());
        }
    }
    Ok(())
}

/// Keeps filesystem arguments native while requiring valid text for public values.
fn utf8(value: &OsStr) -> Result<&str, &'static str> {
    value.to_str().ok_or("Expected a UTF-8 argument.")
}

/// Documents the isolated database and the externally visible HTTP origin.
fn print_usage() {
    eprintln!(
        "Usage:\n  opencodex-relay create-account DATABASE NAME\n  opencodex-relay serve DATABASE PUBLIC_ORIGIN LISTEN_ADDRESS"
    );
}
