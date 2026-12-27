//! The `doctor` command: checks the setup, then talks to a real proxy like an MCP client would.

use std::ffi::OsString;
use std::fs;
use std::io;
use std::process::{Command, ExitCode};
use std::time::Duration;

use serde_json::{Value, json};

use crate::cli::{VERSION, complain, say};
use crate::client::Client;
use crate::config::Config;
use crate::json::Fields as _;
use crate::studio::Server;

const REPLY: Duration = Duration::from_secs(10);
/// Studio's server first has to find Studio.
const TOOLS_REPLY: Duration = Duration::from_secs(30);
const STDERR_LINES: usize = 20;

pub(crate) fn run() -> ExitCode {
    say(&format!("studio-queue v{VERSION} doctor\n"));
    let dir = Config::from_env().dir;
    say(&format!("[1/3] State directory: {}", dir.display()));
    if let Err(error) = fs::create_dir_all(&dir) {
        complain(&format!("  FAIL: could not create state dir: {error}"));
        return ExitCode::FAILURE;
    }
    say("  OK");

    say("[2/3] Upstream Roblox Studio MCP:");
    match Server::find() {
        Server::Given { variable, value } => {
            say(&format!("  OK (override via {variable}={value})"));
        }
        Server::Studio(path) if path.exists() => say(&format!("  OK (found {})", path.display())),
        Server::Studio(path) => complain(&format!(
            "  WARN: {} not found - is Roblox Studio installed?",
            path.display()
        )),
    }

    say("[3/3] Live MCP proxy handshake (initialize -> tools/list -> list_roblox_studios):");
    let mut proxy = match start_proxy() {
        Ok(proxy) => proxy,
        Err(error) => {
            complain(&format!("  FAIL: could not start the proxy: {error}"));
            return ExitCode::FAILURE;
        }
    };
    let shaken = shake_hands(&mut proxy);
    let said = proxy.finish();
    match shaken {
        Ok(()) => {
            say("\nAll checks passed.");
            ExitCode::SUCCESS
        }
        Err(why) => {
            complain(&format!("  {why}"));
            let said = said.unwrap_or_else(|error| error.to_string());
            let lines: Vec<&str> = said.lines().collect();
            if !lines.is_empty() {
                complain("\nProxy/upstream stderr:");
            }
            for line in lines.iter().skip(lines.len().saturating_sub(STDERR_LINES)) {
                complain(&format!("  {line}"));
            }
            ExitCode::FAILURE
        }
    }
}

fn start_proxy() -> io::Result<Client> {
    let mut command = Command::new(std::env::current_exe()?);
    command.args(proxy_args(std::env::args_os().skip(1)));
    Client::start(command, true)
}

/// The arguments that ask for the proxy in the place of `doctor`. A program with this one inside has
/// more of its own before that.
fn proxy_args(own: impl Iterator<Item = OsString>) -> Vec<OsString> {
    let before = own.take_while(|arg| arg != "doctor");
    before.chain(["proxy".into()]).collect()
}

/// Whether the proxy completes the handshake and offers `playtest`. Fails with what to tell people.
fn shake_hands(proxy: &mut Client) -> Result<(), String> {
    let hello = proxy
        .initialize("studio-queue-doctor", REPLY)
        .ok_or("initialize: NO RESPONSE - the upstream Studio MCP did not answer")?;
    if hello.get("result").is_none() {
        return Err(format!("initialize: unexpected response: {hello}"));
    }
    say("  initialize: OK");

    let listed = proxy
        .request("tools/list", &json!({}), TOOLS_REPLY)
        .ok_or("tools/list: NO RESPONSE")?;
    let tools = listed.field("result").field("tools").as_array();
    let tools = tools.map(Vec::as_slice).unwrap_or_default();
    let count = tools.len();
    let is_playtest = |tool: &Value| tool.field("name") == "playtest";
    if !tools.iter().any(is_playtest) {
        return Err(format!(
            "tools/list: FAIL ('playtest' missing; {count} tools returned)"
        ));
    }
    say(&format!(
        "  tools/list: OK ({count} tools, 'playtest' injected)"
    ));

    match proxy.call("list_roblox_studios", REPLY) {
        None => say("  list_roblox_studios: no response (Roblox Studio may not be open)"),
        Some(reply) => {
            let verdict = if reply.ok { "OK" } else { "WARN" };
            let shown: Vec<&str> = reply.text.lines().take(3).collect();
            let shown = shown.join(" | ");
            say(&format!("  list_roblox_studios: {verdict} - {shown}"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_proxy_is_also_found_inside_another_program() {
        let args = |own: &[&str]| proxy_args(own.iter().map(OsString::from));
        assert_eq!(args(&["doctor"]), ["proxy"]);
        assert_eq!(args(&["studio", "doctor"]), ["studio", "proxy"]);
    }
}
