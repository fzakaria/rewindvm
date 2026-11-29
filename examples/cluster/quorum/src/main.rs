//! quorum: a small replicated key-value store with bugs planted in it, for
//! comparing `rewind cluster explore`'s modes (see
//! examples/cluster/quorum_explore.py).
//!
//!     quorum server --id 0 --bug none --peers 10.0.0.1,10.0.0.2,10.0.0.3
//!     quorum client --ops 30 --peers 10.0.0.1,10.0.0.2,10.0.0.3

mod client;
mod history;
mod log;
mod msg;
mod rng;
mod server;

use std::net::{IpAddr, SocketAddr};
use std::process::ExitCode;

fn usage() -> ExitCode {
    eprintln!(
        "usage: quorum server --id N --bug none|lease|stale-vote|truncate|delta-snapshot --peers IP,IP,IP\n       \
         quorum client --ops N --peers IP,IP,IP"
    );
    ExitCode::from(2)
}

/// The value of each `--name value` pair in `args`.
fn flag<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .map(String::as_str)
}

fn peers(args: &[String]) -> Option<Vec<SocketAddr>> {
    flag(args, "--peers")?
        .split(',')
        .map(|ip| Some(SocketAddr::new(ip.parse::<IpAddr>().ok()?, msg::PORT)))
        .collect()
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(peers) = peers(&args) else {
        return usage();
    };
    match args.first().map(String::as_str) {
        Some("server") => {
            let (Some(id), Some(bug)) = (
                flag(&args, "--id").and_then(|s| s.parse::<usize>().ok()),
                flag(&args, "--bug").and_then(server::Bug::parse),
            ) else {
                return usage();
            };
            if id >= peers.len() {
                return usage();
            }
            match server::run(server::Config { id, peers, bug }) {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("quorum server: {e}");
                    ExitCode::FAILURE
                }
            }
        }
        Some("client") => {
            let Some(ops) = flag(&args, "--ops").and_then(|s| s.parse().ok()) else {
                return usage();
            };
            match client::run(client::Config { peers, ops }) {
                Ok(code) => ExitCode::from(code as u8),
                Err(e) => {
                    eprintln!("quorum client: {e}");
                    ExitCode::from(3)
                }
            }
        }
        _ => usage(),
    }
}
