//! Command-line client for diagnostics and automation.

use anyhow::{Context, Result, ensure};
use dropboxmate::protocol::{Request, call, state_dir};

/// Parse a typed request from the first argument or standard input.
fn main() -> Result<()> {
    let mut arguments = std::env::args_os().skip(1);
    let argument = arguments.next();
    ensure!(
        arguments.next().is_none(),
        "Pass one command or JSON request. See dropboxmate-cli --help."
    );
    let argument = argument
        .as_deref()
        .map(|argument| argument.to_str().context("The command must be valid UTF-8"))
        .transpose()?;
    let request = match argument {
        Some("-h" | "--help") => {
            println!(concat!(
                "Usage: dropboxmate-cli [status | list | jobs | JSON]\n",
                "With no argument, read one JSON request from standard input.\n",
                "Set DROPBOXMATE_STATE_DIR to connect to a separate service instance."
            ));
            return Ok(());
        }
        Some("status") => Request::Status,
        Some("list") => Request::List,
        Some("jobs") => Request::Jobs,
        Some(data) => serde_json::from_str(data).context("Invalid request")?,
        None => serde_json::from_reader(std::io::stdin())
            .context("Expected a JSON request on standard input")?,
    };
    println!(
        "{}",
        serde_json::to_string_pretty(&call(&state_dir(), &request)?)?
    );
    Ok(())
}
