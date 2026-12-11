//! seafgwctl: talks to seafgwd over its control socket.
//!
//! Samba share example:
//!
//! ```text
//! [seafile]
//!     path = /srv/seafgw/%U
//!     root preexec = /usr/local/bin/seafgwctl mount %U
//!     root preexec close = yes
//! ```

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut socket = "/run/seafgw/ctl.sock".to_string();
    let mut rest = Vec::new();
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--socket" && i + 1 < args.len() {
            socket = args[i + 1].clone();
            i += 2;
        } else {
            rest.push(args[i].clone());
            i += 1;
        }
    }
    if rest.is_empty() || rest.iter().any(|a| a.contains('\n')) {
        eprintln!("usage: seafgwctl [--socket PATH] mount <user> | unmount <user> | list");
        std::process::exit(2);
    }
    let mut c = match UnixStream::connect(&socket) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("seafgwctl: {socket}: {e}");
            std::process::exit(1);
        }
    };
    // Mounting can take a while for a user with many libraries.
    let _ = c.set_read_timeout(Some(Duration::from_secs(120)));
    if writeln!(c, "{}", rest.join(" ")).is_err() {
        std::process::exit(1);
    }
    let mut ok = false;
    for line in BufReader::new(c).lines() {
        let Ok(line) = line else { break };
        if line == "ok" || line.starts_with("ok ") {
            ok = true;
            if line.len() > 3 {
                println!("{}", &line[3..]);
            }
            break;
        }
        if let Some(m) = line.strip_prefix("err ") {
            eprintln!("seafgwctl: {m}");
            break;
        }
        println!("{line}");
    }
    std::process::exit(if ok { 0 } else { 1 });
}
