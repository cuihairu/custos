//! Custos desktop settings panel (setux-002): a tao window hosting a wry
//! system webview that renders the embedded panel page (verbatim adaptation
//! of the prototype) and bridges page RPC calls to the engine over the
//! local IPC socket.
//!
//! No network listener, no disk temp files, no external browser: the page
//! is served from an embedded asset through the `custos://panel/` custom
//! protocol, and the only I/O is the per-call unix-socket connection.

use serde_json::{json, Value};
use std::borrow::Cow;
use tao::dpi::LogicalSize;
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tao::window::WindowBuilder;
use wry::http::{header::CONTENT_TYPE, Request, Response};
use wry::WebViewBuilder;

/// Host->page callback: the JSON response envelope for one bridge call.
enum PanelEvent {
    IpcReply(String),
}

const PANEL_HTML: &str = include_str!("../assets/panel.html");

fn main() -> wry::Result<()> {
    let event_loop = EventLoopBuilder::<PanelEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();

    let window = WindowBuilder::new()
        .with_title("Custos 设置面板")
        .with_inner_size(LogicalSize::new(1180.0, 800.0))
        .build(&event_loop)
        .expect("create panel window");

    // Page -> host: the JS bridge posts the request envelope as the ipc
    // body. The socket round-trip runs on a worker thread (the socket
    // answering with a fresh connection IS the liveness evidence) and the
    // reply is evaluated back on the event-loop thread, which is the only
    // thread allowed to touch the webview.
    let ipc_handler = move |request: Request<String>| {
        let proxy = proxy.clone();
        let envelope = request.body().clone();
        std::thread::spawn(move || {
            let _ = proxy.send_event(PanelEvent::IpcReply(serve_call(&envelope)));
        });
    };

    let builder = WebViewBuilder::new()
        .with_custom_protocol("custos".into(), move |_webview_id, request| {
            panel_asset(request)
        })
        .with_ipc_handler(ipc_handler)
        .with_url(panel_url());

    #[cfg(any(target_os = "windows", target_os = "macos"))]
    let webview = builder.build(&window)?;
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let webview = {
        use tao::platform::unix::WindowExtUnix;
        use wry::WebViewBuilderExtUnix;
        let vbox = window.default_vbox().unwrap();
        builder.build_gtk(vbox)?
    };

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        match event {
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => *control_flow = ControlFlow::Exit,
            Event::UserEvent(PanelEvent::IpcReply(reply)) => {
                let _ = webview.evaluate_script(&format!("window.__custosResolve({reply})"));
            }
            _ => {}
        }
    });
}

/// Start URL. `CUSTOS_PANEL_VIEW` preselects a page (?view= from the
/// prototype), mainly for acceptance screenshots of a specific page.
fn panel_url() -> String {
    match std::env::var("CUSTOS_PANEL_VIEW") {
        Ok(view) if !view.trim().is_empty() => format!("custos://panel/index.html?view={view}"),
        _ => "custos://panel/index.html".to_owned(),
    }
}

/// Serves the embedded page from the custom protocol. Single asset; any
/// other path is a 404 (there is nothing else to serve by design).
fn panel_asset(request: Request<Vec<u8>>) -> Response<Cow<'static, [u8]>> {
    let body = match request.uri().path() {
        "/" | "/index.html" => Cow::Borrowed(PANEL_HTML.as_bytes()),
        _ => Cow::Owned(b"not found".to_vec()),
    };
    Response::builder()
        .header(CONTENT_TYPE, "text/html; charset=utf-8")
        .status(
            if request.uri().path() == "/" || request.uri().path() == "/index.html" {
                200
            } else {
                404
            },
        )
        .body(body)
        .unwrap()
}

/// One fresh connection per call: cheap on a unix socket, lock-free under
/// concurrency, and a refused connect is exactly the "engine not running"
/// answer the page's badge needs.
fn serve_call(envelope: &str) -> String {
    let parsed: Value = match serde_json::from_str(envelope) {
        Ok(value) => value,
        Err(err) => {
            return json!({"id": 0, "ok": false, "error": format!("bad request: {err}")})
                .to_string();
        }
    };
    let id = parsed.get("id").and_then(Value::as_u64).unwrap_or(0);
    let method = parsed
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let params = parsed.get("params").cloned().unwrap_or(Value::Null);

    let mut client = match custos_ipc::IpcClient::connect(custos_ipc::socket_name()) {
        Ok(client) => client,
        Err(err) => {
            return json!({"id": id, "ok": false, "error": err.to_string()}).to_string();
        }
    };
    match client.request(&method, &params) {
        Ok(result) => json!({"id": id, "ok": true, "result": result}).to_string(),
        Err(err) => json!({"id": id, "ok": false, "error": err.to_string()}).to_string(),
    }
}
