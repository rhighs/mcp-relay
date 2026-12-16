use std::collections::BTreeMap;
use std::time::Instant;

use rmcp::model::{CallToolRequestParams, JsonObject, RequestMetaObject};
use tokio::sync::{mpsc, oneshot};

use super::*;
use crate::config::{Auth, Upstream, UpstreamDisclosure};
use crate::gateway::parked::{Call, Key, Step};

#[derive(Clone, Copy)]
enum Status {
    Enabled,
    Disabled,
}

fn http_upstream(url: &str, status: Status) -> Upstream {
    Upstream::Http {
        url: url.into(),
        auth: Auth::Bearer,
        headers: BTreeMap::new(),
        enabled: matches!(status, Status::Enabled),
        disclosure: UpstreamDisclosure::Inherit,
    }
}

fn base_config() -> Config {
    let mut config = Config {
        concurrency: 6,
        timeout_seconds: 30,
        ..Config::default()
    };
    for (name, url) in [
        ("keep", "https://keep.test/mcp"),
        ("remove", "https://remove.test/mcp"),
        ("disable", "https://disable.test/mcp"),
        ("reconf", "https://reconf-v1.test/mcp"),
        ("cred", "https://cred.test/mcp"),
    ] {
        config
            .upstreams
            .insert(name.into(), http_upstream(url, Status::Enabled));
    }
    config
}

fn park(
    parked: &Parked,
    key: Key,
    connection: &Connection,
) -> oneshot::Receiver<rmcp::model::ElicitResult> {
    let (reply, rx) = oneshot::channel();
    let (_tx, steps) = mpsc::channel::<Step>(1);
    let call = Call {
        key,
        connection: connection.clone(),
        steps,
        done: connection.eviction_token(),
        created: Instant::now(),
    };
    parked.insert(call, reply).unwrap();
    rx
}

fn args_object(value: serde_json::Value) -> JsonObject {
    match value {
        serde_json::Value::Object(map) => map,
        _ => JsonObject::new(),
    }
}

