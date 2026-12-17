use axum::{Json, http::StatusCode, response::IntoResponse};
use serde_json::json;
use ssync_net::{HttpRemote, Remote, RemoteError};
use ssync_testserver::{TEST_TOKEN, TestServer};
use std::sync::atomic::{AtomicBool, Ordering};

struct CheckLogs(AtomicBool);
impl log::Log for CheckLogs {
    fn enabled(&self, _: &log::Metadata<'_>) -> bool {
        true
    }
    fn log(&self, record: &log::Record<'_>) {
        if record.args().to_string().contains(TEST_TOKEN) {
            self.0.store(true, Ordering::SeqCst);
        }
    }
    fn flush(&self) {}
}
static LOG: CheckLogs = CheckLogs(AtomicBool::new(false));

#[test]
fn bearer_not_disclosed_even_when_caller_enables_trace_and_peer_echoes_it() {
    log::set_logger(&LOG).unwrap();
    log::set_max_level(log::LevelFilter::Trace);
    let s = TestServer::start().unwrap();
    let c = HttpRemote::new(s.url(), TEST_TOKEN).unwrap();
    let response = (
        StatusCode::BAD_REQUEST,
        [("server", TEST_TOKEN)],
        Json(json!({"error":{"code":"bad_request","message":TEST_TOKEN}})),
    )
        .into_response();
    s.reply_once(response);
    let e = c.stats().unwrap_err();
    assert!(matches!(e, RemoteError::BadRequest(_)));
    assert!(!format!("{e} {e:?}").contains(TEST_TOKEN));
    assert!(!LOG.0.load(Ordering::SeqCst), "credential was logged");
}
