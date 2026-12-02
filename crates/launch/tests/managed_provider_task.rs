#![cfg(unix)]

use std::os::unix::fs::PermissionsExt as _;

use marshal_launch::{
    LaunchIntent, ManagedIntent,
    api::{ProcessState, Service, StartLaunch, TaskState},
};
use serde_json::{Value, json};

#[tokio::test]
async fn provider_delivery_reuses_its_key_after_a_lost_reply_without_a_roster() {
    let directory = tempfile::tempdir().unwrap();
    let program = directory.path().join("provider");
    std::fs::write(
        &program,
        r#"#!/bin/sh
set -eu
state=${0%/*}
case "$1" in
    check) printf '{"version":3}' ;;
    recover) printf '{"version":3,"handle":"opaque-worker"}' ;;
    launch)
        cat > "$state/launch-request"
        printf x >> "$state/starts"
        printf '{"version":3,"handle":"opaque-worker","host":"provider-host","cwd":"/remote","where":"provider"}'
        ;;
    status) printf '{"version":3,"running":false}' ;;
    submit-first-task)
        if [ ! -f "$state/first-receipt" ]; then
            cat > "$state/first-receipt"
            printf x >> "$state/turns"
            exit 1
        fi
        cat > "$state/repeated-request"
        cmp "$state/first-receipt" "$state/repeated-request"
        printf '{"version":3,"receipt_id":"provider-receipt"}'
        ;;
    *) exit 2 ;;
esac
"#,
    )
    .unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
    let service = || {
        Service::new(
            directory.path().join("records"),
            "ws://127.0.0.1:1".into(),
            "ws://marshal.example:6155".into(),
            Some("http://marshal.example:6156".into()),
        )
        .with_providers([("fixture".into(), program.clone())].into())
        .unwrap()
    };
    let request = StartLaunch {
        launch_id: marshal_launch::new_agent_id(),
        backend: "fixture".into(),
        name: "fixture".into(),
        intent: LaunchIntent::Managed(ManagedIntent {
            provider: "fixture".into(),
            options: [("preset".into(), json!("test"))].into(),
        }),
        check: true,
        timeout_secs: 1,
        first_task: Some("literal first task".into()),
    };

    let first = service().start(request.clone()).await.unwrap();
    assert_eq!(first.process, ProcessState::Running);
    assert_eq!(first.session_id, None);
    assert!(first.error.is_some());
    let key = format!("{}:first-task", request.launch_id);
    assert_eq!(
        first.task,
        TaskState::ProviderDeliveryUncertain {
            idempotency_key: key.clone()
        }
    );

    let recovered = service().start(request.clone()).await.unwrap();
    assert_eq!(recovered.process, ProcessState::Exited);
    assert_eq!(recovered.session_id, None);
    assert_eq!(recovered.error, None);
    let delivered = TaskState::ProviderDelivered {
        receipt_id: "provider-receipt".into(),
    };
    assert_eq!(recovered.task, delivered);
    assert_eq!(service().start(request).await.unwrap().task, delivered);
    assert_eq!(
        std::fs::read(directory.path().join("starts")).unwrap(),
        b"x"
    );
    assert_eq!(std::fs::read(directory.path().join("turns")).unwrap(), b"x");

    let launch: Value =
        serde_json::from_slice(&std::fs::read(directory.path().join("launch-request")).unwrap())
            .unwrap();
    assert_eq!(launch["intent"]["preset"], "test");
    assert!(launch.get("first_task").is_none());
    let task: Value =
        serde_json::from_slice(&std::fs::read(directory.path().join("first-receipt")).unwrap())
            .unwrap();
    assert_eq!(
        task,
        json!({
            "version": marshal_launch::PROTOCOL_VERSION,
            "handle": "opaque-worker",
            "idempotency_key": key,
            "task": "literal first task",
        })
    );
}
