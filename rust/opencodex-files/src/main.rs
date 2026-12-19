use std::io;

use opencodex_files::{PROTOCOL_VERSION, serve};

/// Runs the portable source file process or reports its protocol version for packaging.
fn main() -> io::Result<()> {
    match std::env::args_os().nth(1) {
        Some(argument) if argument == "--check" => {
            println!("opencodex-files {PROTOCOL_VERSION}");
            Ok(())
        }
        None => serve(io::stdin().lock(), io::stdout().lock()),
        Some(_) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Unknown source file helper option.",
        )),
    }
}
