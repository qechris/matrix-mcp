//! Matrix MCP server.
//!
//! Exposes Matrix chat operations (login, list rooms, read/send messages, join
//! rooms) as Model Context Protocol tools, built on the official `rmcp` and
//! `matrix-sdk` Rust SDKs.
//!
//! Two transports are supported, selected via `MATRIX_MCP_TRANSPORT`:
//!
//! * `stdio` (default) - classic stdio transport for local MCP clients.
//! * `http` / `sse`    - SSE-based streamable-HTTP transport served over a TCP
//!   socket, for remote/networked clients.

// The deeply-nested futures inside `matrix-sdk`'s send path push rustc's
// layout computation past the default query depth limit.
#![recursion_limit = "256"]

mod auto_join;
mod matrix;
mod server;
mod watch;

use std::net::Ipv6Addr;
use std::sync::Arc;

use anyhow::{ensure, Context, Result};
use axum::http::uri::Authority;
use rmcp::{
    transport::{
        stdio,
        streamable_http_server::{
            session::local::LocalSessionManager, StreamableHttpServerConfig, StreamableHttpService,
        },
    },
    ServiceExt,
};
use tracing_subscriber::EnvFilter;

use crate::matrix::MatrixManager;
use crate::server::MatrixServer;
use crate::watch::{ChannelGate, Watcher};

const DEFAULT_HTTP_ADDRESS: &str = "127.0.0.1:8000";
const DEFAULT_HTTP_PATH: &str = "/mcp";

#[tokio::main]
async fn main() -> Result<()> {
    // IMPORTANT: in stdio mode stdout is reserved for the MCP JSON-RPC stream,
    // so all logging must go to stderr.
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("matrix_mcp=info")),
        )
        .init();

    let manager = MatrixManager::from_env()?;

    match manager.try_restore().await {
        Ok(true) => tracing::info!("restored existing Matrix session"),
        Ok(false) => tracing::info!("no saved session found; use the `login` tool to authenticate"),
        Err(e) => tracing::warn!("could not restore saved session: {e:#}"),
    }

    if let Err(e) = manager.maybe_login_from_env().await {
        tracing::warn!("automatic login from environment failed: {e:#}");
    }

    let manager = Arc::new(manager);

    let watcher = watch::enabled_from_env().then(|| Arc::new(Watcher::from_env()));
    if let Some(w) = &watcher {
        w.clone().spawn(manager.clone());
    }
    let channel = ChannelGate::from_env().map(Arc::new);
    let auto_join = auto_join::interval_from_env()
        .and_then(|interval| auto_join::spawn(manager.clone(), interval, watcher.is_some()));

    let served = match transport_kind() {
        Transport::Stdio => serve_stdio(manager, watcher, channel).await,
        Transport::Http => serve_http(manager, watcher, channel).await,
    };
    if let Some(handle) = auto_join {
        handle.abort();
    }
    served
}

enum Transport {
    Stdio,
    Http,
}

fn transport_kind() -> Transport {
    match std::env::var("MATRIX_MCP_TRANSPORT")
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "http" | "sse" | "streamable-http" | "streamable_http" => Transport::Http,
        _ => Transport::Stdio,
    }
}

/// Serve over stdio (default).
async fn serve_stdio(
    manager: Arc<MatrixManager>,
    watcher: Option<Arc<Watcher>>,
    channel: Option<Arc<ChannelGate>>,
) -> Result<()> {
    tracing::info!("starting Matrix MCP server on stdio");
    let service = MatrixServer::new(manager, watcher, channel)
        .serve(stdio())
        .await?;
    service.waiting().await?;
    Ok(())
}

/// Whether `entry` is exactly a host or `host:port`. rmcp drops a port it can't
/// parse, and an entry without a port allows every port.
fn is_host_entry(entry: &str) -> bool {
    entry.parse::<Ipv6Addr>().is_ok()
        || entry
            .parse::<Authority>()
            .is_ok_and(|a| match a.port_u16() {
                Some(port) => entry == format!("{}:{port}", a.host()),
                None => entry == a.host(),
            })
}

/// Serve over the SSE-based streamable-HTTP transport.
async fn serve_http(
    manager: Arc<MatrixManager>,
    watcher: Option<Arc<Watcher>>,
    channel: Option<Arc<ChannelGate>>,
) -> Result<()> {
    if channel.is_some() {
        tracing::warn!("Claude Code channels need the stdio transport; channel output is off");
    }
    let address =
        std::env::var("MATRIX_MCP_ADDRESS").unwrap_or_else(|_| DEFAULT_HTTP_ADDRESS.to_string());
    let path = std::env::var("MATRIX_MCP_PATH").unwrap_or_else(|_| DEFAULT_HTTP_PATH.to_string());

    // Added to rmcp's loopback defaults: an empty list would accept any host.
    let mut config = StreamableHttpServerConfig::default();
    for host in watch::env_list("MATRIX_MCP_ALLOWED_HOSTS").unwrap_or_default() {
        ensure!(
            is_host_entry(&host),
            "MATRIX_MCP_ALLOWED_HOSTS: invalid entry '{host}', expected a host name or host:port"
        );
        config.allowed_hosts.push(host);
    }

    // One MatrixServer is created per session, all sharing the same underlying
    // Matrix client/state via the Arc.
    let service = StreamableHttpService::new(
        move || Ok(MatrixServer::new(manager.clone(), watcher.clone(), None)),
        Arc::new(LocalSessionManager::default()),
        config,
    );

    let app = axum::Router::new().nest_service(&path, service);
    let listener = tokio::net::TcpListener::bind(&address)
        .await
        .with_context(|| format!("failed to bind {address}"))?;

    tracing::info!("starting Matrix MCP server on http://{address}{path} (SSE streamable-HTTP)");

    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
            tracing::info!("shutdown signal received");
        })
        .await
        .context("HTTP server error")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_entries() {
        for ok in [
            "backend",
            "MCP.example.org:8443",
            "192.0.2.1:80",
            "::1",
            "[2001:db8::1]",
            "[2001:db8::1]:8000",
        ] {
            assert!(is_host_entry(ok), "{ok}");
        }
        for bad in [
            "backend:",
            "backend:80a",
            "backend:65536",
            "me@backend",
            "https://backend",
            "backend/mcp",
        ] {
            assert!(!is_host_entry(bad), "{bad}");
        }
    }
}
