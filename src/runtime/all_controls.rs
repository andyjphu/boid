//! Operator-wide slash commands use the ordinary per-agent worker boundary.
use super::*;

pub(super) fn command(text: &str) -> Option<&'static str> {
    match text {
        "/all-auto-oai-compact-mini" => Some("/auto-oai-compact-mini on"),
        "/all-reload" => Some("/reload"),
        _ => None,
    }
}

impl Hub {
    pub(super) fn all_control(&self, source: &str, command_text: &str) -> Result<String> {
        let target_text = command(command_text).context("Unknown all-agent command.")?;
        crate::blocking::run(|| {
            let mut data = self.0.data.lock().unwrap();
            if data.closing { bail!("Server is shutting down."); }
            let origin = data.sessions.get(source).context("Unknown session.")?;
            if origin.record.view.archived || origin.record.view.status == "ending" {
                bail!("This agent has ended.");
            }
            if let Some(error) = &origin.storage_error {
                bail!("Session storage failed: {error}");
            }
            // Review subagents keep their scoped assignment and are excluded
            // from fleet controls. Ordinary /reload would erase that assignment.
            let mut skipped_reviewers = 0;
            let targets: Vec<_> = data.sessions.iter().filter_map(|(id, handle)| {
                if handle.record.view.archived || handle.record.view.status == "ending"
                    || data.ending.contains(id) { return None; }
                if handle.record.engine.subagent.is_some() {
                    skipped_reviewers += 1;
                    return None;
                }
                Some(id.clone())
            }).collect();
            // Check every recipient before committing any admission. No control
            // resumes a stopped agent or changes its restart/listening intent.
            for id in &targets {
                let handle = &data.sessions[id];
                if let Some(error) = &handle.storage_error {
                    bail!("Cannot queue for {}: session storage failed: {error}", handle.record.view.name);
                }
                if handle.record.inputs.len() >= 32 {
                    bail!("Cannot queue for {}: input queue is full.", handle.record.view.name);
                }
            }
            let source_name = data.sessions[source].record.view.name.clone();
            let mut source_message = None;
            let mut queued = 0;
            let mut stopped_queued = 0;
            let mut failed = Vec::new();
            for id in targets {
                let message_id = Uuid::new_v4().to_string();
                let is_source = id == source;
                let was_stopped = data.sessions[&id].record.paused;
                let entry = Entry {
                    id: message_id.clone(), kind: "user".into(), timestamp: Some(Self::timestamp_now()),
                    text: (if is_source { command_text.to_owned() } else {
                        format!("{command_text} (sent from {source_name} ({source}))")
                    }).into(), images: vec![], replaces: None, input_batch: None,
                };
                match self.update_locked(&mut data, &id, None, |r| {
                    r.order += 1;
                    let mut input = Input::new(message_id.clone(), target_text.into(), vec![], r.order, None);
                    input.global_control = true;
                    r.inputs.push_back(input);
                    r.view.entries.push(entry);
                    r.view.pending.push(message_id.clone());
                    Ok(())
                }) {
                    Ok(_) => {
                        queued += 1;
                        if was_stopped { stopped_queued += 1; }
                        if is_source { source_message = Some(message_id); }
                        data.sessions[&id].wake.notify_one();
                    }
                    Err(error) => failed.push(format!("{id}: {error:#}")),
                }
            }
            let notice = format!(
                "Queued {target_text} for {queued} of {} eligible agents ({stopped_queued} stopped, kept stopped); {} restricted reviewers skipped; {} failed. Check each agent's notice for application.{}",
                queued + failed.len(), skipped_reviewers, failed.len(),
                if failed.is_empty() { String::new() } else { format!(" Failed: {}", failed.join("; ")) }
            );
            // The issuing pane can be a restricted reviewer skipped by /all-reload.
            // A server acknowledgment must still represent a real saved entry.
            if let Some(id) = source_message {
                if let Err(error) = self.update_locked(&mut data, source, None, |r| {
                    r.view.entries.push(Self::make_entry("notice", notice.clone()));
                    Ok(())
                }) {
                    bail!("{notice} Cannot save summary in issuing pane: {error:#}");
                }
                return Ok(id);
            }
            let message_id = Uuid::new_v4().to_string();
            self.update_locked(&mut data, source, None, |r| {
                r.view.entries.push(Entry { id: message_id.clone(), kind: "user".into(), timestamp: Some(Self::timestamp_now()),
                    text: command_text.to_owned().into(), images: vec![], replaces: None, input_batch: None });
                r.view.entries.push(Self::make_entry("notice", notice.clone()));
                Ok(())
            }).map_err(|error| anyhow::anyhow!("{notice} Cannot save issuing pane receipt: {error:#}"))?;
            Ok(message_id)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn pending_cleared(hub: &Hub, id: &str) {
        tokio::time::timeout(Duration::from_secs(3), async {
            while !hub.view(id).unwrap().pending.is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }).await.unwrap();
    }

    #[tokio::test]
    async fn global_controls_apply_without_resuming_stopped_agents_or_reloading_reviewers() {
        let hub = Hub::new(Client::test_client()).unwrap();
        let create = |name: &str| hub.create(Create { name: name.into(), cwd: String::new(), message: String::new() }).unwrap();
        let origin = create("origin");
        let stopped = create("stopped");
        let reviewer = create("reviewer");
        hub.message(&stopped.id, "/reload".into()).unwrap();
        pending_cleared(&hub, &stopped.id).await;
        hub.stop(&stopped.id).unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            while hub.view(&stopped.id).unwrap().status != "stopped" {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }).await.unwrap();
        hub.update(&reviewer.id, |r| {
            r.engine.subagent = Some(crate::session::SubagentScope {
                parent_id: origin.id.clone(), target_id: stopped.id.clone(),
                template: "trajectory_review".into(), call_id: "review".into(),
                authorization_entry: "user".into(), arguments_digest: "fixture".into(),
            });
            r.engine.instructions = "restricted assignment".into();
            Ok(())
        }).unwrap();

        hub.message(&origin.id, "/all-reload".into()).unwrap();
        pending_cleared(&hub, &origin.id).await;
        pending_cleared(&hub, &stopped.id).await;
        assert_eq!(hub.view(&stopped.id).unwrap().status, "stopped");
        assert!(hub.0.data.lock().unwrap().sessions[&stopped.id].record.paused);
        assert_eq!(hub.0.data.lock().unwrap().sessions[&reviewer.id].record.engine.instructions, "restricted assignment");
        assert!(hub.view(&stopped.id).unwrap().entries.iter().any(|e| e.text.as_str() == "System prompt reloaded."));
        assert!(hub.view(&origin.id).unwrap().entries.iter().any(|e| e.text.contains("restricted reviewers skipped")));

        hub.message(&origin.id, "/all-auto-oai-compact-mini".into()).unwrap();
        pending_cleared(&hub, &origin.id).await;
        pending_cleared(&hub, &stopped.id).await;
        assert_eq!(hub.view(&stopped.id).unwrap().status, "stopped");
        let setting = |id: &str| {
            let data = hub.0.data.lock().unwrap();
            serde_json::to_value(&data.sessions[id].record.engine).unwrap()["auto_oai_compact_mini"].clone()
        };
        assert_eq!(setting(&origin.id), true);
        assert_eq!(setting(&stopped.id), true);
        assert_eq!(setting(&reviewer.id), false);
        assert!(hub.view(&origin.id).unwrap().entries.iter().any(|e|
            e.kind == "notice" && e.text.contains("Queued /auto-oai-compact-mini on")
                && e.text.contains("1 restricted reviewers skipped")));
        hub.message(&origin.id, "/all-auto-oai-compact-mini".into()).unwrap();
        pending_cleared(&hub, &stopped.id).await;
        assert_eq!(setting(&stopped.id), true); // ON again, never toggled off.
        assert_eq!(hub.view(&stopped.id).unwrap().status, "stopped");
        hub.shutdown().await;
    }
}
