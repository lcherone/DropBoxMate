//! Typed request and response protocol for the local service.

use crate::{Action, Item, Preferences};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    io::{BufRead, BufReader, Write},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    time::Duration,
};

/// Commands accepted by the service.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case")]
pub enum Request {
    Status,
    ScanCleanup { include_excluded: bool },
    PlanCleanup,
    CleanupPreview {
        token: String,
        category: String,
        after: i64,
        #[serde(default)]
        query: String,
    },
    CleanupBatch { token: String, categories: Vec<String>, after: i64 },
    CompactDatabase,
    ReviewCleanupVersion { path: PathBuf, identity: String },
    Preferences {
        value: Preferences,
    },
    List,
    RecoveryFolder { id: String },
    Jobs,
    /// Combine the desktop's read-only dashboard requests.
    Dashboard { selected: Option<String> },
    JobDetails {
        job: i64,
    },
    UpdateItem {
        item: Item,
    },
    ExcludePath {
        id: String,
        scan: i64,
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        folder: Option<String>,
    },
    Conflicts {
        id: String,
    },
    Configure {
        dropbox: PathBuf,
        namespace: PathBuf,
    },
    Add {
        item: Item,
        /// Hold the first run for review when true, or start continuous monitoring when false.
        /// Omit to keep legacy registration behaviour.
        review_first: Option<bool>,
    },
    Enable {
        id: String,
        enabled: bool,
        source_override: Option<PathBuf>,
    },
    Remove {
        id: String,
    },
    Plan {
        id: String,
        action: Action,
    },
    Queue {
        id: String,
        action: Action,
        /// Explicit approval for a first run that was registered for review.
        #[serde(default)]
        first_run_confirmed: bool,
    },
    Pause {
        paused: bool,
    },
    Cancel {
        job: i64,
    },
    Retry {
        job: i64,
    },
    Export,
    Import,
    InspectConfiguration {
        file: Option<PathBuf>,
        revision: Option<String>,
    },
    ExportConfiguration {
        file: PathBuf,
    },
    RecoverConfiguration {
        file: Option<PathBuf>,
        revision: String,
        keep_local: bool,
    },
}

/// A structured service result.
#[derive(Debug, Serialize, Deserialize)]
pub struct Response {
    pub data: Value,
    pub error: Option<String>,
}

/// Resolve the local operational directory.
pub fn state_dir() -> PathBuf {
    std::env::var_os("DROPBOXMATE_STATE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("HOME").expect("HOME"))
                .join("Library/Application Support/DropBoxMate")
        })
}

/// Maximum accepted request size, including the terminating newline when present.
pub const MAX_REQUEST_BYTES: usize = 1024 * 1024;

/// Apply the same encoded size limit on both ends of the service connection.
pub fn check_request_size(bytes: usize) -> Result<()> {
    ensure!(
        bytes <= MAX_REQUEST_BYTES,
        "The command exceeds the 1 MiB size limit."
    );
    Ok(())
}

/// Submit a request over the local Unix domain socket.
pub fn call(state: &Path, request: &Request) -> Result<Value> {
    let message = serde_json::to_vec(request)?;
    check_request_size(message.len() + 1)?;
    let mut stream = UnixStream::connect(state.join("service.sock"))?;
    let timeout = if matches!(
        request,
        Request::PlanCleanup | Request::CleanupPreview { .. } | Request::CleanupBatch { .. }
    ) {
        600
    } else {
        15
    };
    stream.set_read_timeout(Some(Duration::from_secs(timeout)))?;
    stream.write_all(&message)?;
    stream.write_all(b"\n")?;
    let mut line = String::new();
    let received = BufReader::new(stream).read_line(&mut line)?;
    ensure!(
        received > 0,
        "The DropBoxMate service closed the connection before replying"
    );
    let response: Response =
        serde_json::from_str(&line).context("The DropBoxMate service sent an invalid reply")?;
    ensure!(
        response.error.is_none(),
        "{}",
        response.error.unwrap_or_default()
    );
    Ok(response.data)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Include the encoded Unicode data and wire delimiter in the client limit.
    #[test]
    fn request_limit_counts_encoded_bytes_and_newline() -> Result<()> {
        let request = |query| Request::CleanupPreview {
            token: "test".into(),
            category: "untracked".into(),
            after: 0,
            query,
        };
        let empty_size = serde_json::to_vec(&request(String::new()))?.len() + 1;
        let available = MAX_REQUEST_BYTES - empty_size;
        let mut query = "é".repeat(available / 2);
        if available % 2 == 1 {
            query.push('a');
        }
        let state =
            Path::new("/private/tmp").join(format!("dropboxmate-unit-{}", uuid::Uuid::new_v4()));
        let accepted = call(&state, &request(query.clone())).unwrap_err();
        assert!(
            accepted
                .downcast_ref::<std::io::Error>()
                .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound)
        );
        query.push('a');
        let oversized = call(&state, &request(query)).unwrap_err();
        assert!(oversized.to_string().contains("size limit"));
        Ok(())
    }

    /// Keep explicit null success distinct from an absent response payload.
    #[test]
    fn response_requires_data() -> Result<()> {
        let success: Response = serde_json::from_str(r#"{"data":null,"error":null}"#)?;
        assert!(success.data.is_null() && success.error.is_none());
        let failure: Response = serde_json::from_str(r#"{"data":null,"error":"unavailable"}"#)?;
        assert_eq!(failure.error.as_deref(), Some("unavailable"));
        assert!(serde_json::from_str::<Response>("{}").is_err());
        Ok(())
    }
}
