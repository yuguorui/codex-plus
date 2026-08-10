use super::*;
use crate::outgoing_message::OutgoingDelivery;
use crate::outgoing_message::OutgoingMessageSender;
use codex_app_server_protocol::AuthRecoveryNotification;
use codex_app_server_protocol::ConfigWarningNotification;
use codex_app_server_protocol::McpToolCallProgressNotification;
use codex_app_server_protocol::RequestId;
use codex_app_server_protocol::ServerNotification;
use codex_app_server_protocol::ServerNotificationEnvelope;
use codex_app_server_protocol::ThreadRealtimeStartedNotification;
use codex_app_server_protocol::ThreadSearchPartialNotification;
use codex_protocol::protocol::RealtimeConversationVersion;
use codex_utils_absolute_path::AbsolutePathBuf;
use pretty_assertions::assert_eq;
use serde_json::json;
use test_case::test_case;
use tokio::time::Duration;
use tokio::time::timeout;

impl ConnectionRouting {
    pub(crate) fn ready(experimental_api: bool, opted_out: HashSet<String>) -> Arc<Self> {
        let routing = Arc::new(Self::default());
        routing
            .publish(Arc::new(DeliveryPolicy::new(experimental_api, opted_out)))
            .expect("fresh connection")
            .open();
        routing
    }
}

fn absolute_path(path: &str) -> AbsolutePathBuf {
    AbsolutePathBuf::from_absolute_path(path).expect("absolute path")
}

fn thread_realtime_started_notification() -> ServerNotification {
    ServerNotification::ThreadRealtimeStarted(ThreadRealtimeStartedNotification {
        thread_id: "thread-1".to_string(),
        realtime_session_id: None,
        version: RealtimeConversationVersion::V1,
    })
}

fn app_server_notification(notification: ServerNotification) -> OutgoingMessage {
    OutgoingMessage::AppServerNotification(ServerNotificationEnvelope {
        notification,
        emitted_at_ms: Some(1_234),
    })
}

#[tokio::test]
async fn optional_progress_leaves_room_for_required_messages_on_a_slow_connection() {
    let connection_id = ConnectionId(7);
    let (writer_tx, mut writer_rx) = mpsc::channel(/*buffer*/ 2);
    let disconnect = CancellationToken::new();
    let mut connections = HashMap::from([(
        connection_id,
        OutboundConnectionState::new(
            writer_tx.clone(),
            ConnectionRouting::ready(/*experimental_api*/ true, HashSet::new()),
            Some(disconnect.clone()),
        ),
    )]);
    for notification in [
        ServerNotification::McpToolCallProgress(McpToolCallProgressNotification {
            thread_id: "thread-1".into(),
            turn_id: "turn-1".into(),
            item_id: "query-1".into(),
            message: "Scanning".into(),
        }),
        thread_realtime_started_notification(),
        ServerNotification::ThreadSearchPartial(ThreadSearchPartialNotification {
            request_id: RequestId::Integer(4),
            data: Vec::new(),
        }),
        thread_realtime_started_notification(),
    ] {
        route_outgoing_envelope(
            &mut connections,
            OutgoingEnvelope::ToConnection {
                connection_id,
                message: app_server_notification(notification),
                write_complete_tx: None,
            },
        )
        .await;
    }
    assert!(!disconnect.is_cancelled());
    assert!(connections.contains_key(&connection_id));
    assert!(writer_rx.try_recv().is_ok());
    assert!(writer_rx.try_recv().is_ok());
    assert!(writer_rx.try_recv().is_err());
}

#[tokio::test]
async fn tracked_delivery_to_disconnected_connection_is_not_acknowledged() {
    let connection_id = ConnectionId(404);
    let (write_complete_tx, write_complete_rx) = tokio::sync::oneshot::channel();

    route_outgoing_envelope(
        &mut HashMap::new(),
        OutgoingEnvelope::ToConnection {
            connection_id,
            message: app_server_notification(ServerNotification::ConfigWarning(
                ConfigWarningNotification {
                    summary: "test".to_string(),
                    details: None,
                    path: None,
                    range: None,
                },
            )),
            write_complete_tx: Some(write_complete_tx),
        },
    )
    .await;

    assert!(write_complete_rx.await.is_err());
}

