//! Command-line client for diagnostics and automation.

use anyhow::{Context, Result};
use dropboxmate::protocol::{Request, call, state_dir};

/// Parse a typed request from the first argument or standard input.
fn main() -> Result<()> {
    let request = match std::env::args().nth(1).as_deref() {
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
