//! Empty-window removal. Browser selection/geometry remains local; IDs are shared.
use super::*;

impl Hub {
    pub fn rename_screen(&self, screen: u32, name: &str) -> Result<Value> {
        let name = name.trim();
        if name.chars().count() > 80 || name.chars().any(char::is_control) {
            bail!("Window names must be at most 80 characters on one line.");
        }
        crate::blocking::run(|| {
            let mut data = self.0.data.lock().unwrap();
            data.screens.validate(screen)?;
            if data
                .screens
                .names
                .get(&screen)
                .map(String::as_str)
                .unwrap_or("")
                == name
            {
                return Ok(Self::screens_value(&data));
            }
            let mut next = data.screens.clone();
            if name.is_empty() {
                next.names.remove(&screen);
            } else {
                next.names.insert(screen, name.to_owned());
            }
            next.revision += 1;
            self.0.store.save_screens(&next)?;
            data.screens = next;
            let result = Self::screens_value(&data);
            self.emit(&mut data, json!({"type":"screens","screens":result}));
            Ok(result)
        })
    }

    pub fn remove_empty_screen(&self, screen: u32) -> Result<Value> {
        crate::blocking::run(|| {
            let mut data = self.0.data.lock().unwrap();
            if screen == 0 || screen > data.screens.count {
                bail!("Unknown screen.");
            }
            // Idempotent stale-browser calls and the last window are harmless.
            if data.screens.removed.contains(&screen)
                || data.screens.count as usize - data.screens.removed.len() == 1
            {
                return Ok(Self::screens_value(&data));
            }
            let agents = data.sessions.values().any(|handle| {
                !handle.record.view.archived
                    && data
                        .screens
                        .screen(&format!("agent:{}", handle.record.view.id))
                        == screen
            });
            let terminals = data.terminal_summaries.iter().any(|(id, summary)| {
                summary["running"] == true
                    && summary["archived"] != true
                    && data.screens.screen(&format!("terminal:{id}")) == screen
            });
            let creating = data
                .terminal_creating
                .iter()
                .any(|id| data.screens.screen(&format!("terminal:{id}")) == screen);
            if agents || terminals || creating {
                return Ok(Self::screens_value(&data));
            }
            let mut next = data.screens.clone();
            next.removed.insert(screen);
            next.order.retain(|id| *id != screen);
            next.names.remove(&screen);
            next.panes.retain(|_, assigned| *assigned != screen);
            let groups_before = next.groups.len();
            next.groups.retain(|_, group| group.screen != screen);
            let groups_changed = next.groups.len() != groups_before;
            if groups_changed {
                next.groups_revision += 1;
            }
            next.revision += 1;
            self.0.store.save_screens(&next)?;
            data.screens = next;
            if groups_changed {
                self.groups_changed(&mut data);
            }
            let result = Self::screens_value(&data);
            self.emit(&mut data, json!({"type":"screens","screens":result}));
            Ok(result)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn input() -> Create {
        Create {
            name: String::new(),
            cwd: String::new(),
            message: String::new(),
        }
    }
    fn removed(catalog: &Value, id: u32) -> bool {
        catalog["removed"].as_array().unwrap().contains(&json!(id))
    }

    #[tokio::test]
    async fn stable_removed_ids_survive_restart_and_defaults_choose_remaining_window() {
        let state = tempfile::tempdir().unwrap();
        let hub = Hub::open(Client::test_client(), state.path().into()).unwrap();
        hub.add_screen().unwrap();
        hub.add_screen().unwrap();
        let retained = hub.create_on_screen(input(), 3).unwrap();
        hub.entry(
            &retained.id,
            "assistant",
            "retained work on stable screen three",
        );
        let before = hub.view(&retained.id).unwrap();
        let (_, mut events) = hub.subscribe();
        assert!(removed(&hub.remove_empty_screen(1).unwrap(), 1));
        assert_eq!(events.try_recv().unwrap()["type"], "screens");
        let default = hub.create(input()).unwrap();
        assert_eq!(
            hub.subscribe_screen(true, Some(2)).0["sessions"][0]["id"],
            default.id
        );
        assert_eq!(
            serde_json::to_value(hub.view(&retained.id).unwrap()).unwrap(),
            serde_json::to_value(before).unwrap()
        );
        assert!(!removed(&hub.remove_empty_screen(2).unwrap(), 2));
        hub.close(&default.id).await.unwrap();
        assert!(removed(&hub.remove_empty_screen(2).unwrap(), 2));
        assert!(!removed(&hub.remove_empty_screen(3).unwrap(), 3)); // last window
        let next = hub.add_screen().unwrap();
        assert_eq!(next["count"], 4);
        assert!(hub.create_on_screen(input(), 1).is_err());
        assert!(hub.move_pane(&format!("agent:{}", retained.id), 2).is_err());
        let catalog = hub.screens();
        assert_eq!(hub.remove_empty_screen(1).unwrap(), catalog); // stale browser
        hub.shutdown().await;
        drop(events);
        drop(hub);
        let restored = Hub::open(Client::test_client(), state.path().into()).unwrap();
        let mut after_restart = restored.screens();
        after_restart.as_object_mut().unwrap().remove("activity_seq");
        let mut before_restart = catalog;
        before_restart.as_object_mut().unwrap().remove("activity_seq");
        assert_eq!(after_restart, before_restart);
        let fresh = restored.create(input()).unwrap();
        assert_eq!(
            restored
                .0
                .data
                .lock()
                .unwrap()
                .screens
                .screen(&format!("agent:{}", fresh.id)),
            3
        );
        assert_eq!(
            restored
                .0
                .data
                .lock()
                .unwrap()
                .screens
                .screen(&format!("agent:{}", retained.id)),
            3
        );
        restored.shutdown().await;
    }

    #[tokio::test]
    async fn hidden_drafts_and_terminal_reservations_keep_windows_until_empty() {
        let hub = Hub::new(Client::test_client()).unwrap();
        hub.add_screen().unwrap();
        let visible = hub.create_on_screen(input(), 2).unwrap();
        let group = hub.profile(&visible.id).unwrap()["pane_group_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let hidden = hub.create_in_group(input(), 2, Some(&group)).unwrap();
        hub.close(&visible.id).await.unwrap();
        assert!(!removed(&hub.remove_empty_screen(2).unwrap(), 2));
        assert!(hub.view(&hidden.id).is_some());
        hub.close(&hidden.id).await.unwrap();
        assert!(removed(&hub.remove_empty_screen(2).unwrap(), 2));
        hub.add_screen().unwrap();
        hub.reserve_terminal_screen("pending", Some(3)).unwrap();
        assert!(!removed(&hub.remove_empty_screen(3).unwrap(), 3));
        hub.cancel_terminal_creation("pending");
        assert!(removed(&hub.remove_empty_screen(3).unwrap(), 3));
        hub.add_screen().unwrap();
        hub.reserve_terminal_screen("live", Some(4)).unwrap();
        hub.terminal_upsert(json!({"id":"live","running":true,"archived":false}));
        assert!(!removed(&hub.remove_empty_screen(4).unwrap(), 4));
        hub.terminal_upsert(json!({"id":"live","running":false,"archived":false}));
        assert!(removed(&hub.remove_empty_screen(4).unwrap(), 4));
        assert!(!removed(&hub.remove_empty_screen(1).unwrap(), 1));
        hub.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn deletion_serializes_with_agent_creation_moves_and_terminal_reservations() {
        let hub = Hub::new(Client::test_client()).unwrap();
        let agent = hub.create(input()).unwrap();
        for operation in 0..3 {
            let screen = hub.add_screen().unwrap()["count"].as_u64().unwrap() as u32;
            let gate = Arc::new(std::sync::Barrier::new(2));
            let remover = hub.clone();
            let delete_gate = gate.clone();
            let deletion = tokio::task::spawn_blocking(move || {
                delete_gate.wait();
                remover.remove_empty_screen(screen).unwrap()
            });
            let creator = hub.clone();
            let pane = format!("agent:{}", agent.id);
            let admission = tokio::task::spawn_blocking(move || {
                gate.wait();
                match operation {
                    0 => creator.create_on_screen(input(), screen).map(|_| ()),
                    1 => creator.move_pane(&pane, screen).map(|_| ()),
                    _ => creator
                        .reserve_terminal_screen("race-terminal", Some(screen))
                        .map(|_| ()),
                }
            });
            let result = admission.await.unwrap();
            let catalog = deletion.await.unwrap();
            if result.is_ok() {
                assert!(!removed(&catalog, screen));
                assert!(hub.validate_screen(screen).is_ok());
            } else {
                assert!(removed(&catalog, screen));
                assert!(hub.validate_screen(screen).is_err());
            }
        }
        hub.cancel_terminal_creation("race-terminal");
        hub.shutdown().await;
    }

    #[tokio::test]
    async fn screen_order_survives_restart_removal_and_legacy_catalog() {
        let state = tempfile::tempdir().unwrap();
        let hub = Hub::open(Client::test_client(), state.path().into()).unwrap();
        hub.add_screen().unwrap();
        hub.add_screen().unwrap();
        let implicit = hub.create(input()).unwrap();
        let before = hub.screens()["revision"].as_u64().unwrap();
        assert!(hub.reorder_screens(vec![3, 3, 1], before).is_err());
        assert!(hub.reorder_screens(vec![3, 1], before).is_err());
        assert!(hub.reorder_screens(vec![3, 1, 4], before).is_err());
        let reordered = hub.reorder_screens(vec![3, 1, 2], before).unwrap();
        assert_eq!(reordered["order"], json!([3, 1, 2]));
        assert_eq!(
            hub.subscribe_screen(true, Some(1)).0["sessions"][0]["id"],
            implicit.id
        );
        assert_eq!(hub.screens()["activity"]["1"]["total"], 1);
        assert!(hub.reorder_screens(vec![1, 2, 3], before)
            .unwrap_err()
            .is::<ScreenRevisionConflict>());
        hub.close(&implicit.id).await.unwrap();
        let removed = hub.remove_empty_screen(1).unwrap();
        assert_eq!(removed["order"], json!([3, 2]));
        assert_eq!(removed["activity"]["3"], json!({"total":0,"working":0,"pending_questions":0}));
        hub.shutdown().await;
        drop(hub);
        let restored = Hub::open(Client::test_client(), state.path().into()).unwrap();
        assert_eq!(restored.screens()["order"], json!([3, 2]));
        let fresh = restored.create(input()).unwrap();
        assert_eq!(
            restored.subscribe_screen(true, Some(2)).0["sessions"][0]["id"],
            fresh.id
        );
        restored.shutdown().await;
        drop(restored);
        let path = state.path().join("screens.json");
        let mut legacy: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        legacy.as_object_mut().unwrap().remove("order");
        std::fs::write(&path, serde_json::to_vec(&legacy).unwrap()).unwrap();
        let migrated = Hub::open(Client::test_client(), state.path().into()).unwrap();
        assert_eq!(migrated.screens()["order"], json!([2, 3]));
        assert_eq!(migrated.screens()["count"], 3);
        migrated.shutdown().await;
    }

    #[tokio::test]
    async fn activity_is_global_and_tracks_offscreen_status_and_movement() {
        let hub = Hub::new(Client::test_client()).unwrap();
        hub.add_screen().unwrap();
        let first = hub.create_on_screen(input(), 1).unwrap();
        let second = hub.create_on_screen(input(), 2).unwrap();
        let (snapshot, mut events) = hub.subscribe_screen(true, Some(2));
        assert_eq!(snapshot["sessions"].as_array().unwrap().len(), 1);
        assert_eq!(snapshot["sessions"][0]["id"], second.id);
        assert_eq!(snapshot["screens"]["activity"]["1"]["total"], 1);
        hub.status(&first.id, "working");
        let status = events.try_recv().unwrap();
        assert_eq!(status["type"], "status");
        assert!(!hub.screen_event(&status, Some(2)));
        let activity = events.try_recv().unwrap();
        assert_eq!(activity["type"], "screen_activity");
        assert!(hub.screen_event(&activity, Some(2)));
        assert_eq!(activity["activity"]["1"], json!({"total":1,"working":1,"pending_questions":0}));
        let moved = hub.move_pane(&format!("agent:{}", first.id), 2).unwrap();
        assert_eq!(moved["activity"]["1"], json!({"total":0,"working":0,"pending_questions":0}));
        assert_eq!(moved["activity"]["2"], json!({"total":2,"working":1,"pending_questions":0}));
        hub.status(&first.id, "idle");
        assert_eq!(hub.screens()["activity"]["2"], json!({"total":2,"working":0,"pending_questions":0}));
        hub.close(&first.id).await.unwrap();
        assert_eq!(hub.screens()["activity"]["2"], json!({"total":1,"working":0,"pending_questions":0}));
        hub.shutdown().await;
    }
}
