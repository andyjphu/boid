//! Retro trace of the displayed conversation and tool results. These rows are
//! private disk artifacts and never inserted into the model's context.
use super::*;

fn entry_row(entry: &Entry) -> Value {
    json!({"id":entry.id,"kind":entry.kind,"timestamp":entry.timestamp,
        "text":entry.text,"images":entry.images,"replaces":entry.replaces,
        "input_batch":entry.input_batch})
}

pub(super) fn snapshot(store: &SessionStore, id: &str, record: &Record) -> Result<()> {
    if store.state_directory().is_none() { return Ok(()) }
    let cursor = store.trace_cursor(id)?;
    if cursor.is_some_and(|seq| seq >= record.journal_seq) { return Ok(()) }
    let kind = if cursor.is_some() { "recovered_snapshot" } else { "snapshot" };
    // For old sessions, rows carry unknown entry times. If a trace was missing
    // across compacted journal events, the gap is explicit rather than invented.
    let row = json!({"schema":"boid.conversation.v1","type":kind,
        "journal_seq":record.journal_seq,"gap_after_seq":cursor,
        "history_before_seq_unknown":cursor.is_none() && record.journal_seq > 0,
        "timestamp":Value::Null,"session_id":id,"status":record.view.status,
        "profile":record.view.profile,
        "model":record.engine.model,"instructions":record.engine.stable_instructions(),
        "tools":record.engine.tools,"model_profile":record.engine.profile,
        "working_context":{"text":record.working_context,
            "editor":record.working_context_editor},
        "context_usage":record.engine.context_usage,
        "model_requests":record.engine.request_count(),
        // Model history contains provider items, including encrypted reasoning,
        // that do not appear in the displayed transcript.
        "model_history":record.engine.history_items(),
        "entries":record.view.entries.iter().map(entry_row).collect::<Vec<_>>()});
    store.append_trace(id, cursor, record.journal_seq, &row)
}

pub(super) fn event(store: &SessionStore, id: &str, event: &journal::Event) -> Result<()> {
    if store.state_directory().is_none() { return Ok(()) }
    let row = match &event.change {
        journal::Change::Delta { delta } => json!({
            "schema":"boid.conversation.v1","type":"delta","session_id":id,
            "journal_seq":event.seq,"timestamp":delta.timestamp,
            "stream_seq":delta.seq,"entry_id":delta.entry,"text":delta.text,
        }),
        journal::Change::Checkpoint {
            metadata, history, entries,
            model_configuration_changed, context_changed,
        } => {
            let model_config = model_configuration_changed.then(|| json!({
                "model":metadata.pointer("/engine/model"),
                "instructions":metadata.pointer("/engine/instructions"),
                "tools":metadata.pointer("/engine/tools"),
                "profile":metadata.pointer("/engine/profile"),
            }));
            let role = context_changed.then(|| json!({
                "identity":{"id":metadata.pointer("/view/id"),
                    "name":metadata.pointer("/view/name")},
                "working_context":metadata.get("working_context"),
                "working_context_editor":metadata.get("working_context_editor"),
            }));
            let changes = entries.updates.iter().map(|change| json!({
                "index":change.index,"entry":entry_row(&change.entry)
            })).collect::<Vec<_>>();
            json!({"schema":"boid.conversation.v1","type":"checkpoint","session_id":id,
                "journal_seq":event.seq,"timestamp":event.timestamp,
                "status":metadata.pointer("/view/status"),
                "profile":metadata.pointer("/view/profile"),
                "entries_length":entries.length,
                "entries_append":entries.append.iter().map(entry_row).collect::<Vec<_>>(),
                "entries_update":changes,
                "history_keep":history.keep,
                "history_append":history.append,
                "model_configuration":model_config,
                "role_context":role,
                "model":metadata.pointer("/engine/model"),
                "model_requests":metadata.pointer("/engine/model_requests"),
                "request_in_flight":metadata.pointer("/engine/request_in_flight"),
                "compaction_in_flight":metadata.pointer("/engine/compact_in_flight"),
                "context_usage":metadata.pointer("/engine/context_usage"),
                "stream_seq":metadata.get("stream_seq"),
            })
        }
    };
    store.append_trace(id, Some(event.base), event.seq, &row)
}

// A provider event is recorded after all preceding journal changes in the
// same FIFO lane. The row remains optional; missing rows are reflected in the
// trace status, never treated as a model-history item.
pub(super) fn observation(store: &SessionStore, id: &str, record: &Record,
                          value: &Value) -> Result<()> {
    if store.state_directory().is_none() { return Ok(()) }
    snapshot(store, id, record)?;
    let row = json!({"schema":"boid.conversation.v1","type":"provider_observation",
        "session_id":id,"journal_seq":record.journal_seq,
        "timestamp":value.get("timestamp"),"observation":value.get("event")});
    store.append_trace_observation(id, record.journal_seq, &row)
}
