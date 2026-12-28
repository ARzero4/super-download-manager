//! How the MCP server reaches SDM: a JSON-RPC call to the service. The trait keeps the
//! protocol code testable with a fake service.

use sdm_ipc::{Client, IpcError};
use serde_json::Value;
use std::future::Future;
use std::time::Duration;

/// One call to the SDM service. Errors are already worded for the agent.
pub trait Backend: Send + Sync + 'static {
    fn call(&self, method: &str, params: Value) -> impl Future<Output = Result<Value, String>> + Send;
}

/// Longest a single service call may take (a stuck pipe must not hang the agent).
const CALL_TIMEOUT: Duration = Duration::from_secs(30);

/// The running `sdm` service on this user's pipe.
pub struct Ipc {
    /// Start `sdm.exe` from this program's folder when it isn't running.
    pub launch: bool,
}

impl Ipc {
    fn describe(&self, e: IpcError) -> String {
        match e {
            IpcError::NotRunning => {
                let mut s = String::from(
                    "Super Download Manager isn't running, so there is nothing to read or change. \
                     Ask the user to start it (Start menu > Super Download Manager, or run sdm.exe) and try again.",
                );
                if !self.launch {
                    s.push_str(" sdm-mcp can also start it by itself when run with --launch-service.");
                }
                s
            }
            IpcError::Rpc { message, .. } => message,
            IpcError::Disconnected => "The SDM service closed the connection (did it quit?). Try again.".into(),
            e => format!("Could not talk to the SDM service: {e}"),
        }
    }
}

impl Backend for Ipc {
    async fn call(&self, method: &str, params: Value) -> Result<Value, String> {
        // A fresh connection per call: local pipes connect in microseconds, and a client kept
        // across a service restart would be stale.
        let work = async {
            let client = if self.launch { sdm_ipc::connect_or_launch().await? } else { Client::connect().await? };
            client.call::<Value>(method, params).await
        };
        match tokio::time::timeout(CALL_TIMEOUT, work).await {
            Ok(r) => r.map_err(|e| self.describe(e)),
            Err(_) => Err(format!("The SDM service didn't answer '{method}' within {} s.", CALL_TIMEOUT.as_secs())),
        }
    }
}
