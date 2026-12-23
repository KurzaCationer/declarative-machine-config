use std::io::{BufRead, Write};

use serde::{Deserialize, Serialize};

use crate::error::{CoreError, Result};
use crate::model::{DesiredHook, DesiredResource};
use crate::provider::{ApplyOutcome, PlannedAction};
use crate::state::LocalStateEntry;

/// Requests sent from the unprivileged parent `dmc` process to the single elevated self-worker.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WorkerRequest {
    Handshake {
        token: String,
    },
    Apply {
        resource: Box<DesiredResource>,
        action: Box<PlannedAction>,
        local_state_entry: Option<Box<LocalStateEntry>>,
        yes: bool,
    },
    Prune {
        local_state_entry: Box<LocalStateEntry>,
        yes: bool,
    },
    RunHook {
        hook: Box<DesiredHook>,
        yes: bool,
    },
    Upgrade {
        provider: String,
        yes: bool,
    },
    Shutdown,
}

/// Responses returned immediately after each individual operation so the parent persists `state.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WorkerResponse {
    Ack,
    Completed { outcome: Box<ApplyOutcome> },
    Error { message: String },
}

pub fn write_ndjson_line<W: Write, T: Serialize>(writer: &mut W, value: &T) -> Result<()> {
    let line = serde_json::to_string(value)?;
    writer
        .write_all(line.as_bytes())
        .and_then(|_| writer.write_all(b"\n"))
        .and_then(|_| writer.flush())
        .map_err(|e| CoreError::Elevation(format!("failed to write worker IPC message: {e}")))?;
    Ok(())
}

pub fn read_ndjson_line<R: BufRead, T: for<'de> Deserialize<'de>>(
    reader: &mut R,
) -> Result<Option<T>> {
    let mut line = String::new();
    let bytes = reader
        .read_line(&mut line)
        .map_err(|e| CoreError::Elevation(format!("failed to read worker IPC message: {e}")))?;
    if bytes == 0 {
        return Ok(None);
    }
    let parsed: T = serde_json::from_str(line.trim())?;
    Ok(Some(parsed))
}
