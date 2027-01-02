use super::*;
use crate::session::storage::jsonl::AppendDurability;

pub(in crate::session) struct ActorGuard {
    pub(in crate::session) handle: PersistenceHandle,
    task: tokio::task::JoinHandle<()>,
}

impl ActorGuard {
    pub(in crate::session) async fn stop(self) {
        self.task.abort();
        let _ = self.task.await;
    }
}

pub(in crate::session) fn test_actor(info: Info, storage: Arc<dyn StorageAdapter>) -> ActorGuard {
    test_actor_with_remote_sync(info, storage, None)
}

fn test_actor_with_remote_sync(
    info: Info,
    storage: Arc<dyn StorageAdapter>,
    remote_sync: Option<RemoteSync>,
) -> ActorGuard {
    test_actor_inner(info, storage, remote_sync, false, None)
}

fn test_actor_with_gateway(
    info: Info,
    storage: Arc<dyn StorageAdapter>,
    gateway: GatewaySender,
) -> ActorGuard {
    test_actor_inner(info, storage, None, false, Some(gateway))
}

fn test_actor_inner(
    info: Info,
    storage: Arc<dyn StorageAdapter>,
    remote_sync: Option<RemoteSync>,
    mark_summary_done: bool,
    gateway: Option<GatewaySender>,
) -> ActorGuard {
    let (tx, rx) = mpsc::unbounded_channel();
    let (disk_full_tx, disk_full_rx) = tokio::sync::watch::channel(false);
    let retry_status_mirror: crate::session::persistence::RetryStatusMirrorSlot =
        Default::default();
    let sampling_client = OaiCompatClient::new(fuigo_sampler::SamplerConfig::default()).unwrap();
    let mut summary =
        crate::session::summary::SummaryGenerator::new(crate::session::summary::SummaryConfig {
            sampling_client,
            auth_manager: None,
            model: String::new(),
            policy: Default::default(),
            session_id: info.id.to_string(),
            persistence_tx: tx.downgrade(),
        });
    if mark_summary_done {
        summary.mark_done();
    }
    let task = tokio::spawn(
        SessionPersistence {
            info,
            storage,
            pending_notification: None,
            rx,
            remote_sync,
            // These tests run the actor as resumed; the backfill on writeback upgrade only runs for a fresh session
            created_fresh: false,
            relay_sync: None,
            summary,
            registry_title_sync: None,
            gateway,
            search_index: crate::session::storage::search::SharedSearchIndex::never_indexed(),
            disk_full_tx,
            disk_full_notified: false,
            save_failed_notified: Default::default(),
            retry_status_mirror: retry_status_mirror.clone(),
            dirty_files: Default::default(),
            pending_write_error: None,
            last_usage_live: None,
            last_usage_turn: None,
            last_incoming_turn: None,
            turn_start_guard: None,
        }
        .run(),
    );
    ActorGuard {
        handle: PersistenceHandle::from_parts_for_test_with_mirror(
            tx,
            disk_full_rx,
            retry_status_mirror,
        ),
        task,
    }
}

fn notification(info: &Info, text: &str) -> acp::SessionNotification {
    acp::SessionNotification::new(
        info.id.clone(),
        acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new(acp::ContentBlock::Text(
            acp::TextContent::new(text),
        ))),
    )
}

fn neutral_update(info: &Info, text: &str) -> SessionUpdate {
    SessionUpdate::Acp(Box::new(notification(info, text)))
}

#[tokio::test]
async fn closing_saves_a_turn_whose_usage_lock_was_busy() {
    let dir = tempfile::tempdir().unwrap();
    let info = Info {
        id: acp::SessionId::new("contended-usage"),
        cwd: fuigo_paths::path_key(dir.path()),
    };
    let storage = Arc::new(JsonlStorageAdapter::with_explicit_session_dir(
        dir.path().to_path_buf(),
    ));
    storage
        .init_session(&info, default_model_id())
        .await
        .unwrap();
    let lock = std::fs::File::create(dir.path().join("usage.json.lock")).unwrap();
    fs2::FileExt::lock_exclusive(&lock).unwrap();
    let actor = test_actor(info.clone(), storage.clone());
    actor
        .handle
        .tx
        .send(PersistenceMsg::UsageTurn {
            turn_number: 1,
            live: UsageSummary {
                input_tokens: 42,
                model_calls: 1,
                ..UsageSummary::default()
            },
        })
        .unwrap();
    let (respond_to, probed) = tokio::sync::oneshot::channel();
    actor
        .handle
        .tx
        .send(PersistenceMsg::ProbeWritable { respond_to })
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(30), probed)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    drop(lock);

    actor.handle.tx.send(PersistenceMsg::ReleaseWriter).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(15), actor.task)
        .await
        .unwrap()
        .unwrap();
    let persisted = storage
        .read_usage(&info)
        .await
        .unwrap()
        .expect("saved usage");
    assert_eq!(persisted.session.input_tokens, 42);
    assert_eq!(persisted.turns[0].usage.input_tokens, 42);
}

#[tokio::test]
async fn writeback_backfill_is_fresh_only_and_acp_only() {
    let info = Info {
        id: acp::SessionId::new("wb-backfill"),
        cwd: "/test".into(),
    };

    // Fresh session: every ACP update is queued to the writeback sync.
    let (sync, mut observed) = RemoteSync::test_observer();
    let updates = vec![neutral_update(&info, "a"), neutral_update(&info, "b")];
    let n = backfill_updates_to_sync(true, updates, &sync);
    assert_eq!(n, 2, "a fresh session backfills its full local ACP history");
    for _ in 0..2 {
        tokio::time::timeout(std::time::Duration::from_secs(1), observed.recv())
            .await
            .expect("backfilled notification not observed within 1s")
            .expect("observer channel closed unexpectedly");
    }

    // Resumed session: nothing is backfilled (prior history may already be synced).
    let (sync2, mut observed2) = RemoteSync::test_observer();
    let n2 = backfill_updates_to_sync(false, vec![neutral_update(&info, "a")], &sync2);
    assert_eq!(n2, 0, "a resumed session is forward-only, no backfill");
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(200), observed2.recv())
            .await
            .is_err(),
        "resumed session must not re-send any prior history",
    );
}

fn break_summary_writes(dir: &std::path::Path) {
    let summary = dir.join("summary.json");
    std::fs::remove_file(&summary).unwrap();
    std::fs::create_dir(summary).unwrap();
}

fn break_plan_writes(dir: &std::path::Path) {
    std::fs::create_dir(dir.join("plan.json")).unwrap();
}

async fn recv_observed(
    observed: &mut tokio::sync::mpsc::UnboundedReceiver<acp::SessionNotification>,
) -> acp::SessionNotification {
    tokio::time::timeout(std::time::Duration::from_secs(1), observed.recv())
        .await
        .expect("remote sync timed out")
        .expect("remote sync observer closed")
}

#[test]
fn committed_error_returns_sync_disposition() {
    let info = Info {
        id: acp::SessionId::new("committed-update"),
        cwd: "/test".into(),
    };
    let notification = notification(&info, "committed");
    let PendingAppendOutcome::CommittedErr(sync_notification, error) =
        SessionPersistence::finish_pending_append(
            notification,
            Err(crate::session::storage::AppendUpdateError::Committed(
                io::Error::other("summary patch failed"),
            )),
        )
    else {
        panic!("expected committed failure");
    };
    assert_eq!(sync_notification.session_id, info.id);
    assert_eq!(error.to_string(), "summary patch failed");
}

#[test]
fn uncommitted_error_returns_restore_disposition() {
    let info = Info {
        id: acp::SessionId::new("uncommitted-update"),
        cwd: "/test".into(),
    };
    let notification = notification(&info, "pending");
    let PendingAppendOutcome::NotCommittedErr(pending_notification, error) =
        SessionPersistence::finish_pending_append(
            notification,
            Err(crate::session::storage::AppendUpdateError::NotCommitted(
                io::Error::other("append failed"),
            )),
        )
    else {
        panic!("expected uncommitted failure");
    };
    assert_eq!(pending_notification.session_id, info.id);
    assert_eq!(error.to_string(), "append failed");
}

#[tokio::test]
async fn noop_handle_rejects_durable_append() {
    let info = Info {
        id: acp::SessionId::new("noop-durable-update"),
        cwd: "/test".into(),
    };
    assert!(matches!(
        PersistenceHandle::noop()
            .append_update_durably(neutral_update(&info, "durable"))
            .await,
        Err(DurableAppendError::NotCommitted(error))
            if error.kind() == io::ErrorKind::Unsupported
    ));
}

#[tokio::test]
async fn pending_drain_disposition_controls_remote_sync() {
    let info = Info {
        id: acp::SessionId::new("pending-remote-sync"),
        cwd: "/test".into(),
    };
    let storage = JsonlStorageAdapter::with_update_append_probe("/unused".into(), |_| {
        Err(io::Error::other("append failed"))
    });
    let (remote_sync, mut observed) = RemoteSync::test_observer();
    let actor = test_actor_with_remote_sync(info.clone(), Arc::new(storage), Some(remote_sync));
    actor
        .handle
        .tx
        .send(PersistenceMsg::Update(neutral_update(&info, "pending")))
        .unwrap();
    assert!(matches!(
        actor
            .handle
            .append_update_durably(neutral_update(&info, "durable"))
            .await,
        Err(DurableAppendError::NotCommitted(_))
    ));
    assert!(observed.try_recv().is_err());
    actor.stop().await;

    let dir = tempfile::tempdir().unwrap();
    let attempts = Arc::new(std::sync::Mutex::new(Vec::new()));
    let observed_attempts = attempts.clone();
    let storage = Arc::new(JsonlStorageAdapter::with_update_append_probe(
        dir.path().to_path_buf(),
        move |durability| {
            observed_attempts.lock().unwrap().push(durability);
            Ok(())
        },
    ));
    storage
        .init_session(&info, default_model_id())
        .await
        .unwrap();
    let (remote_sync, mut observed) = RemoteSync::test_observer();
    let actor = test_actor_with_remote_sync(info.clone(), storage, Some(remote_sync));
    actor
        .handle
        .tx
        .send(PersistenceMsg::Update(neutral_update(&info, "pending")))
        .unwrap();
    break_summary_writes(dir.path());
    assert!(matches!(
        actor
            .handle
            .append_update_durably(neutral_update(&info, "durable"))
            .await,
        Err(DurableAppendError::Committed(_))
    ));
    let synced = recv_observed(&mut observed).await;
    assert_eq!(synced.session_id, info.id);
    assert!(matches!(
        attempts.lock().unwrap().as_slice(),
        [AppendDurability::Buffered, AppendDurability::Durable]
    ));
    actor.stop().await;
}

#[tokio::test]
async fn durable_append_committed_failure_is_synced() {
    let dir = tempfile::tempdir().unwrap();
    let info = Info {
        id: acp::SessionId::new("durable-remote-sync"),
        cwd: "/test".into(),
    };
    let storage = Arc::new(JsonlStorageAdapter::with_explicit_session_dir(
        dir.path().to_path_buf(),
    ));
    storage
        .init_session(&info, default_model_id())
        .await
        .unwrap();
    break_summary_writes(dir.path());
    let (remote_sync, mut observed) = RemoteSync::test_observer();
    let actor = test_actor_with_remote_sync(info.clone(), storage, Some(remote_sync));
    assert!(matches!(
        actor
            .handle
            .append_update_durably(neutral_update(&info, "durable"))
            .await,
        Err(DurableAppendError::Committed(_))
    ));
    let synced = recv_observed(&mut observed).await;
    assert_eq!(synced.session_id, info.id);
    actor.stop().await;
}

#[tokio::test]
async fn failed_pending_drain_retains_record_and_skips_durable_update() {
    let info = Info {
        id: acp::SessionId::new("durable-drain-failure"),
        cwd: "/test".into(),
    };
    let attempts = Arc::new(std::sync::Mutex::new(Vec::new()));
    let observed = attempts.clone();
    let storage =
        JsonlStorageAdapter::with_update_append_probe("/unused".into(), move |durability| {
            observed.lock().unwrap().push(durability);
            Err(io::Error::other("pending append failed"))
        });
    let actor = test_actor(info.clone(), Arc::new(storage));
    actor
        .handle
        .tx
        .send(PersistenceMsg::Update(neutral_update(&info, "pending")))
        .unwrap();
    for _ in 0..2 {
        assert_eq!(
            actor
                .handle
                .append_update_durably(neutral_update(&info, "durable"))
                .await
                .unwrap_err()
                .to_string(),
            "pending append failed"
        );
    }
    assert!(matches!(
        attempts.lock().unwrap().as_slice(),
        [AppendDurability::Buffered, AppendDurability::Buffered]
    ));
    actor.stop().await;
}