#[tokio::test]
async fn tracked_delivery_acknowledges_only_after_writer_completion() {
    let connection_id = ConnectionId(405);
    let (writer_tx, mut writer_rx) = mpsc::channel(1);
    let mut connections = HashMap::from([(
        connection_id,
        OutboundConnectionState::new(
            writer_tx,
            ConnectionRouting::ready(/*experimental_api*/ true, HashSet::new()),
            /*disconnect_sender*/ None,
        ),
    )]);
    let (write_complete_tx, mut write_complete_rx) = tokio::sync::oneshot::channel();

    route_outgoing_envelope(
        &mut connections,
        OutgoingEnvelope::ToConnection {
            connection_id,
            message: app_server_notification(ServerNotification::ConfigWarning(
                ConfigWarningNotification {
                    summary: "test".to_string(),
                    details: None,
                    path: None,
                    range: None,
                },
            )),
            write_complete_tx: Some(write_complete_tx),
        },
    )
    .await;

    assert!(matches!(
        write_complete_rx.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    ));
    let queued = writer_rx
        .recv()
        .await
        .expect("writer should receive message");
    queued
        .write_complete_tx
        .expect("tracked write should include completion sender")
        .send(OutgoingWriteResult::Written)
        .expect("delivery waiter should remain online");
    assert_eq!(
        write_complete_rx.await.expect("writer should acknowledge"),
        OutgoingWriteResult::Written
    );
}

#[tokio::test]
async fn tracked_opt_out_is_not_a_target() {
    let connection_id = ConnectionId(406);
    let (writer_tx, mut writer_rx) = mpsc::channel(1);
    let mut connections = HashMap::from([(
        connection_id,
        OutboundConnectionState::new(
            writer_tx,
            ConnectionRouting::ready(
                /*experimental_api*/ true,
                HashSet::from(["configWarning".to_string()]),
            ),
            /*disconnect_sender*/ None,
        ),
    )]);
    let (write_complete_tx, write_complete_rx) = tokio::sync::oneshot::channel();

    route_outgoing_envelope(
        &mut connections,
        OutgoingEnvelope::ToConnection {
            connection_id,
            message: app_server_notification(ServerNotification::ConfigWarning(
                ConfigWarningNotification {
                    summary: "test".to_string(),
                    details: None,
                    path: None,
                    range: None,
                },
            )),
            write_complete_tx: Some(write_complete_tx),
        },
    )
    .await;

    assert_eq!(
        write_complete_rx
            .await
            .expect("filter should settle delivery"),
        OutgoingWriteResult::NotTarget
    );
    assert!(writer_rx.try_recv().is_err());
}

#[tokio::test]
async fn tracked_experimental_filter_is_not_a_target() {
    let connection_id = ConnectionId(407);
    let (writer_tx, mut writer_rx) = mpsc::channel(1);
    let mut connections = HashMap::from([(
        connection_id,
        OutboundConnectionState::new(
            writer_tx,
            ConnectionRouting::ready(/*experimental_api*/ false, HashSet::new()),
            /*disconnect_sender*/ None,
        ),
    )]);
    let (write_complete_tx, write_complete_rx) = tokio::sync::oneshot::channel();

    route_outgoing_envelope(
        &mut connections,
        OutgoingEnvelope::ToConnection {
            connection_id,
            message: app_server_notification(thread_realtime_started_notification()),
            write_complete_tx: Some(write_complete_tx),
        },
    )
    .await;

    assert_eq!(
        write_complete_rx
            .await
            .expect("filter should settle delivery"),
        OutgoingWriteResult::NotTarget
    );
    assert!(writer_rx.try_recv().is_err());
}

