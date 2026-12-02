//! `marshal-launch-ssh <recover|check|launch|inspect|stop|status>`: JSON request on stdin,
//! JSON response on stdout, reasons on stderr. See the crate docs.

use std::io::Read;

const USAGE: &str = "marshal-launch-ssh

Daemon host (SSH adapter):
  marshal-launch-ssh <recover|check|launch|inspect|stop|status>

Worker host (SSH helper, invoked by the adapter):
  marshal-launch-ssh --target <check|launch|inspect|stop|status>

Both modes read a JSON request on stdin.";

fn main() {
    let mut args = std::env::args().skip(1);
    let mut verb = args.next().unwrap_or_default();
    if verb == "--target-worker" {
        if let Err(error) = marshal_launch_ssh::target_worker(&args.collect::<Vec<_>>()) {
            eprintln!("marshal-launch-ssh target worker: {error:#}");
            std::process::exit(1);
        }
        return;
    }
    if verb == "--target-attach" {
        let result = match (args.next(), args.next()) {
            (Some(key), None) => marshal_launch_ssh::target_attach(&key),
            _ => Err(anyhow::anyhow!("expected one target session key")),
        };
        if let Err(error) = result {
            eprintln!("marshal-launch-ssh target attach: {error:#}");
            std::process::exit(1);
        }
        return;
    }
    let worker_helper = verb == "--target";
    if worker_helper {
        verb = args.next().unwrap_or_default();
    }
    match verb.as_str() {
        "-h" | "--help" => {
            println!("{USAGE}");
            return;
        }
        "-V" | "--version" => {
            println!("marshal-launch-ssh {}", marshal_launch_ssh::VERSION);
            return;
        }
        "recover" | "check" | "launch" | "inspect" | "stop" | "status" => {}
        _ => {
            eprintln!(
                "marshal-launch-ssh: unknown verb `{verb}`\n\
                 {USAGE}"
            );
            std::process::exit(2);
        }
    }
    let mut input = String::new();
    let result = std::io::stdin()
        .read_to_string(&mut input)
        .map_err(anyhow::Error::from)
        .and_then(|_| {
            if worker_helper {
                marshal_launch_ssh::run_target(&verb, &input)
            } else {
                marshal_launch_ssh::run(&verb, &input)
            }
        });
    match result {
        Ok(v) if worker_helper => println!("@@marshal-target {v}"),
        Ok(v) => println!("{v}"),
        Err(e) => {
            let role = if worker_helper {
                "worker helper"
            } else {
                "SSH adapter"
            };
            eprintln!("marshal-launch-ssh {role} {verb}: {e:#}");
            std::process::exit(1);
        }
    }
}