#[tokio::test]
async fn committed_pending_drain_still_writes_the_durable_update() {
    let dir = tempfile::tempdir().unwrap();
    let info = Info {
        id: acp::SessionId::new("durable-after-committed-drain"),
        cwd: "/test".into(),
    };
    let storage = Arc::new(JsonlStorageAdapter::with_explicit_session_dir(
        dir.path().to_path_buf(),
    ));
    storage
        .init_session(&info, default_model_id())
        .await
        .unwrap();
    let actor = test_actor(info.clone(), storage);
    actor
        .handle
        .tx
        .send(PersistenceMsg::Update(neutral_update(&info, "pending")))
        .unwrap();
    break_summary_writes(dir.path());
    assert!(matches!(
        actor
            .handle
            .append_update_durably(neutral_update(&info, "terminal"))
            .await,
        Err(DurableAppendError::Committed(_))
    ));
    let jsonl = std::fs::read_to_string(dir.path().join("updates.jsonl")).unwrap();
    assert!(
        jsonl.contains("pending") && jsonl.contains("terminal"),
        "a committed drain must not drop the durable terminal: {jsonl}"
    );
    actor.stop().await;
}

#[tokio::test]
async fn durable_append_drains_pending_update_in_fifo_order() {
    let dir = tempfile::tempdir().unwrap();
    let info = Info {
        id: acp::SessionId::new("durable-update"),
        cwd: dir.path().to_string_lossy().into_owned(),
    };
    let storage = Arc::new(JsonlStorageAdapter::with_explicit_session_dir(
        dir.path().to_path_buf(),
    ));
    storage
        .init_session(&info, default_model_id())
        .await
        .unwrap();
    let actor = test_actor(info.clone(), storage.clone());
    actor
        .handle
        .tx
        .send(PersistenceMsg::Update(neutral_update(&info, "before")))
        .unwrap();
    actor
        .handle
        .append_update_durably(neutral_update(&info, "durable"))
        .await
        .unwrap();
    let summary = storage.load_summary(&info).await.unwrap();
    assert_eq!(summary.num_messages, 2);

    let updates = storage
        .load_session(&info, crate::session::storage::Access::Reader)
        .await
        .unwrap()
        .updates;
    let texts = updates
        .iter()
        .filter_map(|update| {
            let SessionUpdate::Acp(notification) = update else {
                return None;
            };
            let acp::SessionUpdate::AgentMessageChunk(chunk) = &notification.update else {
                return None;
            };
            let acp::ContentBlock::Text(text) = &chunk.content else {
                return None;
            };
            Some(text.text.clone())
        })
        .collect::<Vec<_>>();
    assert_eq!(texts, ["before", "durable"]);
    actor.stop().await;
}

async fn flush_ack(handle: &PersistenceHandle) -> io::Result<()> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    handle
        .tx
        .send(PersistenceMsg::FlushAndAck { respond_to: tx })
        .unwrap();
    rx.await.unwrap()
}

fn merge_boundary_update(info: &Info, text: &str) -> SessionUpdate {
    let mut chunk_meta = serde_json::Map::new();
    chunk_meta.insert("mergeBoundary".into(), serde_json::json!(true));
    SessionUpdate::Acp(Box::new(acp::SessionNotification::new(
        info.id.clone(),
        acp::SessionUpdate::AgentMessageChunk(
            acp::ContentChunk::new(acp::ContentBlock::Text(acp::TextContent::new(text)))
                .meta(Some(chunk_meta)),
        ),
    )))
}

struct SyncBarrierProbe {
    appends: Arc<std::sync::Mutex<Vec<AppendDurability>>>,
    syncs: Arc<std::sync::Mutex<Vec<crate::session::storage::SessionFileSet>>>,
}

fn actor_with_barrier_probes(dir: &std::path::Path, info: &Info) -> (ActorGuard, SyncBarrierProbe) {
    let appends = Arc::new(std::sync::Mutex::new(Vec::new()));
    let observed_appends = appends.clone();
    let syncs = Arc::new(std::sync::Mutex::new(Vec::new()));
    let observed_syncs = syncs.clone();
    let storage = Arc::new(JsonlStorageAdapter::with_probes(
        dir.to_path_buf(),
        move |durability| {
            observed_appends.lock().unwrap().push(durability);
            Ok(())
        },
        move |files| {
            observed_syncs.lock().unwrap().push(files);
            Ok(())
        },
    ));
    let actor = test_actor(info.clone(), storage);
    (actor, SyncBarrierProbe { appends, syncs })
}

#[tokio::test]
async fn flush_and_ack_syncs_only_dirty_files_once_and_keeps_streamed_appends_buffered() {
    let dir = tempfile::tempdir().unwrap();
    let info = Info {
        id: acp::SessionId::new("flush-ack-sync"),
        cwd: "/test".into(),
    };
    JsonlStorageAdapter::with_explicit_session_dir(dir.path().to_path_buf())
        .init_session(&info, default_model_id())
        .await
        .unwrap();
    let (actor, probe) = actor_with_barrier_probes(dir.path(), &info);

    for text in ["chunk-a", "chunk-b"] {
        actor
            .handle
            .tx
            .send(PersistenceMsg::Update(neutral_update(&info, text)))
            .unwrap();
    }
    actor
        .handle
        .tx
        .send(PersistenceMsg::Update(merge_boundary_update(
            &info, "boundary",
        )))
        .unwrap();
    flush_ack(&actor.handle).await.unwrap();

    assert!(
        matches!(
            probe.appends.lock().unwrap().as_slice(),
            [AppendDurability::Buffered, AppendDurability::Buffered]
        ),
        "every streamed-chunk append must stay buffered (no per-chunk syncs)"
    );
    assert_eq!(
        probe.syncs.lock().unwrap().as_slice(),
        [crate::session::storage::SessionFileSet {
            updates: true,
            ..Default::default()
        }],
        "the barrier must sync exactly once, covering only the dirtied updates file"
    );

    flush_ack(&actor.handle).await.unwrap();
    assert_eq!(
        probe.syncs.lock().unwrap().len(),
        1,
        "a second barrier with nothing dirtied since the first must sync no files"
    );
    actor.stop().await;
}

#[tokio::test]
async fn idle_flush_and_ack_acks_without_syncing_any_files() {
    let dir = tempfile::tempdir().unwrap();
    let info = Info {
        id: acp::SessionId::new("flush-ack-idle"),
        cwd: "/test".into(),
    };
    JsonlStorageAdapter::with_explicit_session_dir(dir.path().to_path_buf())
        .init_session(&info, default_model_id())
        .await
        .unwrap();
    let (actor, probe) = actor_with_barrier_probes(dir.path(), &info);

    flush_ack(&actor.handle).await.unwrap();

    assert!(
        probe.syncs.lock().unwrap().is_empty(),
        "an idle barrier must not pay for untouched files"
    );
    actor.stop().await;
}

#[tokio::test]
async fn buffered_chat_plan_and_rewind_writes_dirty_exactly_their_files() {
    let dir = tempfile::tempdir().unwrap();
    let info = Info {
        id: acp::SessionId::new("flush-ack-dirty-set"),
        cwd: "/test".into(),
    };
    JsonlStorageAdapter::with_explicit_session_dir(dir.path().to_path_buf())
        .init_session(&info, default_model_id())
        .await
        .unwrap();
    let (actor, probe) = actor_with_barrier_probes(dir.path(), &info);

    actor
        .handle
        .tx
        .send(PersistenceMsg::Chat(ConversationItem::user("hello")))
        .unwrap();
    actor
        .handle
        .tx
        .send(PersistenceMsg::PlanState(TodoState::default()))
        .unwrap();
    actor
        .handle
        .tx
        .send(PersistenceMsg::RewindPoint(RewindPoint::new(0)))
        .unwrap();
    flush_ack(&actor.handle).await.unwrap();

    assert_eq!(
        probe.syncs.lock().unwrap().as_slice(),
        [crate::session::storage::SessionFileSet {
            chat: true,
            rewind_points: true,
            ..Default::default()
        }],
        "buffered chat/rewind writes must dirty exactly their files; \
         atomic-rename writes (plan, summary bookkeeping) are durable at write time and stay out"
    );
    actor.stop().await;
}

#[tokio::test]
async fn copy_file_flush_syncs_every_file_regardless_of_dirtiness() {
    let dir = tempfile::tempdir().unwrap();
    let info = Info {
        id: acp::SessionId::new("copy-file-sync-all"),
        cwd: "/test".into(),
    };
    JsonlStorageAdapter::with_explicit_session_dir(dir.path().to_path_buf())
        .init_session(&info, default_model_id())
        .await
        .unwrap();
    let (actor, probe) = actor_with_barrier_probes(dir.path(), &info);

    let (one_shot, copied) = tokio::sync::oneshot::channel();
    actor
        .handle
        .tx
        .send(PersistenceMsg::CopyFile { one_shot })
        .unwrap();
    copied.await.unwrap().unwrap();

    assert_eq!(
        probe.syncs.lock().unwrap().as_slice(),
        [crate::session::storage::SessionFileSet::ALL],
        "a CopyFile snapshot must sync the full barrier file set even when clean"
    );
    actor.stop().await;
}

#[tokio::test]
async fn flush_and_ack_syncs_chat_when_summary_bookkeeping_fails_after_append() {
    let dir = tempfile::tempdir().unwrap();
    let info = Info {
        id: acp::SessionId::new("flush-ack-chat-committed"),
        cwd: "/test".into(),
    };
    JsonlStorageAdapter::with_explicit_session_dir(dir.path().to_path_buf())
        .init_session(&info, default_model_id())
        .await
        .unwrap();
    break_summary_writes(dir.path());
    let (actor, probe) = actor_with_barrier_probes(dir.path(), &info);

    actor
        .handle
        .tx
        .send(PersistenceMsg::Chat(ConversationItem::user("hello")))
        .unwrap();
    flush_ack(&actor.handle).await.unwrap();

    assert_eq!(
        probe.syncs.lock().unwrap().as_slice(),
        [crate::session::storage::SessionFileSet {
            chat: true,
            ..Default::default()
        }],
        "a chat append that reached the page cache must stay on the barrier dirty set even when summary bookkeeping fails"
    );
    assert!(
        std::fs::read_to_string(dir.path().join("chat_history.jsonl"))
            .unwrap()
            .contains("hello"),
        "the chat JSONL record must survive the bookkeeping failure"
    );
    actor.stop().await;
}

#[tokio::test]
async fn flush_and_ack_succeeds_after_committed_pending_drain() {
    let dir = tempfile::tempdir().unwrap();
    let info = Info {
        id: acp::SessionId::new("flush-ack-committed-drain"),
        cwd: "/test".into(),
    };
    JsonlStorageAdapter::with_explicit_session_dir(dir.path().to_path_buf())
        .init_session(&info, default_model_id())
        .await
        .unwrap();
    let (actor, probe) = actor_with_barrier_probes(dir.path(), &info);

    actor
        .handle
        .tx
        .send(PersistenceMsg::Update(neutral_update(&info, "pending")))
        .unwrap();
    break_summary_writes(dir.path());
    flush_ack(&actor.handle).await.unwrap();

    assert_eq!(
        probe.syncs.lock().unwrap().as_slice(),
        [crate::session::storage::SessionFileSet {
            updates: true,
            ..Default::default()
        }],
        "a Committed pending drain must not fail FlushAndAck after the prompt bytes are on the dirty set"
    );
    assert!(
        std::fs::read_to_string(dir.path().join("updates.jsonl"))
            .unwrap()
            .contains("pending"),
        "the pending JSONL record must survive the bookkeeping failure"
    );
    actor.stop().await;
}

#[tokio::test]
async fn flush_and_ack_succeeds_after_not_committed_pending_drain() {
    let dir = tempfile::tempdir().unwrap();
    let info = Info {
        id: acp::SessionId::new("flush-ack-restored-drain"),
        cwd: "/test".into(),
    };
    let remaining_failures = std::sync::atomic::AtomicUsize::new(1);
    let syncs = Arc::new(std::sync::Mutex::new(Vec::new()));
    let observed_syncs = syncs.clone();
    let storage = Arc::new(JsonlStorageAdapter::with_probes(
        dir.path().to_path_buf(),
        move |durability| {
            if matches!(durability, AppendDurability::Buffered)
                && remaining_failures.fetch_sub(1, std::sync::atomic::Ordering::SeqCst) == 1
            {
                Err(io::Error::other("pending drain failed"))
            } else {
                Ok(())
            }
        },
        move |files| {
            observed_syncs.lock().unwrap().push(files);
            Ok(())
        },
    ));
    storage
        .init_session(&info, default_model_id())
        .await
        .unwrap();
    let actor = test_actor(info.clone(), storage);

    actor
        .handle
        .tx
        .send(PersistenceMsg::Update(neutral_update(&info, "pending")))
        .unwrap();
    assert_eq!(
        actor
            .handle
            .append_update_durably(neutral_update(&info, "terminal"))
            .await
            .unwrap_err()
            .to_string(),
        "pending drain failed"
    );

    actor
        .handle
        .tx
        .send(PersistenceMsg::Chat(ConversationItem::user("hello")))
        .unwrap();
    flush_ack(&actor.handle).await.unwrap();

    assert_eq!(
        syncs.lock().unwrap().as_slice(),
        [crate::session::storage::SessionFileSet {
            chat: true,
            updates: true,
            ..Default::default()
        }],
        "a restored NotCommitted drain must not latch into the prompt barrier after a later successful redrain and chat append"
    );
    assert!(
        std::fs::read_to_string(dir.path().join("updates.jsonl"))
            .unwrap()
            .contains("pending"),
        "the restored pending record must be written on the next FlushAndAck"
    );
    actor.stop().await;
}