#[tokio::test]
async fn tracked_fanout_reports_partial_writer_success_per_subscriber() {
    let (outgoing_tx, mut outgoing_rx) = mpsc::channel(2);
    let outgoing = Arc::new(OutgoingMessageSender::new(
        outgoing_tx,
        codex_analytics::AnalyticsEventsClient::disabled(),
    ));
    let written_connection = ConnectionId(408);
    let disconnected_connection = ConnectionId(409);
    let (written_tx, mut written_rx) = mpsc::channel(1);
    let (disconnected_tx, disconnected_rx) = mpsc::channel(1);
    drop(disconnected_rx);
    let mut connections = HashMap::from([
        (
            written_connection,
            OutboundConnectionState::new(
                written_tx,
                ConnectionRouting::ready(/*experimental_api*/ true, HashSet::new()),
                /*disconnect_sender*/ None,
            ),
        ),
        (
            disconnected_connection,
            OutboundConnectionState::new(
                disconnected_tx,
                ConnectionRouting::ready(/*experimental_api*/ true, HashSet::new()),
                /*disconnect_sender*/ None,
            ),
        ),
    ]);
    let delivery = tokio::spawn({
        let outgoing = Arc::clone(&outgoing);
        async move {
            outgoing
                .try_send_server_notification_to_connections_with_timeout(
                    &[written_connection, disconnected_connection],
                    ServerNotification::ConfigWarning(ConfigWarningNotification {
                        summary: "test".to_string(),
                        details: None,
                        path: None,
                        range: None,
                    }),
                    Duration::from_secs(1),
                )
                .await
        }
    });

    for _ in 0..2 {
        let envelope = outgoing_rx
            .recv()
            .await
            .expect("fanout should enqueue message");
        route_outgoing_envelope(&mut connections, envelope).await;
    }
    written_rx
        .recv()
        .await
        .expect("connected writer should receive message")
        .write_complete_tx
        .expect("tracked message should carry writer acknowledgment")
        .send(OutgoingWriteResult::Written)
        .expect("fanout should still await writer");

    let delivery = delivery.await.expect("fanout task should finish");
    assert!(!delivery.truncated);
    assert_eq!(delivery.subscribers.len(), 2);
    assert!(delivery.subscribers.iter().any(|subscriber| {
        subscriber.connection_id == written_connection
            && subscriber.outcome == OutgoingDelivery::Written
    }));
    assert!(delivery.subscribers.iter().any(|subscriber| {
        subscriber.connection_id == disconnected_connection
            && subscriber.outcome == OutgoingDelivery::Retryable
    }));
}

#[tokio::test]
async fn tracked_fanout_times_out_after_writer_accepts_without_completing() {
    let (outgoing_tx, mut outgoing_rx) = mpsc::channel(1);
    let outgoing = Arc::new(OutgoingMessageSender::new(
        outgoing_tx,
        codex_analytics::AnalyticsEventsClient::disabled(),
    ));
    let connection_id = ConnectionId(410);
    let (writer_tx, mut writer_rx) = mpsc::channel(1);
    let mut connections = HashMap::from([(
        connection_id,
        OutboundConnectionState::new(
            writer_tx,
            ConnectionRouting::ready(/*experimental_api*/ true, HashSet::new()),
            /*disconnect_sender*/ None,
        ),
    )]);
    let delivery = tokio::spawn({
        let outgoing = Arc::clone(&outgoing);
        async move {
            outgoing
                .try_send_server_notification_to_connections_with_timeout(
                    &[connection_id],
                    ServerNotification::ConfigWarning(ConfigWarningNotification {
                        summary: "test".to_string(),
                        details: None,
                        path: None,
                        range: None,
                    }),
                    Duration::from_millis(10),
                )
                .await
        }
    });
    let envelope = outgoing_rx
        .recv()
        .await
        .expect("fanout should enqueue message");
    route_outgoing_envelope(&mut connections, envelope).await;
    let queued = writer_rx
        .recv()
        .await
        .expect("writer should accept tracked message");

    let delivery = timeout(Duration::from_secs(1), delivery)
        .await
        .expect("write deadline should finish")
        .expect("fanout task should not panic");
    assert_eq!(delivery.subscribers.len(), 1);
    assert_eq!(delivery.subscribers[0].outcome, OutgoingDelivery::Retryable);
    assert!(
        queued
            .write_complete_tx
            .expect("tracked message should carry writer acknowledgment")
            .send(OutgoingWriteResult::Written)
            .is_err()
    );
}

