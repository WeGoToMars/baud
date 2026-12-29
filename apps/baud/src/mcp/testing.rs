//! Agents' calls for tests, each made as a served tool makes one: into Calls, permission from
//! [`permit`](super::permit), then the engine, against the real app without the server's HTTP.
//! A test plays the tool, so the owner's side needs no console and no wire.

use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use baud_core::{ObjectRef, PowerOp};
use baud_engine::{AppState, Seen};
use rmcp::model::{CallToolResponse, CallToolResult, ContentBlock, IntoContents};
use serde_json::Value;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::ToolError;
use super::asks::Asks;
use super::bridge::{Bridge, Shared};
use super::calls::Handle;
use super::permit::Need;
use super::policy::Key;
use crate::testing::Rt;

/// The agent server's parts on the app, as `start` wires them, and a runtime for the calls.
pub struct Agents {
    shared: Arc<Shared>,
    tokio: tokio::runtime::Runtime,
}

/// An agent's call in flight; canceling `ct` is the agent canceling it.
pub struct Agent {
    result: JoinHandle<CallToolResult>,
    pub ct: CancellationToken,
}

/// What a call does once it has leave.
#[derive(Clone, Copy)]
pub enum Act {
    Power(PowerOp),
    /// Nothing more, as a screenshot needs no engine change.
    Nothing,
    /// Nothing more, and returns a 4 × 3 screenshot after its text, as the console tools do.
    Screenshot,
    /// Runs until it's stopped, as a long wait does.
    Hang,
}

impl Agents {
    /// The parts on `rt`'s app, its asks waiting `wait` for the owner. It runs the server's
    /// part of `on_ready`, as the window does at launch, with the settings `rt` holds.
    pub fn new(rt: &mut Rt, wait: Duration) -> Self {
        let app = rt.handle();
        rt.state.mcp.asks = Arc::new(Asks::new(wait, move || app.update(|_, _| {})));
        let handle = rt.handle();
        super::on_ready(&mut rt.state, handle);
        let (feed, app) = rt.state.mcp.feed.clone().expect("a feed");
        let mut shared = Shared::new(feed, app, CancellationToken::new());
        shared.asks = rt.state.mcp.asks.clone();
        shared.log = rt.state.mcp.calls.clone();
        let tokio = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        Self {
            shared: Arc::new(shared),
            tokio,
        }
    }

    /// An agent calls `tool` with `args`, needing `key` on `vm`, then does `act` with the
    /// machine as it was seen before any ask.
    pub fn call(
        &self,
        tool: &'static str,
        args: Value,
        key: Key,
        vm: &ObjectRef,
        act: Act,
    ) -> Agent {
        let (shared, vm, ct) = (self.shared.clone(), vm.clone(), CancellationToken::new());
        let args = args.as_object().cloned();
        let cancel = ct.clone();
        let result = self.tokio.spawn(async move {
            let log = shared.log.clone();
            let run = |call: Handle| async move {
                let done = async {
                    let mut b = Bridge::new(shared, call.stop.clone(), None).await?;
                    b.call = Some(call);
                    // The machine before any ask, as a tool takes it: one made
                    // again while the owner answers is refused.
                    let leave = b.permit(Need::vm(key, vm.clone())).await?;
                    match act {
                        Act::Power(op) => power(&b, vm, op, leave.seen).await,
                        Act::Nothing | Act::Screenshot => Ok("done".to_owned()),
                        Act::Hang => {
                            let never = |_: &AppState| false;
                            b.wait(Duration::from_secs(600), never, |_| String::new())
                                .await?;
                            Ok("done".to_owned())
                        }
                    }
                };
                Ok(CallToolResponse::Complete(match done.await {
                    Ok(text) => {
                        let mut content = vec![ContentBlock::text(text)];
                        if matches!(act, Act::Screenshot) {
                            let png = BASE64.encode(screenshot());
                            content.push(ContentBlock::image(png, "image/png"));
                        }
                        CallToolResult::success(content)
                    }
                    Err(e) => CallToolResult::error(e.into_contents()),
                }))
            };
            let args = (tool, args.as_ref());
            match super::tracked(&log, args, "Test agent", &cancel, run).await {
                Ok(CallToolResponse::Complete(r)) => r,
                other => panic!("a result: {other:?}"),
            }
        });
        Agent { result, ct }
    }

    /// What the agent got, once it got it; the app runs meanwhile.
    #[track_caller]
    pub fn result(&self, rt: &mut Rt, agent: Agent) -> CallToolResult {
        rt.pump_until("the agent's answer", |_| agent.result.is_finished());
        self.tokio.block_on(agent.result).unwrap()
    }
}

/// A 4 × 3 screenshot, as the console tools encode one.
pub fn screenshot() -> Vec<u8> {
    let rgba = (0..4 * 3 * 4).map(|i| i as u8).collect();
    let shot = baud_console::Capture {
        width: 4,
        height: 3,
        rgba,
    };
    crate::console::png(&shot).unwrap()
}

/// Powers `vm` as a control tool would, refused if it's no longer the machine in `seen`.
async fn power(b: &Bridge, vm: ObjectRef, op: PowerOp, seen: Seen) -> Result<String, ToolError> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    b.on_ui(move |s, _| {
        let engine = s.engine.as_ref().expect("an engine");
        engine.power_then(vm, op, seen, move |r| _ = tx.send(r));
    })
    .await?;
    let done = rx.await.map_err(|_| ToolError("dropped".into()))?;
    done.map(|()| "done".to_owned()).map_err(ToolError)
}

/// A result's one text block.
pub fn text(r: &CallToolResult) -> &str {
    &r.content[0].as_text().expect("a text block").text
}

/// The sentence a failed call gave the agent.
#[track_caller]
pub fn failed(r: &CallToolResult) -> &str {
    assert_eq!(r.is_error, Some(true), "{r:?}");
    text(r)
}

/// That the call ran to its end.
#[track_caller]
pub fn ran(r: &CallToolResult) {
    assert_eq!(r.is_error, Some(false), "{r:?}");
    assert_eq!(text(r), "done");
}