#[tokio::test]
async fn flush_and_ack_succeeds_after_atomic_plan_write_failure() {
    let dir = tempfile::tempdir().unwrap();
    let info = Info {
        id: acp::SessionId::new("flush-ack-plan-fail"),
        cwd: "/test".into(),
    };
    JsonlStorageAdapter::with_explicit_session_dir(dir.path().to_path_buf())
        .init_session(&info, default_model_id())
        .await
        .unwrap();
    break_plan_writes(dir.path());
    let (actor, probe) = actor_with_barrier_probes(dir.path(), &info);

    actor
        .handle
        .tx
        .send(PersistenceMsg::PlanState(TodoState::default()))
        .unwrap();
    actor
        .handle
        .tx
        .send(PersistenceMsg::Chat(ConversationItem::user("hello")))
        .unwrap();
    flush_ack(&actor.handle).await.unwrap();

    assert_eq!(
        probe.syncs.lock().unwrap().as_slice(),
        [crate::session::storage::SessionFileSet {
            chat: true,
            ..Default::default()
        }],
        "a failed atomic-rename plan write must not latch into the prompt barrier or skip a later successful chat append"
    );
    actor.stop().await;
}

#[tokio::test]
async fn flush_and_ack_succeeds_after_durable_append_never_reached_disk() {
    let dir = tempfile::tempdir().unwrap();
    let info = Info {
        id: acp::SessionId::new("flush-ack-durable-not-committed"),
        cwd: "/test".into(),
    };
    let syncs = Arc::new(std::sync::Mutex::new(Vec::new()));
    let observed_syncs = syncs.clone();
    let storage = Arc::new(JsonlStorageAdapter::with_probes(
        dir.path().to_path_buf(),
        |durability| match durability {
            AppendDurability::Durable => Err(io::Error::other("durable append failed")),
            AppendDurability::Buffered => Ok(()),
        },
        move |files| {
            observed_syncs.lock().unwrap().push(files);
            Ok(())
        },
    ));
    storage
        .init_session(&info, default_model_id())
        .await
        .unwrap();
    let actor = test_actor(info.clone(), storage);

    assert_eq!(
        actor
            .handle
            .append_update_durably(neutral_update(&info, "terminal"))
            .await
            .unwrap_err()
            .to_string(),
        "durable append failed"
    );

    actor
        .handle
        .tx
        .send(PersistenceMsg::Chat(ConversationItem::user("hello")))
        .unwrap();
    flush_ack(&actor.handle).await.unwrap();

    assert_eq!(
        syncs.lock().unwrap().as_slice(),
        [crate::session::storage::SessionFileSet {
            chat: true,
            ..Default::default()
        }],
        "a NotCommitted durable append must not latch into the prompt barrier or skip a later successful chat append"
    );
    actor.stop().await;
}

#[tokio::test]
async fn flush_and_ack_retries_fsync_after_durable_append_file_barrier_failure() {
    let dir = tempfile::tempdir().unwrap();
    let info = Info {
        id: acp::SessionId::new("flush-ack-durable-barrier"),
        cwd: "/test".into(),
    };
    JsonlStorageAdapter::with_explicit_session_dir(dir.path().to_path_buf())
        .init_session(&info, default_model_id())
        .await
        .unwrap();
    let syncs = Arc::new(std::sync::Mutex::new(Vec::new()));
    let observed_syncs = syncs.clone();
    let storage = Arc::new(
        JsonlStorageAdapter::with_probes(
            dir.path().to_path_buf(),
            |_| Ok(()),
            move |files| {
                observed_syncs.lock().unwrap().push(files);
                Ok(())
            },
        )
        .with_file_sync_probe(|| Err(io::Error::other("file barrier failed"))),
    );
    let actor = test_actor(info.clone(), storage);

    assert!(matches!(
        actor
            .handle
            .append_update_durably(neutral_update(&info, "terminal"))
            .await,
        Err(DurableAppendError::Committed(_))
    ));
    assert!(
        std::fs::read_to_string(dir.path().join("updates.jsonl"))
            .unwrap()
            .contains("terminal"),
        "the durable JSONL record must survive the file-barrier failure"
    );

    flush_ack(&actor.handle).await.unwrap();

    assert_eq!(
        syncs.lock().unwrap().as_slice(),
        [crate::session::storage::SessionFileSet {
            updates: true,
            ..Default::default()
        }],
        "a durable append whose file barrier failed must stay on the dirty set so a later idle FlushAndAck retries the fsync"
    );
    actor.stop().await;
}

#[tokio::test]
async fn flush_and_ack_fails_after_copy_file_when_a_buffered_write_never_reached_disk() {
    let dir = tempfile::tempdir().unwrap();
    let info = Info {
        id: acp::SessionId::new("flush-ack-copy-file-latch"),
        cwd: "/test".into(),
    };
    let remaining_failures = std::sync::atomic::AtomicUsize::new(1);
    let storage = Arc::new(JsonlStorageAdapter::with_probes(
        dir.path().to_path_buf(),
        move |_| {
            if remaining_failures.fetch_sub(1, std::sync::atomic::Ordering::SeqCst) == 1 {
                Err(io::Error::other("update append failed"))
            } else {
                Ok(())
            }
        },
        |_| Ok(()),
    ));
    storage
        .init_session(&info, default_model_id())
        .await
        .unwrap();
    let actor = test_actor(info.clone(), storage);

    actor
        .handle
        .tx
        .send(PersistenceMsg::Update(neutral_update(&info, "chunk")))
        .unwrap();
    actor
        .handle
        .tx
        .send(PersistenceMsg::Update(merge_boundary_update(
            &info, "boundary",
        )))
        .unwrap();

    let (one_shot, copied) = tokio::sync::oneshot::channel();
    actor
        .handle
        .tx
        .send(PersistenceMsg::CopyFile { one_shot })
        .unwrap();
    copied.await.unwrap().unwrap();

    assert_eq!(
        flush_ack(&actor.handle).await.unwrap_err().to_string(),
        "update append failed",
        "CopyFile must not take the write-failure latch; FlushAndAck still withholds persist_ack"
    );
    actor.stop().await;
}

#[tokio::test]
async fn flush_and_ack_fails_when_a_buffered_update_write_never_reached_disk() {
    let dir = tempfile::tempdir().unwrap();
    let info = Info {
        id: acp::SessionId::new("flush-ack-lost-write"),
        cwd: "/test".into(),
    };
    let remaining_failures = std::sync::atomic::AtomicUsize::new(1);
    let storage = Arc::new(JsonlStorageAdapter::with_probes(
        dir.path().to_path_buf(),
        move |_| {
            if remaining_failures.fetch_sub(1, std::sync::atomic::Ordering::SeqCst) == 1 {
                Err(io::Error::other("update append failed"))
            } else {
                Ok(())
            }
        },
        |_| Ok(()),
    ));
    storage
        .init_session(&info, default_model_id())
        .await
        .unwrap();
    let actor = test_actor(info.clone(), storage);

    actor
        .handle
        .tx
        .send(PersistenceMsg::Update(neutral_update(&info, "chunk")))
        .unwrap();
    actor
        .handle
        .tx
        .send(PersistenceMsg::Update(merge_boundary_update(
            &info, "boundary",
        )))
        .unwrap();
    assert_eq!(
        flush_ack(&actor.handle).await.unwrap_err().to_string(),
        "update append failed"
    );
    actor.stop().await;
}

#[tokio::test]
async fn flush_and_ack_propagates_session_file_sync_error_through_the_ack() {
    let dir = tempfile::tempdir().unwrap();
    let info = Info {
        id: acp::SessionId::new("flush-ack-sync-error"),
        cwd: "/test".into(),
    };
    let storage = Arc::new(JsonlStorageAdapter::with_probes(
        dir.path().to_path_buf(),
        |_| Ok(()),
        |_| Err(io::Error::other("session file sync failed")),
    ));
    storage
        .init_session(&info, default_model_id())
        .await
        .unwrap();
    let actor = test_actor(info.clone(), storage);

    actor
        .handle
        .tx
        .send(PersistenceMsg::Update(neutral_update(&info, "chunk")))
        .unwrap();
    assert_eq!(
        flush_ack(&actor.handle).await.unwrap_err().to_string(),
        "session file sync failed"
    );
    actor.stop().await;
}

/// Baselines on APFS (M-series laptop SSD), 50 iterations, medians:
/// prompt-send FlushAndAck round-trip ~26 ms (max ~48 ms);
/// idle FlushAndAck ~30-40 us with zero file syncs (was ~5 ms for the fixed 5-file set before dirty tracking);
/// barrier sync of 2 dirty files and their dir ~4-5 ms;
/// summary.json atomic rewrite (per-append bookkeeping) ~10 ms.
#[tokio::test]
#[ignore = "manual durability-cost measurement; run with --ignored --nocapture and RUST_MIN_STACK=8388608"]
async fn measure_prompt_barrier_idle_barrier_and_summary_rewrite_cost() {
    fn median_and_max(mut samples: Vec<std::time::Duration>) -> (String, String) {
        samples.sort();
        (
            format!("{:?}", samples[samples.len() / 2]),
            format!("{:?}", samples[samples.len() - 1]),
        )
    }

    const N: usize = 50;
    let dir = tempfile::tempdir().unwrap();
    let info = Info {
        id: acp::SessionId::new("measure-barrier"),
        cwd: "/test".into(),
    };
    let storage = Arc::new(JsonlStorageAdapter::with_explicit_session_dir(
        dir.path().to_path_buf(),
    ));
    storage
        .init_session(&info, default_model_id())
        .await
        .unwrap();
    let actor = test_actor(info.clone(), storage.clone());

    actor
        .handle
        .tx
        .send(PersistenceMsg::Chat(ConversationItem::user("seed")))
        .unwrap();
    actor
        .handle
        .tx
        .send(PersistenceMsg::PlanState(TodoState::default()))
        .unwrap();
    actor
        .handle
        .tx
        .send(PersistenceMsg::RewindPoint(RewindPoint::new(0)))
        .unwrap();
    flush_ack(&actor.handle).await.unwrap();

    let mut prompt_shaped_barrier = Vec::with_capacity(N);
    for index in 0..N {
        actor
            .handle
            .tx
            .send(PersistenceMsg::Chat(ConversationItem::user(format!(
                "prompt {index}"
            ))))
            .unwrap();
        actor
            .handle
            .tx
            .send(PersistenceMsg::Update(neutral_update(&info, "user echo")))
            .unwrap();
        let start = std::time::Instant::now();
        flush_ack(&actor.handle).await.unwrap();
        prompt_shaped_barrier.push(start.elapsed());
    }

    let mut idle_barrier = Vec::with_capacity(N);
    for _ in 0..N {
        let start = std::time::Instant::now();
        flush_ack(&actor.handle).await.unwrap();
        idle_barrier.push(start.elapsed());
    }

    let dirty_two = crate::session::storage::SessionFileSet {
        updates: true,
        chat: true,
        ..Default::default()
    };
    let mut sync_two_files = Vec::with_capacity(N);
    for _ in 0..N {
        let start = std::time::Instant::now();
        storage
            .sync_session_files_selected(&info, dirty_two)
            .await
            .unwrap();
        sync_two_files.push(start.elapsed());
    }

    let mut sync_all_files = Vec::with_capacity(N);
    for _ in 0..N {
        let start = std::time::Instant::now();
        storage
            .sync_session_files_selected(&info, crate::session::storage::SessionFileSet::ALL)
            .await
            .unwrap();
        sync_all_files.push(start.elapsed());
    }

    let summary_path = dir.path().join("summary.json");
    let payload = std::fs::read(&summary_path).unwrap();
    let mut summary_rewrite = Vec::with_capacity(N);
    for _ in 0..N {
        let start = std::time::Instant::now();
        crate::session::storage::write_bytes_atomic_fixture(&summary_path, &payload).unwrap();
        summary_rewrite.push(start.elapsed());
    }

    for (label, samples) in [
        (
            "prompt-send FlushAndAck (chat+echo appends, their summary bookkeeping, dirty barrier)",
            prompt_shaped_barrier,
        ),
        ("idle FlushAndAck (nothing dirty)", idle_barrier),
        ("barrier sync of 2 dirty files + dir", sync_two_files),
        (
            "barrier sync of all 5 files + dir (pre-dirty-tracking shape)",
            sync_all_files,
        ),
        (
            "summary.json atomic rewrite (per-append bookkeeping cost)",
            summary_rewrite,
        ),
    ] {
        let (median, max) = median_and_max(samples);
        println!("{label}: median {median}, max {max}");
    }

    actor.stop().await;
}