#[test_case("configWarning", false; "muted")]
#[test_case("other", true; "allowed")]
#[tokio::test]
async fn targeted_filter_runs_before_disconnect(opt_out: &str, expect_disconnect: bool) {
    let connection_id = ConnectionId(7);
    let (writer, _reader) = mpsc::channel(/*buffer*/ 1);
    let _full = writer.try_reserve().unwrap();
    let disconnect = CancellationToken::new();
    let routing = ConnectionRouting::ready(
        /*experimental_api*/ false,
        HashSet::from([opt_out.to_string()]),
    );
    let mut connections = HashMap::from([(
        connection_id,
        OutboundConnectionState::new(writer.clone(), routing, Some(disconnect.clone())),
    )]);
    let (written, mut receipt) = tokio::sync::oneshot::channel();

    route_outgoing_envelope(
        &mut connections,
        OutgoingEnvelope::ToConnection {
            connection_id,
            message: app_server_notification(ServerNotification::ConfigWarning(
                ConfigWarningNotification {
                    summary: "task_started".to_string(),
                    details: None,
                    path: None,
                    range: None,
                },
            )),
            write_complete_tx: Some(written),
        },
    )
    .await;

    let expected_receipt = if expect_disconnect {
        Err(tokio::sync::oneshot::error::TryRecvError::Closed)
    } else {
        Ok(OutgoingWriteResult::NotTarget)
    };
    assert_eq!(receipt.try_recv(), expected_receipt);
    assert_eq!(disconnect.is_cancelled(), expect_disconnect);
    assert_eq!(connections.contains_key(&connection_id), !expect_disconnect);
}

#[tokio::test]
async fn to_connection_notifications_are_dropped_for_opted_out_clients() {
    let connection_id = ConnectionId(10);
    let (writer_tx, mut writer_rx) = mpsc::channel(1);

    let mut connections = HashMap::new();
    connections.insert(
        connection_id,
        OutboundConnectionState::new(
            writer_tx,
            ConnectionRouting::ready(
                /*experimental_api*/ true,
                HashSet::from(["configWarning".to_string()]),
            ),
            /*disconnect_sender*/ None,
        ),
    );

    route_outgoing_envelope(
        &mut connections,
        OutgoingEnvelope::ToConnection {
            connection_id,
            message: app_server_notification(ServerNotification::ConfigWarning(
                ConfigWarningNotification {
                    summary: "task_started".to_string(),
                    details: None,
                    path: None,
                    range: None,
                },
            )),
            write_complete_tx: None,
        },
    )
    .await;

    assert!(
        writer_rx.try_recv().is_err(),
        "opted-out notifications should not reach clients"
    );
}

