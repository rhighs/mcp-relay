use super::*;
use crate::progress::Inbox;
use rmcp::model::{
    ElicitationCapability, ErrorCode, FormElicitationCapability, UrlElicitationCapability,
};

fn form_params() -> ElicitRequestParams {
    serde_json::from_value(serde_json::json!({
        "mode": "form",
        "message": "Confirm?",
        "requestedSchema": {"type": "object", "properties": {"ok": {"type": "boolean"}}}
    }))
    .unwrap()
}

fn url_params() -> ElicitRequestParams {
    ElicitRequestParams::UrlElicitationParams {
        meta: None,
        message: "Open URL".into(),
        url: "https://example.test/auth".into(),
        elicitation_id: "id-1".into(),
    }
}

fn meta_with(capabilities: serde_json::Value) -> RequestMetaObject {
    serde_json::from_value(serde_json::json!({
        "io.modelcontextprotocol/clientCapabilities": capabilities
    }))
    .unwrap()
}

#[test]
fn inbox_routes_only_when_a_single_call_is_active() {
    let inbox = Inbox::default();
    assert!(inbox.route(form_params()).is_none());
    let (_plain, none) = inbox.enter(None);
    assert!(none.is_none());
    assert!(inbox.route(form_params()).is_none());
    drop(_plain);

    let (first, asks) = inbox.enter(Some(ElicitationCapability::new()));
    let mut asks = asks.unwrap();
    assert!(inbox.route(url_params()).is_none());
    let receiver = inbox.route(form_params()).unwrap();
    let ask = asks.try_recv().unwrap();
    ask.reply
        .send(ElicitResult::new(ElicitationAction::Accept))
        .unwrap();
    assert_eq!(
        receiver.blocking_recv().unwrap().action,
        ElicitationAction::Accept
    );

    let (second, _other) = inbox.enter(Some(
        ElicitationCapability::new()
            .with_form(FormElicitationCapability::new())
            .with_url(UrlElicitationCapability::new()),
    ));
    assert!(inbox.route(form_params()).is_none());
    drop(second);

    let receiver = inbox.route(form_params()).unwrap();
    let ask = asks.try_recv().unwrap();
    drop(ask);
    assert!(receiver.blocking_recv().is_err());

    drop(first);
    assert!(inbox.route(form_params()).is_none());
}

#[test]
fn parked_entries_are_single_use_key_bound_capped_and_swept() {
    let parked = Parked::new(2, Duration::from_secs(60));
    let (reply_a, _rx_a) = oneshot::channel();
    let (_tx_a, steps_a) = mpsc::channel(1);
    let state_a = parked
        .insert(Key::Tool("s__a".into()), reply_a, steps_a, Instant::now())
        .unwrap();
    assert!(state_a.starts_with("mcp-relay:"));
    assert_eq!(state_a.len(), "mcp-relay:".len() + 32);

    let (reply_b, rx_b) = oneshot::channel();
    let (_tx_b, steps_b) = mpsc::channel(1);
    let state_b = parked
        .insert(Key::Tool("s__b".into()), reply_b, steps_b, Instant::now())
        .unwrap();

    let (reply_c, _rx_c) = oneshot::channel();
    let (_tx_c, steps_c) = mpsc::channel(1);
    let busy = parked
        .insert(Key::Tool("s__c".into()), reply_c, steps_c, Instant::now())
        .unwrap_err();
    assert_eq!(busy.data.unwrap()["relay"], "busy");

    let wrong_key = parked
        .claim(&state_a, &Key::Prompt("s__a".into()))
        .unwrap_err();
    assert_eq!(wrong_key.code, ErrorCode::INVALID_PARAMS);
    assert_eq!(wrong_key.data.unwrap()["relay"], "expired");

    assert!(parked.claim(&state_a, &Key::Tool("s__a".into())).is_ok());
    let replay = parked
        .claim(&state_a, &Key::Tool("s__a".into()))
        .unwrap_err();
    assert_eq!(replay.data.unwrap()["relay"], "expired");

    drop(rx_b);
    let closed = parked
        .claim(&state_b, &Key::Tool("s__b".into()))
        .unwrap_err();
    assert_eq!(closed.data.unwrap()["relay"], "expired");

    let expired = Parked::new(1, Duration::ZERO);
    let (reply_d, _rx_d) = oneshot::channel();
    let (_tx_d, steps_d) = mpsc::channel(1);
    let state_d = expired
        .insert(Key::Resource("r".into()), reply_d, steps_d, Instant::now())
        .unwrap();
    let stale = expired
        .claim(&state_d, &Key::Resource("r".into()))
        .unwrap_err();
    assert_eq!(stale.data.unwrap()["relay"], "expired");
    let (reply_e, _rx_e) = oneshot::channel();
    let (_tx_e, steps_e) = mpsc::channel(1);
    assert!(
        expired
            .insert(Key::Resource("r".into()), reply_e, steps_e, Instant::now())
            .is_ok()
    );
}

#[test]
fn url_required_converts_valid_errors_and_keeps_malformed_ones() {
    let url_meta = meta_with(serde_json::json!({"elicitation": {"url": {}}}));
    let form_meta = meta_with(serde_json::json!({"elicitation": {}}));
    let make = |code: ErrorCode, data: Option<serde_json::Value>| {
        anyhow::Error::new(ServiceError::McpError(ErrorData::new(
            code,
            "auth required",
            data,
        )))
    };

    let valid = make(
        URL_ELICITATION_REQUIRED,
        Some(serde_json::json!({
            "elicitations": [
                {"mode": "url", "url": "https://example.test/1", "message": "Sign in", "elicitationId": "one"},
                {"mode": "url", "url": "https://example.test/2", "message": "Grant", "elicitationId": "two"}
            ]
        })),
    );
    let Some(ServerResult::InputRequiredResult(result)) = url_required(&valid, &url_meta) else {
        panic!("expected input_required");
    };
    assert!(result.request_state.is_none());
    let requests = result.input_requests.unwrap();
    assert_eq!(requests.len(), 2);
    assert!(requests.contains_key("url-one"));
    assert!(requests.contains_key("url-two"));

    assert!(url_required(&valid, &form_meta).is_none());
    assert!(url_required(&valid, &RequestMetaObject::new()).is_none());
    assert!(url_required(&make(ErrorCode::INVALID_PARAMS, None), &url_meta).is_none());

    for bad in [
        None,
        Some(serde_json::json!({})),
        Some(serde_json::json!({"elicitations": []})),
        Some(
            serde_json::json!({"elicitations": [{"mode": "form", "url": "https://e.test", "message": "m", "elicitationId": "a"}]}),
        ),
        Some(
            serde_json::json!({"elicitations": [{"mode": "url", "url": "", "message": "m", "elicitationId": "a"}]}),
        ),
        Some(
            serde_json::json!({"elicitations": [{"mode": "url", "url": "https://e.test", "message": "m", "elicitationId": ""}]}),
        ),
        Some(
            serde_json::json!({"elicitations": [{"mode": "url", "url": "https://e.test", "message": "m"}]}),
        ),
        Some(serde_json::json!({"elicitations": [
            {"mode": "url", "url": "https://e.test/1", "message": "m", "elicitationId": "dup"},
            {"mode": "url", "url": "https://e.test/2", "message": "m", "elicitationId": "dup"}
        ]})),
    ] {
        assert!(
            url_required(&make(URL_ELICITATION_REQUIRED, bad), &url_meta).is_none(),
            "malformed -32042 must stay an error"
        );
    }
}
