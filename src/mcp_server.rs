//! Opt-in MCP server adapter built on the official `rmcp` SDK.
//!
//! The adapter owns tool registration and authorization; it does not own your
//! domain operations. Downstream crates compose by calling [`Server::register`]
//! with an SDK [`ToolRoute`].
//!
//! # Authorization
//!
//! [`Server::new`] installs a default-deny authorizer, so a server with no
//! explicit policy serves discovery but refuses every call. [`Effect`] is taken
//! from registration only: client arguments and SDK tool annotations
//! are never consulted. The authorizer is evaluated on every call, including
//! repeats, and a denial returns a tool-level `isError` result without running
//! the handler.
//!
//! # Handler contract
//!
//! The SDK only deserializes typed [`Parameters`](rmcp::handler::server::wrapper::Parameters)
//! values; it does not validate arbitrary JSON Schema constraints such as
//! ranges, formats, or string patterns. Handlers must validate their own input
//! and treat every argument as untrusted data. Mutating handlers must observe the
//! [`RequestContext::ct`](rmcp::service::RequestContext) cancellation token at
//! operation-defined safe points. Cancellation does not undo completed effects;
//! this adapter does not cancel or drop handlers automatically.
//!
//! # Discovery
//!
//! [`Server`] advertises the tools capability only, with deterministic,
//! sorted, static discovery and no `list_changed` notification.
//!
//! # Stdio
//!
//! [`Server::serve_stdio`] and [`serve_handler_stdio`] speak newline-delimited
//! JSON-RPC on stdin/stdout, cap a single inbound line at
//! [`MAX_STDIO_LINE_LENGTH`], and treat EOF as a clean shutdown. The library
//! never writes to stdout outside that transport.

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;

use rmcp::handler::server::router::tool::{ToolRoute, ToolRouter};
use rmcp::handler::server::tool::ToolCallContext;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
    JsonObject, ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::transport::async_rw::AsyncRwTransport;
use rmcp::{ErrorData, ServerHandler};
use tokio_util::bytes::{Bytes, BytesMut};
use tokio_util::codec::{Decoder, FramedRead};
use tokio_util::io::StreamReader;

pub use rmcp;

/// Maximum size of one inbound JSON-RPC line on the stdio transport.
pub const MAX_STDIO_LINE_LENGTH: usize = 1024 * 1024;

/// The registered authority a tool requires.
///
/// The effect is fixed at registration time. It is never inferred from client
/// arguments or the tool's SDK annotations.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Effect {
    /// Observes state without changing it.
    Read,
    /// Changes managed state. This implies neither idempotence nor retry safety.
    Write,
    /// Changes state irreversibly or with side effects beyond the managed system.
    Destructive,
}

/// What an authorizer sees for one call.
pub struct Invocation<'a> {
    /// The registered tool name.
    pub name: &'a str,
    /// The effect declared when the tool was registered.
    pub effect: Effect,
    /// Raw client arguments. Treat them as untrusted input.
    pub arguments: Option<&'a JsonObject>,
}

type Authorizer = dyn Fn(&Invocation<'_>) -> bool + Send + Sync;

/// An MCP server with a tool catalog and a call-time authorizer.
pub struct Server {
    name: String,
    version: String,
    authorizer: Arc<Authorizer>,
    router: ToolRouter<()>,
    effects: HashMap<String, Effect>,
}

impl Server {
    /// Create a server that advertises its tools but denies every call until an
    /// authorizer is installed with [`Server::with_authorizer`].
    pub fn new(name: impl Into<String>, version: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            version: version.into(),
            authorizer: Arc::new(|_: &Invocation<'_>| false),
            router: ToolRouter::new(),
            effects: HashMap::new(),
        }
    }

    /// Replace the default-deny authorizer. The closure runs on every call.
    pub fn with_authorizer<F>(mut self, authorizer: F) -> Self
    where
        F: Fn(&Invocation<'_>) -> bool + Send + Sync + 'static,
    {
        self.authorizer = Arc::new(authorizer);
        self
    }

    /// Register one tool route.
    ///
    /// Duplicate names and names outside the MCP tool-name character set
    /// (1-128 ASCII alphanumerics, `_`, `-`, `.`) are refused without changing
    /// the catalog; the existing route is never overwritten.
    pub fn register(&mut self, effect: Effect, route: ToolRoute<()>) -> Result<(), ErrorData> {
        let name = route.name().to_owned();
        if !valid_tool_name(&name) {
            return Err(ErrorData::invalid_params(
                format!(
                    "invalid tool name {name:?}: expected 1-128 ASCII alphanumerics, '_', '-', or '.'"
                ),
                None,
            ));
        }
        if self.effects.contains_key(&name) || self.router.has_route(&name) {
            return Err(ErrorData::invalid_params(
                format!("tool {name:?} is already registered"),
                None,
            ));
        }
        self.effects.insert(name, effect);
        self.router.add_route(route);
        Ok(())
    }

    /// Serve this server over stdin/stdout until EOF.
    ///
    /// Delegates to [`serve_handler_stdio`] (and [`serve_handler_io`]):
    /// protocol messages are the only output written to stdout, an oversized
    /// inbound line (over [`MAX_STDIO_LINE_LENGTH`]) closes the connection,
    /// and returning `Ok(())` does not distinguish clean EOF from line-limit
    /// overflow or other inbound read errors.
    pub async fn serve_stdio(self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        serve_handler_stdio(self).await
    }
}

/// Raw byte-level LF framer bounded by `max_len` wire bytes (including `\n`).
///
/// Forwards complete `\n`-terminated frames unchanged so `rmcp` still owns
/// UTF-8/JSON parse errors, closes with `InvalidData` as soon as a frame
/// cannot fit within `max_len`, and discards any unterminated tail at EOF
/// instead of synthesizing a delimiter.
struct BoundedLineCodec {
    max_len: usize,
    next_index: usize,
}

impl BoundedLineCodec {
    const fn new(max_len: usize) -> Self {
        Self {
            max_len,
            next_index: 0,
        }
    }
}

impl Decoder for BoundedLineCodec {
    type Item = Bytes;
    type Error = std::io::Error;

    fn decode(&mut self, src: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        let search_end = src.len().min(self.max_len);
        if let Some(offset) = src[self.next_index..search_end]
            .iter()
            .position(|&byte| byte == b'\n')
        {
            let newline_pos = self.next_index + offset;
            self.next_index = 0;
            return Ok(Some(src.split_to(newline_pos + 1).freeze()));
        }
        self.next_index = search_end;
        if src.len() >= self.max_len {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "inbound MCP line exceeds maximum length",
            ));
        }
        Ok(None)
    }

    fn decode_eof(&mut self, src: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        if let Some(frame) = self.decode(src)? {
            return Ok(Some(frame));
        }
        src.clear();
        self.next_index = 0;
        Ok(None)
    }
}