#[tokio::test]
async fn to_connection_notifications_are_preserved_for_non_opted_out_clients() {
    let connection_id = ConnectionId(11);
    let (writer_tx, mut writer_rx) = mpsc::channel(1);

    let mut connections = HashMap::new();
    connections.insert(
        connection_id,
        OutboundConnectionState::new(
            writer_tx,
            ConnectionRouting::ready(/*experimental_api*/ true, HashSet::new()),
            /*disconnect_sender*/ None,
        ),
    );

    route_outgoing_envelope(
        &mut connections,
        OutgoingEnvelope::ToConnection {
            connection_id,
            message: app_server_notification(ServerNotification::ConfigWarning(
                ConfigWarningNotification {
                    summary: "task_started".to_string(),
                    details: None,
                    path: None,
                    range: None,
                },
            )),
            write_complete_tx: None,
        },
    )
    .await;

    let message = writer_rx
        .recv()
        .await
        .expect("notification should reach non-opted-out clients");
    assert!(matches!(
        message.message,
        OutgoingMessage::AppServerNotification(ServerNotificationEnvelope {
            notification: ServerNotification::ConfigWarning(ConfigWarningNotification { summary, .. }),
            ..
        }) if summary == "task_started"
    ));
}

#[test_case(Arc::default(); "before publication")]
#[test_case(ConnectionRouting::ready(/*experimental_api*/ false, HashSet::new()); "stable client")]
#[tokio::test]
async fn experimental_notifications_are_dropped_without_capability(
    routing: Arc<ConnectionRouting>,
) {
    let connection_id = ConnectionId(12);
    let (writer_tx, mut writer_rx) = mpsc::channel(1);

    let mut connections = HashMap::new();
    connections.insert(
        connection_id,
        OutboundConnectionState::new(writer_tx, routing, /*disconnect_sender*/ None),
    );

    route_outgoing_envelope(
        &mut connections,
        OutgoingEnvelope::ToConnection {
            connection_id,
            message: app_server_notification(thread_realtime_started_notification()),
            write_complete_tx: None,
        },
    )
    .await;

    assert!(
        writer_rx.try_recv().is_err(),
        "experimental notifications should not reach clients without capability"
    );

    let recovery = AuthRecoveryNotification {
        thread_id: "thread-1".to_string(),
        turn_id: "turn-1".to_string(),
        provider: "Amazon Bedrock".to_string(),
        message: "Refreshing AWS authentication.".to_string(),
    };

    for (method, notification) in [
        (
            "modelProvider/authRecoveryStarted",
            ServerNotification::AuthRecoveryStarted(recovery.clone()),
        ),
        (
            "modelProvider/authRecoveryCompleted",
            ServerNotification::AuthRecoveryCompleted(recovery),
        ),
    ] {
        route_outgoing_envelope(
            &mut connections,
            OutgoingEnvelope::ToConnection {
                connection_id,
                message: app_server_notification(notification),
                write_complete_tx: None,
            },
        )
        .await;

        let message = writer_rx
            .try_recv()
            .expect("stable auth recovery notification should reach clients without capability");
        let OutgoingMessage::AppServerNotification(envelope) = message.message else {
            panic!("stable auth recovery notification should be delivered");
        };
        assert_eq!(envelope.notification.to_string(), method);
    }
}

#[tokio::test]
async fn experimental_notifications_are_preserved_with_capability() {
    let connection_id = ConnectionId(13);
    let (writer_tx, mut writer_rx) = mpsc::channel(1);

    let mut connections = HashMap::new();
    connections.insert(
        connection_id,
        OutboundConnectionState::new(
            writer_tx,
            ConnectionRouting::ready(/*experimental_api*/ true, HashSet::new()),
            /*disconnect_sender*/ None,
        ),
    );

    route_outgoing_envelope(
        &mut connections,
        OutgoingEnvelope::ToConnection {
            connection_id,
            message: app_server_notification(thread_realtime_started_notification()),
            write_complete_tx: None,
        },
    )
    .await;

    let message = writer_rx
        .recv()
        .await
        .expect("experimental notification should reach opted-in client");
    assert!(matches!(
        message.message,
        OutgoingMessage::AppServerNotification(ServerNotificationEnvelope {
            notification: ServerNotification::ThreadRealtimeStarted(_),
            ..
        })
    ));
}

