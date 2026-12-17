use axum::{
    Json,
    body::Body,
    response::{IntoResponse, Response},
};
use serde_json::json;
use ssync_net::*;
use ssync_testserver::{TEST_TOKEN, TestServer};

fn setup() -> (TestServer, HttpRemote) {
    let s = TestServer::start().unwrap();
    let c = HttpRemote::new(s.url(), TEST_TOKEN).unwrap();
    (s, c)
}

#[test]
fn conditional_acknowledgements_are_either_confirmed_refused_or_unknown() {
    let (s, c) = setup();
    for replace in [false, true] {
        let write = || {
            if replace {
                c.replace_vault(b"h", &"0".repeat(64))
            } else {
                c.create_vault(b"h")
            }
        };
        let status = if replace { 200 } else { 201 };
        for (code, body) in [
            (status, "not empty"),
            (204, ""),
            (412, "invalid"),
            (401, "invalid"),
        ] {
            s.reply_once(
                Response::builder()
                    .status(code)
                    .body(Body::from(body))
                    .unwrap(),
            );
            assert!(
                matches!(write(), Err(RemoteError::Network(_))),
                "replace={replace}, status={code}"
            );
        }
        for (code, name, expected) in [
            (
                400,
                "bad_request",
                RemoteError::BadRequest("bad request".into()),
            ),
            (401, "unauthorized", RemoteError::Unauthorized),
            (412, "precondition_failed", RemoteError::PreconditionFailed),
            (413, "too_large", RemoteError::TooLarge),
        ] {
            let mut reply =
                Json(json!({"error":{"code":name,"message":"refused"}})).into_response();
            *reply.status_mut() = axum::http::StatusCode::from_u16(code).unwrap();
            s.reply_once(reply);
            assert_eq!(write(), Err(expected));
        }
    }
}

#[test]
fn binary_media_type_is_required_before_hashing() {
    let (s, c) = setup();
    let id = blake3::hash(b"opaque");
    for op in [CallKind::GetBlob, CallKind::GetVault, CallKind::HasBlob] {
        s.reply_once(
            Response::builder()
                .header("content-type", "text/html")
                .header("etag", format!("\"{}\"", id.to_hex()))
                .header("accept-ranges", "bytes")
                .header("content-length", 6)
                .body(Body::from("opaque"))
                .unwrap(),
        );
        let result = match op {
            CallKind::GetVault => c.get_vault().map(drop),
            CallKind::HasBlob => c.has_blob(id.as_bytes()).map(drop),
            _ => c.get_blob(id.as_bytes()).map(drop),
        };
        assert!(matches!(result, Err(RemoteError::Protocol(_))));
    }
}

#[test]
fn impossible_conflict_does_not_acknowledge_append() {
    let (s, c) = setup();
    for expected in [None, Some(7)] {
        s.reply_once(
            (
                axum::http::StatusCode::CONFLICT,
                Json(json!({"error":{"code":"head_mismatch","message":"conflict"},"head":7})),
            )
                .into_response(),
        );
        assert!(matches!(
            c.append_log(&[0; 16], b"record", expected),
            Err(RemoteError::Protocol(_))
        ));
    }
}

#[test]
fn proxy_500_like_502_is_retryable() {
    let (s, c) = setup();
    for (status, media) in [
        (500, "text/html"),
        (502, "text/html"),
        (500, "application/json"),
    ] {
        s.reply_once(
            Response::builder()
                .status(status)
                .header("content-type", media)
                .body(Body::from("unavailable"))
                .unwrap(),
        );
        assert_eq!(RetryRemote::new(c.clone()).log_head(), Ok(0));
    }
}

#[test]
fn error_envelope_and_inner_error_must_be_objects() {
    let (s, c) = setup();
    for value in [
        json!([{"code":"unauthorized","message":"refused"},null]),
        json!({"error":["unauthorized","refused"]}),
    ] {
        s.reply_once((axum::http::StatusCode::UNAUTHORIZED, Json(value)).into_response());
        assert!(matches!(c.log_head(), Err(RemoteError::Protocol(_))));
    }
}

#[test]
fn stats_never_debugs_peer_text_or_exposes_echoed_token() {
    let (s, c) = setup();
    for version in ["arbitrary peer string", TEST_TOKEN] {
        s.reply_once(Json(json!({"protocol":1,"server_version":version,"vault_initialized":false,"blob_count":0,"blob_bytes":0,"log_head":0,"log_bytes":0})).into_response());
        match c.stats() {
            Ok(stats) => {
                assert!(!format!("{stats:?}").contains(version));
                assert!(!stats.server_version.contains(TEST_TOKEN));
            }
            Err(RemoteError::Protocol(_)) if version == TEST_TOKEN => (),
            other => panic!("unexpected stats result: {}", other.is_ok()),
        }
    }
}