async fn probe_writable(handle: &PersistenceHandle) -> io::Result<()> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    handle
        .tx
        .send(PersistenceMsg::ProbeWritable { respond_to: tx })
        .unwrap();
    rx.await.unwrap()
}

/// Seeds `RemoteSync` with a pre-rename title (the cache at init), drives `PersistenceMsg::ManualTitleRenamed`, then queues an update and flushes.
/// The flush's `save_session_data` payload must carry the manual title.
#[tokio::test]
async fn manual_rename_next_flush_does_not_revert_backend_title() {
    let Some(front) = crate::test_support::session_wire::fronted_child(
        "session::persistence::durable_update_tests::manual_rename_next_flush_does_not_revert_backend_title",
    ) else {
        return;
    };
    use std::sync::Arc;

    use crate::auth::{AuthManager, FuigoAuth};
    use crate::remote::BackendClient;
    use crate::session::export::ExportedMetadata;
    use fuigo_test_support::MockInferenceServer;

    const OLD_TITLE: &str = "Auto first-prompt summary";
    const NEW_TITLE: &str = "Manual rename";
    const SESSION_ID: &str = "rename-writeback";

    let server = MockInferenceServer::start()
        .await
        .expect("start MockInferenceServer");
    let home = tempfile::tempdir().unwrap();
    let auth = Arc::new(AuthManager::new(
        home.path(),
        crate::auth::FuigoComConfig::default(),
    ));
    auth.hot_swap(FuigoAuth {
        key: "writeback-test-token".into(),
        ..FuigoAuth::test_default()
    });

    let info = Info {
        id: acp::SessionId::new(SESSION_ID),
        cwd: "/test".into(),
    };
    let dir = tempfile::tempdir().unwrap();
    let storage = Arc::new(JsonlStorageAdapter::with_explicit_session_dir(
        dir.path().to_path_buf(),
    ));
    storage
        .init_session(&info, default_model_id())
        .await
        .unwrap();

    let metadata = ExportedMetadata {
        title: Some(OLD_TITLE.into()),
        cwd: info.cwd.clone(),
        model_id: Some("test-model".into()),
        created_at: None,
        updated_at: None,
        total_messages: None,
        parent_session_id: None,
        session_kind: None,
        subagent_type: None,
        subagent_persona: None,
        subagent_role: None,
        fork_context_source: None,
        subagent_depth: None,
        agent_name: None,
        workflow_child: None,
        session_tool_policy: Default::default(),
        title_is_manual: None,
        side_title: None,
    };
    let client =
        BackendClient::with_base_url(front.front(&server.origin())).with_auth_manager(auth);
    let remote_sync = RemoteSync::new(SESSION_ID.to_owned(), metadata, client);
    let actor = test_actor_with_remote_sync(info.clone(), storage, Some(remote_sync));

    actor
        .handle
        .tx
        .send(PersistenceMsg::ManualTitleRenamed(NEW_TITLE.into()))
        .unwrap();
    actor
        .handle
        .tx
        .send(PersistenceMsg::Update(neutral_update(
            &info,
            "turn after rename",
        )))
        .unwrap();
    flush_ack(&actor.handle).await.unwrap();

    let titles = wait_for_save_session_titles(&server, SESSION_ID).await;
    let last_nonempty = titles
        .iter()
        .rev()
        .find(|t| t.nonempty_messages)
        .map(|t| t.title.as_str());
    assert_eq!(
        last_nonempty,
        Some(NEW_TITLE),
        "next RemoteSync flush after ManualTitleRenamed must not revert to {OLD_TITLE:?}"
    );
    assert!(
        titles
            .iter()
            .filter(|t| t.nonempty_messages)
            .all(|t| t.title != OLD_TITLE),
        "no non-empty save_session_data may carry the pre-rename title"
    );
    assert!(
        titles
            .iter()
            .filter(|t| t.title == NEW_TITLE)
            .all(|t| t.title_is_manual == Some(true)),
        "every save of the manual title must stamp title_is_manual: {titles:?}"
    );
    let upsert_path = format!("/sessions/{SESSION_ID}");
    let upserted_title = server.requests().into_iter().rev().find_map(|r| {
        (r.method == "PUT" && r.path == upsert_path)
            .then(|| {
                r.body
                    .as_ref()?
                    .get("session")?
                    .get("title")?
                    .as_str()
                    .map(str::to_owned)
            })
            .flatten()
    });
    assert_eq!(
        upserted_title.as_deref(),
        Some(NEW_TITLE),
        "SetTitle must upsert the session-row title, not only the metadata blob; requests={:?}",
        request_path_summary(&server)
    );
    actor.stop().await;
}

#[derive(Debug)]
struct SaveTitle {
    title: String,
    title_present: bool,
    nonempty_messages: bool,
    title_is_manual: Option<bool>,
}

fn save_session_titles(
    server: &fuigo_test_support::MockInferenceServer,
    session_id: &str,
) -> Vec<SaveTitle> {
    let path = format!("/sessions/{session_id}/data");
    server
        .requests()
        .into_iter()
        .filter(|r| r.method == "POST" && r.path == path)
        .filter_map(|r| {
            let body = r.body.as_ref()?;
            let metadata = body.get("metadata");
            let title_field = metadata.and_then(|m| m.get("title"));
            let title_present = title_field.is_some();
            let title = title_field
                .and_then(|t| t.as_str())
                .unwrap_or("")
                .to_owned();
            let title_is_manual = metadata
                .and_then(|m| m.get("title_is_manual"))
                .and_then(|v| v.as_bool());
            let nonempty_messages = body
                .get("messages")
                .and_then(|m| m.as_array())
                .is_some_and(|msgs| !msgs.is_empty());
            Some(SaveTitle {
                title,
                title_present,
                nonempty_messages,
                title_is_manual,
            })
        })
        .collect()
}

fn request_path_summary(server: &fuigo_test_support::MockInferenceServer) -> Vec<String> {
    server
        .requests()
        .iter()
        .map(|r| format!("{} {}", r.method, r.path))
        .collect()
}