#[test_case(Audience::Targeted; "targeted")]
#[test_case(Audience::Broadcast; "broadcast")]
#[tokio::test]
async fn approval_fields_follow_each_recipient(audience: Audience) {
    let stable_id = ConnectionId(8);
    let experimental_id = ConnectionId(9);
    let (stable_writer, mut stable) = mpsc::channel(/*buffer*/ 1);
    let (experimental_writer, mut experimental) = mpsc::channel(/*buffer*/ 1);
    // Method opt-outs only apply to notifications. This is a server request.
    let opted_out = HashSet::from(["item/commandExecution/requestApproval".to_string()]);
    let mut connections = HashMap::from([
        (
            stable_id,
            OutboundConnectionState::new(
                stable_writer,
                ConnectionRouting::ready(/*experimental_api*/ false, opted_out),
                /*disconnect_sender*/ None,
            ),
        ),
        (
            experimental_id,
            OutboundConnectionState::new(
                experimental_writer,
                ConnectionRouting::ready(/*experimental_api*/ true, HashSet::new()),
                /*disconnect_sender*/ None,
            ),
        ),
    ]);
    let message = OutgoingMessage::Request(ServerRequest::CommandExecutionRequestApproval {
        request_id: RequestId::Integer(1),
        params: codex_app_server_protocol::CommandExecutionRequestApprovalParams {
            kind: Default::default(),
            thread_id: "thr_123".to_string(),
            turn_id: "turn_123".to_string(),
            item_id: "call_123".to_string(),
            started_at_ms: 0,
            approval_id: None,
            environment_id: None,
            reason: Some("Need extra read access".to_string()),
            network_approval_context: None,
            command: Some("cat file".to_string()),
            cwd: Some(absolute_path("/tmp").into()),
            command_actions: None,
            additional_permissions: Some(codex_app_server_protocol::AdditionalPermissionProfile {
                network: None,
                file_system: Some(codex_app_server_protocol::AdditionalFileSystemPermissions {
                    read: Some(vec![absolute_path("/tmp/allowed").into()]),
                    write: None,
                    glob_scan_max_depth: None,
                    entries: None,
                }),
            }),
            proposed_execpolicy_amendment: None,
            proposed_network_policy_amendments: None,
            available_decisions: None,
        },
    });

    match audience {
        Audience::Targeted => {
            for connection_id in [stable_id, experimental_id] {
                route_outgoing_envelope(
                    &mut connections,
                    OutgoingEnvelope::ToConnection {
                        connection_id,
                        message: message.clone(),
                        write_complete_tx: None,
                    },
                )
                .await;
            }
        }
        Audience::Broadcast => {
            route_outgoing_envelope(&mut connections, OutgoingEnvelope::Broadcast { message })
                .await;
        }
    }

    let stable = serde_json::to_value(stable.try_recv().unwrap().message).unwrap();
    assert_eq!(stable["params"].get("additionalPermissions"), None);
    let experimental = serde_json::to_value(experimental.try_recv().unwrap().message).unwrap();
    let allowed_path = absolute_path("/tmp/allowed").to_string_lossy().into_owned();
    assert_eq!(
        experimental["params"]["additionalPermissions"],
        json!({
            "network": null,
            "fileSystem": { "read": [allowed_path], "write": null },
        })
    );
}

