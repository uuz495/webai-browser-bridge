use serde_json::{json, Value};
use webai_dispatch_core::api::{
    CancelAck, ConfirmDoneAck, KeepOpenAck, SubmitTaskResponse, TaskResultResponse,
    TaskStatusResponse,
};
use webai_dispatch_core::session::{ResultRole, TaskOutcome};
use webai_dispatch_core::{ProviderKind, SessionState};

#[test]
fn checked_in_task_api_fixture_is_serialized_by_the_rust_dtos() {
    let actual = json!({
        "schema_version": 1,
        "states": [
            SessionState::Queued,
            SessionState::Running,
            SessionState::Deferred,
            SessionState::Cancelling,
            SessionState::Cancelled,
            SessionState::Done,
            SessionState::Error,
            SessionState::Confirmed,
            SessionState::Reaped,
        ],
        "responses": {
            "submit": SubmitTaskResponse {
                task_id: "task-contract".to_string(),
                client_turn_id: Some("turn-contract".to_string()),
                request_sha256: Some("sha256-contract".to_string()),
                provider: ProviderKind::Chatgpt,
                model: Some("chatgpt-pro".to_string()),
                status: SessionState::Queued,
                queued_at: "2026-07-10T00:00:00Z".to_string(),
                capability: "cap-contract".to_string(),
            },
            "status": TaskStatusResponse {
                task_id: "task-contract".to_string(),
                state: SessionState::Deferred.to_string(),
                terminal: false,
            },
            "result": TaskResultResponse {
                task_id: "task-contract".to_string(),
                status: SessionState::Cancelled.to_string(),
                provider: ProviderKind::Chatgpt,
                model_alias: Some("chatgpt-pro".to_string()),
                result_role: ResultRole::Final,
                outcome: Some(TaskOutcome::Cancelled),
                model_id: None,
                result_text: None,
                error_kind: Some("cancelled".to_string()),
                error_message: Some("cancel completed".to_string()),
                out_dir: Some("/tmp/task-contract".to_string()),
                objects: vec![],
                app_binding: None,
                model_binding: None,
                conversation_handle: None,
            },
            "cancel": CancelAck {
                task_id: "task-contract".to_string(),
                state: SessionState::Cancelling,
                terminal: false,
            },
            "confirm_done": ConfirmDoneAck {
                task_id: "task-contract".to_string(),
                state: SessionState::Reaped,
                reaped: true,
            },
            "keep_open": KeepOpenAck {
                task_id: "task-contract".to_string(),
                tab_deadline: "2026-07-10T03:00:00Z".to_string(),
            },
        },
    });
    let fixture: Value = serde_json::from_str(include_str!("../../contracts/task-api-v1.json"))
        .expect("valid task API fixture");
    assert_eq!(actual, fixture);
}
