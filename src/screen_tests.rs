use super::*;

#[tokio::test]
async fn screen_membership_filters_streams_and_survives_restart_without_changing_agents() {
    let dir = tempfile::tempdir().unwrap();
    let hub = Hub::open(Client::test_client(), dir.path().into()).unwrap();
    let input = || Create {
        name: String::new(),
        cwd: String::new(),
        message: String::new(),
    };
    let first = hub.create(input()).unwrap();
    hub.entry(&first.id, "assistant", "retained fixture work");
    assert_eq!(hub.screens()["count"], 1);
    assert_eq!(hub.screens()["panes"], json!({}));
    assert_eq!(
        hub.pane_groups()["groups"][0]["id"],
        format!("agent:{}", first.id)
    );
    assert_eq!(hub.add_screen().unwrap()["count"], 2);
    let (_, mut events) = hub.subscribe();
    let second = hub.create_on_screen(input(), 2).unwrap();
    let creation = events.try_recv().unwrap();
    assert_eq!(creation["session"]["screen"], 2);
    hub.entry(&second.id, "assistant", "retained fixture work");
    let (one, _) = hub.subscribe_screen(true, Some(1));
    let (two, _) = hub.subscribe_screen(true, Some(2));
    assert_eq!(one["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(one["sessions"][0]["id"], first.id);
    assert_eq!(two["sessions"][0]["id"], second.id);
    assert_eq!(two["catalog"].as_array().unwrap().len(), 2);
    assert!(!hub.screen_event(
        &json!({"type":"delta","session_id":second.id,"screen":2}),
        Some(1)
    ));
    assert!(hub.screen_event(
        &json!({"type":"delta","session_id":second.id,"screen":2}),
        Some(2)
    ));
    assert!(hub.screen_event(&json!({"type":"closed","session_id":second.id}), Some(1)));
    let before = serde_json::to_value(hub.view(&second.id)).unwrap();
    let mut named = hub.rename_screen(2, "  stuff stuff  ").unwrap();
    assert_eq!(named["names"]["2"], "stuff stuff");
    let mut unchanged = hub.rename_screen(2, "stuff stuff").unwrap();
    named.as_object_mut().unwrap().remove("activity_seq");
    unchanged.as_object_mut().unwrap().remove("activity_seq");
    assert_eq!(unchanged, named);
    assert!(hub.rename_screen(99, "missing").is_err());
    assert!(hub.rename_screen(2, "two\nlines").is_err());
    assert!(hub.rename_screen(2, &"a".repeat(81)).is_err());
    hub.move_pane(&format!("agent:{}", second.id), 1).unwrap();
    assert_eq!(serde_json::to_value(hub.view(&second.id)).unwrap(), before);
    assert!(hub.move_pane(&format!("agent:{}", second.id), 99).is_err());
    assert!(hub.move_pane("agent:missing", 2).is_err());
    assert!(hub.create_on_screen(input(), 99).is_err());
    hub.move_pane(&format!("agent:{}", second.id), 2).unwrap();
    hub.assign_terminal_screen("test", 2).unwrap();
    hub.terminal_upsert(json!({"id":"test","running":true,"archived":false}));
    hub.move_pane("terminal:test", 1).unwrap();
    assert_eq!(hub.add_screen().unwrap()["count"], 3); // Empty screens persist, too.
    let mut saved = hub.screens();
    hub.shutdown().await;
    drop(events);
    drop(hub);
    let restored = Hub::open(Client::test_client(), dir.path().into()).unwrap();
    let mut restored_screens = restored.screens();
    // SSE sequence is process-local; only the catalog and activity persist.
    saved.as_object_mut().unwrap().remove("activity_seq");
    restored_screens.as_object_mut().unwrap().remove("activity_seq");
    assert_eq!(restored_screens, saved);
    assert_eq!(restored.screens()["names"]["2"], "stuff stuff");
    assert_eq!(restored.rename_screen(2, " ").unwrap()["names"], json!({}));
    assert_eq!(
        restored.subscribe_screen(true, Some(2)).0["sessions"][0]["id"],
        second.id
    );
    restored.shutdown().await;
}