/// Broadcasts preserve their payload for eligible recipients and skip every other connection.
/// The empty eligible set must not accidentally send to an uninitialized or opted-out client.
#[tokio::test]
async fn broadcast_only_reaches_eligible_connections() {
    for eligible_count in 0..=2 {
        let notification = thread_realtime_started_notification();
        let method = notification.to_string();
        let message = app_server_notification(notification);
        let expected = serde_json::to_value(&message).expect("serialize notification");
        let mut connections = HashMap::new();
        let mut receivers = Vec::new();
        let routes = [
            Arc::default(),
            ConnectionRouting::ready(/*experimental_api*/ false, HashSet::new()),
            ConnectionRouting::ready(/*experimental_api*/ true, HashSet::from([method])),
        ]
        .into_iter()
        .chain(
            (0..eligible_count)
                .map(|_| ConnectionRouting::ready(/*experimental_api*/ true, HashSet::new())),
        );
        for (index, routing) in routes.enumerate() {
            let (writer_tx, writer_rx) = mpsc::channel(1);
            connections.insert(
                ConnectionId(index as u64),
                OutboundConnectionState::new(writer_tx, routing, /*disconnect_sender*/ None),
            );
            receivers.push(writer_rx);
        }

        route_outgoing_envelope(&mut connections, OutgoingEnvelope::Broadcast { message }).await;

        for (index, mut receiver) in receivers.into_iter().enumerate() {
            if index < 3 {
                assert!(receiver.try_recv().is_err());
            } else {
                let queued = receiver
                    .try_recv()
                    .expect("eligible client receives notification");
                assert_eq!(serde_json::to_value(&queued.message).unwrap(), expected);
                assert!(queued.write_complete_tx.is_none());
                assert!(receiver.try_recv().is_err());
            }
        }
    }
}

#[tokio::test]
async fn broadcast_keeps_its_recipients_while_a_writer_is_blocked() {
    let mut connections = HashMap::new();
    let mut clients = HashMap::new();
    for id in [ConnectionId(1), ConnectionId(2)] {
        let (writer, reader) = mpsc::channel(/*buffer*/ 1);
        let routing = Arc::new(ConnectionRouting::default());
        let policy = DeliveryPolicy::new(/*experimental_api*/ true, HashSet::new());
        let open = routing.publish(Arc::new(policy)).unwrap();
        connections.insert(
            id,
            OutboundConnectionState::new(writer, routing, /*disconnect_sender*/ None),
        );
        clients.insert(id, (open, reader));
    }

    // Block the first writer in the map's actual scan order. A lazy scan
    // would then include the second client after the wait.
    let mut scan = connections.iter();
    let (first_id, first) = scan.next().unwrap();
    let (late_id, _) = scan.next().unwrap();
    let slot = first.writer.clone().try_reserve_owned().unwrap();
    let (open_first, mut first) = clients.remove(first_id).unwrap();
    let (open_late, late) = clients.remove(late_id).unwrap();
    open_first.open();
    let broadcast = || OutgoingEnvelope::Broadcast {
        message: app_server_notification(thread_realtime_started_notification()),
    };
    {
        let mut send = std::pin::pin!(route_outgoing_envelope(&mut connections, broadcast()));
        assert!(futures::poll!(&mut send).is_pending());
        open_late.open();
        drop(slot);
        send.await;
    }
    first.try_recv().expect("first broadcast");
    assert!(late.is_empty());

    route_outgoing_envelope(&mut connections, broadcast()).await;
    assert_eq!((first.len(), late.len()), (1, 1));
}

