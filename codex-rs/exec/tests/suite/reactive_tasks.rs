#![cfg(unix)]

use core_test_support::responses;
use core_test_support::test_codex_exec::test_codex_exec;
use pretty_assertions::assert_eq;
use serde_json::json;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exec_waits_for_reactive_background_command_wakeup() -> anyhow::Result<()> {
    core_test_support::skip_if_no_network!(Ok(()));
    let test = test_codex_exec();
    let server = responses::start_mock_server().await;
    let output_path = test.cwd_path().join("last-message.txt");

    let exec_args = json!({
        "cmd": "sleep 1; echo reactive_bg_marker_42",
        "shell": "/bin/sh",
        "login": false,
        "yield_time_ms": 50,
    });
    let mock = responses::mount_sse_sequence(
        &server,
        vec![
            responses::sse(vec![
                responses::ev_response_created("resp-1"),
                responses::ev_function_call("call-bg-1", "exec_command", &exec_args.to_string()),
                responses::ev_completed("resp-1"),
            ]),
            responses::sse(vec![
                responses::ev_response_created("resp-2"),
                responses::ev_assistant_message(
                    "msg-wait",
                    "Background command started; waiting for completion.",
                ),
                responses::ev_completed("resp-2"),
            ]),
            responses::sse(vec![
                responses::ev_response_created("resp-3"),
                responses::ev_assistant_message(
                    "msg-final",
                    "Observed reactive_bg_marker_42 after completion.",
                ),
                responses::ev_completed("resp-3"),
            ]),
        ],
    )
    .await;

    let mut cmd = test.cmd_with_server(&server);
    cmd.args([
        "--skip-git-repo-check",
        "--dangerously-bypass-approvals-and-sandbox",
        "--output-last-message",
    ])
    .arg(&output_path)
    .arg("Run a background command and report its output when finished.");

    cmd.assert().success();

    let requests = mock.requests();
    assert_eq!(
        requests.len(),
        3,
        "codex exec should wait for the reactive wakeup turn after the background command exits"
    );
    let wakeup_body = requests[2].body_json().to_string();
    assert!(
        wakeup_body.contains("<background_task_notification>"),
        "expected reactive notification in follow-up request, got: {wakeup_body}"
    );
    assert!(
        wakeup_body.contains("reactive_bg_marker_42"),
        "expected background command output in follow-up request, got: {wakeup_body}"
    );
    assert_eq!(
        std::fs::read_to_string(&output_path)?.trim(),
        "Observed reactive_bg_marker_42 after completion."
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exec_does_not_block_on_daemon_background_command() -> anyhow::Result<()> {
    core_test_support::skip_if_no_network!(Ok(()));
    let test = test_codex_exec();
    let server = responses::start_mock_server().await;
    let output_path = test.cwd_path().join("daemon-last-message.txt");

    let exec_args = json!({
        "cmd": "sleep 60",
        "shell": "/bin/sh",
        "login": false,
        "yield_time_ms": 50,
        "is_daemon": true,
    });
    let mock = responses::mount_sse_sequence(
        &server,
        vec![
            responses::sse(vec![
                responses::ev_response_created("resp-daemon-1"),
                responses::ev_function_call(
                    "call-daemon-1",
                    "exec_command",
                    &exec_args.to_string(),
                ),
                responses::ev_completed("resp-daemon-1"),
            ]),
            responses::sse(vec![
                responses::ev_response_created("resp-daemon-2"),
                responses::ev_assistant_message("msg-daemon-done", "Daemon started."),
                responses::ev_completed("resp-daemon-2"),
            ]),
        ],
    )
    .await;

    let mut cmd = test.cmd_with_server(&server);
    cmd.args([
        "--skip-git-repo-check",
        "--dangerously-bypass-approvals-and-sandbox",
        "--output-last-message",
    ])
    .arg(&output_path)
    .arg("Start a long-running daemon command.");

    let started = std::time::Instant::now();
    cmd.assert().success();
    assert!(
        started.elapsed() < std::time::Duration::from_secs(20),
        "codex exec should not wait for is_daemon=true background processes"
    );
    assert_eq!(mock.requests().len(), 2);
    assert_eq!(
        std::fs::read_to_string(&output_path)?.trim(),
        "Daemon started."
    );
    Ok(())
}
