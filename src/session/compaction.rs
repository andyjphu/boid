//! Provider compaction and its existing scheduling policy.
use super::*;

impl Session {
    pub(crate) fn auto_compaction_preference_uninitialized(&self) -> bool {
        self.auto_compact_preference_set.is_none()
    }

    pub(crate) fn initialize_auto_compaction_preference(&mut self, prior_command: bool) {
        if self.auto_compact_preference_set.is_some() {
            return;
        }
        let explicitly_set = prior_command || self.auto_oai_compact || self.auto_oai_compact_mini;
        self.auto_compact_preference_set = Some(explicitly_set);
        if !explicitly_set {
            self.auto_oai_compact_mini = true;
        }
    }

    pub fn auto_compaction_command(
        &mut self,
        text: &str,
        profile: &Value,
        active: bool,
    ) -> (String, bool) {
        self.auto_compaction_command_with_schedule(text, profile, active, true)
    }
    pub(crate) fn auto_compaction_command_with_schedule(
        &mut self,
        text: &str,
        profile: &Value,
        active: bool,
        schedule: bool,
    ) -> (String, bool) {
        let words: Vec<_> = text.split_whitespace().collect();
        let (mut standard, mut mini) = match words.as_slice() {
            ["/auto-oai-compact"] => (!self.auto_oai_compact, false),
            ["/auto-oai-compact", "on"] => (true, false),
            ["/auto-oai-compact", "off"] => (false, self.auto_oai_compact_mini),
            ["/auto-oai-compact-mini"] => (false, !self.auto_oai_compact_mini),
            ["/auto-oai-compact-mini", "on"] => (false, true),
            ["/auto-oai-compact-mini", "off"] => (self.auto_oai_compact, false),
            _ => {
                return (
                    "Use /auto-oai-compact [on|off] or /auto-oai-compact-mini [on|off].".into(),
                    active,
                );
            }
        };
        if (standard || mini) && profile["billing_route"] == "chatgpt" {
            if !matches!(words.last(), Some(&"off")) {
                return ("Automatic OpenAI compaction is unavailable on subscription credentials. No change or API-key request was made.".into(), active);
            }
            // The other mode cannot run on this credential either.
            standard = false;
            mini = false;
        }
        let enabled = standard || mini;
        self.auto_oai_compact = standard;
        self.auto_oai_compact_mini = mini;
        self.auto_compact_preference_set = Some(true);
        if self.compact_automatic
            && self.compact_requested
            && !self.auto_compaction_usage_over_threshold()
        {
            self.compact_requested = false;
            self.compact_automatic = false;
            // A queued automatic compaction may be the only active work.
            let resume = self.compact_resume;
            self.compact_resume = false;
            return (
                if enabled {
                    "Automatic compaction threshold changed; queued compaction cancelled.".into()
                } else {
                    "Automatic compaction is off.".into()
                },
                resume,
            );
        }
        if enabled && schedule && self.auto_compaction_due() {
            self.request_compaction(active);
            self.compact_automatic = true;
        }
        (
            if enabled {
                format!(
                    "Automatic compaction is on above {} context tokens.",
                    if mini { "240,000" } else { "900,000" }
                )
            } else {
                "Automatic compaction is off.".into()
            },
            active || self.compact_requested,
        )
    }
    fn auto_compaction_usage_over_threshold(&self) -> bool {
        let limit = if self.auto_oai_compact_mini {
            240_000
        } else {
            900_000
        };
        (self.auto_oai_compact || self.auto_oai_compact_mini)
            && self
                .context_usage
                .as_ref()
                .is_some_and(|usage| usage.input_tokens.saturating_add(usage.output_tokens) > limit)
    }
    fn auto_compaction_due(&self) -> bool {
        !self.compact_requested
            && self.pending.is_empty()
            && self.auto_compaction_usage_over_threshold()
    }
    pub(super) fn schedule_auto_compaction(
        &mut self,
        hub: &Hub,
        id: &str,
        resume: bool,
    ) -> Result<()> {
        if !self.auto_compaction_due() {
            return Ok(());
        }
        // Resolve the current pane credential only when compaction is due.
        self.refresh_request_profile(hub, id)?;
        if self.profile["billing_route"] == "chatgpt" {
            self.auto_oai_compact = false;
            self.auto_oai_compact_mini = false;
            self.auto_compact_preference_set = Some(true);
            hub.checkpoint_entries(id, self, vec![("notice".into(),
                "Automatic compaction is off: subscription credentials do not support it. No API-key request was made.".into())])?;
        } else {
            self.request_compaction(resume);
            self.compact_automatic = true;
        }
        Ok(())
    }
    pub fn request_compaction(&mut self, resume: bool) {
        if !self.compact_requested {
            self.compact_resume = resume;
        }
        self.compact_requested = true;
    }
    pub(super) async fn compact(&mut self, client: &Client, hub: &Hub, id: &str) -> Result<bool> {
        let resume = self.compact_resume;
        let automatic = self.compact_automatic;
        self.compact_requested = false;
        self.compact_resume = false;
        self.compact_in_flight = true;
        self.model_requests += 1;
        hub.checkpoint_entries(
            id,
            self,
            vec![("notice".into(), "Compacting context…".into())],
        )?;
        hub.archive_context(id, self.model_requests)?;
        // Compact conversation history, not a temporary roster snapshot. The
        // working note is stored separately and survives the returned window.
        let instructions = format!("{}\n\n{}", self.stable_instructions(), hub.identity(id)?);
        let result = async {
            let materialized = self.provider_input(hub, id).await?;
            let input = materialized.as_deref().unwrap_or(&self.history);
            hub.record_provider_observation(id, json!({"type":"boid.compaction_prepared",
                "request_metadata":{"model":self.model,"instructions":instructions},
                "history_items":self.history.len(),
                "image_references_materialized":self.has_image_refs(),
                "model_request_index":self.model_requests}));
            let mut result = client
                .compact(input, &self.model, &instructions, &self.profile)
                .await?;
            hub.record_provider_observation(id, json!({"type":"boid.compaction_completed",
                "id":result.get("id"),"model":result.get("model"),
                "usage":result.get("usage"),"output_items":result["output"].as_array().map(Vec::len)}));
            let encoded_images = result["output"]
                .as_array()
                .is_some_and(|items| items.iter().any(crate::images::has_data_images));
            if encoded_images {
                let store = hub.image_store();
                let id = id.to_owned();
                let permit = store.work_permit().await;
                result = tokio::task::spawn_blocking(move || -> Result<Value> {
                    let _permit = permit;
                    store.retain_compaction_images(
                        &id,
                        result["output"]
                            .as_array_mut()
                            .context("Missing compaction window.")?,
                    )?;
                    Ok(result)
                })
                .await
                .context("Cannot retain compacted images.")??;
            }
            Ok::<_, anyhow::Error>(result)
        }
        .await;
        self.compact_in_flight = false;
        self.compact_automatic = false;
        let (kind, notice) = match result {
            Ok(result) => {
                // The whole returned window is canonical, including retained messages.
                self.cache_boundary = None;
                self.history = result["output"].as_array().unwrap().clone().into();
                self.context_usage = None;
                (
                    "notice",
                    "Context compacted. The transcript is unchanged.".to_owned(),
                )
            }
            Err(error) => {
                let suffix = if automatic {
                    self.auto_oai_compact = false;
                    self.auto_oai_compact_mini = false;
                    self.auto_compact_preference_set = Some(true);
                    "\nAutomatic compaction is off; use /auto-oai-compact on or /auto-oai-compact-mini on to retry."
                } else {
                    ""
                };
                (
                    "error",
                    format!("Compaction failed; previous context retained: {error:#}{suffix}"),
                )
            }
        };
        if resume {
            self.history
                .push(json!({"role":"developer","content":notice}));
        }
        hub.checkpoint_entries(id, self, vec![(kind.into(), notice)])?;
        Ok(resume)
    }
}