/// Serve any [`rmcp::ServerHandler`] over an arbitrary async reader/writer
/// using the same bounded newline-delimited JSON-RPC framing as
/// [`serve_handler_stdio`].
///
/// Protocol messages are the only output written to `writer`. An oversized
/// inbound line (over [`MAX_STDIO_LINE_LENGTH`]) closes the connection rather
/// than leaving its caller waiting for a silently discarded request. Because
/// `rmcp` treats inbound reader failures as transport closure, returning
/// `Ok(())` does not distinguish clean EOF from line-limit overflow or other
/// read errors.
pub async fn serve_handler_io<H, R, W>(
    handler: H,
    reader: R,
    writer: W,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>>
where
    H: ServerHandler,
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
    W: tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    // The SDK drops oversized lines but keeps the connection open. A bounded
    // byte-level LF framer turns that framing failure into an I/O error while
    // forwarding complete lines unchanged and discarding unterminated EOF tails.
    let lines = FramedRead::new(reader, BoundedLineCodec::new(MAX_STDIO_LINE_LENGTH));
    let transport = AsyncRwTransport::new_server(StreamReader::new(lines), writer)
        .with_max_line_length(MAX_STDIO_LINE_LENGTH);
    let running = match rmcp::serve_server(handler, transport).await {
        Ok(running) => running,
        Err(rmcp::service::ServerInitializeError::ConnectionClosed(_)) => return Ok(()),
        Err(error) => return Err(Box::new(error)),
    };
    running.waiting().await?;
    Ok(())
}

/// Serve any [`rmcp::ServerHandler`] over stdin/stdout until EOF.
///
/// Delegates to [`serve_handler_io`]: protocol messages are the only output
/// written to stdout, an oversized inbound line (over
/// [`MAX_STDIO_LINE_LENGTH`]) closes the connection, and returning `Ok(())`
/// does not distinguish clean EOF from line-limit overflow or other inbound
/// read errors.
pub async fn serve_handler_stdio<H>(
    handler: H,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>>
where
    H: ServerHandler,
{
    serve_handler_io(handler, tokio::io::stdin(), tokio::io::stdout()).await
}

fn valid_tool_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
}

impl ServerHandler for Server {
    fn get_info(&self) -> ServerConfig {
        let mut info = ServerConfig::new(ServerCapabilities::builder().enable_tools().build());
        info.server_info = Implementation::new(self.name.clone(), self.version.clone());
        info
    }

    fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ListToolsResult, ErrorData>> + Send + '_ {
        std::future::ready(Ok(ListToolsResult::with_all_items(self.router.list_all())))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let effect = self
            .effects
            .get(request.name.as_ref())
            .copied()
            .ok_or_else(|| ErrorData::invalid_params("tool not found", None))?;
        let allowed = {
            let invocation = Invocation {
                name: &request.name,
                effect,
                arguments: request.arguments.as_ref(),
            };
            (self.authorizer)(&invocation)
        };
        if !allowed {
            return Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                "tool {:?} denied by authorizer",
                request.name
            ))])
            .into());
        }
        let service = ();
        self.router
            .call(ToolCallContext::new(&service, request, context))
            .await
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        self.router.get(name).cloned()
    }
}