async fn wait_for_save_session_titles(
    server: &fuigo_test_support::MockInferenceServer,
    session_id: &str,
) -> Vec<SaveTitle> {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let titles = save_session_titles(server, session_id);
        if titles.iter().any(|t| t.nonempty_messages) {
            return titles;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!(
                "timed out waiting for flush save_session_data; requests={:?}",
                request_path_summary(server)
            );
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn manual_after_auto_last_flush_is_manual() {
    let Some(front) = crate::test_support::session_wire::fronted_child(
        "session::persistence::durable_update_tests::manual_after_auto_last_flush_is_manual",
    ) else {
        return;
    };
    use std::sync::Arc;

    use crate::auth::{AuthManager, FuigoAuth};
    use crate::remote::BackendClient;
    use crate::session::export::ExportedMetadata;
    use fuigo_test_support::MockInferenceServer;

    const AUTO: &str = "Auto title";
    const MANUAL: &str = "Manual wins";
    const SESSION_ID: &str = "rename-fifo-auto-then-manual";

    let server = MockInferenceServer::start()
        .await
        .expect("start MockInferenceServer");
    let home = tempfile::tempdir().unwrap();
    let auth = Arc::new(AuthManager::new(
        home.path(),
        crate::auth::FuigoComConfig::default(),
    ));
    auth.hot_swap(FuigoAuth {
        key: "writeback-test-token".into(),
        ..FuigoAuth::test_default()
    });

    let info = Info {
        id: acp::SessionId::new(SESSION_ID),
        cwd: "/test".into(),
    };
    let dir = tempfile::tempdir().unwrap();
    let storage = Arc::new(JsonlStorageAdapter::with_explicit_session_dir(
        dir.path().to_path_buf(),
    ));
    storage
        .init_session(&info, default_model_id())
        .await
        .unwrap();

    let metadata = ExportedMetadata {
        title: Some("pre".into()),
        cwd: info.cwd.clone(),
        model_id: Some("test-model".into()),
        created_at: None,
        updated_at: None,
        total_messages: None,
        parent_session_id: None,
        session_kind: None,
        subagent_type: None,
        subagent_persona: None,
        subagent_role: None,
        fork_context_source: None,
        subagent_depth: None,
        agent_name: None,
        workflow_child: None,
        session_tool_policy: Default::default(),
        title_is_manual: None,
        side_title: None,
    };
    let client =
        BackendClient::with_base_url(front.front(&server.origin())).with_auth_manager(auth);
    let remote_sync = RemoteSync::new(SESSION_ID.to_owned(), metadata, client);
    let actor = test_actor_with_remote_sync(info.clone(), storage, Some(remote_sync));

    actor
        .handle
        .tx
        .send(PersistenceMsg::GeneratedTitle(AUTO.into()))
        .unwrap();
    actor
        .handle
        .tx
        .send(PersistenceMsg::ManualTitleRenamed(MANUAL.into()))
        .unwrap();
    actor
        .handle
        .tx
        .send(PersistenceMsg::Update(neutral_update(&info, "after")))
        .unwrap();
    flush_ack(&actor.handle).await.unwrap();

    let titles = wait_for_save_session_titles(&server, SESSION_ID).await;
    let last = titles
        .iter()
        .rev()
        .find(|t| t.nonempty_messages)
        .map(|t| t.title.as_str());
    assert_eq!(
        last,
        Some(MANUAL),
        "auto-then-manual last flush must be manual"
    );
    assert!(
        titles
            .iter()
            .filter(|t| t.title == AUTO)
            .all(|t| t.title_is_manual.is_none()),
        "auto SetTitle must omit title_is_manual: {titles:?}"
    );
    assert!(
        titles
            .iter()
            .filter(|t| t.title == MANUAL)
            .all(|t| t.title_is_manual == Some(true)),
        "manual SetTitle/flush must stamp title_is_manual: {titles:?}"
    );
    actor.stop().await;
}

#[tokio::test]
async fn auto_after_committed_manual_emits_no_set_title() {
    let Some(front) = crate::test_support::session_wire::fronted_child(
        "session::persistence::durable_update_tests::auto_after_committed_manual_emits_no_set_title",
    ) else {
        return;
    };
    use std::sync::Arc;

    use crate::auth::{AuthManager, FuigoAuth};
    use crate::remote::BackendClient;
    use crate::session::export::ExportedMetadata;
    use fuigo_test_support::MockInferenceServer;

    const AUTO: &str = "Rejected auto";
    const MANUAL: &str = "Pinned manual";
    const SESSION_ID: &str = "rename-fifo-manual-then-auto";

    let server = MockInferenceServer::start()
        .await
        .expect("start MockInferenceServer");
    let home = tempfile::tempdir().unwrap();
    let auth = Arc::new(AuthManager::new(
        home.path(),
        crate::auth::FuigoComConfig::default(),
    ));
    auth.hot_swap(FuigoAuth {
        key: "writeback-test-token".into(),
        ..FuigoAuth::test_default()
    });

    let info = Info {
        id: acp::SessionId::new(SESSION_ID),
        cwd: "/test".into(),
    };
    let dir = tempfile::tempdir().unwrap();
    let storage = Arc::new(JsonlStorageAdapter::with_explicit_session_dir(
        dir.path().to_path_buf(),
    ));
    storage
        .init_session(&info, default_model_id())
        .await
        .unwrap();
    storage
        .update_session_title(&info, MANUAL.to_owned())
        .await
        .unwrap();

    let metadata = ExportedMetadata {
        title: Some("stale".into()),
        cwd: info.cwd.clone(),
        model_id: Some("test-model".into()),
        created_at: None,
        updated_at: None,
        total_messages: None,
        parent_session_id: None,
        session_kind: None,
        subagent_type: None,
        subagent_persona: None,
        subagent_role: None,
        fork_context_source: None,
        subagent_depth: None,
        agent_name: None,
        workflow_child: None,
        session_tool_policy: Default::default(),
        title_is_manual: None,
        side_title: None,
    };
    let client =
        BackendClient::with_base_url(front.front(&server.origin())).with_auth_manager(auth);
    let remote_sync = RemoteSync::new(SESSION_ID.to_owned(), metadata, client);
    let actor = test_actor_with_remote_sync(info.clone(), storage, Some(remote_sync));

    actor
        .handle
        .tx
        .send(PersistenceMsg::ManualTitleRenamed(MANUAL.into()))
        .unwrap();
    actor
        .handle
        .tx
        .send(PersistenceMsg::GeneratedTitle(AUTO.into()))
        .unwrap();
    actor
        .handle
        .tx
        .send(PersistenceMsg::Update(neutral_update(&info, "after")))
        .unwrap();
    flush_ack(&actor.handle).await.unwrap();

    let titles = wait_for_save_session_titles(&server, SESSION_ID).await;
    assert!(
        titles.iter().all(|t| t.title != AUTO),
        "rejected auto title must not reach save_session_data"
    );
    let last = titles
        .iter()
        .rev()
        .find(|t| t.nonempty_messages)
        .map(|t| t.title.as_str());
    assert_eq!(last, Some(MANUAL));
    assert!(
        titles
            .iter()
            .filter(|t| t.title == MANUAL)
            .all(|t| t.title_is_manual == Some(true)),
        "manual stamp must survive rejected auto + flush: {titles:?}"
    );
    actor.stop().await;
}

#[tokio::test]
async fn manual_title_renamed_is_noop_without_remote_sync() {
    let dir = tempfile::tempdir().unwrap();
    let info = Info {
        id: acp::SessionId::new("rename-local-only"),
        cwd: "/test".into(),
    };
    let storage = Arc::new(JsonlStorageAdapter::with_explicit_session_dir(
        dir.path().to_path_buf(),
    ));
    storage
        .init_session(&info, default_model_id())
        .await
        .unwrap();
    let actor = test_actor(info.clone(), storage);
    actor
        .handle
        .tx
        .send(PersistenceMsg::ManualTitleRenamed("Local only".into()))
        .unwrap();
    flush_ack(&actor.handle)
        .await
        .expect("ManualTitleRenamed with remote_sync=None must not fail");
    actor.stop().await;
}

/// The title goes auto, then manual, then unpinned; the generator starts Done (as production `load` would).
/// A ContentChunk before reset must not spawn.
/// ResetTitleToAuto must `reset()` and clear the remote pin.
/// A later ContentChunk must adopt via the fallback (empty model, no live LLM).
#[tokio::test]
async fn reset_title_to_auto_then_generated_title_is_adopted() {
    let Some(front) = crate::test_support::session_wire::fronted_child(
        "session::persistence::durable_update_tests::reset_title_to_auto_then_generated_title_is_adopted",
    ) else {
        return;
    };
    use std::sync::Arc;

    use crate::auth::{AuthManager, FuigoAuth};
    use crate::remote::BackendClient;
    use crate::session::export::ExportedMetadata;
    use crate::session::helpers::session_summary::title_fallback_from_user_text;
    use crate::session::persistence::PersistenceContentChunk;
    use fuigo_test_support::MockInferenceServer;

    const AUTO: &str = "Auto first title";
    const MANUAL: &str = "Pinned manual";
    const CHUNK: &str = "fresh auto title from next chunk please";
    const SESSION_ID: &str = "rename-reset-to-auto";
    let expected_fresh = title_fallback_from_user_text(CHUNK);

    let server = MockInferenceServer::start()
        .await
        .expect("start MockInferenceServer");
    let home = tempfile::tempdir().unwrap();
    let auth = Arc::new(AuthManager::new(
        home.path(),
        crate::auth::FuigoComConfig::default(),
    ));
    auth.hot_swap(FuigoAuth {
        key: "writeback-test-token".into(),
        ..FuigoAuth::test_default()
    });

    let info = Info {
        id: acp::SessionId::new(SESSION_ID),
        cwd: "/test".into(),
    };
    let dir = tempfile::tempdir().unwrap();
    let storage = Arc::new(JsonlStorageAdapter::with_explicit_session_dir(
        dir.path().to_path_buf(),
    ));
    storage
        .init_session(&info, default_model_id())
        .await
        .unwrap();
    assert!(
        storage
            .set_generated_title_if_absent(&info, AUTO.to_owned())
            .await
            .unwrap()
    );
    storage
        .update_session_title(&info, MANUAL.to_owned())
        .await
        .unwrap();
    assert!(
        !storage
            .set_generated_title_if_absent(&info, "Rejected auto".into())
            .await
            .unwrap(),
        "manual pin must reject auto title before reset"
    );

    let metadata = ExportedMetadata {
        title: Some(MANUAL.into()),
        cwd: info.cwd.clone(),
        model_id: Some("test-model".into()),
        created_at: None,
        updated_at: None,
        total_messages: None,
        parent_session_id: None,
        session_kind: None,
        subagent_type: None,
        subagent_persona: None,
        subagent_role: None,
        fork_context_source: None,
        subagent_depth: None,
        agent_name: None,
        workflow_child: None,
        session_tool_policy: Default::default(),
        title_is_manual: Some(true),
        side_title: None,
    };
    let client =
        BackendClient::with_base_url(front.front(&server.origin())).with_auth_manager(auth);
    let remote_sync = RemoteSync::new(SESSION_ID.to_owned(), metadata, client);
    let actor = test_actor_inner(
        info.clone(),
        storage.clone(),
        Some(remote_sync),
        true, /* mark_summary_done: production load after a titled session */
        None,
    );

    let pre_reset_chunk = PersistenceContentChunk::new(vec![acp::ContentBlock::Text(
        acp::TextContent::new("should not generate while still manual and Done"),
    )]);
    actor
        .handle
        .tx
        .send(PersistenceMsg::ContentChunk(pre_reset_chunk))
        .unwrap();
    flush_ack(&actor.handle).await.unwrap();
    let summary_path = dir.path().join("summary.json");
    let still_manual: crate::session::persistence::Summary =
        serde_json::from_slice(&std::fs::read(&summary_path).unwrap()).unwrap();
    assert_eq!(still_manual.display_title(), MANUAL);
    assert!(still_manual.title_is_manual);
    assert!(
        save_session_titles(&server, SESSION_ID)
            .iter()
            .filter(|t| t.title_present)
            .all(|t| t.title == MANUAL),
        "Done generator must not adopt an in-flight title before reset"
    );

    assert!(storage.reset_title_to_auto(&info).await.unwrap());
    actor
        .handle
        .tx
        .send(PersistenceMsg::ResetTitleToAuto)
        .unwrap();
    actor
        .handle
        .tx
        .send(PersistenceMsg::Update(neutral_update(&info, "after reset")))
        .unwrap();
    flush_ack(&actor.handle).await.unwrap();

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let titles = save_session_titles(&server, SESSION_ID);
        if titles
            .iter()
            .any(|t| t.title_present && t.title.is_empty() && t.title_is_manual == Some(false))
        {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!(
                "unpin must POST title:\"\" and title_is_manual:false (merge backends keep a prior true if omitted): {titles:?}"
            );
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }

    // The sync task sends the row PUT only after the data POST's response.
    let upsert_path = format!("/sessions/{SESSION_ID}");
    let find_upserted_title = || {
        server.requests().into_iter().rev().find_map(|r| {
            (r.method == "PUT" && r.path == upsert_path)
                .then(|| {
                    r.body
                        .as_ref()?
                        .get("session")?
                        .get("title")?
                        .as_str()
                        .map(str::to_owned)
                })
                .flatten()
        })
    };
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    let upserted_title = loop {
        if let Some(title) = find_upserted_title() {
            break Some(title);
        }
        if tokio::time::Instant::now() >= deadline {
            break None;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    };
    assert_eq!(
        upserted_title.as_deref(),
        Some(""),
        "ClearTitle must upsert the session-row title empty, not only the metadata blob; requests={:?}",
        request_path_summary(&server)
    );

    let post_reset: crate::session::persistence::Summary =
        serde_json::from_slice(&std::fs::read(&summary_path).unwrap()).unwrap();
    assert!(
        post_reset.display_title().trim().is_empty(),
        "display_title must be blank so if-absent can adopt"
    );

    let post_reset_chunk =
        PersistenceContentChunk::new(vec![acp::ContentBlock::Text(acp::TextContent::new(CHUNK))]);
    actor
        .handle
        .tx
        .send(PersistenceMsg::ContentChunk(post_reset_chunk))
        .unwrap();
    actor
        .handle
        .tx
        .send(PersistenceMsg::Update(neutral_update(&info, "after auto")))
        .unwrap();
    flush_ack(&actor.handle).await.unwrap();

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(8);
    let on_disk = loop {
        let on_disk: crate::session::persistence::Summary =
            serde_json::from_slice(&std::fs::read(&summary_path).unwrap()).unwrap();
        if on_disk.display_title() == expected_fresh && !on_disk.title_is_manual {
            break on_disk;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!(
                "ContentChunk after reset never adopted fallback {expected_fresh:?}; display={:?}",
                on_disk.display_title()
            );
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    };
    assert_eq!(on_disk.display_title(), expected_fresh);

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let titles = save_session_titles(&server, SESSION_ID);
        if titles
            .iter()
            .any(|t| t.title == expected_fresh && t.title_is_manual.is_none())
        {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("adopted auto title after reset never reached save_session_data: {titles:?}");
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    actor.stop().await;
}

/// A title generation from the first chunk is still running when the unpin lands.
/// Disk is already blank when the stale `GeneratedTitle` arrives, so `set_generated_title_if_absent` adopts it as auto (never re-pins).
#[tokio::test]
async fn reset_title_to_auto_adopts_in_flight_generation_as_auto() {
    use std::sync::Arc;

    use crate::session::persistence::PersistenceContentChunk;

    const MANUAL: &str = "Pinned manual";
    const CHUNK: &str = "in flight chunk text for title fallback";

    let info = Info {
        id: acp::SessionId::new("rename-reset-inflight"),
        cwd: "/test".into(),
    };
    let dir = tempfile::tempdir().unwrap();
    let storage = Arc::new(JsonlStorageAdapter::with_explicit_session_dir(
        dir.path().to_path_buf(),
    ));
    storage
        .init_session(&info, default_model_id())
        .await
        .unwrap();
    storage
        .update_session_title(&info, MANUAL.to_owned())
        .await
        .unwrap();

    let actor = test_actor_inner(info.clone(), storage.clone(), None, false, None);

    // Unpin disk first: the unpin yields, so a generation started before it could finish while the manual title still
    // stands and be rightly rejected. The actor hears of the unpin only after the generation has started.
    assert!(storage.reset_title_to_auto(&info).await.unwrap());
    actor
        .handle
        .tx
        .send(PersistenceMsg::ContentChunk(PersistenceContentChunk::new(
            vec![acp::ContentBlock::Text(acp::TextContent::new(CHUNK))],
        )))
        .unwrap();
    actor
        .handle
        .tx
        .send(PersistenceMsg::ResetTitleToAuto)
        .unwrap();
    flush_ack(&actor.handle).await.unwrap();

    let summary_path = dir.path().join("summary.json");
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(8);
    let on_disk = loop {
        let on_disk: crate::session::persistence::Summary =
            serde_json::from_slice(&std::fs::read(&summary_path).unwrap()).unwrap();
        if !on_disk.display_title().trim().is_empty() {
            break on_disk;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("in-flight GeneratedTitle after unpin never adopted");
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    };
    assert_ne!(on_disk.display_title(), MANUAL);
    assert!(
        !on_disk.title_is_manual,
        "in-flight adopt after unpin must stay auto"
    );
    actor.stop().await;
}

/// An unpin while the session is not resident only patches disk.
/// The next load sees a blank `display_title()` so the generator stays Idle and a ContentChunk adopts.
#[tokio::test]
async fn non_resident_reset_then_load_regenerates() {
    use std::sync::Arc;

    use crate::session::helpers::session_summary::title_fallback_from_user_text;
    use crate::session::persistence::PersistenceContentChunk;

    const CHUNK: &str = "dormant session next turn title text";
    let expected = title_fallback_from_user_text(CHUNK);

    let info = Info {
        id: acp::SessionId::new("rename-reset-dormant-load"),
        cwd: "/test".into(),
    };
    let dir = tempfile::tempdir().unwrap();
    let storage = Arc::new(JsonlStorageAdapter::with_explicit_session_dir(
        dir.path().to_path_buf(),
    ));
    storage
        .init_session(&info, default_model_id())
        .await
        .unwrap();
    assert!(
        storage
            .set_generated_title_if_absent(&info, "Auto Title".into())
            .await
            .unwrap()
    );
    storage
        .update_session_title(&info, "Manual Title".into())
        .await
        .unwrap();
    assert!(storage.reset_title_to_auto(&info).await.unwrap());

    let summary_path = dir.path().join("summary.json");
    let after_reset: crate::session::persistence::Summary =
        serde_json::from_slice(&std::fs::read(&summary_path).unwrap()).unwrap();
    let has_title = !after_reset.display_title().is_empty();
    assert!(
        !has_title,
        "production load would mark_done() if display_title stayed set"
    );

    let actor = test_actor_inner(info.clone(), storage, None, has_title, None);
    actor
        .handle
        .tx
        .send(PersistenceMsg::ContentChunk(PersistenceContentChunk::new(
            vec![acp::ContentBlock::Text(acp::TextContent::new(CHUNK))],
        )))
        .unwrap();
    flush_ack(&actor.handle).await.unwrap();

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(8);
    let on_disk = loop {
        let on_disk: crate::session::persistence::Summary =
            serde_json::from_slice(&std::fs::read(&summary_path).unwrap()).unwrap();
        if on_disk.display_title() == expected && !on_disk.title_is_manual {
            break on_disk;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!(
                "load after non-resident unpin never adopted {expected:?}; display={:?}",
                on_disk.display_title()
            );
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    };
    assert_eq!(on_disk.display_title(), expected);
    actor.stop().await;
}

#[tokio::test]
async fn reset_title_to_auto_is_noop_without_remote_sync() {
    let dir = tempfile::tempdir().unwrap();
    let info = Info {
        id: acp::SessionId::new("reset-local-only"),
        cwd: "/test".into(),
    };
    let storage = Arc::new(JsonlStorageAdapter::with_explicit_session_dir(
        dir.path().to_path_buf(),
    ));
    storage
        .init_session(&info, default_model_id())
        .await
        .unwrap();
    storage
        .update_session_title(&info, "Manual".into())
        .await
        .unwrap();
    storage.reset_title_to_auto(&info).await.unwrap();
    let actor = test_actor(info.clone(), storage);
    actor
        .handle
        .tx
        .send(PersistenceMsg::ResetTitleToAuto)
        .unwrap();
    flush_ack(&actor.handle)
        .await
        .expect("ResetTitleToAuto with remote_sync=None must not fail");
    actor.stop().await;
}

#[tokio::test]
async fn successful_append_clears_disk_full_latch() {
    let dir = tempfile::tempdir().unwrap();
    let info = Info {
        id: acp::SessionId::new("disk-full-clear"),
        cwd: "/test".into(),
    };
    let fail = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let fail_flag = fail.clone();
    let storage = Arc::new(JsonlStorageAdapter::with_update_append_probe(
        dir.path().to_path_buf(),
        move |_| {
            if fail_flag.load(std::sync::atomic::Ordering::SeqCst) {
                Err(io::Error::from(io::ErrorKind::StorageFull))
            } else {
                Ok(())
            }
        },
    ));
    storage
        .init_session(&info, default_model_id())
        .await
        .unwrap();
    let actor = test_actor(info.clone(), storage);
    actor
        .handle
        .tx
        .send(PersistenceMsg::Update(neutral_update(&info, "chunk")))
        .unwrap();
    assert!(flush_ack(&actor.handle).await.is_err());
    assert!(actor.handle.is_disk_full());

    fail.store(false, std::sync::atomic::Ordering::SeqCst);
    actor
        .handle
        .tx
        .send(PersistenceMsg::Update(neutral_update(&info, "recovered")))
        .unwrap();
    assert!(flush_ack(&actor.handle).await.is_ok());
    assert!(!actor.handle.is_disk_full());
    actor.stop().await;
}

/// The disk-full `RetryState::Failed` is mirrored onto the standard rail like every other retry state.
/// Stock ACP clients drop `_fuigo/session_notification`, so without the mirror they see no reason for the failure.
#[tokio::test]
async fn disk_full_failure_is_mirrored_on_the_standard_rail() {
    use crate::extensions::notification::{
        DISK_FULL_ERROR_TYPE, DISK_FULL_USER_MESSAGE, RETRY_STATUS_META_KEY, RetryState,
    };
    let dir = tempfile::tempdir().unwrap();
    let info = Info {
        id: acp::SessionId::new("disk-full-mirror"),
        cwd: "/test".into(),
    };
    let storage = Arc::new(JsonlStorageAdapter::with_update_append_probe(
        dir.path().to_path_buf(),
        |_| Err(io::Error::from(io::ErrorKind::StorageFull)),
    ));
    storage
        .init_session(&info, default_model_id())
        .await
        .unwrap();
    let (gateway_tx, mut gateway_rx) = mpsc::unbounded_channel::<fuigo_acp_lib::AcpClientMessage>();
    let actor = test_actor_with_gateway(info.clone(), storage, GatewaySender::new(gateway_tx));
    actor
        .handle
        .tx
        .send(PersistenceMsg::Update(neutral_update(&info, "chunk")))
        .unwrap();
    assert!(flush_ack(&actor.handle).await.is_err());
    assert!(actor.handle.is_disk_full());
    actor.stop().await;

    let failed = RetryState::Failed {
        error_type: DISK_FULL_ERROR_TYPE.to_string(),
        message: DISK_FULL_USER_MESSAGE.to_string(),
        upstream: Default::default(),
        verdicts: None,
    };
    let mut fuigo_rail = Vec::new();
    let mut standard_rail = Vec::new();
    while let Ok(msg) = gateway_rx.try_recv() {
        match msg {
            fuigo_acp_lib::AcpClientMessage::ExtNotification(args) => fuigo_rail.push((
                args.request.method.to_string(),
                serde_json::from_str::<serde_json::Value>(args.request.params.get()).unwrap(),
            )),
            fuigo_acp_lib::AcpClientMessage::SessionNotification(args) => {
                standard_rail.push(serde_json::to_value(&args.request).unwrap());
            }
            _ => {}
        }
    }
    assert_eq!(
        fuigo_rail.len(),
        1,
        "one retry_state on the _fuigo rail: {fuigo_rail:?}"
    );
    assert_eq!(fuigo_rail[0].0, "fuigo/session_notification");
    assert_eq!(fuigo_rail[0].1["update"]["type"], "failed");
    assert_eq!(
        standard_rail.len(),
        1,
        "one mirror on session/update: {standard_rail:?}"
    );
    let update = &standard_rail[0]["update"];
    assert_eq!(update["sessionUpdate"], "agent_thought_chunk");
    assert_eq!(
        update["content"]["text"],
        format!("Fuigo could not save this session: {DISK_FULL_USER_MESSAGE}\n\n"),
        "the one failure on this rail that is not the model's names its own subject"
    );
    assert_eq!(
        update["_meta"][RETRY_STATUS_META_KEY],
        serde_json::to_value(&failed).unwrap()
    );
    assert!(
        standard_rail[0]["_meta"].get("eventId").is_none(),
        "live-only: no replay cursor"
    );
}

/// With a session queue installed, the disk-full mirror rides it instead of going straight to the
/// gateway.
///
/// This actor is the one mirror producer outside the session, and the write it fails on happens
/// while that session is streaming: sent directly, the mirror can reach the client ahead of answer
/// text still held in the replay buffer's merge window, and it carries neither the paragraph
/// separator nor the prompt id, which are session state this task cannot read.
/// The `_fuigo` rail is unchanged -- only the standard-rail mirror moves.
#[tokio::test]
async fn disk_full_mirror_takes_the_session_queue_when_one_is_installed() {
    use crate::extensions::notification::{
        DISK_FULL_ERROR_TYPE, DISK_FULL_USER_MESSAGE, RetryState,
    };
    use crate::session::replay_events::SessionEvent;
    let dir = tempfile::tempdir().unwrap();
    let info = Info {
        id: acp::SessionId::new("disk-full-queued-mirror"),
        cwd: "/test".into(),
    };
    let storage = Arc::new(JsonlStorageAdapter::with_update_append_probe(
        dir.path().to_path_buf(),
        |_| Err(io::Error::from(io::ErrorKind::StorageFull)),
    ));
    storage
        .init_session(&info, default_model_id())
        .await
        .unwrap();
    let (gateway_tx, mut gateway_rx) = mpsc::unbounded_channel::<fuigo_acp_lib::AcpClientMessage>();
    let actor = test_actor_with_gateway(info.clone(), storage, GatewaySender::new(gateway_tx));
    let (event_tx, mut event_rx) = mpsc::unbounded_channel::<SessionEvent>();
    actor.handle.install_retry_status_mirror(event_tx);
    actor
        .handle
        .tx
        .send(PersistenceMsg::Update(neutral_update(&info, "chunk")))
        .unwrap();
    assert!(flush_ack(&actor.handle).await.is_err());
    assert!(actor.handle.is_disk_full());
    actor.stop().await;

    let mut fuigo_rail = 0;
    let mut standard_rail = 0;
    while let Ok(msg) = gateway_rx.try_recv() {
        match msg {
            fuigo_acp_lib::AcpClientMessage::ExtNotification(_) => fuigo_rail += 1,
            fuigo_acp_lib::AcpClientMessage::SessionNotification(_) => standard_rail += 1,
            _ => {}
        }
    }
    assert_eq!(fuigo_rail, 1, "the _fuigo rail is unchanged");
    assert_eq!(
        standard_rail, 0,
        "the mirror does not go straight to the gateway when a session queue is installed"
    );

    let mut queued = Vec::new();
    while let Ok(event) = event_rx.try_recv() {
        queued.push(event);
    }
    match queued.as_slice() {
        [SessionEvent::RetryStatusMirror(state)] => assert_eq!(
            **state,
            RetryState::Failed {
                error_type: DISK_FULL_ERROR_TYPE.to_string(),
                message: DISK_FULL_USER_MESSAGE.to_string(),
                upstream: Default::default(),
                verdicts: None,
            }
        ),
        other => panic!("expected one queued mirror, got {other:?}"),
    }
}

#[tokio::test]
async fn successful_probe_writable_clears_disk_full_latch() {
    let dir = tempfile::tempdir().unwrap();
    let info = Info {
        id: acp::SessionId::new("disk-full-probe"),
        cwd: "/test".into(),
    };
    let storage = Arc::new(JsonlStorageAdapter::with_update_append_probe(
        dir.path().to_path_buf(),
        |_| Err(io::Error::from(io::ErrorKind::StorageFull)),
    ));
    storage
        .init_session(&info, default_model_id())
        .await
        .unwrap();
    let actor = test_actor(info.clone(), storage);
    actor
        .handle
        .tx
        .send(PersistenceMsg::Update(neutral_update(&info, "chunk")))
        .unwrap();
    assert!(flush_ack(&actor.handle).await.is_err());
    assert!(actor.handle.is_disk_full());

    assert!(probe_writable(&actor.handle).await.is_ok());
    assert!(!actor.handle.is_disk_full());
    actor.stop().await;
}

#[cfg(unix)]
mod prompt_file_tests {
    use super::*;
    use crate::test_support::unix_mode;

    /// ensure_owner_only_session_dir_in is the dir creator for chat-kind (noop-persistence) writers.
    #[test]
    fn ensure_owner_only_session_dir_tightens_chain() {
        let home = tempfile::TempDir::new().unwrap();
        let info = Info {
            id: agent_client_protocol::SessionId::new("chat-kind-perm-test"),
            cwd: "/some/project".to_string(),
        };

        let dir = ensure_owner_only_session_dir_in(home.path(), &info).unwrap();

        assert_eq!(unix_mode(&dir), 0o700, "session dir must be 0700");
        assert_eq!(
            unix_mode(dir.parent().unwrap()),
            0o700,
            "<encoded-cwd> dir must be 0700"
        );
        assert_eq!(
            unix_mode(&home.path().join("sessions")),
            0o700,
            "sessions root must be 0700"
        );
    }

    #[test]
    fn ensure_owner_only_session_dir_syncs_each_parent_that_gained_an_entry() {
        let home = tempfile::TempDir::new().unwrap();
        let info = Info {
            id: agent_client_protocol::SessionId::new("chat-kind-sync-test"),
            cwd: "/some/project".to_string(),
        };
        let dir = session_dir_in(home.path(), &info);
        let synced = std::cell::RefCell::new(Vec::new());

        ensure_owner_only_session_dir_in_with(
            home.path(),
            &info,
            |path| {
                synced.borrow_mut().push(path.to_path_buf());
                Ok(())
            },
            |_| Ok(()),
        )
        .unwrap();

        assert!(dir.is_dir());
        let synced = synced.borrow();
        assert!(
            synced.iter().any(|path| path == dir.parent().unwrap()),
            "encoded-cwd must be synced after gaining the session direntry, got {synced:?}"
        );
        assert!(
            synced
                .iter()
                .any(|path| path == &home.path().join("sessions")),
            "sessions root must be synced after gaining encoded-cwd, got {synced:?}"
        );
    }

    #[test]
    fn ensure_owner_only_session_dir_does_not_return_ok_when_a_parent_sync_fails() {
        let home = tempfile::TempDir::new().unwrap();
        let info = Info {
            id: agent_client_protocol::SessionId::new("chat-kind-sync-fail"),
            cwd: "/some/project".to_string(),
        };

        let error = ensure_owner_only_session_dir_in_with(
            home.path(),
            &info,
            |_| Err(std::io::Error::other("directory barrier failed")),
            |_| Ok(()),
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "directory barrier failed");
        assert!(
            session_dir_in(home.path(), &info).is_dir(),
            "create must still leave the session dir so a retry can finish the barrier"
        );
    }

    #[test]
    fn ensure_owner_only_session_dir_skips_parent_sync_on_a_populated_session() {
        let home = tempfile::TempDir::new().unwrap();
        let info = Info {
            id: agent_client_protocol::SessionId::new("chat-kind-occupied"),
            cwd: "/some/project".to_string(),
        };
        let dir = ensure_owner_only_session_dir_in(home.path(), &info).unwrap();
        std::fs::write(dir.join("summary.json"), b"{}").unwrap();

        let synced = std::cell::RefCell::new(Vec::new());
        ensure_owner_only_session_dir_in_with(
            home.path(),
            &info,
            |path| {
                synced.borrow_mut().push(path.to_path_buf());
                Ok(())
            },
            |_| Ok(()),
        )
        .unwrap();
        assert!(
            synced.borrow().is_empty(),
            "occupied resume must not fsync ancestors, got {:?}",
            synced.borrow()
        );
    }

    /// Hash-encoded `.cwd` contents must hit stable media before the parent dir sync that makes the direntry durable.
    /// Otherwise power loss can freeze a present-but-torn marker and path recovery cannot fall back to missing.
    #[test]
    fn hash_encoded_cwd_marker_is_synced_before_parent_dir_sync() {
        let home = tempfile::TempDir::new().unwrap();
        // URL-encoded form exceeds 255 bytes, so encode writes `.cwd`.
        let long_cwd = format!("/Users/test/{}", "中".repeat(80));
        let info = Info {
            id: agent_client_protocol::SessionId::new("cwd-marker-sync"),
            cwd: long_cwd,
        };
        let cwd_dir = crate::util::fuigo_home::sessions_cwd_dir_in(home.path(), &info.cwd);
        let cwd_file = cwd_dir.join(".cwd");

        let events = std::cell::RefCell::new(Vec::new());
        ensure_owner_only_session_dir_in_with(
            home.path(),
            &info,
            |path| {
                events.borrow_mut().push(format!("dir:{}", path.display()));
                Ok(())
            },
            |_file| {
                events
                    .borrow_mut()
                    .push(format!("file:{}", cwd_file.display()));
                Ok(())
            },
        )
        .unwrap();

        assert!(
            cwd_file.is_file(),
            "hash-encoded cwd must write a .cwd marker"
        );
        let events = events.borrow();
        let file_pos = events
            .iter()
            .position(|event| event == &format!("file:{}", cwd_file.display()))
            .unwrap_or_else(|| {
                panic!("cwd marker file must be fsynced before parent dir sync, got {events:?}")
            });
        let dir_pos = events
            .iter()
            .position(|event| event == &format!("dir:{}", cwd_dir.display()))
            .unwrap_or_else(|| {
                panic!("encoded-cwd parent must be synced after gaining .cwd, got {events:?}")
            });
        assert!(
            file_pos < dir_pos,
            ".cwd file sync must happen before the parent-dir sync that would freeze the direntry, got {events:?}"
        );
    }
}

/// Commit compaction `id` through the actor (checkpoint, witness, then the activation marker), as the compaction flow
/// does before it rewrites the chat history with `projection`.
async fn commit_compaction(
    actor: &ActorGuard,
    info: &Info,
    id: &str,
    projection: &[ConversationItem],
) {
    let checkpoint = crate::extensions::notification::CompactionCheckpointFile {
        inherited_prefix_len: Some(0),
        checkpoint_id: id.to_string(),
        prompt_index_at_compaction: 1,
        compacted_history: projection.to_vec(),
        schema_version: 1,
        created_at: "2026-01-01T00:00:00Z".to_string(),
        original_user_info: None,
        original_head_withheld: false,
        reread_file_paths: vec![],
    };
    let activation = SessionUpdate::Fuigo(Box::new(FuigoSessionNotification {
        session_id: info.id.clone(),
        update: FuigoSessionUpdate::CompactionCheckpoint(Box::new(
            crate::extensions::notification::CompactionCheckpointInfo {
                checkpoint_id: id.to_string(),
                prompt_index_at_compaction: 1,
                checkpoint_file: format!("compaction_checkpoints/{id}.json"),
                auto_continue: None,
                schema_version: 1,
                created_at: "2026-01-01T00:00:00Z".to_string(),
            },
        )),
        meta: None,
    }));
    let (respond_to, committed) = tokio::sync::oneshot::channel();
    actor
        .handle
        .tx
        .send(PersistenceMsg::CommitCompactionAndAck {
            control: None,
            checkpoint,
            activation,
            cancel: tokio_util::sync::CancellationToken::new(),
            respond_to,
        })
        .unwrap();
    assert!(committed.await.unwrap().is_ok(), "the compaction commits");
}

fn chat_texts(dir: &Path) -> Vec<String> {
    std::fs::read_to_string(dir.join("chat_history.jsonl"))
        .unwrap()
        .lines()
        .map(|line| {
            serde_json::from_str::<ConversationItem>(line)
                .unwrap()
                .text_content()
        })
        .collect()
}

/// P111 (r5 #1/#2): a compaction commits, its `chat_history.jsonl` rewrite fails, and later messages are
/// appended. They land after the pre-compaction history, and that file used to stop matching the DI-03 witness, so a
/// reload (or a fork) silently took the old history. Now the witness recognises the old history at the start of the
/// file: a reload and a fork take the compacted history followed by the later messages, the flush barrier reports the
/// failed write, and a later rewrite that lands makes the file authoritative again.
#[tokio::test]
async fn a_failed_compaction_rewrite_followed_by_appends_resumes_compacted_with_them() {
    let root = tempfile::tempdir().unwrap();
    let info = Info {
        id: acp::SessionId::new(format!("p111-r5-unapplied-{}", std::process::id())),
        cwd: "/test".into(),
    };
    let storage = Arc::new(JsonlStorageAdapter::with_root(root.path().to_path_buf()));
    storage
        .init_session(&info, default_model_id())
        .await
        .unwrap();
    let dir_of = |session: &Info| {
        crate::util::fuigo_home::sessions_cwd_dir_in(root.path(), &session.cwd)
            .join(session.id.to_string())
    };
    let dir = dir_of(&info);
    let actor = test_actor(info.clone(), storage.clone());
    for item in [
        ConversationItem::user("OLD-P0"),
        ConversationItem::assistant("OLD-A0"),
    ] {
        actor.handle.tx.send(PersistenceMsg::Chat(item)).unwrap();
    }
    flush_ack(&actor.handle).await.unwrap();
    let projection = vec![
        ConversationItem::system("SYS"),
        ConversationItem::user("SUMMARY"),
    ];
    commit_compaction(&actor, &info, "c1", &projection).await;

    crate::session::persistence::test_seam::fail_history_replacements(&info.id.0, 1);
    actor
        .handle
        .tx
        .send(PersistenceMsg::ReplaceChatHistory(projection.clone()))
        .unwrap();
    for item in [
        ConversationItem::user("NEW-P1"),
        ConversationItem::assistant("NEW-A1"),
    ] {
        actor.handle.tx.send(PersistenceMsg::Chat(item)).unwrap();
    }
    let flushed = flush_ack(&actor.handle).await;

    let resumed = storage.unapplied_compaction_projection(&info).await;
    assert_eq!(
        resumed.as_deref().map(|items| items
            .iter()
            .map(ConversationItem::text_content)
            .collect::<Vec<_>>()),
        Some(vec![
            "SYS".to_string(),
            "SUMMARY".to_string(),
            "NEW-P1".to_string(),
            "NEW-A1".to_string()
        ]),
        "a reload resumes the compacted history and the messages after it, not the pre-compaction history"
    );
    assert!(
        flushed.is_err(),
        "the failed rewrite is reported by the flush barrier"
    );
    // A fork of the session (whole copy) gets the same history.
    let child = Info {
        id: acp::SessionId::new(format!("p111-r5-unapplied-child-{}", std::process::id())),
        cwd: "/test".into(),
    };
    storage
        .copy_session_data(
            &info,
            &child,
            crate::session::storage::CopySessionOptions::default(),
        )
        .await
        .unwrap();
    assert_eq!(
        chat_texts(&dir_of(&child)),
        ["SYS", "SUMMARY", "NEW-P1", "NEW-A1"]
    );

    // A later rewrite that lands (here the startup re-persist of the recovered history) makes the file authoritative.
    let recovered = resumed.unwrap();
    actor
        .handle
        .tx
        .send(PersistenceMsg::ReplaceChatHistory(recovered))
        .unwrap();
    flush_ack(&actor.handle).await.unwrap();
    assert_eq!(chat_texts(&dir), ["SYS", "SUMMARY", "NEW-P1", "NEW-A1"]);
    assert!(
        storage
            .unapplied_compaction_projection(&info)
            .await
            .is_none()
    );
    actor.stop().await;
}

/// P111: an acknowledged replacement (a rewind's) reports `Committed` when the new history reached
/// `chat_history.jsonl` and only a later step failed, and `NotCommitted` only while the file holds the previous history,
/// so a caller that keeps its previous history on failure never disagrees with the file.
#[tokio::test]
async fn commit_aware_history_replacement_tells_whether_the_file_was_replaced() {
    use crate::session::storage::AppendChatError;
    let dir = tempfile::tempdir().unwrap();
    let info = Info {
        id: acp::SessionId::new("p111-r5-commit-aware"),
        cwd: "/test".into(),
    };
    let storage = JsonlStorageAdapter::with_explicit_session_dir(dir.path().to_path_buf());
    storage
        .init_session(&info, default_model_id())
        .await
        .unwrap();
    let old = vec![ConversationItem::user("OLD")];
    storage.replace_chat_history(&info, &old).await.unwrap();
    let new = vec![ConversationItem::user("NEW")];

    // The bookkeeping after the file replacement fails: the history is stored.
    break_summary_writes(dir.path());
    let result = storage.replace_chat_history_commit_aware(&info, &new).await;
    assert!(
        matches!(result, Err(AppendChatError::Committed(_))),
        "{result:?}"
    );
    assert_eq!(chat_texts(dir.path()), ["NEW"]);

    // The file itself cannot be replaced: the previous history is still there.
    let chat = dir.path().join("chat_history.jsonl");
    std::fs::remove_file(&chat).unwrap();
    std::fs::create_dir_all(chat.join("occupied")).unwrap();
    let result = storage.replace_chat_history_commit_aware(&info, &old).await;
    assert!(
        matches!(result, Err(AppendChatError::NotCommitted(_))),
        "{result:?}"
    );
}

/// A committed compaction uploads its checkpoint (marker + file) to remote storage, in order after earlier updates.
#[tokio::test]
async fn committed_compaction_queues_its_checkpoint_for_remote_sync() {
    let info = Info {
        id: acp::SessionId::new("cp-push"),
        cwd: "/test".into(),
    };
    let dir = tempfile::tempdir().unwrap();
    let storage = Arc::new(JsonlStorageAdapter::with_explicit_session_dir(
        dir.path().to_path_buf(),
    ));
    storage
        .init_session(&info, default_model_id())
        .await
        .unwrap();
    let (sync, mut observed) = RemoteSync::test_raw_observer();
    let actor = test_actor_with_remote_sync(info.clone(), storage, Some(sync));

    let (marker, file) = crate::session::export::checkpoint_upload_tests::marker_and_file(
        "cp-push-1",
        "PUSHED-SUMMARY",
    );
    let (respond_to, response) = tokio::sync::oneshot::channel();
    actor
        .handle
        .tx
        .send(PersistenceMsg::CommitCompactionAndAck {
            control: None,
            checkpoint: file,
            activation: SessionUpdate::Fuigo(Box::new(marker)),
            cancel: tokio_util::sync::CancellationToken::new(),
            respond_to,
        })
        .unwrap();
    response.await.unwrap().unwrap();

    let msg = tokio::time::timeout(std::time::Duration::from_secs(5), observed.recv())
        .await
        .expect("checkpoint must be queued")
        .unwrap();
    assert!(
        msg.content.contains("_fuigo/compaction_checkpoint")
            && msg.content.contains("PUSHED-SUMMARY")
    );
    actor.stop().await;
}

/// A compaction that did not commit must not upload anything.
#[tokio::test]
async fn cancelled_compaction_queues_no_checkpoint() {
    let info = Info {
        id: acp::SessionId::new("cp-push-cancel"),
        cwd: "/test".into(),
    };
    let dir = tempfile::tempdir().unwrap();
    let storage = Arc::new(JsonlStorageAdapter::with_explicit_session_dir(
        dir.path().to_path_buf(),
    ));
    storage
        .init_session(&info, default_model_id())
        .await
        .unwrap();
    let (sync, mut observed) = RemoteSync::test_raw_observer();
    let actor = test_actor_with_remote_sync(info.clone(), storage, Some(sync));
    let (marker, file) =
        crate::session::export::checkpoint_upload_tests::marker_and_file("cp-push-2", "NOPE");
    let cancel = tokio_util::sync::CancellationToken::new();
    cancel.cancel();
    let (respond_to, response) = tokio::sync::oneshot::channel();
    actor
        .handle
        .tx
        .send(PersistenceMsg::CommitCompactionAndAck {
            control: None,
            checkpoint: file,
            activation: SessionUpdate::Fuigo(Box::new(marker)),
            cancel,
            respond_to,
        })
        .unwrap();
    assert!(response.await.unwrap().is_err());
    flush_ack(&actor.handle).await.unwrap();
    assert!(observed.try_recv().is_err());
    actor.stop().await;
}

/// P146 (S17): the copy of a session folder (`CopyFile`) never follows a symlink planted in it, neither a checkpoint
/// file linked to a file outside the session nor a linked subdirectory; the regular files are still copied.
#[cfg(unix)]
#[test]
fn a_session_copy_never_follows_a_symlink() {
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("sentinel.json"), b"P146-OUTSIDE").unwrap();
    std::fs::create_dir(outside.path().join("dir")).unwrap();
    std::fs::write(outside.path().join("dir/inner.txt"), b"P146-OUTSIDE").unwrap();
    let session = tempfile::tempdir().unwrap();
    let base = session.path();
    std::fs::create_dir(base.join("compaction_checkpoints")).unwrap();
    std::fs::write(base.join("compaction_checkpoints/real.json"), b"inside").unwrap();
    std::os::unix::fs::symlink(
        outside.path().join("sentinel.json"),
        base.join("compaction_checkpoints/linked.json"),
    )
    .unwrap();
    std::os::unix::fs::symlink(outside.path().join("dir"), base.join("prompts")).unwrap();
    let mut files = Vec::new();
    collect_session_files_recursive(base, base, &mut files);
    let names: Vec<&str> = files.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(
        names,
        vec!["compaction_checkpoints/real.json"],
        "only the regular file is copied"
    );
    assert!(files.iter().all(|f| f.data != b"P146-OUTSIDE"));
}

// F5-C4: the by-path session-folder creator survives only as a test fixture (production goes through the writer).
/// Inner implementation with an injectable fuigo home for tests.
fn ensure_owner_only_session_dir_in(fuigo_home: &Path, info: &Info) -> std::io::Result<PathBuf> {
    ensure_owner_only_session_dir_in_with(
        fuigo_home,
        info,
        crate::session::storage::sync_dir_durable,
        crate::session::storage::sync_file_durable,
    )
}

fn ensure_owner_only_session_dir_in_with(
    fuigo_home: &Path,
    info: &Info,
    sync_dir: impl Fn(&Path) -> std::io::Result<()>,
    sync_file: impl Fn(&std::fs::File) -> std::io::Result<()>,
) -> std::io::Result<PathBuf> {
    let dir = session_dir_in(fuigo_home, info);
    crate::session::storage::create_dir_all_durable_with(
        &dir,
        |dir| {
            // Keep swallowing ensure errors: other failures must not block session-dir create
            // But fsync `.cwd` on Ok so a later parent-dir sync cannot freeze a torn marker
            if let Ok(cwd_dir) =
                crate::util::fuigo_home::ensure_sessions_cwd_dir_in(fuigo_home, &info.cwd)
            {
                crate::session::storage::sync_cwd_marker_if_present_with(&cwd_dir, &sync_file)?;
            }
            crate::util::fuigo_home::create_dir_all_owner_only(dir)
        },
        sync_dir,
    )?;
    Ok(dir)
}

/// Fable code review #6 (1.0.47 S2): a session whose `summary.json` the at-rest layer withheld is still listed for its
/// cwd, with a rebuilt summary.
#[test]
fn a_withheld_summary_is_still_listed() {
    let root = tempfile::TempDir::new().unwrap();
    let info = Info {
        id: acp::SessionId::new("0b4f0c55-5e2a-4d43-9a60-3c1a7b9e2f10"),
        cwd: "/test/withheld".to_string(),
    };
    let adapter =
        crate::session::storage::JsonlStorageAdapter::with_root(root.path().to_path_buf());
    let dir = adapter.session_dir(&info);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("summary.json"),
        fuigo_secrets::at_rest::WITHHELD_MARKER,
    )
    .unwrap();
    let listed = local_summaries_for_cwd_sync_in_root(
        &info.cwd,
        RecentSessionSelection::Any,
        &fuigo_config::sessions_root_in(root.path()),
    )
    .unwrap();
    assert_eq!(listed.len(), 1, "{listed:?}");
    assert_eq!(listed[0].info.id, info.id);
}

/// F3-SNAP-13 (P-31): an append that fails for a reason other than a full disk tells the client once per file, on the
/// `_fuigo` rail only (the standard-rail mirror would say the model request failed).
#[tokio::test]
async fn non_disk_full_append_failure_notifies_once_per_file() {
    use crate::extensions::notification::RetryState;
    let dir = tempfile::tempdir().unwrap();
    let info = Info {
        id: acp::SessionId::new("save-failed-once"),
        cwd: "/test".into(),
    };
    let storage = Arc::new(JsonlStorageAdapter::with_update_append_probe(
        dir.path().to_path_buf(),
        |_| Err(io::Error::from(io::ErrorKind::PermissionDenied)),
    ));
    storage
        .init_session(&info, default_model_id())
        .await
        .unwrap();
    let (gateway_tx, mut gateway_rx) = mpsc::unbounded_channel::<fuigo_acp_lib::AcpClientMessage>();
    let actor = test_actor_with_gateway(info.clone(), storage, GatewaySender::new(gateway_tx));
    for text in ["one", "two"] {
        actor
            .handle
            .tx
            .send(PersistenceMsg::Update(neutral_update(&info, text)))
            .unwrap();
        assert!(flush_ack(&actor.handle).await.is_err());
    }
    assert!(!actor.handle.is_disk_full());
    actor.stop().await;

    let mut failed = Vec::new();
    let mut standard_rail = 0;
    while let Ok(msg) = gateway_rx.try_recv() {
        match msg {
            fuigo_acp_lib::AcpClientMessage::ExtNotification(args) => {
                let v: serde_json::Value = serde_json::from_str(args.request.params.get()).unwrap();
                failed.push(serde_json::from_value::<RetryState>(v["update"].clone()).unwrap());
            }
            fuigo_acp_lib::AcpClientMessage::SessionNotification(_) => standard_rail += 1,
            _ => {}
        }
    }
    match failed.as_slice() {
        [
            RetryState::Failed {
                error_type,
                message,
                ..
            },
        ] => {
            assert_eq!(error_type, "session_save_failed");
            assert!(message.contains("updates.jsonl"), "{message}");
        }
        other => panic!("expected one save-failed notification, got {other:?}"),
    }
    assert_eq!(standard_rail, 0, "no standard-rail mirror");
}

/// A process that loads the session's file sends what the live process sends, turn for turn. The file still holds
/// results the live process has cleared in memory (it is rewritten only after 1 MiB of them), the history is near half of
/// the window, where counting those would decide differently, and the turns carry reminders.
#[tokio::test]
async fn a_session_loaded_from_its_file_sends_the_bytes_of_the_live_one() {
    use crate::session::chat_persistence::ChannelChatPersistence;
    use fuigo_chat_state::{
        ChatPersistence, ChatStateActor, ChatStateHandle, NullChatPersistence, PruningConfig,
    };

    let dir = tempfile::tempdir().unwrap();
    let info = Info {
        id: acp::SessionId::new("r268-loaded-from-file"),
        cwd: "/test".into(),
    };
    let storage = Arc::new(JsonlStorageAdapter::with_explicit_session_dir(
        dir.path().to_path_buf(),
    ));
    storage
        .init_session(&info, default_model_id())
        .await
        .unwrap();
    let actor = test_actor(info, storage.clone());
    let config = || fuigo_sampling_types::SamplingConfig {
        context_window: std::num::NonZeroU64::new(50_000).unwrap(),
        ..Default::default()
    };
    let spawn = |items: Vec<ConversationItem>, persistence: Box<dyn ChatPersistence>| {
        ChatStateActor::spawn_with_pruning(
            items,
            config(),
            PruningConfig::default(),
            persistence,
            mpsc::unbounded_channel().0,
            tokio_util::sync::CancellationToken::new(),
        )
    };
    let request = async |handle: &ChatStateHandle| {
        let request = handle
            .build_request(vec![], None, false, None, "c".into(), "r".into())
            .await
            .unwrap();
        serde_json::to_value(request.items).unwrap()
    };
    let live = spawn(
        vec![],
        Box::new(ChannelChatPersistence::new(actor.handle.tx.clone())),
    );
    let (mut file_was_fuller, mut trimmed) = (false, false);
    for turn in 0..30usize {
        live.increment_prompt_index();
        live.push_user_message(ConversationItem::user(format!("q{turn}")));
        live.push_user_message(ConversationItem::system_reminder("a reminder"));
        live.push_assistant_response(ConversationItem::assistant_tool_calls(vec![
            fuigo_sampling_types::ToolCall {
                id: format!("call_{turn}").into(),
                name: "read_file".into(),
                arguments: "{}".into(),
            },
        ]));
        live.push_tool_result(ConversationItem::tool_result(
            format!("call_{turn}"),
            "x".repeat(8_000),
        ));
        let sent = request(&live).await;
        flush_ack(&actor.handle).await.unwrap();

        let on_disk = storage
            .load_chat_history_from_dir(dir.path(), None)
            .unwrap();
        file_was_fuller |= serde_json::to_value(&on_disk).unwrap()
            != serde_json::to_value(live.get_conversation().await).unwrap();
        trimmed |= sent.to_string().contains("[…trimmed…]");
        // As `spawn.rs` resumes: the loaded history, then a restore with the replayed prompt index.
        let loaded = spawn(on_disk, Box::new(NullChatPersistence));
        let mut snapshot = loaded.snapshot().await.unwrap();
        snapshot.prompt_index = turn + 1;
        loaded.restore_snapshot(snapshot);
        assert_eq!(request(&loaded).await, sent, "turn {turn}");
    }
    assert!(
        file_was_fuller,
        "the file held results the live one cleared"
    );
    assert!(trimmed, "requests were trimmed");
    actor.stop().await;
}

/// R-420 witness, through the persistence actor: a saved side answer shows the session; the first real prompt's title still wins,
/// even with its counters already folded in.
#[tokio::test]
async fn r420_side_answer_summary_does_not_block_the_first_prompts_title() {
    let dir = tempfile::tempdir().unwrap();
    let info = Info {
        id: acp::SessionId::new("r420-actor"),
        cwd: "/test".into(),
    };
    let storage = Arc::new(JsonlStorageAdapter::with_explicit_session_dir(
        dir.path().to_path_buf(),
    ));
    storage
        .init_session(&info, default_model_id())
        .await
        .unwrap();
    let actor = test_actor(info.clone(), storage);
    let entry: crate::session::persistence::BtwEntry = serde_json::from_value(serde_json::json!({
        "btwSessionId": "btw-1",
        "parentSessionId": info.id,
        "askedAt": "2026-01-01T12:00:00Z",
        "question": "what is the status?",
        "answer": "fine",
        "model": "test-model",
        "success": true,
    }))
    .unwrap();
    actor.handle.tx.send(PersistenceMsg::Btw(entry)).unwrap();
    flush_ack(&actor.handle).await.unwrap();
    let read = || -> crate::session::persistence::Summary {
        serde_json::from_slice(&std::fs::read(dir.path().join("summary.json")).unwrap()).unwrap()
    };
    let after_side = read();
    assert!(!after_side.is_unused_optimistic_husk());
    assert_eq!(after_side.display_title(), "what is the status?");
    assert_eq!(after_side.num_messages, 0);

    actor
        .handle
        .tx
        .send(PersistenceMsg::Update(neutral_update(&info, "real prompt")))
        .unwrap();
    actor
        .handle
        .tx
        .send(PersistenceMsg::GeneratedTitle("Fix the build".into()))
        .unwrap();
    flush_ack(&actor.handle).await.unwrap();
    let after_prompt = read();
    assert_eq!(after_prompt.display_title(), "Fix the build");
    assert_eq!(after_prompt.session_summary, "Fix the build");
    assert!(!after_prompt.title_is_manual);
    actor.stop().await;
}