#[cfg(test)]
mod mini_tests {
    use super::*;

    #[test]
    fn changing_to_higher_threshold_cancels_queued_automatic_compaction() {
        let mut session = Session {
            auto_oai_compact_mini: true,
            context_usage: Some(ContextUsage {
                input_tokens: 250_000,
                output_tokens: 1,
            }),
            ..Session::default()
        };
        session.request_compaction(false);
        session.compact_automatic = true;
        let (notice, resume) = session.auto_compaction_command(
            "/auto-oai-compact on",
            &json!({"billing_route":"api"}),
            false,
        );
        assert!(notice.contains("cancelled"));
        assert!(!resume);
        assert!(session.auto_oai_compact);
        assert!(!session.auto_oai_compact_mini);
        assert!(!session.compact_requested);
        assert!(!session.auto_compaction_due());
    }

    #[test]
    fn automatic_interruption_holds_default_off_across_recovery() {
        let mut session = Session::new("fixture".into(), "".into(), json!([]), "id".into());
        session.request_compaction(false);
        session.compact_automatic = true;
        session.recover();
        assert!(!session.auto_oai_compact_mini);
        assert_eq!(session.auto_compact_preference_set, Some(true));
        let serialized = serde_json::to_value(&session).unwrap();
        let mut restored: Session = serde_json::from_value(serialized).unwrap();
        restored.initialize_auto_compaction_preference(false);
        assert!(!restored.auto_oai_compact_mini);
        assert_eq!(restored.auto_compact_preference_set, Some(true));
    }

    #[test]
    fn subscription_route_allows_disabling_a_different_mode() {
        let mut session = Session {
            auto_oai_compact: true,
            ..Session::default()
        };
        let (notice, resume) = session.auto_compaction_command(
            "/auto-oai-compact-mini off",
            &json!({"billing_route":"chatgpt"}),
            false,
        );
        assert_eq!(notice, "Automatic compaction is off.");
        assert!(!resume);
        assert!(!session.auto_oai_compact);
        assert!(!session.auto_oai_compact_mini);
        let (notice, _) = session.auto_compaction_command(
            "/auto-oai-compact off",
            &json!({"billing_route":"chatgpt"}),
            false,
        );
        assert_eq!(notice, "Automatic compaction is off.");
        assert!(!session.auto_oai_compact);
    }

    #[test]
    fn off_command_after_credential_change_cannot_schedule_compaction() {
        let mut session = Session {
            auto_oai_compact: true,
            context_usage: Some(ContextUsage {
                input_tokens: 900_001,
                output_tokens: 1,
            }),
            ..Session::default()
        };
        let (notice, resume) = session.auto_compaction_command(
            "/auto-oai-compact-mini off",
            &json!({"billing_route":"chatgpt"}),
            false,
        );
        assert_eq!(notice, "Automatic compaction is off.");
        assert!(!resume);
        assert!(!session.compact_requested);
        assert!(!session.auto_oai_compact);
        assert!(!session.auto_oai_compact_mini);
    }
}