#[tokio::test]
async fn reconcile_preserves_unchanged_evicts_changed_and_updates_settings() {
    let initial = base_config();
    let state = State::new(&initial);
    let before = state.snapshot();

    let mut rx_keep = park(
        state.parked(),
        Key::Tool("keep__echo".into()),
        &before.connections["keep"],
    );
    let mut rx_remove = park(
        state.parked(),
        Key::Tool("remove__echo".into()),
        &before.connections["remove"],
    );
    let mut rx_disable = park(
        state.parked(),
        Key::Tool("disable__echo".into()),
        &before.connections["disable"],
    );
    let mut rx_reconf = park(
        state.parked(),
        Key::Tool("reconf__echo".into()),
        &before.connections["reconf"],
    );
    let mut rx_cred = park(
        state.parked(),
        Key::Tool("cred__echo".into()),
        &before.connections["cred"],
    );

    let in_flight = state.acquire_upstream("disable", &Selection::Root).unwrap();
    let catalogue_targets = state
        .acquire_catalogue(&RequestMetaObject::new(), &Selection::Root)
        .unwrap();

    let mut next = base_config();
    next.upstreams.remove("remove");
    next.upstreams.insert(
        "disable".into(),
        http_upstream("https://disable.test/mcp", Status::Disabled),
    );
    next.upstreams.insert(
        "reconf".into(),
        http_upstream("https://reconf-v2.test/mcp", Status::Enabled),
    );
    next.upstreams.insert(
        "added".into(),
        http_upstream("https://added.test/mcp", Status::Enabled),
    );
    next.disclosure = Disclosure::Progressive;
    next.progressive.expose_list_servers = true;
    next.timeout_seconds = 12;

    let invalidated = BTreeSet::from(["cred".to_owned()]);
    state.reconcile(&next, &invalidated);

    let after = state.snapshot();
    assert!(Arc::ptr_eq(&before.permits, &after.permits));
    assert!(after.connections["keep"].same_instance(&before.connections["keep"]));
    assert!(!after.connections.contains_key("remove"));
    assert!(!after.connections.contains_key("disable"));
    assert!(!after.connections["reconf"].same_instance(&before.connections["reconf"]));
    assert!(!after.connections["cred"].same_instance(&before.connections["cred"]));
    assert!(after.connections.contains_key("added"));
    assert_eq!(after.disclosure, Disclosure::Progressive);
    assert!(after.progressive.expose_list_servers);
    assert_eq!(after.timeout, Duration::from_secs(12));
    assert_eq!(state.parked().timeout(), Duration::from_secs(12));

    assert!(matches!(
        rx_keep.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    for rx in [
        &mut rx_remove,
        &mut rx_disable,
        &mut rx_reconf,
        &mut rx_cred,
    ] {
        assert!(matches!(
            rx.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        ));
    }

    let (late_reply, _late_rx) = oneshot::channel();
    let (_tx, late_steps) = mpsc::channel::<Step>(1);
    let late_call = Call {
        key: Key::Tool("disable__echo".into()),
        connection: before.connections["disable"].clone(),
        steps: late_steps,
        done: before.connections["disable"].eviction_token(),
        created: Instant::now(),
    };
    assert!(state.parked().insert(late_call, late_reply).is_err());

    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(!before.connections["remove"].is_closed());
    assert!(!before.connections["reconf"].is_closed());
    assert!(!before.connections["cred"].is_closed());
    assert!(!before.connections["keep"].is_closed());
    assert!(!before.connections["disable"].is_closed());

    drop(catalogue_targets);
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(before.connections["remove"].is_closed());
    assert!(before.connections["reconf"].is_closed());
    assert!(before.connections["cred"].is_closed());
    assert!(!before.connections["keep"].is_closed());
    assert!(!before.connections["disable"].is_closed());

    drop(in_flight);
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(before.connections["disable"].is_closed());

    let mut resized = next.clone();
    resized.concurrency = 8;
    state.reconcile(&resized, &BTreeSet::new());
    let resized_snap = state.snapshot();
    assert!(!Arc::ptr_eq(&after.permits, &resized_snap.permits));
    assert_eq!(resized_snap.concurrency, 8);
    assert_eq!(resized_snap.permits.available_permits(), 8);

    let kept_before_close = resized_snap.connections["keep"].clone();
    let draining_guard = state.acquire_upstream("added", &Selection::Root).unwrap();
    let mut without_added = resized.clone();
    without_added.upstreams.remove("added");
    state.reconcile(&without_added, &BTreeSet::new());
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(!draining_guard.connection.is_closed());

    state.close().await;
    assert!(kept_before_close.is_closed());
    assert!(draining_guard.connection.is_closed());
}

#[tokio::test]
async fn progressive_list_and_discovery_plans_hold_in_flight_guards_across_reconcile() {
    let mut config = Config {
        disclosure: Disclosure::Progressive,
        ..Config::default()
    };
    config.progressive.expose_describe_tool = true;
    config.progressive.allow_direct_calls = false;
    config.progressive.pinned_tools.push("alpha__echo".into());
    config.upstreams.insert(
        "alpha".into(),
        http_upstream("https://alpha.test/mcp", Status::Enabled),
    );
    config.upstreams.insert(
        "beta".into(),
        http_upstream("https://beta.test/mcp", Status::Enabled),
    );

    let state = State::new(&config);
    let before = state.snapshot();
    let meta = RequestMetaObject::new();

    let list_plan = state.acquire_tool_list(&meta, &Selection::Root).unwrap();
    let search_plan = state
        .acquire_tool_call(
            CallToolRequestParams::new("search_tools")
                .with_arguments(args_object(serde_json::json!({"server": "beta"}))),
            &meta,
            &Selection::Root,
        )
        .unwrap();
    let describe_plan = state
        .acquire_tool_call(
            CallToolRequestParams::new("describe_tool").with_arguments(args_object(
                serde_json::json!({"server": "alpha", "tool": "echo"}),
            )),
            &meta,
            &Selection::Root,
        )
        .unwrap();
    assert!(matches!(list_plan.2, ToolList::Progressive(_)));
    assert!(matches!(search_plan, CallPlan::Discovery(_, _)));
    assert!(matches!(describe_plan, CallPlan::Discovery(_, _)));

    let blocked = state
        .acquire_tool_call(
            CallToolRequestParams::new("beta__echo"),
            &meta,
            &Selection::Root,
        )
        .unwrap_err();
    assert!(blocked.message.contains("direct calls are disabled"));

    state.reconcile(&Config::default(), &BTreeSet::new());
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(!before.connections["alpha"].is_closed());
    assert!(!before.connections["beta"].is_closed());

    drop(search_plan);
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(!before.connections["alpha"].is_closed());
    assert!(before.connections["beta"].is_closed());

    drop(list_plan);
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(!before.connections["alpha"].is_closed());

    drop(describe_plan);
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(before.connections["alpha"].is_closed());

    state.close().await;
}

#[tokio::test]
async fn new_and_reconcile_carry_profiles() {
    let mut initial = base_config();
    initial
        .profiles
        .insert("sre".into(), vec!["keep".into(), "cred:list_*".into()]);
    let state = State::new(&initial);
    assert_eq!(state.snapshot().profiles, initial.profiles);

    let mut edited = initial.clone();
    edited.profiles.remove("sre");
    edited
        .profiles
        .insert("analytics".into(), vec!["reconf".into()]);
    state.reconcile(&edited, &BTreeSet::new());
    assert_eq!(state.snapshot().profiles, edited.profiles);

    state.close().await;
}

fn sre() -> Selection {
    Selection::Profiles(vec!["sre".into()])
}

fn profiled(disclosure: Disclosure) -> State {
    let mut config = base_config();
    config.disclosure = disclosure;
    config
        .profiles
        .insert("sre".into(), vec!["keep".into(), "cred:list_*".into()]);
    State::new(&config)
}

fn names(targets: &Targets) -> Vec<&str> {
    match targets {
        Targets::All(entries) => entries.iter().map(|target| target.name.as_str()).collect(),
        Targets::One(target) => vec![target.name.as_str()],
    }
}

#[tokio::test]
async fn profile_narrows_catalogue_and_tool_list_targets() {
    let state = profiled(Disclosure::Flat);
    let meta = RequestMetaObject::new();

    let (_, filter, targets) = state.acquire_catalogue(&meta, &sre()).unwrap();
    assert_eq!(names(&targets), ["cred", "keep"]);
    assert!(filter.allows_tool("cred", "list_keys"));
    assert!(!filter.allows_tool("cred", "delete_key"));

    let (_, _, plan) = state.acquire_tool_list(&meta, &sre()).unwrap();
    assert!(matches!(&plan, ToolList::Catalogue(targets) if names(targets) == ["cred", "keep"]));

    let mut scoped = RequestMetaObject::new();
    scoped.insert(UPSTREAM_SCOPE.into(), serde_json::json!("remove"));
    assert!(state.acquire_tool_list(&scoped, &sre()).is_err());
    assert!(state.acquire_tool_list(&scoped, &Selection::Root).is_ok());

    let error = state
        .acquire_catalogue(&meta, &Selection::Profiles(vec!["ops".into()]))
        .unwrap_err();
    assert!(error.message.contains("unknown profile \"ops\""));

    state.close().await;
}

#[tokio::test]
async fn profile_rejects_out_of_profile_calls_and_routes() {
    let state = profiled(Disclosure::Flat);
    let meta = RequestMetaObject::new();

    for name in ["cred__delete_key", "remove__anything"] {
        let error = state
            .acquire_tool_call(CallToolRequestParams::new(name), &meta, &sre())
            .unwrap_err();
        assert_eq!(error.message, format!("tool not in profile {name}"));
    }
    let allowed = state
        .acquire_tool_call(CallToolRequestParams::new("cred__list_keys"), &meta, &sre())
        .unwrap();
    assert!(matches!(allowed, CallPlan::Forward(_, _, _)));

    let error = state.acquire_route("remove__prompt", &sre()).unwrap_err();
    assert_eq!(error.message, "server not in profile remove");
    assert!(state.acquire_upstream("remove", &sre()).is_err());
    assert!(state.acquire_route("cred__any_prompt", &sre()).is_ok());
    assert!(
        state
            .acquire_route("remove__prompt", &Selection::Root)
            .is_ok()
    );

    state.close().await;
}

#[tokio::test]
async fn profile_rejects_out_of_profile_execute_and_discovery() {
    let state = profiled(Disclosure::Progressive);
    let meta = RequestMetaObject::new();
    let execute = |arguments: serde_json::Value| {
        CallToolRequestParams::new("execute_tool").with_arguments(args_object(arguments))
    };

    let error = state
        .acquire_tool_call(
            execute(serde_json::json!({"server": "cred", "tool": "delete_key"})),
            &meta,
            &sre(),
        )
        .unwrap_err();
    assert_eq!(error.message, "tool not in profile cred__delete_key");
    let allowed = state
        .acquire_tool_call(
            execute(serde_json::json!({"tool": "keep__run"})),
            &meta,
            &sre(),
        )
        .unwrap();
    assert!(matches!(allowed, CallPlan::Forward(_, _, _)));

    let search = CallToolRequestParams::new("search_tools")
        .with_arguments(args_object(serde_json::json!({"server": "remove"})));
    assert!(state.acquire_tool_call(search, &meta, &sre()).is_err());

    state.close().await;
}