#[tokio::test]
async fn broadcast_does_not_block_on_slow_connection() {
    let fast_connection_id = ConnectionId(1);
    let slow_connection_id = ConnectionId(2);

    let (fast_writer_tx, mut fast_writer_rx) = mpsc::channel(1);
    let (slow_writer_tx, mut slow_writer_rx) = mpsc::channel(1);
    let fast_disconnect_token = CancellationToken::new();
    let slow_disconnect_token = CancellationToken::new();

    let mut connections = HashMap::new();
    connections.insert(
        fast_connection_id,
        OutboundConnectionState::new(
            fast_writer_tx,
            ConnectionRouting::ready(/*experimental_api*/ true, HashSet::new()),
            Some(fast_disconnect_token.clone()),
        ),
    );
    connections.insert(
        slow_connection_id,
        OutboundConnectionState::new(
            slow_writer_tx.clone(),
            ConnectionRouting::ready(/*experimental_api*/ true, HashSet::new()),
            Some(slow_disconnect_token.clone()),
        ),
    );

    let queued_message = app_server_notification(ServerNotification::ConfigWarning(
        ConfigWarningNotification {
            summary: "already-buffered".to_string(),
            details: None,
            path: None,
            range: None,
        },
    ));
    slow_writer_tx
        .try_send(QueuedOutgoingMessage::new(queued_message))
        .expect("channel should have room");

    let broadcast_message = app_server_notification(ServerNotification::ConfigWarning(
        ConfigWarningNotification {
            summary: "test".to_string(),
            details: None,
            path: None,
            range: None,
        },
    ));
    timeout(
        Duration::from_millis(100),
        route_outgoing_envelope(
            &mut connections,
            OutgoingEnvelope::Broadcast {
                message: broadcast_message,
            },
        ),
    )
    .await
    .expect("broadcast should return even when one connection is slow");
    assert!(!connections.contains_key(&slow_connection_id));
    assert!(slow_disconnect_token.is_cancelled());
    assert!(!fast_disconnect_token.is_cancelled());
    let fast_message = fast_writer_rx
        .try_recv()
        .expect("fast connection should receive the broadcast notification");
    assert!(matches!(
        fast_message.message,
        OutgoingMessage::AppServerNotification(ServerNotificationEnvelope {
            notification: ServerNotification::ConfigWarning(ConfigWarningNotification { summary, .. }),
            ..
        }) if summary == "test"
    ));

    let slow_message = slow_writer_rx
        .try_recv()
        .expect("slow connection should retain its original buffered message");
    assert!(matches!(
        slow_message.message,
        OutgoingMessage::AppServerNotification(ServerNotificationEnvelope {
            notification: ServerNotification::ConfigWarning(ConfigWarningNotification { summary, .. }),
            ..
        }) if summary == "already-buffered"
    ));
}

#[tokio::test]
async fn to_connection_stdio_waits_instead_of_disconnecting_when_writer_queue_is_full() {
    let connection_id = ConnectionId(3);
    let (writer_tx, mut writer_rx) = mpsc::channel(1);
    writer_tx
        .send(QueuedOutgoingMessage::new(app_server_notification(
            ServerNotification::ConfigWarning(ConfigWarningNotification {
                summary: "queued".to_string(),
                details: None,
                path: None,
                range: None,
            }),
        )))
        .await
        .expect("channel should accept the first queued message");

    let mut connections = HashMap::new();
    connections.insert(
        connection_id,
        OutboundConnectionState::new(
            writer_tx,
            ConnectionRouting::ready(/*experimental_api*/ true, HashSet::new()),
            /*disconnect_sender*/ None,
        ),
    );

    let route_task = tokio::spawn(async move {
        route_outgoing_envelope(
            &mut connections,
            OutgoingEnvelope::ToConnection {
                connection_id,
                message: app_server_notification(ServerNotification::ConfigWarning(
                    ConfigWarningNotification {
                        summary: "second".to_string(),
                        details: None,
                        path: None,
                        range: None,
                    },
                )),
                write_complete_tx: None,
            },
        )
        .await
    });

    let first = timeout(Duration::from_millis(100), writer_rx.recv())
        .await
        .expect("first queued message should be readable")
        .expect("first queued message should exist");
    timeout(Duration::from_millis(100), route_task)
        .await
        .expect("routing should finish after the first queued message is drained")
        .expect("routing task should succeed");

    assert!(matches!(
        first.message,
        OutgoingMessage::AppServerNotification(ServerNotificationEnvelope {
            notification: ServerNotification::ConfigWarning(ConfigWarningNotification { summary, .. }),
            ..
        }) if summary == "queued"
    ));
    let second = writer_rx
        .try_recv()
        .expect("second notification should be delivered once the queue has room");
    assert!(matches!(
        second.message,
        OutgoingMessage::AppServerNotification(ServerNotificationEnvelope {
            notification: ServerNotification::ConfigWarning(ConfigWarningNotification { summary, .. }),
            ..
        }) if summary == "second"
    ));
}
