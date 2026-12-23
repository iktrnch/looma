//! Typed Codex App Server v2 connection to one persistent Docker sandbox.

mod protocol;
#[cfg(test)]
mod tests;
mod transport;

use std::{
    path::Path,
    process::{ExitStatus, Stdio},
    time::Duration,
};

use tokio::{process::Command, time::timeout};

pub use protocol::*;
pub use transport::{CodexError, CodexMessage, CodexMessages, DynamicToolCall, ServerRequest};

use transport::Connection;

const INITIALIZE_TIMEOUT: Duration = Duration::from_secs(30);

/// A live App Server subprocess. All threads on it share the same connection.
pub struct CodexAppServer {
    pub(super) connection: Connection,
    pub(super) server_info: InitializeResponse,
}

impl CodexAppServer {
    /// Provision a mountless sandbox using Docker's official Codex kit.
    pub async fn create_sandbox(sandbox_name: &str) -> Result<(), CodexError> {
        let status = Command::new("sbx")
            .args(["create", "--name", sandbox_name, "codex"])
            .kill_on_drop(true)
            .status()
            .await?;
        if !status.success() {
            return Err(CodexError::SandboxCreation(status));
        }
        Ok(())
    }

    /// Launch App Server in an existing sandbox and complete the handshake.
    pub async fn spawn(sandbox_name: &str) -> Result<(Self, CodexMessages), CodexError> {
        Self::spawn_command(Self::command(sandbox_name, None, Path::new("sbx"))).await
    }

    pub(super) fn command(sandbox_name: &str, socket: Option<&Path>, launcher: &Path) -> Command {
        let mut command = Command::new(launcher);
        if let Some(socket) = socket {
            command.env(
                "DOCKER_SANDBOXES_API",
                format!("unix://{}", socket.display()),
            );
        }
        command.args([
            "exec",
            "-i",
            "--no-progress",
            "--",
            sandbox_name,
            "codex",
            "app-server",
            "--listen",
            "stdio://",
        ]);
        command
    }

    pub(super) async fn spawn_command(
        command: Command,
    ) -> Result<(Self, CodexMessages), CodexError> {
        let (connection, messages) = Self::launch(command)?;
        let server_info = Self::initialize(&connection).await?;
        Ok((
            Self {
                connection,
                server_info,
            },
            messages,
        ))
    }

    pub(super) fn launch(mut command: Command) -> Result<(Connection, CodexMessages), CodexError> {
        let child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()?;
        Ok(Connection::new(child))
    }

    pub(super) async fn initialize(
        connection: &Connection,
    ) -> Result<InitializeResponse, CodexError> {
        timeout(INITIALIZE_TIMEOUT, async {
            let response = connection
                .request("initialize", InitializeParams::looma())
                .await?;
            connection.initialized().await?;
            Ok::<_, CodexError>(response)
        })
        .await
        .map_err(|_| CodexError::InitializeTimeout)?
    }

    pub fn server_info(&self) -> &InitializeResponse {
        &self.server_info
    }

    pub async fn start_thread(
        &self,
        params: ThreadStartParams,
    ) -> Result<ThreadSession, CodexError> {
        self.connection.request("thread/start", params).await
    }

    pub async fn resume_thread(
        &self,
        params: ThreadResumeParams,
    ) -> Result<ThreadSession, CodexError> {
        self.connection.request("thread/resume", params).await
    }

    pub async fn read_thread(
        &self,
        params: ThreadReadParams,
    ) -> Result<ThreadReadResponse, CodexError> {
        self.connection.request("thread/read", params).await
    }

    /// Start a turn. Its outcome arrives separately as a completion event.
    pub async fn start_turn(
        &self,
        params: TurnStartParams,
    ) -> Result<TurnStartResponse, CodexError> {
        self.connection.request("turn/start", params).await
    }

    pub async fn steer_turn(
        &self,
        params: TurnSteerParams,
    ) -> Result<TurnSteerResponse, CodexError> {
        self.connection.request("turn/steer", params).await
    }

    pub async fn interrupt_turn(&self, params: TurnInterruptParams) -> Result<(), CodexError> {
        self.connection
            .request::<_, TurnInterruptResponse>("turn/interrupt", params)
            .await?;
        Ok(())
    }

    /// Close the stdio connection and reap the subprocess. The sandbox persists.
    pub async fn shutdown(self) -> Result<ExitStatus, CodexError> {
        self.connection.shutdown().await
    }
}
