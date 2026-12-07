use super::{Connection, EVENT_FIELDS, Range, hosted, parse_event};
use crate::{
    calendar::{Calendar, Event},
    recommendations::{Change, MeetingResponse, Operation, real_categories},
};
use async_trait::async_trait;
use chrono::{Local, Utc};
use rmcp::model::{CallToolRequestParams, Tool};
use serde_json::{Value, json};
use std::time::Duration;

pub const POLICY_BLOCKED: &str = "WorkIQ denied this calendar change. Your tenant may block mutations; an administrator must enable calendar writes. Nothing was changed by this request.";
pub const UNCERTAIN: &str = "Calendar write outcome is uncertain. Inspect Outlook before proposing another change; this operation will not be replayed automatically.";
pub const MEETING_CHANGED: &str = "Meeting changed after the recommendation; no calendar write was submitted";
pub const INVITATIONS_UNSUPPORTED: &str = "Your calendar provider does not accept attendees on new events through Tomlook; remove the attendees or invite them in Outlook";

#[derive(Clone, Debug)]
pub enum Outcome {
    Applied(Box<Event>),
    Removed(String),
    Stale(Box<Event>),
    NotSent(String),
    Review(String),
}

pub fn validate_tool(tool: &Tool) -> bool {
    let parameters: &[&str] = match tool.name.as_ref() {
        "create_entity" => &["parentUrl", "jsonBody"],
        "update_entity" => &["entityUrl", "jsonBody"],
        "get_schema" => &["path", "operationType"],
        "delete_entity" => &["entityUrl"],
        "do_action" => &["actionUrl", "jsonBody"],
        _ => return false,
    };
    let properties = tool
        .input_schema
        .get("properties")
        .and_then(Value::as_object);
    let required = tool.input_schema.get("required").and_then(Value::as_array);
    parameters.iter().all(|name| {
        properties
            .and_then(|properties| properties.get(*name))
            .is_some_and(|property| {
                property["type"] == "string"
                    || property["type"]
                        .as_array()
                        .is_some_and(|types| types.iter().any(|kind| kind == "string"))
                    || (*name == "jsonBody"
                        && property.is_object()
                        && (property.get("type").is_none()
                            || (tool.name == "do_action"
                                && (property["type"] == "object"
                                    || property["type"].as_array().is_some_and(|types| {
                                        types.iter().any(|kind| kind == "object")
                                    })))))
            })
    }) && required.is_none_or(|required| {
        required
            .iter()
            .all(|name| name.as_str().is_some_and(|name| parameters.contains(&name)))
    }) && (tool.name == "get_schema"
        || parameters
            .iter()
            .filter(|name| tool.name != "do_action" || **name == "actionUrl")
            .all(|name| {
                required.is_some_and(|required| {
                    required.iter().any(|value| value.as_str() == Some(*name))
                })
            }))
}

pub(super) fn action_body_is_string(tool: &Tool) -> bool {
    let kind = &tool.input_schema["properties"]["jsonBody"]["type"];
    kind == "string"
        || kind.as_array().is_some_and(|types| {
            types.iter().any(|kind| kind == "string") && !types.iter().any(|kind| kind == "object")
        })
}

#[async_trait]
pub trait Api: Send + Sync {
    fn account(&self) -> &str;
    async fn schema(&self, create: bool) -> Result<(), String>;
    async fn capability(&self, change: &Change) -> Result<(), String> {
        match change {
            Change::Category(_) | Change::ClearCategory | Change::Follow(_) | Change::Text(_)
            | Change::Reschedule { .. } => self.schema(false).await,
            Change::Buffer { .. } => self.schema(true).await,
            _ => Err("Calendar provider has no verified meeting action capability".into()),
        }
    }
    async fn event(&self, id: &str) -> Result<Event, String>;
    async fn text_event(&self, id: &str) -> Result<Event, String> {
        self.event(id).await
    }
    async fn calendar(&self, range: Range) -> Result<Calendar, String>;
    async fn submit(&self, operation: &Operation) -> Result<String, SubmissionError>;
    async fn removed(&self, _id: &str) -> Result<bool, String> {
        Err("Calendar removal read-back is unavailable".into())
    }
    async fn creation_capability(&self, _teams: bool, _invitations: bool) -> Result<(), String> {
        Err("Calendar provider has no verified event creation capability".into())
    }
    async fn create(&self, _part: &crate::event_creation::Part) -> Result<String, SubmissionError> {
        Err(SubmissionError::InvalidRequest)
    }
    async fn created_event(&self, id: &str) -> Result<Event, String> {
        self.event(id).await
    }
}

pub async fn create_events(
    api: &impl Api,
    record: &crate::event_creation::Record,
) -> crate::event_creation::CreationResult {
    use crate::event_creation::{CreationResult, State};
    let mut result = CreationResult {
        id: record.id.clone(), state: State::NotSent, events: Vec::new(), message: String::new(),
    };
    let validation = async {
        record.validate()?;
        if record.state != State::Creating || record.account != api.account() {
            return Err("Calendar account or event creation approval changed".to_owned());
        }
        if record.draft.attendees.iter().any(|attendee| attendee.email.eq_ignore_ascii_case(api.account())) {
            return Err("Your own mailbox is the organizer and cannot be invited".to_owned());
        }
        api.creation_capability(record.draft.teams, !record.draft.attendees.is_empty()).await?;
        if let Some(parent) = &record.parent {
            let current = api.event(&parent.id).await?;
            if crate::scheduler::fingerprint(&current) != crate::scheduler::fingerprint(parent) {
                return Err("Meeting changed after the recommendation; no calendar write was submitted".into());
            }
            crate::event_creation::validate_travel_parent(&current)?;
            let parts = record.parts();
            let first = parts.first().ok_or("Travel time is unavailable")?.start.with_timezone(&Local).date_naive();
            let last = parts.last().ok_or("Travel time is unavailable")?.end.with_timezone(&Local).date_naive();
            let calendar = api.calendar(Range::new(first, last)?).await?;
            if !(0..=(last - first).num_days()).all(|offset| calendar.coverage.contains(&(first + chrono::Duration::days(offset)))) {
                return Err("Calendar coverage is incomplete; no write was submitted".into());
            }
            if calendar.events.iter().any(|event| event.id != parent.id
                && event.extra.get("isCancelled").and_then(Value::as_bool) != Some(true)
                && event.extra.get("showAs").and_then(Value::as_str) != Some("free")
                && parts.iter().any(|part| event.start < part.end && event.end > part.start)) {
                return Err("The proposed interval is no longer free; no calendar write was submitted".into());
            }
        }
        Ok::<(), String>(())
    }.await;
    if let Err(message) = validation {
        result.message = message;
        return result;
    }
    for part in record.parts() {
        let id = match api.create(&part).await {
            Ok(id) => id,
            Err(error) => {
                result.state = if result.events.is_empty() && !matches!(error, SubmissionError::Unknown) {
                    State::NotSent
                } else { State::Review };
                result.message = match error {
                    SubmissionError::Denied => POLICY_BLOCKED.into(),
                    SubmissionError::Rejected(status) => format!("Calendar provider rejected the write with HTTP {status}; nothing was changed by this request"),
                    SubmissionError::RejectedWithCode(status, code) => format!("Calendar provider rejected the write with HTTP {status} ({code}); nothing was changed by this request"),
                    SubmissionError::InvalidRequest => "Confirmed calendar request is invalid; no write was submitted".into(),
                    SubmissionError::Unknown => UNCERTAIN.into(),
                };
                if !result.events.is_empty() {
                    result.message = format!("{}\n{}", "Some events were created; remaining events were not completed. Inspect Outlook before creating anything again.", result.message);
                }
                if result.state == State::Review {
                    result.message = record.review_message(&result.message);
                }
                return result;
            }
        };
        let mut verified = None;
        for attempt in 0..4 {
            if let Ok(event) = api.created_event(&id).await
                && event.id == id && part.verified(&event) {
                verified = Some(event);
                break;
            }
            if attempt < 3 { tokio::time::sleep(Duration::from_millis(500)).await; }
        }
        let Some(mut event) = verified else {
            result.state = State::Review;
            result.message = record.review_message("Event creation could not be verified completely. Inspect Outlook; no write will be repeated automatically.");
            return result;
        };
        // Full invitation text is only needed for this read-back, not the calendar cache.
        event.extra.remove("body");
        event.extra.remove("transactionId");
        result.events.push(event);
    }
    result.state = State::Created;
    result.message = if record.draft.attendees.is_empty() {
        "All requested events were created and verified"
    } else {
        "All requested events were created and verified; Outlook sent the invitations"
    }.into();
    result
}

/// Whether the connected provider accepts attendees on new events, checked before any invitation
/// can be approved. Reads the create schema only; never writes.
pub async fn invitation_capability(connection: &Connection) -> Result<(), String> {
    Api::creation_capability(connection, false, true).await
}

/// Property names, types and read-only flags of the create schema's attendees, for the read-only
/// live probe. Schema metadata only; never calendar data.
pub async fn invitation_schema_shape(connection: &Connection) -> Result<Value, String> {
    let schema = discover_schema(connection, true).await?;
    let schema = schema.get("data").unwrap_or(&schema);
    let attendees = schema_property(schema, schema, "attendees", 0)
        .ok_or("Calendar create schema has no attendees")?;
    Ok(schema_shape(schema, attendees, 0))
}

/// A schema's property names, types, titles and read-only flags with local references resolved;
/// metadata only.
pub(super) fn schema_shape(root: &Value, node: &Value, depth: usize) -> Value {
    if depth > 6 {
        return Value::Null;
    }
    let node = node
        .get("$ref")
        .and_then(Value::as_str)
        .and_then(|reference| root.pointer(reference.strip_prefix('#')?))
        .unwrap_or(node);
    let mut out = serde_json::Map::new();
    for key in ["type", "readOnly", "title"] {
        if let Some(value) = node.get(key) {
            out.insert(key.into(), value.clone());
        }
    }
    if let Some(properties) = node.get("properties").and_then(Value::as_object) {
        out.insert("properties".into(), Value::Object(properties.iter().take(40)
            .map(|(name, value)| (name.clone(), schema_shape(root, value, depth + 1))).collect()));
    }
    if let Some(items) = node.get("items") {
        out.insert("items".into(), schema_shape(root, items, depth + 1));
    }
    for key in ["allOf", "anyOf", "oneOf"] {
        if let Some(nodes) = node.get(key).and_then(Value::as_array) {
            out.insert(key.into(), nodes.iter().take(8).map(|node| schema_shape(root, node, depth + 1)).collect());
        }
    }
    Value::Object(out)
}

/// Deletes held BLOCKERs of a proposal through the verified owned-appointment delete path
/// ([`execute`] with [`Change::Delete`]). Each one is read again first and must still be the
/// BLOCKER Tomlook created: the stored event ID, the transaction ID it was created with, the
/// `BLOCKER:` title prefix, you as organizer and nobody invited. Every deletion is submitted at
/// most once; uncertain outcomes are reported for review and never repeated.
pub async fn release_blockers(
    api: &impl Api,
    request: &crate::scheduling::ReleaseRequest,
) -> crate::scheduling::ReleaseResult {
    use crate::scheduling::{ReleaseOutcome, ReleaseResult};
    let mut outcomes = Vec::new();
    for blocker in &request.blockers {
        let Some(id) = blocker.event_id.clone() else { continue };
        let (state, message) = release_one(api, &request.account, blocker, &id).await;
        outcomes.push(ReleaseOutcome { event_id: id, state, message });
    }
    ReleaseResult { proposal: request.proposal.clone(), outcomes }
}

async fn release_one(
    api: &impl Api,
    account: &str,
    blocker: &crate::scheduling::Blocker,
    id: &str,
) -> (crate::scheduling::BlockerState, String) {
    use crate::scheduling::BlockerState;
    const NOT_OURS: &str = "This event is no longer the BLOCKER Tomlook created; nothing was deleted. Delete it in Outlook if needed.";
    if api.account() != account {
        return (BlockerState::Held, "Calendar account changed; nothing was deleted".into());
    }
    let current = match api.event(id).await {
        Ok(event) => event,
        Err(_) if api.removed(id).await == Ok(true) => {
            return (BlockerState::Released, "Already deleted in Outlook".into());
        }
        Err(error) => return (BlockerState::Held, format!("{error}; nothing was deleted")),
    };
    let tagged = match api.created_event(id).await {
        Ok(event) => event,
        Err(error) => return (BlockerState::Held, format!("{error}; nothing was deleted")),
    };
    if current.id != id
        || tagged.id != id
        || tagged.extra.get("transactionId").and_then(Value::as_str) != Some(blocker.transaction_id.as_str())
        || !crate::scheduling::is_blocker(&current)
        || current.extra.get("isOrganizer").and_then(Value::as_bool) != Some(true)
    {
        return (BlockerState::Held, NOT_OURS.into());
    }
    let mut recommendation = match crate::recommendations::Recommendation::from_manual(
        &current, account, Change::Delete, Local::now().fixed_offset(),
    ) {
        Ok(recommendation) => recommendation,
        Err(error) => return (BlockerState::Held, error),
    };
    recommendation.state = crate::recommendations::State::Dispatching;
    let operation = Operation { recommendation, event: current, change: Change::Delete };
    match execute(api, &operation).await {
        Outcome::Removed(_) => (BlockerState::Released, "BLOCKER deleted and verified".into()),
        Outcome::Stale(_) => (BlockerState::Held, "The BLOCKER changed before deletion; nothing was deleted".into()),
        Outcome::NotSent(message) => (BlockerState::Held, message),
        Outcome::Applied(_) | Outcome::Review(_) => (BlockerState::ReleaseReview, crate::scheduling::UNCERTAIN_RELEASE.into()),
    }
}

#[cfg(test)]
pub(crate) fn parse_event_for_tests(value: Value) -> Result<Event, String> {
    parse_event(value)
}

#[derive(Clone, Copy, Debug)]
pub enum SubmissionError {
    Denied,
    Rejected(u16),
    RejectedWithCode(u16, &'static str),
    InvalidRequest,
    Unknown,
}

pub async fn execute(api: &impl Api, operation: &Operation) -> Outcome {
    let Change::Respond { response: MeetingResponse::Accept, category: Some(category), .. } = &operation.change else {
        return execute_single(api, operation).await;
    };
    if operation.event.status.eq_ignore_ascii_case(MeetingResponse::Accept.status())
        || real_categories(&operation.event) == crate::recommendations::replacement_categories(&operation.event, Some(category))
    {
        return execute_single(api, operation).await;
    }
    if let Err(message) = operation.validate(api.account()) {
        return Outcome::NotSent(message);
    }
    if let Err(message) = api.capability(&operation.change).await {
        return Outcome::NotSent(message);
    }
    // Both steps derive from the same consumed approval. Verify the category before accepting.
    let mut categorized = operation.clone();
    categorized.change = Change::Category(category.clone());
    categorized.recommendation.manual_change = Some(categorized.change.clone());
    let current = match execute_single(api, &categorized).await {
        Outcome::Applied(current) => current,
        Outcome::Review(message) => return Outcome::Review(format!(
            "Category assignment could not be verified; meeting acceptance was not attempted.\n{message}")),
        outcome => return outcome,
    };
    let mut acceptance = operation.clone();
    acceptance.event = *current;
    acceptance.recommendation.fingerprint = crate::scheduler::fingerprint(&acceptance.event);
    match execute_single(api, &acceptance).await {
        outcome @ Outcome::Applied(_) => outcome,
        Outcome::NotSent(message) => Outcome::Review(format!(
            "The category was assigned, but meeting acceptance was not submitted. Inspect Outlook; this approval will not be replayed automatically.\n{message}")),
        Outcome::Review(message) => Outcome::Review(format!(
            "The category was assigned, but meeting acceptance could not be verified. Inspect Outlook; this approval will not be replayed automatically.\n{message}")),
        Outcome::Stale(_) | Outcome::Removed(_) => Outcome::Review(
            "The category was assigned, but the meeting changed before acceptance could be verified. Inspect Outlook; this approval will not be replayed automatically.".into()),
    }
}

async fn execute_single(api: &impl Api, operation: &Operation) -> Outcome {
    let check = async {
        operation.validate(api.account())?;
        api.capability(&operation.change).await?;
        let mut current = if matches!(&operation.change, Change::Text(edit) if edit.body.is_some()) {
            api.text_event(&operation.event.id).await?
        } else { api.event(&operation.event.id).await? };
        if current.id != operation.event.id {
            return Err("Calendar provider returned a different meeting; no write was submitted".into());
        }
        let body = current.extra.remove("body");
        Ok::<_, String>((current, body))
    }.await;
    let (current, body) = match check {
        Ok(current) => current,
        Err(message) => return Outcome::NotSent(message),
    };
    if crate::scheduler::fingerprint(&current) != operation.recommendation.fingerprint {
        return Outcome::Stale(Box::new(current));
    }
    if let Change::Text(edit) = &operation.change
        && let Some(edit) = &edit.body
        && !body.as_ref().is_some_and(|body| edit.matches_before(body)) {
        return Outcome::Stale(Box::new(current));
    }
    let check = async {
        if let Change::Category(category) = &operation.change
            && real_categories(&current) == [category.clone()]
        {
            return Err(
                "The meeting already has the proposed category; no write was submitted".into(),
            );
        }
        if matches!(operation.change, Change::ClearCategory) && real_categories(&current).is_empty()
        {
            return Err("The meeting already has no category; no write was submitted".into());
        }
        if let Change::Respond { response, .. } = operation.change
            && current.status.eq_ignore_ascii_case(response.status())
        {
            return Err("The meeting already has this response; no write was submitted".into());
        }
        if let Change::Buffer { start, end, .. } = &operation.change {
            let first = start.with_timezone(&Local).date_naive();
            let last = end.with_timezone(&Local).date_naive();
            let calendar = Api::calendar(api, Range::new(first, last)?).await?;
            if !(0..=(last - first).num_days()).all(|offset| {
                calendar
                    .coverage
                    .contains(&(first + chrono::Duration::days(offset)))
            }) {
                return Err("Calendar coverage is incomplete; no write was submitted".into());
            }
            if calendar.events.iter().any(|event| {
                !event.unconfirmed()
                    && event.start < *end
                    && event.end > *start
                    && event.extra.get("showAs").and_then(Value::as_str) != Some("free")
                    && event.extra.get("isCancelled").and_then(Value::as_bool) != Some(true)
            }) {
                return Err(
                    "The proposed interval is no longer free; no calendar write was submitted"
                        .into(),
                );
            }
            operation.validate(api.account())?;
        }
        Ok::<(), String>(())
    }
    .await;
    if let Err(message) = check {
        return Outcome::NotSent(message);
    }
    let id = match api.submit(operation).await {
        Ok(id) => id,
        Err(SubmissionError::Denied) => return Outcome::NotSent(POLICY_BLOCKED.into()),
        Err(SubmissionError::Rejected(status)) => {
            return Outcome::NotSent(format!(
                "Calendar provider rejected the write with HTTP {status}; nothing was changed by this request"
            ));
        }
        Err(SubmissionError::RejectedWithCode(status, code)) => {
            return Outcome::NotSent(format!(
                "Calendar provider rejected the write with HTTP {status} ({code}); nothing was changed by this request"
            ));
        }
        Err(SubmissionError::InvalidRequest) => {
            return Outcome::NotSent(
                "Confirmed calendar request is invalid; no write was submitted".into(),
            );
        }
        Err(SubmissionError::Unknown) => return Outcome::Review(UNCERTAIN.into()),
    };
    verify_readback(api, operation, &id).await
}

pub async fn verify_only(api: &impl Api, operation: &Operation) -> Outcome {
    if operation.validate(api.account()).is_err()
        || matches!(operation.change, Change::Buffer { .. })
    {
        return Outcome::Review(
            "Calendar approval no longer matches its account, meeting or proposal".into(),
        );
    }
    verify_readback(api, operation, &operation.event.id).await
}

async fn verify_readback(api: &impl Api, operation: &Operation, id: &str) -> Outcome {
    let may_remove = matches!(
        operation.change,
        Change::Delete
            | Change::Respond {
                response: MeetingResponse::Decline | MeetingResponse::Cancel,
                ..
            }
    );
    for attempt in 0..4 {
        let result = if matches!(&operation.change, Change::Text(edit) if edit.body.is_some()) {
            api.text_event(id).await
        } else { api.event(id).await };
        match result {
            Ok(mut event) if verified(&event, operation) => {
                event.extra.remove("body");
                return Outcome::Applied(Box::new(event));
            }
            Err(_) if may_remove && api.removed(id).await == Ok(true) => {
                return Outcome::Removed(id.to_owned());
            }
            _ => {}
        }
        if attempt < 3 {
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }
    Outcome::Review("Calendar write was returned but read-back did not verify the exact change. Inspect Outlook; the operation will not be replayed automatically.".into())
}

fn verified(event: &Event, operation: &Operation) -> bool {
    let mut original = operation.event.clone();
    // A changed recurring occurrence becomes an exception, without changing the series.
    if original.extra.get("type").and_then(Value::as_str) == Some("occurrence")
        && event.extra.get("type").and_then(Value::as_str) == Some("exception")
    {
        original.extra.insert("type".into(), json!("exception"));
    }
    match &operation.change {
        Change::Document(_) => false,
        Change::Text(edit) => {
            let mut actual = event.clone();
            let body = actual.extra.remove("body");
            let mut expected = original;
            if let Some(title) = &edit.title { expected.title = title.clone(); }
            event.id == operation.event.id
                && edit.body.as_ref().is_none_or(|edit| body.as_ref().is_some_and(|body| edit.matches_after(body)))
                && crate::scheduler::fingerprint(&actual) == crate::scheduler::fingerprint(&expected)
        }
        Change::Follow(enabled) => {
            let categories = crate::recommendations::follow_categories(&original, *enabled);
            let mut expected = original;
            expected.category = categories.join(", ");
            expected.extra.insert("categories".into(), json!(categories));
            if *enabled {
                expected.extra.insert("showAs".into(), json!("free"));
            }
            event.id == operation.event.id
                && crate::scheduler::fingerprint(event) == crate::scheduler::fingerprint(&expected)
        }
        Change::Category(_) | Change::ClearCategory => {
            let categories = match &operation.change {
                Change::Category(category) => crate::recommendations::replacement_categories(&original, Some(category)),
                _ => crate::recommendations::replacement_categories(&original, None),
            };
            let mut expected = original;
            expected.category = categories.join(", ");
            expected
                .extra
                .insert("categories".into(), json!(categories));
            event.id == operation.event.id
                && real_categories(event) == categories
                && crate::scheduler::fingerprint(event) == crate::scheduler::fingerprint(&expected)
        }
        Change::Respond { response, category, .. } => {
            let mut expected = original;
            if let Some(category) = category {
                let categories = crate::recommendations::replacement_categories(&expected, Some(category));
                expected.category = categories.join(", ");
                expected.extra.insert("categories".into(), json!(categories));
            }
            expected.status = event.status.clone();
            if let Some(show_as) = event.extra.get("showAs") {
                expected.extra.insert("showAs".into(), show_as.clone());
            }
            let response_matches = if *response == MeetingResponse::Cancel {
                expected.extra.insert("isCancelled".into(), json!(true));
                event.extra.get("isCancelled") == Some(&json!(true))
            } else {
                event.status.eq_ignore_ascii_case(response.status())
            };
            response_matches
                && crate::scheduler::fingerprint(event) == crate::scheduler::fingerprint(&expected)
        }
        Change::Delete => false,
        Change::Reschedule { start, end } => {
            if event.id != operation.event.id || event.start != *start || event.end != *end {
                return false;
            }
            let mut expected = original;
            // Keep the provider's representation of the verified instants for the comparison.
            expected.start = event.start;
            expected.end = event.end;
            crate::scheduler::fingerprint(event) == crate::scheduler::fingerprint(&expected)
        }
        Change::Buffer {
            title,
            start,
            end,
            category,
        } => {
            event.title == *title
                && event.start == *start
                && event.end == *end
                && event.attendees.is_empty()
                && !event.is_all_day
                && event.extra.get("showAs").and_then(Value::as_str) == Some("busy")
                && event.extra.get("isCancelled").and_then(Value::as_bool) != Some(true)
                && operation.event.extra.get("sensitivity").is_none_or(|sensitivity|
                    event.extra.get("sensitivity") == Some(sensitivity))
                && real_categories(event) == category.iter().cloned().collect::<Vec<_>>()
        }
    }
}

fn event_path(id: &str) -> Result<String, String> {
    super::event_path(id)
}

fn graph_utc(time: &chrono::DateTime<chrono::FixedOffset>) -> Value {
    json!({"dateTime":time.with_timezone(&Utc).format("%Y-%m-%dT%H:%M:%S%.f").to_string(),"timeZone":"UTC"})
}

fn request(
    operation: &Operation,
    action_body_is_string: bool,
) -> Result<CallToolRequestParams, String> {
    let (name, arguments) = match &operation.change {
        Change::Document(_) => return Err("Local document edits never use the calendar provider".into()),
        Change::Text(edit) => {
            let mut body = json!({});
            if let Some(title) = &edit.title { body["subject"] = json!(title); }
            if let Some(edit) = &edit.body {
                body["body"] = json!({"contentType":edit.content_type,"content":edit.after()});
            }
            ("update_entity", json!({"entityUrl":event_path(&operation.event.id)?, "jsonBody":body.to_string()}))
        }
        Change::Follow(enabled) => {
            let mut body = json!({"categories": crate::recommendations::follow_categories(&operation.event, *enabled)});
            if *enabled {
                body["showAs"] = json!("free");
            }
            ("update_entity", json!({"entityUrl":event_path(&operation.event.id)?, "jsonBody":body.to_string()}))
        }
        Change::Category(category) => {
            if category.trim().is_empty()
                || category.len() > 256
                || category.chars().any(char::is_control)
            {
                return Err("Invalid confirmed calendar category".into());
            }
            (
                "update_entity",
                json!({"entityUrl":event_path(&operation.event.id)?,
                "jsonBody":json!({"categories":crate::recommendations::replacement_categories(&operation.event, Some(category))}).to_string()}),
            )
        }
        Change::ClearCategory => (
            "update_entity",
            json!({"entityUrl":event_path(&operation.event.id)?, "jsonBody":json!({"categories":crate::recommendations::replacement_categories(&operation.event, None)}).to_string()}),
        ),
        Change::Reschedule { start, end } => {
            let body = json!({"start":graph_utc(start),"end":graph_utc(end)});
            ("update_entity", json!({"entityUrl":event_path(&operation.event.id)?, "jsonBody":body.to_string()}))
        }
        Change::Delete => (
            "delete_entity",
            json!({"entityUrl":event_path(&operation.event.id)?}),
        ),
        Change::Respond {
            response,
            comment,
            send_response,
            ..
        } => {
            let body = if *response == MeetingResponse::Cancel {
                json!({"comment":comment})
            } else {
                let mut body = json!({"sendResponse":send_response});
                if !comment.is_empty() {
                    body["comment"] = json!(comment);
                }
                body
            };
            let body = if action_body_is_string {
                Value::String(body.to_string())
            } else {
                body
            };
            (
                "do_action",
                json!({"actionUrl":format!("{}/{}", event_path(&operation.event.id)?, response.action()),
                "jsonBody":body}),
            )
        }
        Change::Buffer {
            title,
            start,
            end,
            category,
        } => {
            let mut body = json!({
                "subject":title,"start":graph_utc(start),"end":graph_utc(end),"showAs":"busy",
                "isReminderOn":false,"categories":category.iter().cloned().collect::<Vec<_>>(),
                "transactionId":operation.recommendation.id,
            });
            if let Some(sensitivity) = operation.event.extra.get("sensitivity") {
                body["sensitivity"] = sensitivity.clone();
            }
            (
                "create_entity",
                json!({"parentUrl":"/me/events","jsonBody":body.to_string()}),
            )
        }
    };
    let arguments = arguments
        .as_object()
        .cloned()
        .ok_or("Invalid calendar mutation arguments")?;
    Ok(CallToolRequestParams::new(name).with_arguments(arguments))
}

#[async_trait]
impl Api for Connection {
    fn account(&self) -> &str {
        &self.account
    }

    async fn schema(&self, create: bool) -> Result<(), String> {
        let schema = discover_schema(self, create).await?;
        let schema = schema.get("data").unwrap_or(&schema);
        if !compatible_schema(schema, create) {
            return Err(
                "Calendar provider did not return a compatible JSON schema; no write was submitted"
                    .into(),
            );
        }
        Ok(())
    }

    async fn creation_capability(&self, teams: bool, invitations: bool) -> Result<(), String> {
        if !self.is_active() {
            return Err("WorkIQ is disconnected; sign in again".into());
        }
        let schema = discover_schema(self, true).await?;
        let schema = schema.get("data").unwrap_or(&schema);
        if !compatible_creation_schema(schema) {
            return Err("Calendar provider has no compatible event creation schema; nothing was submitted".into());
        }
        if invitations && !compatible_invitation_schema(schema) {
            return Err(INVITATIONS_UNSUPPORTED.into());
        }
        if teams {
            let calendar = self.fetch_in("/me/calendar?$select=allowedOnlineMeetingProviders", &self.admission.calendar).await?;
            if !calendar["allowedOnlineMeetingProviders"].as_array().is_some_and(|providers| providers.iter().any(|provider| provider == "teamsForBusiness")) {
                return Err("This calendar does not support Teams meetings; turn off Teams or ask your administrator".into());
            }
        }
        Ok(())
    }
    async fn create(&self, part: &crate::event_creation::Part) -> Result<String, SubmissionError> {
        if !self.is_active() { return Err(SubmissionError::InvalidRequest); }
        let arguments = json!({"parentUrl":"/me/events","jsonBody":part.body().to_string()});
        let request = CallToolRequestParams::new("create_entity").with_arguments(
            arguments.as_object().cloned().ok_or(SubmissionError::InvalidRequest)?);
        let result = tokio::time::timeout(Duration::from_secs(60), self.peer.call_tool(request))
            .await.map_err(|_| SubmissionError::Unknown)?.map_err(|_| SubmissionError::Unknown)?;
        created_id(&result)
    }
    async fn created_event(&self, id: &str) -> Result<Event, String> {
        parse_event(self.fetch_in(
            &format!("{}?$select={EVENT_FIELDS},transactionId,body", event_path(id)?),
            &self.admission.calendar).await?)
    }
    async fn event(&self, id: &str) -> Result<Event, String> {
        parse_event(
            self.fetch_in(
                &format!("{}?$select={EVENT_FIELDS}", event_path(id)?),
                &self.admission.calendar,
            )
            .await?,
        )
    }
    async fn text_event(&self, id: &str) -> Result<Event, String> {
        parse_event(self.fetch_in(&format!("{}?$select={EVENT_FIELDS},body", event_path(id)?),
            &self.admission.calendar).await?)
    }
    async fn capability(&self, change: &Change) -> Result<(), String> {
        match change {
            Change::Text(edit) => {
                let schema = discover_schema(self, false).await?;
                let schema = schema.get("data").unwrap_or(&schema);
                let writable = |name| schema_property(schema, schema, name, 0)
                    .is_none_or(|property| property.get("readOnly") != Some(&Value::Bool(true)));
                if !compatible_schema(schema, false) || (edit.title.is_some() && !writable("subject"))
                    || (edit.body.is_some() && !writable("body")) {
                    return Err("Calendar provider has no compatible writable event text schema; nothing was submitted".into());
                }
                Ok(())
            }
            Change::Category(_) | Change::ClearCategory => Api::schema(self, false).await,
            Change::Reschedule { .. } => {
                let schema = discover_schema(self, false).await?;
                let schema = schema.get("data").unwrap_or(&schema);
                let writable = |name| schema_property(schema, schema, name, 0)
                    .is_none_or(|property| property.get("readOnly") != Some(&Value::Bool(true)));
                if !compatible_schema(schema, false) || !writable("start") || !writable("end") {
                    return Err("Calendar provider has no compatible writable event time schema; nothing was submitted".into());
                }
                Ok(())
            }
            Change::Follow(_) => {
                let schema = discover_schema(self, false).await?;
                let schema = schema.get("data").unwrap_or(&schema);
                if !compatible_schema(schema, false)
                    || !schema_property(schema, schema, "showAs", 0).is_some_and(|property| property.get("readOnly") != Some(&Value::Bool(true))) {
                    return Err("Calendar provider has no writable availability schema for Follow; nothing was submitted".into());
                }
                Ok(())
            }
            Change::Buffer { .. } => Api::schema(self, true).await,
            Change::Delete if self.calendar_write_tools.contains("delete_entity") => Ok(()),
            // get_schema describes entity fetch/create/update, not POST actions.
            // Responses use fixed native Graph contracts and the validated do_action tool.
            Change::Respond { .. } if self.calendar_write_tools.contains("do_action") => Ok(()),
            _ => Err("Calendar provider has no verified meeting action capability".into()),
        }
    }
    async fn removed(&self, id: &str) -> Result<bool, String> {
        let _permit = super::ReadSlots::acquire(&self.admission.calendar).await?;
        if !self.is_active() {
            return Err("WorkIQ is disconnected; sign in again".into());
        }
        let request = super::fetch_request(&event_path(id)?)?;
        let result = tokio::time::timeout(Duration::from_secs(30), self.peer.call_tool(request))
            .await
            .map_err(|_| "Calendar removal read-back timed out")?
            .map_err(|_| "Calendar removal read-back failed")?;
        removal_result(&result)
    }
    async fn calendar(&self, range: Range) -> Result<Calendar, String> {
        Connection::calendar(self, range).await
    }
    async fn submit(&self, operation: &Operation) -> Result<String, SubmissionError> {
        let request = request(operation, self.calendar_action_body_is_string)
            .map_err(|_| SubmissionError::InvalidRequest)?;
        let result = tokio::time::timeout(Duration::from_secs(60), self.peer.call_tool(request))
            .await
            .map_err(|_| SubmissionError::Unknown)?
            .map_err(|_| SubmissionError::Unknown)?;
        submission_result(&result, operation)
    }
}

fn compatible_creation_schema(schema: &Value) -> bool {
    compatible_schema(schema, true)
        && ["body", "sensitivity", "isOnlineMeeting", "onlineMeetingProvider", "attendees"]
            .iter().all(|name| {
                // Like subject/categories, sensitivity is inherited from outlookItem
                // and is omitted by WorkIQ's flattened microsoft.graph.event schema.
                schema_property(schema, schema, name, 0).map_or(*name == "sensitivity", |property| {
                    property["readOnly"] != true
                })
            })
}

/// Writable attendees. WorkIQ's flattened schema lists only an attendee's own properties
/// (`status`, `proposedNewTime`) and omits the inherited `emailAddress` and `type`, like the
/// event's inherited subject and categories; those are rejected only when described read-only.
fn compatible_invitation_schema(schema: &Value) -> bool {
    let Some(attendees) = schema_property(schema, schema, "attendees", 0) else {
        return false;
    };
    if attendees.get("readOnly") == Some(&Value::Bool(true)) {
        return false;
    }
    let mut items = attendees.get("items");
    if items.is_none() {
        items = attendees
            .get("anyOf")
            .and_then(Value::as_array)
            .and_then(|nodes| nodes.iter().find_map(|node| node.get("items")));
    }
    items.is_none_or(|items| {
        ["emailAddress", "type"].iter().all(|name| {
            schema_property(schema, items, name, 0)
                .is_none_or(|property| property.get("readOnly") != Some(&Value::Bool(true)))
        })
    })
}

fn created_id(result: &rmcp::model::CallToolResult) -> Result<String, SubmissionError> {
    let payload = hosted::read_json_payload(result).map_err(|_| SubmissionError::Unknown)?;
    match payload["statusCode"].as_u64() {
        Some(401 | 403) => Err(SubmissionError::Denied),
        Some(status @ (400 | 404 | 409 | 412 | 422 | 429)) => Err(provider_error_code(&payload)
            .map_or(SubmissionError::Rejected(status as u16), |code| SubmissionError::RejectedWithCode(status as u16, code))),
        Some(200 | 201) if result.is_error != Some(true) => payload["data"]["id"].as_str()
            .filter(|id| event_path(id).is_ok()).map(str::to_owned).ok_or(SubmissionError::Unknown),
        _ => Err(SubmissionError::Unknown),
    }
}

fn removal_result(result: &rmcp::model::CallToolResult) -> Result<bool, String> {
    let payload = hosted::read_json_payload(result)?;
    let rows = payload
        .get("results")
        .and_then(Value::as_array)
        .filter(|rows| rows.len() == 1)
        .ok_or("Calendar removal read-back has no unambiguous HTTP status")?;
    match rows[0]["statusCode"].as_u64() {
        Some(404) => Ok(true),
        Some(200) if result.is_error != Some(true) => Ok(false),
        _ => Err("Calendar removal read-back was denied or failed".into()),
    }
}

async fn discover_schema(connection: &Connection, create: bool) -> Result<Value, String> {
    let operation = if create {
        "create_entity"
    } else {
        "update_entity"
    };
    if !connection.calendar_write_tools.contains(operation)
        || !connection.calendar_write_tools.contains("get_schema")
    {
        return Err(
            "WorkIQ has no compatible calendar write tool; read-only research remains available"
                .into(),
        );
    }
    let request = CallToolRequestParams::new("get_schema").with_arguments(
        json!({
            "path": if create { "/me/events" } else { "/me/events/{event-id}" },
            "operationType":if create { "create" } else { "update" }, "format":"jsonschema"
        })
        .as_object()
        .cloned()
        .ok_or("Invalid calendar schema request")?,
    );
    let result = tokio::time::timeout(Duration::from_secs(30), connection.peer.call_tool(request))
        .await
        .map_err(|_| "Calendar schema discovery timed out")?
        .map_err(|_| "Calendar schema discovery failed; no write was submitted")?;
    hosted::read_json(&result)
}

pub(super) fn schema_property<'a>(
    root: &'a Value,
    node: &'a Value,
    name: &str,
    depth: usize,
) -> Option<&'a Value> {
    if depth > 8 {
        return None;
    }
    if let Some(reference) = node.get("$ref").and_then(Value::as_str) {
        return schema_property(
            root,
            root.pointer(reference.strip_prefix('#')?)?,
            name,
            depth + 1,
        );
    }
    node.get("properties")
        .and_then(|properties| properties.get(name))
        .or_else(|| {
            node.get("allOf")
                .and_then(Value::as_array)?
                .iter()
                .find_map(|node| schema_property(root, node, name, depth + 1))
        })
}

fn compatible_schema(schema: &Value, create: bool) -> bool {
    let event = schema["type"] == "object"
        && schema["title"] == "microsoft.graph.event"
        && ["start", "end", "showAs", "isAllDay"]
            .iter()
            .all(|name| schema_property(schema, schema, name, 0).is_some());
    let array = |node: &Value| {
        node.get("type").is_some_and(|kind| {
            kind == "array"
                || kind
                    .as_array()
                    .is_some_and(|types| types.iter().any(|kind| kind == "array"))
        })
    };
    // WorkIQ's event schema omits inherited outlookItem categories and subject.
    let categories = schema_property(schema, schema, "categories", 0).map_or(event, |categories| {
        categories.get("readOnly") != Some(&Value::Bool(true))
            && (array(categories)
                || categories
                    .get("anyOf")
                    .and_then(Value::as_array)
                    .is_some_and(|nodes| nodes.iter().any(array)))
    });
    categories
        && (!create
            || [
                "subject",
                "start",
                "end",
                "showAs",
                "transactionId",
                "isReminderOn",
            ]
            .iter()
            .all(|name| {
                schema_property(schema, schema, name, 0)
                    .map_or(event && *name == "subject", |property| {
                        property.get("readOnly") != Some(&Value::Bool(true))
                    })
            }))
}

fn submission_result(
    result: &rmcp::model::CallToolResult,
    operation: &Operation,
) -> Result<String, SubmissionError> {
    let payload = hosted::read_json_payload(result).map_err(|_| SubmissionError::Unknown)?;
    match payload["statusCode"].as_u64() {
        Some(401 | 403) => Err(SubmissionError::Denied),
        Some(status @ (400 | 404 | 409 | 412 | 422 | 429)) => Err(provider_error_code(&payload)
            .map_or(SubmissionError::Rejected(status as u16), |code| {
                SubmissionError::RejectedWithCode(status as u16, code)
            })),
        Some(200 | 201) if result.is_error != Some(true) => payload["data"]["id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .ok_or(SubmissionError::Unknown),
        Some(204)
            if result.is_error != Some(true)
                && matches!(
                    operation.change,
                    Change::Category(_) | Change::ClearCategory | Change::Follow(_) | Change::Delete
                ) =>
        {
            Ok(operation.event.id.clone())
        }
        Some(202 | 204)
            if result.is_error != Some(true)
                && matches!(operation.change, Change::Respond { .. }) =>
        {
            Ok(operation.event.id.clone())
        }
        _ => Err(SubmissionError::Unknown),
    }
}

pub(super) fn provider_error_code(payload: &Value) -> Option<&'static str> {
    // Persist known error identifiers, never arbitrary provider text or calendar data.
    const CODES: &[&str] = &[
        "BadRequest",
        "Request_BadRequest",
        "RequestBodyRead",
        "InvalidRequest",
        "ErrorInvalidRequest",
        "ErrorInvalidOperation",
        "ErrorInvalidIdMalformed",
        "ErrorItemNotFound",
        "ErrorAccessDenied",
        "Authorization_RequestDenied",
        "ErrorInvalidParameter",
        "ErrorInvalidProperty",
        "ErrorInvalidRecipients",
        "ErrorInvalidUser",
        "ErrorCalendarOccurrenceIsDeletedFromRecurrence",
        "ErrorCalendarCannotMoveOrCopyOccurrence",
        "ErrorOccurrenceCrossingBoundary",
        "ErrorIrresolvableConflict",
        "ErrorCannotDeleteObject",
        "TooManyRequests",
    ];
    fn read(node: &Value, depth: usize) -> Option<&'static str> {
        if depth > 3 {
            return None;
        }
        if let Some(code) = node.get("code").and_then(Value::as_str)
            && let Some(known) = CODES.iter().copied().find(|known| *known == code)
        {
            return Some(known);
        }
        if let Some(text) = node.as_str().filter(|text| text.len() <= 16_384) {
            let decoded: Value = serde_json::from_str(text).ok()?;
            return read(&decoded, depth + 1);
        }
        ["error", "data", "body"]
            .into_iter()
            .find_map(|key| node.get(key).and_then(|node| read(node, depth + 1)))
    }
    read(payload, 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };

    struct CreationFake {
        bodies: Mutex<Vec<Value>>,
        writes: AtomicUsize,
        reject: Option<usize>,
        unknown: bool,
        unsupported: bool,
        invitations_unsupported: bool,
        wrong_readback: bool,
        readback: Option<fn(&mut Value)>,
        parent: Option<Event>,
        busy: bool,
        incomplete: bool,
    }

    #[async_trait]
    impl Api for CreationFake {
        fn account(&self) -> &str { "owner" }
        async fn schema(&self, _: bool) -> Result<(), String> { Ok(()) }
        async fn event(&self, id: &str) -> Result<Event, String> {
            if let Some(parent) = &self.parent && parent.id == id { return Ok(parent.clone()); }
            let index = id.strip_prefix("created-").unwrap().parse::<usize>().unwrap();
            let mut body = self.bodies.lock().unwrap()[index].clone();
            body["id"] = json!(id);
            body["isOrganizer"] = json!(true);
            if body["isOnlineMeeting"] == true {
                body["onlineMeeting"] = json!({"joinUrl":"https://teams.microsoft.com/l/meetup-join/example"});
            }
            if self.wrong_readback { body["sensitivity"] = json!("normal"); }
            if let Some(change) = self.readback { change(&mut body); }
            parse_event(body)
        }
        async fn calendar(&self, range: Range) -> Result<Calendar, String> {
            let parent = self.parent.as_ref().expect("New appointments do not need a calendar read");
            let mut events = vec![parent.clone()];
            if self.busy {
                let mut blocker = parent.clone();
                blocker.id = "already-existing-travel".into();
                blocker.end = parent.start;
                blocker.start = parent.start - chrono::Duration::minutes(30);
                blocker.extra.insert("showAs".into(), json!("busy"));
                events.push(blocker);
            }
            let coverage = if self.incomplete { Default::default() } else {
                (0..=(range.last - range.first).num_days()).map(|offset| range.first + chrono::Duration::days(offset)).collect()
            };
            Calendar::build(events, coverage, Vec::new())
        }
        async fn submit(&self, _: &Operation) -> Result<String, SubmissionError> { panic!("Creation must use its exact approval") }
        async fn creation_capability(&self, _: bool, invitations: bool) -> Result<(), String> {
            if self.unsupported { Err("Unsupported calendar".into()) }
            else if invitations && self.invitations_unsupported { Err(INVITATIONS_UNSUPPORTED.into()) }
            else { Ok(()) }
        }
        async fn create(&self, part: &crate::event_creation::Part) -> Result<String, SubmissionError> {
            let index = self.writes.fetch_add(1, Ordering::Relaxed);
            if self.reject == Some(index) {
                return Err(if self.unknown { SubmissionError::Unknown } else { SubmissionError::Denied });
            }
            self.bodies.lock().unwrap().push(part.body());
            Ok(format!("created-{index}"))
        }
    }

    fn creation_fake() -> CreationFake {
        CreationFake { bodies: Mutex::new(Vec::new()), writes: AtomicUsize::new(0),
            reject: None, unknown: false, unsupported: false, invitations_unsupported: false,
            wrong_readback: false, readback: None, parent: None, busy: false, incomplete: false }
    }

    #[tokio::test]
    async fn invitations_are_sent_once_with_the_main_event_and_read_back_exactly() {
        use crate::event_creation::{INVITATIONS_MAY_BE_SENT, Record, State, tests::invited};
        let record = Record::new("owner".into(), invited()).unwrap();
        let fake = creation_fake();
        let result = create_events(&fake, &record).await;
        assert_eq!(result.state, State::Created, "{}", result.message);
        assert_eq!(fake.writes.load(Ordering::Relaxed), 3);
        let bodies = fake.bodies.lock().unwrap().clone();
        assert_eq!(bodies[0]["attendees"].as_array().unwrap().len(), 2);
        assert_eq!(bodies[0]["attendees"][1]["type"], "optional");
        assert!(bodies[1..].iter().all(|body| body["attendees"] == json!([])), "Reserves invite nobody");
        for change in [
            (|body: &mut Value| { body["attendees"].as_array_mut().unwrap().pop(); }) as fn(&mut Value),
            |body: &mut Value| { body["attendees"].as_array_mut().unwrap().push(
                json!({"emailAddress":{"address":"eve@example.com"},"type":"required"})); },
            |body: &mut Value| { body["attendees"][0]["type"] = json!("optional"); },
        ] {
            let mut fake = creation_fake();
            fake.readback = Some(change);
            let result = create_events(&fake, &record).await;
            assert_eq!(result.state, State::Review);
            assert_eq!(fake.writes.load(Ordering::Relaxed), 1, "Never replay or continue after an unverified invitation");
            assert!(result.message.ends_with(INVITATIONS_MAY_BE_SENT), "{}", result.message);
        }
        let mut fake = creation_fake();
        fake.reject = Some(0);
        fake.unknown = true;
        let result = create_events(&fake, &record).await;
        assert_eq!(result.state, State::Review);
        assert!(result.message.contains(UNCERTAIN) && result.message.ends_with(INVITATIONS_MAY_BE_SENT));
        let mut fake = creation_fake();
        fake.reject = Some(0);
        let result = create_events(&fake, &record).await;
        assert_eq!(result.state, State::NotSent);
        assert!(!result.message.contains(INVITATIONS_MAY_BE_SENT), "A definitive rejection sent nothing");
        let mut fake = creation_fake();
        fake.invitations_unsupported = true;
        let result = create_events(&fake, &record).await;
        assert_eq!(result.state, State::NotSent);
        assert_eq!(result.message, INVITATIONS_UNSUPPORTED);
        assert_eq!(fake.writes.load(Ordering::Relaxed), 0);
        let plain = Record::new("owner".into(), crate::event_creation::tests::draft()).unwrap();
        assert_eq!(create_events(&fake, &plain).await.state, State::Created, "Appointments without attendees stay available");
        let mut own = invited();
        own.attendees[0].email = "owner@example.com".into();
        let record = Record::new("owner@example.com".into(), own).unwrap();
        struct Owner(CreationFake);
        #[async_trait]
        impl Api for Owner {
            fn account(&self) -> &str { "owner@example.com" }
            async fn schema(&self, _: bool) -> Result<(), String> { Ok(()) }
            async fn event(&self, id: &str) -> Result<Event, String> { self.0.event(id).await }
            async fn calendar(&self, range: Range) -> Result<Calendar, String> { self.0.calendar(range).await }
            async fn submit(&self, operation: &Operation) -> Result<String, SubmissionError> { self.0.submit(operation).await }
            async fn creation_capability(&self, teams: bool, invitations: bool) -> Result<(), String> { self.0.creation_capability(teams, invitations).await }
            async fn create(&self, part: &crate::event_creation::Part) -> Result<String, SubmissionError> { self.0.create(part).await }
        }
        let owner = Owner(creation_fake());
        assert_eq!(create_events(&owner, &record).await.state, State::NotSent);
        assert_eq!(owner.0.writes.load(Ordering::Relaxed), 0, "Never invite your own mailbox");
    }

    #[test]
    fn invitation_schema_accepts_workiq_flattened_attendees_but_not_read_only_ones() {
        let base = json!({"title":"microsoft.graph.event","type":"object","properties":{
            "start":{},"end":{},"showAs":{},"isAllDay":{},"transactionId":{},"isReminderOn":{},
            "body":{},"isOnlineMeeting":{},"onlineMeetingProvider":{},
            "attendees":{"type":"array","items":{"$ref":"#/$defs/attendee"}}
        }, "$defs":{"attendee":{"type":"object","properties":{"emailAddress":{},"type":{}}}}});
        assert!(compatible_invitation_schema(&base));
        // The live WorkIQ shape lists only the attendee's own properties.
        let mut live = base.clone();
        live["properties"]["attendees"] = json!({"type":"array","items":{"type":"object","properties":{
            "@odata.type":{"type":"string"},"proposedNewTime":{"anyOf":[{"type":"object"},{"type":["object","null"]}]},
            "status":{"anyOf":[{"type":"object"},{"type":["object","null"]}]}}}});
        assert!(compatible_invitation_schema(&live), "Inherited address and type are omitted, not forbidden");
        let mut schema = base.clone();
        schema["properties"]["attendees"] = json!({"type":"array"});
        assert!(compatible_invitation_schema(&schema), "An undescribed item shape is accepted");
        schema["properties"]["attendees"]["readOnly"] = json!(true);
        assert!(!compatible_invitation_schema(&schema));
        let mut schema = base.clone();
        schema["$defs"]["attendee"]["properties"]["type"] = json!({"readOnly":true});
        assert!(!compatible_invitation_schema(&schema));
        let mut schema = base;
        schema["properties"].as_object_mut().unwrap().remove("attendees");
        assert!(!compatible_invitation_schema(&schema));
    }

    #[tokio::test]
    async fn existing_meeting_creates_only_two_private_travel_blocks_without_copying_or_updating_parent() {
        use crate::event_creation::{Record, State, tests::parent};
        for organizer in [true, false] {
            let mut parent = parent();
            parent.extra.insert("isOrganizer".into(), json!(organizer));
            parent.status = if organizer { "organizer" } else { "accepted" }.into();
            let record = Record::travel("owner".into(), parent, 45, crate::i18n::Language::En).unwrap();
            let mut fake = creation_fake();
            fake.parent = record.parent.clone();
            let result = create_events(&fake, &record).await;
            assert_eq!(result.state, State::Created);
            assert_eq!(result.events.len(), 2);
            assert_eq!(fake.writes.load(Ordering::Relaxed), 2);
            let bodies = fake.bodies.lock().unwrap();
            assert!(bodies.iter().all(|body| body["subject"] != record.draft.title
                && body["sensitivity"] == "private" && body["isOnlineMeeting"] == false && body["attendees"] == json!([])));
        }
    }

    #[tokio::test]
    async fn existing_meeting_travel_rejects_changed_parent_missing_coverage_and_existing_buffers() {
        use crate::event_creation::{Record, State, tests::parent};
        let record = Record::travel("owner".into(), parent(), 30, crate::i18n::Language::En).unwrap();
        for case in 0..3 {
            let mut fake = creation_fake();
            fake.parent = record.parent.clone();
            match case {
                0 => fake.parent.as_mut().unwrap().title = "Changed after approval".into(),
                1 => fake.incomplete = true,
                _ => fake.busy = true,
            }
            let result = create_events(&fake, &record).await;
            assert_eq!(result.state, State::NotSent);
            assert_eq!(fake.writes.load(Ordering::Relaxed), 0);
        }
        let mut fake = creation_fake();
        fake.parent = record.parent.clone();
        fake.reject = Some(1);
        let result = create_events(&fake, &record).await;
        assert_eq!(result.state, State::Review);
        assert_eq!(result.events.len(), 1);
        assert_eq!(fake.writes.load(Ordering::Relaxed), 2);
    }

    #[tokio::test]
    async fn creation_verifies_all_three_events_and_stops_at_rejected_or_uncertain_parts() {
        use crate::event_creation::{Record, State, tests::draft};
        let record = Record::new("owner".into(), draft()).unwrap();
        let fake = creation_fake();
        let result = create_events(&fake, &record).await;
        assert_eq!(result.state, State::Created);
        assert_eq!(result.events.len(), 3);
        assert_eq!(fake.writes.load(Ordering::Relaxed), 3);
        assert!(result.events.iter().all(|event| !event.extra.contains_key("body")));
        for (index, unknown, state, verified) in [
            (0, false, State::NotSent, 0), (0, true, State::Review, 0),
            (1, false, State::Review, 1), (2, false, State::Review, 2),
        ] {
            let mut fake = creation_fake();
            fake.reject = Some(index);
            fake.unknown = unknown;
            let result = create_events(&fake, &record).await;
            assert_eq!(result.state, state);
            assert_eq!(result.events.len(), verified);
            assert_eq!(fake.writes.load(Ordering::Relaxed), index + 1, "Never retry a write");
            assert!(!result.message.is_empty());
        }
    }

    #[tokio::test]
    async fn creation_requires_exact_account_supported_schema_and_private_readback() {
        use crate::event_creation::{Record, State, tests::draft};
        let mut record = Record::new("other".into(), draft()).unwrap();
        let fake = creation_fake();
        assert_eq!(create_events(&fake, &record).await.state, State::NotSent);
        assert_eq!(fake.writes.load(Ordering::Relaxed), 0);
        record = Record::new("owner".into(), draft()).unwrap();
        let mut fake = creation_fake();
        fake.unsupported = true;
        assert_eq!(create_events(&fake, &record).await.state, State::NotSent);
        assert_eq!(fake.writes.load(Ordering::Relaxed), 0);
        fake.unsupported = false;
        fake.wrong_readback = true;
        assert_eq!(create_events(&fake, &record).await.state, State::Review);
        assert_eq!(fake.writes.load(Ordering::Relaxed), 1, "No buffers after unverified private event");
    }

    #[test]
    fn creation_schema_accepts_known_inherited_sensitivity_but_not_read_only_or_missing_teams() {
        let mut schema = json!({"title":"microsoft.graph.event","type":"object","properties":{
            "start":{},"end":{},"showAs":{},"isAllDay":{},"transactionId":{},"isReminderOn":{},
            "body":{},"attendees":{},"isOnlineMeeting":{},"onlineMeetingProvider":{}
        }});
        assert!(compatible_creation_schema(&schema));
        schema["properties"]["sensitivity"] = json!({"readOnly":true});
        assert!(!compatible_creation_schema(&schema));
        schema["properties"]["sensitivity"] = json!({"type":"string"});
        schema["properties"].as_object_mut().unwrap().remove("onlineMeetingProvider");
        assert!(!compatible_creation_schema(&schema));
    }

    #[tokio::test]
    #[ignore = "Requires an explicit saved approval fingerprint and app-owned WorkIQ sign-in; performs reads only"]
    async fn live_approved_category_readback_only() {
        let root =
            std::path::PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap()).join("Tomlook");
        let store = crate::storage::Store::open(&root).unwrap();
        let fingerprint = std::env::var("TOMLOOK_APPROVAL_READBACK_FINGERPRINT")
            .expect("Select the exact saved category approval explicitly");
        let records = store
            .recommendations()
            .unwrap()
            .into_values()
            .filter(|record| record.fingerprint == fingerprint)
            .collect::<Vec<_>>();
        assert_eq!(records.len(), 1, "Select exactly one saved approval");
        let record = &records[0];
        let operation = store.calendar_approval(&record.id).unwrap();
        operation.validate(&record.account).unwrap();
        let categories = match &operation.change {
            Change::Category(category) => vec![category.clone()],
            Change::ClearCategory => Vec::new(),
            _ => panic!("Select a saved category approval"),
        };
        let original = &operation.event;
        let preferences = store.preferences().unwrap();
        let connection = Connection::connect_saved(&root, &preferences.work_email, false, |_| {})
            .await
            .unwrap();
        let current = Api::event(&connection, &original.id).await;
        let report = match current {
            Ok(current) => {
                let mut expected = original.clone();
                expected.category = categories.join(", ");
                expected
                    .extra
                    .insert("categories".into(), json!(categories));
                let occurrence_to_exception = expected.extra.get("type").and_then(Value::as_str)
                    == Some("occurrence")
                    && current.extra.get("type").and_then(Value::as_str) == Some("exception");
                if occurrence_to_exception {
                    expected.extra.insert("type".into(), json!("exception"));
                }
                let left = serde_json::to_value(&expected).unwrap();
                let right = serde_json::to_value(&current).unwrap();
                let changed = left
                    .as_object()
                    .unwrap()
                    .keys()
                    .filter(|key| {
                        key.as_str() != "briefing_status" && left.get(*key) != right.get(*key)
                    })
                    .cloned()
                    .collect::<Vec<_>>();
                json!({"exact_category":real_categories(&current)==categories,
                    "unchanged_other_fields":changed.is_empty(),"differing_field_names":changed,
                    "single_occurrence_became_exception":occurrence_to_exception,
                    "original_event_type":original.extra.get("type"),
                    "returned_event_type":current.extra.get("type"),
                    "native_verification_passed":verified(&current, &operation),
                    "live_mutations":0,"approved_operation_state":record.state})
            }
            Err(error) => json!({"read_error":error,"live_mutations":0}),
        };
        if let Some(path) = std::env::var_os("TOMLOOK_APPROVAL_READBACK_REPORT") {
            use std::io::Write;
            std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(path)
                .unwrap()
                .write_all(serde_json::to_string_pretty(&report).unwrap().as_bytes())
                .unwrap();
        }
        connection.close().await.unwrap();
        assert!(
            report["exact_category"] == true
                && report["unchanged_other_fields"] == true
                && report["native_verification_passed"] == true,
            "{report}"
        );
    }

    #[tokio::test]
    #[ignore = "Reads live WorkIQ tool schemas with app-owned saved sign-in; never submits calendar writes"]
    async fn live_calendar_capabilities_readonly() {
        let root =
            std::path::PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap()).join("Tomlook");
        let preferences = crate::storage::Store::open(&root)
            .unwrap()
            .preferences()
            .unwrap();
        let connection = Connection::connect_saved(&root, &preferences.work_email, false, |_| {})
            .await
            .map_err(
                |_| "Saved WorkIQ connection could not be restored without interactive sign-in",
            )
            .unwrap();
        let category = Api::schema(&connection, false).await;
        let buffer = Api::schema(&connection, true).await;
        let actions = {
            let mut actions = Vec::new();
            for response in [
                MeetingResponse::Accept,
                MeetingResponse::Tentative,
                MeetingResponse::Decline,
                MeetingResponse::Cancel,
            ] {
                let change = Change::Respond {
                    response,
                    comment: String::new(),
                    send_response: true,
                    category: None,
                };
                let result = Api::capability(&connection, &change).await;
                actions.push(json!({"action":response.action(),"compatible":result.is_ok(),"error":result.err()}));
            }
            actions
        };
        let deletion = Api::capability(&connection, &Change::Delete).await;
        fn shape(value: &Value, depth: usize) -> Value {
            if depth > 4 {
                return Value::Null;
            }
            match value {
                Value::Object(object) => Value::Object(
                    object
                        .iter()
                        .take(24)
                        .map(|(key, value)| {
                            (
                                key.clone(),
                                if matches!(key.as_str(), "type" | "$ref" | "readOnly") {
                                    value.clone()
                                } else {
                                    shape(value, depth + 1)
                                },
                            )
                        })
                        .collect(),
                ),
                Value::Array(values) => Value::Array(
                    values
                        .iter()
                        .take(3)
                        .map(|value| shape(value, depth + 1))
                        .collect(),
                ),
                _ => Value::Null,
            }
        }
        let category_shape = discover_schema(&connection, false)
            .await
            .map(|schema| shape(&schema, 0));
        let buffer_shape = discover_schema(&connection, true)
            .await
            .map(|schema| shape(&schema, 0));
        let title = discover_schema(&connection, false)
            .await
            .ok()
            .and_then(|schema| schema.get("title").cloned());
        let discovered = connection.peer.list_tools(None).await.unwrap();
        let schemas = discovered.tools.into_iter()
            .filter(|tool| matches!(tool.name.as_ref(), "create_entity" | "update_entity" | "get_schema" | "delete_entity" | "do_action"))
            .map(|tool| {
                let properties = tool.input_schema.get("properties").and_then(Value::as_object);
                let types = ["parentUrl", "entityUrl", "actionUrl", "jsonBody", "path", "operationType", "agentId"].into_iter()
                    .filter_map(|name| properties.and_then(|properties| properties.get(name)).map(|property|
                        (name.to_owned(), json!({"type":property.get("type"), "anyOf":property.get("anyOf").and_then(Value::as_array)
                            .map(|types| types.iter().map(|kind| kind.get("type")).collect::<Vec<_>>())}))))
                    .collect::<serde_json::Map<String, Value>>();
                json!({"tool":tool.name, "description":tool.description,
                    "json_body_schema":properties.and_then(|properties| properties.get("jsonBody")),
                    "required":tool.input_schema.get("required"), "parameter_types":types})
            }).collect::<Vec<_>>();
        let mut response_schemas = Vec::new();
        for action in [
            "decline",
            "tentativelyAccept",
            "microsoft.graph.tentativelyAccept",
        ] {
            let path = format!("/me/events/{{event-id}}/{action}");
            let request = CallToolRequestParams::new("get_schema").with_arguments(
                json!({"path":path, "operationType":"create", "format":"jsonschema"})
                    .as_object()
                    .unwrap()
                    .clone(),
            );
            let result =
                tokio::time::timeout(Duration::from_secs(30), connection.peer.call_tool(request))
                    .await
                    .unwrap()
                    .unwrap();
            let payload = hosted::read_json_payload(&result).unwrap();
            let schema = payload.get("data").unwrap_or(&payload);
            let parameters = ["comment", "sendResponse", "proposedNewTime"]
                .into_iter()
                .filter_map(|name| {
                    schema_property(schema, schema, name, 0)
                        .map(|property| (name.to_owned(), shape(property, 0)))
                })
                .collect::<serde_json::Map<_, _>>();
            response_schemas.push(json!({
                "path":path, "operation":"get_schema", "operation_type":"create",
                "http_status":payload.get("statusCode"),
                "error_code":provider_error_code(&payload),
                "title":schema.get("title"),
                "parameters":parameters,
                "tool_error":result.is_error
            }));
        }
        let report = json!({
            "registered_tools":connection.capabilities,
            "schema_title":title,
            "category_schema_shape":category_shape,
            "buffer_schema_shape":buffer_shape,
            "write_tool_metadata":schemas,
            "response_action_schema_probes":response_schemas,
            "response_action_body_is_string":connection.calendar_action_body_is_string,
            "category_metadata_compatible":category.is_ok(),
            "buffer_metadata_compatible":buffer.is_ok(),
            "category_error":category.as_ref().err(),
            "buffer_error":buffer.as_ref().err(),
            "response_tool_contracts":actions,
            "response_body_contract":"Native Graph action contracts with separately captured action-schema probe results",
            "delete_metadata_compatible":deletion.is_ok(),
            "delete_error":deletion.err(),
            "write_permission_verified":false,
            "calendar_mutations":0,
        });
        if let Some(path) = std::env::var_os("TOMLOOK_CALENDAR_CAPABILITIES_REPORT") {
            use std::io::Write;
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path)
                .unwrap();
            file.write_all(serde_json::to_string_pretty(&report).unwrap().as_bytes())
                .unwrap();
        }
        connection.close().await.unwrap();
        assert!(
            category.is_ok()
                && buffer.is_ok()
                && actions.iter().all(|action| action["compatible"] == true),
            "{report}"
        );
    }

    fn operation(buffer: bool) -> Operation {
        let now = Local::now().fixed_offset();
        let mut event = crate::calendar::fixture(1).remove(0);
        event.start = now + chrono::Duration::hours(2);
        event.end = event.start + chrono::Duration::hours(1);
        event.is_all_day = false;
        event.category = "Call, Travel".into();
        event
            .extra
            .insert("categories".into(), json!(["Call", "Travel"]));
        let suggestion = crate::recommendations::Suggestion {
            kind: if buffer {
                crate::recommendations::Kind::Travel
            } else {
                crate::recommendations::Kind::Category
            },
            reason: "Confirmed physical visit.".into(),
            reason_cs: "Potvrzena osobni navsteva.".into(),
            category: (!buffer).then(|| "Office".into()),
            minutes: buffer.then_some(30),
        };
        let mut recommendation =
            crate::recommendations::Recommendation::from_insights(&event, "owner", suggestion, now)
                .unwrap();
        recommendation.state = crate::recommendations::State::Dispatching;
        let change = if buffer {
            Change::Buffer {
                title: "Travel buffer".into(),
                start: event.start - chrono::Duration::minutes(30),
                end: event.start,
                category: None,
            }
        } else {
            Change::Category("Office".into())
        };
        Operation {
            recommendation,
            event,
            change,
        }
    }

    struct Fake {
        current: Event,
        written: Mutex<Option<Event>>,
        writes: AtomicUsize,
        operations: Mutex<Vec<Operation>>,
        rejection: Option<SubmissionError>,
        response_rejection: Option<SubmissionError>,
        response_denied: bool,
        mismatch: bool,
        busy: bool,
        incomplete: bool,
        account: &'static str,
        removed: AtomicBool,
        stale_reads: AtomicUsize,
    }

    impl Fake {
        fn new(operation: &Operation) -> Self {
            Self {
                current: operation.event.clone(),
                written: Mutex::new(None),
                writes: AtomicUsize::new(0),
                operations: Mutex::new(Vec::new()),
                rejection: None,
                response_rejection: None,
                response_denied: false,
                mismatch: false,
                busy: false,
                incomplete: false,
                account: "owner",
                removed: AtomicBool::new(false),
                stale_reads: AtomicUsize::new(0),
            }
        }
    }

    #[async_trait]
    impl Api for Fake {
        fn account(&self) -> &str {
            self.account
        }
        async fn schema(&self, _: bool) -> Result<(), String> {
            Ok(())
        }
        async fn capability(&self, change: &Change) -> Result<(), String> {
            if self.response_denied && matches!(change, Change::Respond { .. }) {
                Err("Response capability denied".into())
            } else {
                Ok(())
            }
        }
        async fn event(&self, _: &str) -> Result<Event, String> {
            if self.removed.load(Ordering::Relaxed) {
                return Err("HTTP 404".into());
            }
            if self.writes.load(Ordering::Relaxed) > 0
                && self
                    .stale_reads
                    .try_update(Ordering::Relaxed, Ordering::Relaxed, |remaining| {
                        remaining.checked_sub(1)
                    })
                    .is_ok()
            {
                return Ok(self.current.clone());
            }
            Ok(self
                .written
                .lock()
                .unwrap()
                .as_ref()
                .unwrap_or(&self.current)
                .clone())
        }
        async fn removed(&self, _: &str) -> Result<bool, String> {
            Ok(self.removed.load(Ordering::Relaxed))
        }
        async fn calendar(&self, range: Range) -> Result<Calendar, String> {
            let mut event = self.current.clone();
            event.start -= chrono::Duration::hours(1);
            Ok(Calendar::build(
                if self.busy { vec![event] } else { Vec::new() },
                if self.incomplete {
                    Default::default()
                } else {
                    (0..=(range.last - range.first).num_days())
                        .map(|offset| range.first + chrono::Duration::days(offset))
                        .collect()
                },
                Vec::new(),
            )
            .unwrap())
        }
        async fn submit(&self, operation: &Operation) -> Result<String, SubmissionError> {
            self.writes.fetch_add(1, Ordering::SeqCst);
            self.operations.lock().unwrap().push(operation.clone());
            if let Some(error) = self.rejection {
                return Err(error);
            }
            if matches!(operation.change, Change::Respond { .. })
                && let Some(error) = self.response_rejection {
                return Err(error);
            }
            let mut event = operation.event.clone();
            match &operation.change {
                Change::Document(_) => return Err(SubmissionError::InvalidRequest),
                Change::Text(edit) => {
                    if let Some(title) = &edit.title { event.title = title.clone(); }
                    if let Some(body) = &edit.body {
                        event.extra.insert("body".into(), json!({"contentType":body.content_type,"content":body.after()}));
                    }
                }
                Change::Follow(enabled) => {
                    let categories = crate::recommendations::follow_categories(&event, *enabled);
                    event.category = categories.join(", ");
                    event.extra.insert("categories".into(), json!(categories));
                    if *enabled { event.extra.insert("showAs".into(), json!("free")); }
                }
                Change::Category(category) => {
                    let categories = crate::recommendations::replacement_categories(&event, Some(category));
                    event.category = categories.join(", ");
                    event.extra.insert("categories".into(), json!(categories));
                }
                Change::ClearCategory => {
                    let categories = crate::recommendations::replacement_categories(&event, None);
                    event.category = categories.join(", ");
                    event.extra.insert("categories".into(), json!(categories));
                }
                Change::Respond {
                    response: MeetingResponse::Cancel,
                    ..
                } => {
                    event.extra.insert("isCancelled".into(), json!(true));
                }
                Change::Respond { response, .. } => {
                    event.status = response.status().into();
                }
                Change::Delete => {
                    self.removed.store(true, Ordering::Relaxed);
                    return Ok(operation.event.id.clone());
                }
                Change::Reschedule { start, end } => {
                    event.start = start.with_timezone(&Utc).fixed_offset();
                    event.end = end.with_timezone(&Utc).fixed_offset();
                    event.extra.insert("type".into(), json!("exception"));
                }
                Change::Buffer {
                    title,
                    start,
                    end,
                    category,
                } => {
                    event.id = "created-buffer".into();
                    event.title = title.clone();
                    event.start = *start;
                    event.end = *end;
                    event.attendees.clear();
                    event.is_all_day = false;
                    event.category = category.clone().unwrap_or_default();
                    event.extra.insert("showAs".into(), json!("busy"));
                    event.extra.insert(
                        "categories".into(),
                        json!(category.iter().collect::<Vec<_>>()),
                    );
                }
            }
            if self.mismatch {
                event.title.push_str(" unexpected change");
            }
            let id = event.id.clone();
            *self.written.lock().unwrap() = Some(event);
            Ok(id)
        }
    }

    #[tokio::test]
    async fn exactly_one_category_or_solo_buffer_is_submitted_and_read_back() {
        for buffer in [false, true] {
            let operation = operation(buffer);
            let api = Fake::new(&operation);
            assert!(matches!(
                execute(&api, &operation).await,
                Outcome::Applied(_)
            ));
            assert_eq!(api.writes.load(Ordering::SeqCst), 1);
            if buffer {
                let request = request(&operation, false).unwrap();
                let body: Value =
                    serde_json::from_str(request.arguments.unwrap()["jsonBody"].as_str().unwrap())
                        .unwrap();
                assert_eq!(body["transactionId"], operation.recommendation.id);
                assert!(body.get("attendees").is_none());
                assert_eq!(body["categories"], json!([]));
            }
        }
    }

    #[tokio::test]
    async fn invitation_previews_never_make_an_approval_stale_or_fail_read_back() {
        let operation = operation(false);
        assert!(!operation.event.extra.contains_key("bodyPreview"), "Approved from a cache without previews");
        let mut api = Fake::new(&operation);
        api.current.extra.insert("bodyPreview".into(), json!("Agenda: confirm the rollout owner"));
        let Outcome::Applied(applied) = execute(&api, &operation).await else {
            panic!("A preview from the live read must not make the approval stale");
        };
        assert_eq!(api.writes.load(Ordering::SeqCst), 1);
        let mut returned = *applied;
        returned.extra.insert("bodyPreview".into(), json!("Agenda changed by the organizer"));
        assert!(verified(&returned, &operation), "Read-back ignores the preview, not the change");
        returned.title.push_str(" moved");
        assert!(!verified(&returned, &operation));
    }

    #[tokio::test]
    async fn a_travel_buffer_inherits_only_its_uncertain_parent_category() {
        let mut operation = operation(true);
        operation.event.category = "nejist\u{e9}".into();
        operation
            .event
            .extra
            .insert("categories".into(), json!(["nejist\u{e9}"]));
        operation.recommendation = crate::recommendations::Recommendation::from_insights(
            &operation.event,
            "owner",
            operation.recommendation.suggestion.clone(),
            Local::now().fixed_offset(),
        )
        .unwrap();
        operation.recommendation.state = crate::recommendations::State::Dispatching;
        if let Change::Buffer { category, .. } = &mut operation.change {
            *category = Some("nejist\u{e9}".into());
        }
        let api = Fake::new(&operation);
        assert!(matches!(
            execute(&api, &operation).await,
            Outcome::Applied(_)
        ));
        assert_eq!(api.writes.load(Ordering::SeqCst), 1);
        let request = request(&operation, false).unwrap();
        let body: Value =
            serde_json::from_str(request.arguments.unwrap()["jsonBody"].as_str().unwrap()).unwrap();
        assert_eq!(body["categories"], json!(["nejist\u{e9}"]));
        assert!(body.get("attendees").is_none());
    }

    #[tokio::test]
    async fn stale_account_event_conflicting_or_uncovered_interval_never_submits() {
        for mode in 0..5 {
            let operation = operation(mode >= 2);
            let mut api = Fake::new(&operation);
            match mode {
                0 => api.account = "other",
                1 => api.current.title.push_str(" changed"),
                2 => api.busy = true,
                3 => api.incomplete = true,
                _ => api.current.id = "different-meeting".into(),
            }
            let result = execute(&api, &operation).await;
            assert!(if mode == 1 {
                matches!(result, Outcome::Stale(event)
                    if serde_json::to_value(&event).unwrap() == serde_json::to_value(&api.current).unwrap())
            } else {
                matches!(result, Outcome::NotSent(_))
            });
            assert_eq!(api.writes.load(Ordering::SeqCst), 0);
        }
    }

    #[tokio::test]
    async fn denied_unknown_and_mismatched_outcomes_are_not_replayed() {
        for mode in 0..3 {
            let operation = operation(false);
            let mut api = Fake::new(&operation);
            match mode {
                0 => api.rejection = Some(SubmissionError::Denied),
                1 => api.rejection = Some(SubmissionError::Unknown),
                _ => api.mismatch = true,
            }
            let result = execute(&api, &operation).await;
            assert!(if mode == 0 {
                matches!(result, Outcome::NotSent(_))
            } else {
                matches!(result, Outcome::Review(_))
            });
            assert_eq!(api.writes.load(Ordering::SeqCst), 1);
        }
    }

    #[test]
    fn structured_policy_denials_survive_mcp_error_flag_and_schemas_resolve_local_refs() {
        let result: rmcp::model::CallToolResult = serde_json::from_value(json!({
            "content":[], "isError":true, "structuredContent":{"statusCode":403}
        }))
        .unwrap();
        assert!(matches!(
            submission_result(&result, &operation(false)),
            Err(SubmissionError::Denied)
        ));
        let schema = json!({"$ref":"#/$defs/event", "$defs":{"event":{"properties":{"categories":{"type":"array"}}}}});
        assert!(compatible_schema(&schema, false));
        assert!(!compatible_schema(&schema, true));
        assert!(!compatible_schema(
            &json!({"$ref":"#/$defs/event","$defs":{"event":{"$ref":"#/$defs/event"}}}),
            false
        ));
        assert!(!compatible_schema(
            &json!({"properties":{"categories":{"type":"array","readOnly":true}}}),
            false
        ));
        assert!(event_path("../users/other").is_err());
        assert!(event_path("event?query=1").is_err());
    }

    #[test]
    fn ai_calendar_base64_event_ids_are_one_encoded_resource_for_reads_deletes_and_readback() {
        for id in ["AAMkOld/Blocker+ID=", "base64-url_safe=="] {
            let path = event_path(id).unwrap();
            assert_eq!(path.split('/').count(), 4);
            assert!(super::super::read_resource(&path).is_ok());
            let mut operation = manual_operation(Change::Delete, true);
            operation.event.id = id.into();
            operation.recommendation.event_id = id.into();
            let arguments = request(&operation, false).unwrap().arguments.unwrap();
            assert_eq!(arguments["entityUrl"], path);
        }
        assert_eq!(event_path("AAMkOld/Blocker+ID=").unwrap(), "/me/events/AAMkOld%2FBlocker+ID=");
        for invalid in ["../other", "id%2Fsend", "id?query=1", "id#fragment", "id\\other"] {
            assert!(event_path(invalid).is_err());
        }
        for invalid in ["/me/events/id/send", "/me/events/id%252Fsend", "/me/events/id%3Faction",
            "/me/events/id%5Cother", "/me/events/id%00"]
        {
            assert!(super::super::read_resource(invalid).is_err(), "{invalid}");
        }
        for valid in ["/me/events/AAMk%2Fid%2Babc%3D", "/me/messages/AAMk%2fid%2babc%3d"] {
            assert!(super::super::read_resource(valid).is_ok());
        }
    }

    #[test]
    fn published_wire_contract_accepts_live_nullable_and_unconstrained_metadata() {
        let create: Tool = serde_json::from_value(json!({"name":"create_entity", "inputSchema":{
            "type":"object","properties":{"parentUrl":{"type":"string"},"jsonBody":{}},
            "required":["parentUrl","jsonBody"]}}))
        .unwrap();
        let schema: Tool = serde_json::from_value(json!({"name":"get_schema", "inputSchema":{
            "type":"object","properties":{"path":{"type":["string","null"]},"operationType":{"type":["string","null"]}}}})).unwrap();
        assert!(validate_tool(&create));
        assert!(validate_tool(&schema));
        let wrong: Tool = serde_json::from_value(json!({"name":"create_entity", "inputSchema":{
            "type":"object","properties":{"parentUrl":{"type":"string"},"jsonBody":{"type":"object"}},
            "required":["parentUrl","jsonBody"]}})).unwrap();
        assert!(!validate_tool(&wrong));
        let event = json!({"title":"microsoft.graph.event","type":"object",
            "properties":{"start":{},"end":{},"showAs":{},"isAllDay":{},"transactionId":{},"isReminderOn":{}}});
        assert!(compatible_schema(&event, false));
        assert!(compatible_schema(&event, true));
        let mut unknown = event.clone();
        unknown["title"] = "unknown".into();
        assert!(!compatible_schema(&unknown, false));
        let mut readonly = event;
        readonly["properties"]["categories"] = json!({"type":"array","readOnly":true});
        assert!(!compatible_schema(&readonly, false));
    }

    #[test]
    fn response_body_encoding_follows_discovered_provider_schema() {
        for (property, valid, encoded) in [
            (json!({}), true, false),
            (json!({"type":"object"}), true, false),
            (json!({"type":["object","null"]}), true, false),
            (json!({"type":"string"}), true, true),
            (json!({"type":["string","null"]}), true, true),
            (json!({"type":["object","string","null"]}), true, false),
            (json!({"type":"integer"}), false, false),
        ] {
            let tool: Tool = serde_json::from_value(json!({
                "name":"do_action", "inputSchema":{
                    "type":"object",
                    "properties":{"actionUrl":{"type":"string"},"jsonBody":property},
                    "required":["actionUrl","jsonBody"]
                }
            }))
            .unwrap();
            assert_eq!(validate_tool(&tool), valid);
            assert_eq!(action_body_is_string(&tool), encoded);
        }
    }

    #[test]
    fn category_wire_body_replaces_all_categories_and_never_updates_other_fields() {
        let mut event = crate::calendar::fixture(1).remove(0);
        event.start = Local::now().fixed_offset() + chrono::Duration::hours(2);
        event.end = event.start + chrono::Duration::hours(1);
        let suggestion = crate::recommendations::Suggestion {
            kind: crate::recommendations::Kind::Category,
            reason: "Office.".into(),
            reason_cs: "Kancelar.".into(),
            category: Some("Office".into()),
            minutes: None,
        };
        let mut recommendation = crate::recommendations::Recommendation::from_insights(
            &event,
            "owner",
            suggestion,
            Local::now().fixed_offset(),
        )
        .unwrap();
        recommendation.state = crate::recommendations::State::Dispatching;
        let operation = Operation {
            recommendation,
            event,
            change: Change::Category("Office".into()),
        };
        let request = request(&operation, false).unwrap();
        assert_eq!(request.name, "update_entity");
        let body: Value =
            serde_json::from_str(request.arguments.unwrap()["jsonBody"].as_str().unwrap()).unwrap();
        assert_eq!(body, json!({"categories":["Office"]}));
    }

    #[tokio::test]
    async fn approved_text_edits_use_partial_native_requests_and_verify_full_readback() {
        let body = crate::changes::BodyEdit {
            content_type: "html".into(),
            before: "<html><body>Agenda<a href=\"https://example.invalid/join\">Join</a></body></html>".into(),
            replacement: None, append: Some("Existing draft: https://example.invalid/material".into()),
        };
        let operation = manual_operation(Change::Text(crate::changes::TextEdit {
            title: Some("Reviewed workshop".into()), body: Some(body.clone()),
        }), true);
        let mut fake = Fake::new(&operation);
        fake.current.extra.insert("body".into(), json!({"contentType":"html","content":body.before}));
        let result = execute(&fake, &operation).await;
        let Outcome::Applied(event) = result else { panic!("{result:?}"); };
        assert_eq!(event.title, "Reviewed workshop");
        assert!(!event.extra.contains_key("body"), "Private bodies are not added to the general calendar cache");
        assert_eq!(fake.writes.load(Ordering::SeqCst), 1);
        let native = request(&operation, false).unwrap();
        let patch: Value = serde_json::from_str(
            native.arguments.as_ref().unwrap()["jsonBody"].as_str().unwrap()).unwrap();
        assert_eq!(patch.as_object().unwrap().len(), 2);
        assert_eq!(patch["subject"], "Reviewed workshop");
        assert_eq!(patch["body"]["content"], body.after());
        assert!(patch.get("attendees").is_none());
        assert!(matches!(verify_only(&fake, &operation).await, Outcome::Applied(_)));
        assert_eq!(fake.writes.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn changed_description_expires_the_exact_proposal_without_submitting_any_write() {
        let operation = manual_operation(Change::Text(crate::changes::TextEdit {
            title: None,
            body: Some(crate::changes::BodyEdit { content_type: "text".into(), before: "Original description".into(),
                replacement: None, append: Some("New reference".into()) }),
        }), true);
        let mut fake = Fake::new(&operation);
        fake.current.extra.insert("body".into(), json!({"contentType":"text","content":"Edited elsewhere"}));
        assert!(matches!(execute(&fake, &operation).await, Outcome::Stale(_)));
        assert_eq!(fake.writes.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn text_write_unknown_outcomes_are_review_only_and_document_edits_never_reach_provider() {
        let operation = manual_operation(Change::Text(crate::changes::TextEdit {
            title: Some("New title".into()), body: None,
        }), true);
        let mut fake = Fake::new(&operation);
        fake.rejection = Some(SubmissionError::Unknown);
        assert!(matches!(execute(&fake, &operation).await, Outcome::Review(_)));
        assert_eq!(fake.writes.load(Ordering::SeqCst), 1);
        let document = crate::changes::fixture_document();
        let edit = crate::changes::DocumentEdit::new(crate::changes::Document::Insights,
            crate::changes::revision(&document).unwrap(),
            vec![crate::changes::Section {name:"summary".into(),en:json!("New summary"),cs:json!("Novy souhrn")}],
            &document).unwrap();
        let operation = manual_operation(Change::Document(edit), true);
        let fake = Fake::new(&operation);
        assert!(matches!(execute(&fake, &operation).await, Outcome::NotSent(_)));
        assert_eq!(fake.writes.load(Ordering::SeqCst), 0);
        assert!(request(&operation, false).is_err());
    }

    #[tokio::test]
    async fn explicit_travel_proposals_keep_the_exact_side_duration_and_parent_privacy() {
        for after in [false, true] {
            let mut event = manual_operation(Change::ClearCategory, true).event;
            event.extra.insert("sensitivity".into(), json!("private"));
            let (start, end) = if after { (event.end, event.end + chrono::Duration::minutes(45)) }
                else { (event.start - chrono::Duration::minutes(45), event.start) };
            let change = Change::Buffer {title:"Travel buffer".into(),start,end,category:None};
            let mut recommendation = crate::recommendations::Recommendation::from_manual(
                &event, "owner", change.clone(), Local::now().fixed_offset()).unwrap();
            assert_eq!(recommendation.suggestion.minutes, Some(45));
            recommendation.state = crate::recommendations::State::Dispatching;
            let operation = Operation { recommendation, event, change };
            let native = request(&operation, false).unwrap();
            let patch: Value = serde_json::from_str(
                native.arguments.as_ref().unwrap()["jsonBody"].as_str().unwrap()).unwrap();
            assert_eq!(patch["sensitivity"], "private");
            assert!(patch.get("attendees").is_none());
            let fake = Fake::new(&operation);
            assert!(matches!(execute(&fake, &operation).await, Outcome::Applied(_)));
            assert_eq!(fake.writes.load(Ordering::SeqCst), 1);
        }
    }

    fn manual_operation(change: Change, organizer: bool) -> Operation {
        let mut event = operation(false).event;
        event.extra.insert("type".into(), json!("occurrence"));
        event.extra.insert("isOrganizer".into(), json!(organizer));
        event.organizer = "organizer@example.test".into();
        event.status = if organizer {
            "organizer"
        } else {
            "notResponded"
        }
        .into();
        if matches!(change, Change::Delete) {
            event.attendees.clear();
        }
        let mut recommendation = crate::recommendations::Recommendation::from_manual(
            &event,
            "owner",
            change.clone(),
            Local::now().fixed_offset(),
        )
        .unwrap();
        recommendation.state = crate::recommendations::State::Dispatching;
        Operation {
            event,
            change,
            recommendation,
        }
    }

    #[tokio::test]
    async fn reschedule_patches_only_the_organized_occurrence_time_and_verifies_the_instants() {
        let original = manual_operation(Change::Delete, true).event;
        let change = Change::Reschedule {
            start: original.start + chrono::Duration::minutes(90),
            end: original.end + chrono::Duration::minutes(120),
        };
        let operation = manual_operation(change.clone(), true);
        let wire = request(&operation, false).unwrap();
        assert_eq!(wire.name, "update_entity");
        let body: Value = serde_json::from_str(wire.arguments.unwrap()["jsonBody"].as_str().unwrap()).unwrap();
        let mut keys = body.as_object().unwrap().keys().collect::<Vec<_>>();
        keys.sort();
        assert_eq!(keys, ["end", "start"]);
        assert_eq!(body["start"]["timeZone"], "UTC");
        let api = Fake::new(&operation);
        let Outcome::Applied(event) = execute(&api, &operation).await else { panic!("Reschedule did not verify") };
        let Change::Reschedule { start, end } = change.clone() else { unreachable!() };
        assert_eq!((event.start, event.end), (start, end));
        assert_eq!(api.writes.load(Ordering::SeqCst), 1);
        let mut mismatch = Fake::new(&operation);
        mismatch.mismatch = true;
        assert!(matches!(execute(&mismatch, &operation).await, Outcome::Review(_)));
        let mut invitation = operation.event.clone();
        invitation.extra.insert("isOrganizer".into(), json!(false));
        assert!(crate::recommendations::validate_manual_change(&invitation, &change).is_err());
        let unchanged = Change::Reschedule { start: operation.event.start, end: operation.event.end };
        assert!(crate::recommendations::validate_manual_change(&operation.event, &unchanged).is_err());
        let reversed = Change::Reschedule { start: operation.event.end, end: operation.event.start };
        assert!(crate::recommendations::validate_manual_change(&operation.event, &reversed).is_err());
    }

    fn acceptance_operation() -> Operation {
        let mut operation = manual_operation(Change::Respond {
            response: MeetingResponse::Accept, comment: "Confirmed.".into(),
            send_response: true, category: Some("Call".into()),
        }, false);
        operation.event.category = "Work, Follow".into();
        operation.event.extra.insert("categories".into(), json!(["Work", "Follow"]));
        operation.recommendation.fingerprint = crate::scheduler::fingerprint(&operation.event);
        operation
    }

    #[tokio::test]
    async fn acceptance_category_is_verified_before_one_exact_response_and_read_only_recovery() {
        let operation = acceptance_operation();
        let api = Fake::new(&operation);
        let Outcome::Applied(event) = execute(&api, &operation).await else { panic!("Combined acceptance did not verify"); };
        assert_eq!(event.status, "accepted");
        assert_eq!(real_categories(&event), ["Call", "Follow"]);
        let operations = api.operations.lock().unwrap().clone();
        assert_eq!(operations.len(), 2);
        assert_eq!(operations[0].change, Change::Category("Call".into()));
        assert_eq!(operations[1].change, operation.change);
        assert!(operations.iter().all(|part| part.recommendation.id == operation.recommendation.id));
        let patch = request(&operations[0], false).unwrap();
        assert_eq!(patch.name, "update_entity");
        let patch: Value = serde_json::from_str(patch.arguments.unwrap()["jsonBody"].as_str().unwrap()).unwrap();
        assert_eq!(patch, json!({"categories":["Call","Follow"]}));
        let response = request(&operations[1], false).unwrap();
        assert_eq!(response.name, "do_action");
        assert_eq!(response.arguments.unwrap()["jsonBody"], json!({"comment":"Confirmed.","sendResponse":true}));
        assert!(matches!(verify_only(&api, &operation).await, Outcome::Applied(_)));
        assert_eq!(api.writes.load(Ordering::SeqCst), 2, "Recovery is read-only");
    }

    #[tokio::test]
    async fn acceptance_category_never_hides_partial_results_or_accepts_an_unverified_category() {
        let operation = acceptance_operation();
        let mut denied = Fake::new(&operation);
        denied.response_denied = true;
        assert!(matches!(execute(&denied, &operation).await, Outcome::NotSent(_)));
        assert_eq!(denied.writes.load(Ordering::SeqCst), 0);
        for rejection in [SubmissionError::Rejected(403), SubmissionError::Unknown] {
            let mut api = Fake::new(&operation);
            api.rejection = Some(rejection);
            assert!(matches!(execute(&api, &operation).await, Outcome::NotSent(_) | Outcome::Review(_)));
            assert_eq!(api.writes.load(Ordering::SeqCst), 1, "A rejected/uncertain category never submits Accept");
            let mut api = Fake::new(&operation);
            api.response_rejection = Some(rejection);
            let Outcome::Review(message) = execute(&api, &operation).await else { panic!("Partial result must not be retryable"); };
            assert!(message.starts_with("The category was assigned"), "{message}");
            assert!(message.contains("will not be replayed automatically"), "{message}");
            assert_eq!(api.writes.load(Ordering::SeqCst), 2);
            assert_eq!(real_categories(api.written.lock().unwrap().as_ref().unwrap()), ["Call", "Follow"]);
            assert!(matches!(verify_only(&api, &operation).await, Outcome::Review(_)));
            assert_eq!(api.writes.load(Ordering::SeqCst), 2, "Recovery never resubmits Accept");
        }
        let mut mismatch = Fake::new(&operation);
        mismatch.mismatch = true;
        let Outcome::Review(message) = execute(&mismatch, &operation).await else { panic!("Unverified category must stop acceptance"); };
        assert!(message.contains("acceptance was not attempted"));
        assert_eq!(mismatch.writes.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn acceptance_category_skips_redundant_patches_and_guards_account_role_and_fingerprint() {
        let mut operation = acceptance_operation();
        for change in ["account", "role", "fingerprint"] {
            let mut api = Fake::new(&operation);
            match change {
                "account" => api.account = "different-owner",
                "role" => { api.current.extra.insert("isOrganizer".into(), json!(true)); }
                _ => api.current.title.push_str(" changed"),
            }
            assert!(matches!(execute(&api, &operation).await, Outcome::NotSent(_) | Outcome::Stale(_)));
            assert_eq!(api.writes.load(Ordering::SeqCst), 0, "{change}");
        }
        operation.event.category = "Call, Follow".into();
        operation.event.extra.insert("categories".into(), json!(["Call", "Follow"]));
        operation.recommendation.fingerprint = crate::scheduler::fingerprint(&operation.event);
        let api = Fake::new(&operation);
        assert!(matches!(execute(&api, &operation).await, Outcome::Applied(_)));
        assert_eq!(api.writes.load(Ordering::SeqCst), 1);
        assert!(matches!(api.operations.lock().unwrap()[0].change, Change::Respond { .. }));
        operation.event.status = "accepted".into();
        operation.event.extra.insert("categories".into(), json!(["Work", "Follow"]));
        operation.event.category = "Work, Follow".into();
        operation.recommendation.fingerprint = crate::scheduler::fingerprint(&operation.event);
        let api = Fake::new(&operation);
        assert!(matches!(execute(&api, &operation).await, Outcome::NotSent(_)));
        assert_eq!(api.writes.load(Ordering::SeqCst), 0, "An accepted meeting does not cause a hidden category-only write");
    }

    #[tokio::test]
    async fn acceptance_read_only_recovery_requires_both_the_response_and_the_approved_category() {
        let operation = acceptance_operation();
        let api = Fake::new(&operation);
        for (status, category, expected) in [
            ("accepted", "Work", false), ("notResponded", "Call", false), ("accepted", "Call", true),
        ] {
            let mut current = operation.event.clone();
            current.status = status.into();
            current.category = format!("{category}, Follow");
            current.extra.insert("categories".into(), json!([category, "Follow"]));
            *api.written.lock().unwrap() = Some(current);
            assert_eq!(matches!(verify_only(&api, &operation).await, Outcome::Applied(_)), expected);
        }
        assert_eq!(api.writes.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn follow_is_one_verified_update_preserving_categories_response_and_free_time() {
        for enabled in [true, false] {
            let mut operation = manual_operation(Change::Follow(true), false);
            let categories = if enabled { vec!["Work", "AI"] } else { vec!["Work", "fOlLoW", "AI"] };
            operation.event.category = categories.join(", ");
            operation.event.extra.insert("categories".into(), json!(categories));
            operation.event.extra.insert("showAs".into(), json!(if enabled { "busy" } else { "free" }));
            operation.change = Change::Follow(enabled);
            operation.recommendation = crate::recommendations::Recommendation::from_manual(
                &operation.event, "owner", operation.change.clone(), Local::now().fixed_offset()).unwrap();
            operation.recommendation.state = crate::recommendations::State::Dispatching;
            let wire = request(&operation, false).unwrap();
            assert_eq!(wire.name, "update_entity", "Follow must not send an invitation response");
            let body: Value = serde_json::from_str(wire.arguments.unwrap()["jsonBody"].as_str().unwrap()).unwrap();
            assert_eq!(body["categories"], json!(if enabled { vec!["Work", "AI", "Follow"] } else { vec!["Work", "AI"] }));
            assert_eq!(body.get("showAs"), enabled.then_some(&json!("free")));
            assert!(body.get("responseStatus").is_none());
            assert!(body.get("sendResponse").is_none());
            assert_eq!(submission_result(&rmcp::model::CallToolResult::structured(json!({"statusCode":204})), &operation).unwrap(), operation.event.id);
            let api = Fake::new(&operation);
            let Outcome::Applied(event) = execute(&api, &operation).await else { panic!("Follow was not verified"); };
            assert_eq!(event.status, operation.event.status);
            assert_eq!(event.extra["showAs"], "free");
            assert_eq!(api.writes.load(Ordering::SeqCst), 1);
        }
        let mut event = manual_operation(Change::Follow(true), false).event;
        event.extra.insert("categories".into(), json!(["Work", "Follow"]));
        assert_eq!(crate::recommendations::replacement_categories(&event, Some("AI")), ["AI", "Follow"]);
        assert_eq!(crate::recommendations::replacement_categories(&event, None), ["Follow"]);
    }

    #[tokio::test]
    async fn manual_responses_are_single_submission_with_exact_native_requests() {
        for response in [
            MeetingResponse::Accept,
            MeetingResponse::Tentative,
            MeetingResponse::Decline,
            MeetingResponse::Cancel,
        ] {
            let operation = manual_operation(
                Change::Respond {
                    response,
                    comment: "Confirmed comment.".into(),
                    send_response: true,
                    category: None,
                },
                response == MeetingResponse::Cancel,
            );
            let wire = request(&operation, false).unwrap();
            assert_eq!(wire.name, "do_action");
            let arguments = wire.arguments.unwrap();
            assert_eq!(
                arguments["actionUrl"],
                format!("/me/events/{}/{}", operation.event.id, response.action())
            );
            let body = &arguments["jsonBody"];
            assert!(body.is_object());
            assert_eq!(
                *body,
                if response == MeetingResponse::Cancel {
                    json!({"comment":"Confirmed comment."})
                } else {
                    json!({"comment":"Confirmed comment.","sendResponse":true})
                }
            );
            let encoded = request(&operation, true).unwrap().arguments.unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(encoded["jsonBody"].as_str().unwrap()).unwrap(),
                *body
            );
            assert_eq!(
                submission_result(
                    &rmcp::model::CallToolResult::structured(json!({"statusCode":202})),
                    &operation
                )
                .unwrap(),
                operation.event.id
            );
            let fake = Fake::new(&operation);
            fake.stale_reads.store(2, Ordering::Relaxed);
            assert!(matches!(
                execute(&fake, &operation).await,
                Outcome::Applied(_)
            ));
            assert_eq!(fake.writes.load(Ordering::Relaxed), 1);
        }
        let operation = manual_operation(
            Change::Respond {
                response: MeetingResponse::Decline,
                comment: String::new(),
                send_response: false,
                category: None,
            },
            false,
        );
        let body = request(&operation, false).unwrap().arguments.unwrap()["jsonBody"].clone();
        assert_eq!(body, json!({"sendResponse":false}));
        assert!(body["sendResponse"].is_boolean());
    }

    #[test]
    fn responses_without_comments_omit_the_optional_parameter_and_preserve_notification_choice() {
        for response in [
            MeetingResponse::Accept,
            MeetingResponse::Tentative,
            MeetingResponse::Decline,
        ] {
            for send_response in [false, true] {
                let operation = manual_operation(
                    Change::Respond {
                        response,
                        comment: String::new(),
                        send_response,
                        category: None,
                    },
                    false,
                );
                for encoded in [false, true] {
                    let arguments = request(&operation, encoded).unwrap().arguments.unwrap();
                    let body = if encoded {
                        serde_json::from_str::<Value>(arguments["jsonBody"].as_str().unwrap())
                            .unwrap()
                    } else {
                        arguments["jsonBody"].clone()
                    };
                    assert_eq!(body, json!({"sendResponse":send_response}));
                }
            }
        }
    }

    #[tokio::test]
    async fn rejection_codes_are_safe_persistent_and_never_trigger_a_write_retry() {
        let operation = manual_operation(
            Change::Respond {
                response: MeetingResponse::Decline,
                comment: String::new(),
                send_response: false,
                category: None,
            },
            false,
        );
        let error = submission_result(&rmcp::model::CallToolResult::structured(json!({
            "statusCode":400,
            "data":{"error":{"code":"ErrorInvalidOperation","message":"PRIVATE body and person@example.test"}}
        })), &operation).unwrap_err();
        assert!(matches!(
            error,
            SubmissionError::RejectedWithCode(400, "ErrorInvalidOperation")
        ));
        let mut fake = Fake::new(&operation);
        fake.rejection = Some(error);
        let Outcome::NotSent(message) = execute(&fake, &operation).await else {
            panic!("Expected definitive rejection");
        };
        assert!(message.contains("HTTP 400 (ErrorInvalidOperation)"));
        assert!(!message.contains("PRIVATE"));
        assert!(!message.contains("person@"));
        assert_eq!(fake.writes.load(Ordering::Relaxed), 1);
        for code in [
            "person@example.test",
            "private-token",
            "UnknownPrivateIdentifier",
        ] {
            assert!(matches!(
                submission_result(
                    &rmcp::model::CallToolResult::structured(json!({
                        "statusCode":400, "error":{"code":code,"message":"private"}
                    })),
                    &operation
                ),
                Err(SubmissionError::Rejected(400))
            ));
        }
        fake.rejection = Some(SubmissionError::InvalidRequest);
        let Outcome::NotSent(message) = execute(&fake, &operation).await else {
            panic!("Expected local validation failure");
        };
        assert!(!message.contains("HTTP"));
        assert!(message.contains("no write was submitted"));
    }

    #[test]
    fn encoded_error_envelopes_retain_only_known_codes_with_bounded_decoding() {
        let error = json!({
            "error":{"code":"RequestBodyRead","message":"PRIVATE person@example.test"}
        });
        for payload in [
            json!({"data":error.to_string()}),
            json!({"body":error.to_string()}),
            json!({"error":{"code":"RequestBodyRead","message":"PRIVATE"}}),
            json!({"data":{"body":error}}),
        ] {
            assert_eq!(provider_error_code(&payload), Some("RequestBodyRead"));
        }
        for payload in [
            json!({"data":"not JSON; PRIVATE person@example.test"}),
            json!({"data":json!({"error":{"code":"person@example.test"}}).to_string()}),
            json!({"body":"x".repeat(16_385)}),
            json!({"data":{"body":{"data":{"error":{"code":"RequestBodyRead"}}}}}),
        ] {
            assert_eq!(provider_error_code(&payload), None);
        }
    }

    #[tokio::test]
    async fn manual_clear_delete_and_role_staleness_follow_verified_outcome_rules() {
        let operation = manual_operation(Change::ClearCategory, false);
        let body: Value = serde_json::from_str(
            request(&operation, false).unwrap().arguments.unwrap()["jsonBody"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(body, json!({"categories":[]}));
        assert!(matches!(
            execute(&Fake::new(&operation), &operation).await,
            Outcome::Applied(_)
        ));
        let operation = manual_operation(Change::Delete, true);
        assert_eq!(request(&operation, false).unwrap().name, "delete_entity");
        let fake = Fake::new(&operation);
        assert!(
            matches!(execute(&fake, &operation).await, Outcome::Removed(id) if id == operation.event.id)
        );
        assert_eq!(fake.writes.load(Ordering::Relaxed), 1);
        let operation = manual_operation(
            Change::Respond {
                response: MeetingResponse::Accept,
                comment: String::new(),
                send_response: true,
                category: None,
            },
            false,
        );
        let mut fake = Fake::new(&operation);
        fake.current.extra.insert("isOrganizer".into(), json!(true));
        assert!(matches!(
            execute(&fake, &operation).await,
            Outcome::Stale(_)
        ));
        assert_eq!(fake.writes.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn only_an_exact_single_resource_404_proves_removal() {
        use rmcp::model::CallToolResult;
        assert_eq!(
            removal_result(&CallToolResult::structured(
                json!({"results":[{"statusCode":404}]})
            )),
            Ok(true)
        );
        assert_eq!(
            removal_result(&CallToolResult::structured(
                json!({"results":[{"statusCode":200}]})
            )),
            Ok(false)
        );
        for payload in [
            json!({"results":[{"statusCode":401}]}),
            json!({"results":[{"statusCode":403}]}),
            json!({"results":[{"statusCode":500}]}),
            json!({"statusCode":404}),
            json!({"results":[{"statusCode":404},{"statusCode":404}]}),
            json!({"results":[]}),
        ] {
            assert!(removal_result(&CallToolResult::structured(payload)).is_err());
        }
    }

    #[tokio::test]
    async fn recurring_exception_recheck_never_repeats_the_write() {
        let operation = manual_operation(Change::Category("Office".into()), false);
        let fake = Fake::new(&operation);
        let mut returned = operation.event.clone();
        returned.category = "Office".into();
        returned
            .extra
            .insert("categories".into(), json!(["Office"]));
        returned.extra.insert("type".into(), json!("exception"));
        *fake.written.lock().unwrap() = Some(returned.clone());
        assert!(matches!(
            verify_only(&fake, &operation).await,
            Outcome::Applied(_)
        ));
        assert_eq!(fake.writes.load(Ordering::Relaxed), 0);
        returned.extra.insert("type".into(), json!("seriesMaster"));
        assert!(!verified(&returned, &operation));
        returned
            .extra
            .insert("type".into(), json!("singleInstance"));
        assert!(!verified(&returned, &operation));
        returned.extra.insert("type".into(), json!("exception"));
        let mut unexpected = operation.clone();
        unexpected.event.extra.remove("type");
        assert!(!verified(&returned, &unexpected));
        unexpected
            .event
            .extra
            .insert("type".into(), json!("exception"));
        returned.extra.insert("type".into(), json!("occurrence"));
        assert!(!verified(&returned, &unexpected));
        returned.extra.insert("type".into(), json!("exception"));
        returned.start += chrono::Duration::minutes(1);
        assert!(!verified(&returned, &operation));
    }

    fn hold_record(private: bool) -> (crate::scheduling::Proposal, crate::event_creation::Record) {
        let proposal = crate::scheduling::tests::proposal(crate::i18n::Language::En);
        let draft = proposal.hold_draft(private, None).unwrap();
        let record = crate::event_creation::Record::blockers("owner".into(), proposal.id.clone(), draft,
            proposal.candidates.clone()).unwrap();
        (proposal, record)
    }

    #[tokio::test]
    async fn blockers_are_busy_holds_without_attendees_teams_or_reminders_and_keep_partial_success() {
        use crate::event_creation::State;
        let (mut proposal, record) = hold_record(true);
        record.validate().unwrap();
        let fake = creation_fake();
        let result = create_events(&fake, &record).await;
        assert_eq!(result.state, State::Created, "{}", result.message);
        assert_eq!(result.events.len(), 2);
        let bodies = fake.bodies.lock().unwrap().clone();
        for (index, body) in bodies.iter().enumerate() {
            assert_eq!(body["subject"], "BLOCKER: Pilot kickoff");
            assert_eq!(body["showAs"], "busy");
            assert_eq!(body["attendees"], json!([]));
            assert_eq!(body["isOnlineMeeting"], false);
            assert_eq!(body["isReminderOn"], false);
            assert_eq!(body["sensitivity"], "private");
            assert_eq!(body["categories"], json!([]));
            assert_eq!(body["transactionId"], format!("{}-blocker-{index}", record.id));
            assert_eq!(body["body"]["content"], proposal.blocker_body());
            assert!(body.get("onlineMeetingProvider").is_none());
        }
        assert_eq!(bodies[0]["start"]["dateTime"], proposal.candidates[0].start.with_timezone(&Utc).format("%Y-%m-%dT%H:%M:%S").to_string());
        assert_eq!(bodies[1]["start"]["dateTime"], proposal.candidates[1].start.with_timezone(&Utc).format("%Y-%m-%dT%H:%M:%S").to_string());
        let mut fake = creation_fake();
        fake.reject = Some(1);
        let result = create_events(&fake, &record).await;
        assert_eq!((result.state, result.events.len()), (State::Review, 1), "Successful BLOCKERs stay");
        assert_eq!(fake.writes.load(Ordering::Relaxed), 2, "Never retried");
        proposal.begin_hold(&record, proposal.created_at).unwrap();
        proposal.finish_hold(result.state, &result.events.iter().map(|event| event.id.clone()).collect::<Vec<_>>(),
            &result.message, proposal.created_at);
        assert_eq!(proposal.blockers[0].state, crate::scheduling::BlockerState::Held);
        assert_eq!(proposal.blockers[0].event_id.as_deref(), Some("created-0"));
        assert_eq!(proposal.blockers[1].state, crate::scheduling::BlockerState::Review);
        let mut fake = creation_fake();
        fake.reject = Some(0);
        fake.unknown = true;
        let result = create_events(&fake, &record).await;
        assert_eq!((result.state, result.events.len()), (State::Review, 0));
        assert_eq!(fake.writes.load(Ordering::Relaxed), 1);
        let mut fake = creation_fake();
        fake.readback = Some(|body| { body["attendees"] = json!([{"emailAddress":{"address":"eve@example.com"},"type":"required"}]); });
        assert_eq!(create_events(&fake, &record).await.state, State::Review, "A BLOCKER with attendees is never verified");
        let mut fake = creation_fake();
        fake.readback = Some(|body| { body["showAs"] = json!("free"); });
        assert_eq!(create_events(&fake, &record).await.state, State::Review);
        let mut changed = record.clone();
        changed.hold.as_mut().unwrap().slots.pop();
        assert!(changed.validate().is_err(), "The approval binds every proposed time");
        let mut invited = proposal.hold_draft(false, None).unwrap();
        invited.attendees = crate::attendees::parse_input("alex@example.com").unwrap();
        assert!(crate::event_creation::Record::blockers("owner".into(), proposal.id.clone(), invited, proposal.candidates.clone()).is_err());
        let mut teams = proposal.hold_draft(false, None).unwrap();
        teams.teams = true;
        assert!(crate::event_creation::Record::blockers("owner".into(), proposal.id.clone(), teams, proposal.candidates.clone()).is_err());
        let normal = hold_record(false).1;
        assert_ne!(normal.id, record.id, "Privacy is part of the approval");
    }

    fn blocker_fake() -> (Fake, crate::scheduling::Blocker) {
        let operation = manual_operation(Change::Delete, true);
        let mut fake = Fake::new(&operation);
        fake.current.title = "BLOCKER: Pilot kickoff".into();
        fake.current.extra.insert("type".into(), json!("singleInstance"));
        fake.current.extra.insert("transactionId".into(), json!("approval-blocker-0"));
        let blocker = crate::scheduling::Blocker {
            start: fake.current.start, end: fake.current.end, title: fake.current.title.clone(),
            transaction_id: "approval-blocker-0".into(), event_id: Some(fake.current.id.clone()),
            state: crate::scheduling::BlockerState::Releasing, message: String::new(),
        };
        (fake, blocker)
    }

    #[tokio::test]
    async fn releasing_deletes_only_the_exact_tomlook_blockers_once_through_the_verified_delete_path() {
        use crate::scheduling::{BlockerState, ReleaseRequest};
        let request = |blocker: &crate::scheduling::Blocker, account: &str| ReleaseRequest {
            proposal: "p".repeat(32), account: account.into(), blockers: vec![blocker.clone()],
        };
        let (fake, blocker) = blocker_fake();
        let result = release_blockers(&fake, &request(&blocker, "owner")).await;
        assert_eq!(result.outcomes[0].state, BlockerState::Released, "{}", result.outcomes[0].message);
        assert_eq!(fake.writes.load(Ordering::Relaxed), 1);
        for change in [
            (|event: &mut Event| { event.extra.insert("transactionId".into(), json!("someone-else")); }) as fn(&mut Event),
            |event| event.title = "Pilot kickoff".into(),
            |event| event.attendees = vec!["alex@example.com".into()],
            |event| { event.extra.insert("isOrganizer".into(), json!(false)); },
        ] {
            let (mut fake, blocker) = blocker_fake();
            change(&mut fake.current);
            let result = release_blockers(&fake, &request(&blocker, "owner")).await;
            assert_eq!(result.outcomes[0].state, BlockerState::Held, "{}", result.outcomes[0].message);
            assert_eq!(fake.writes.load(Ordering::Relaxed), 0, "Only Tomlook's own BLOCKER is ever deleted");
        }
        let (fake, blocker) = blocker_fake();
        assert_eq!(release_blockers(&fake, &request(&blocker, "someone")).await.outcomes[0].state, BlockerState::Held);
        assert_eq!(fake.writes.load(Ordering::Relaxed), 0);
        let (mut fake, blocker) = blocker_fake();
        fake.rejection = Some(SubmissionError::Rejected(409));
        let result = release_blockers(&fake, &request(&blocker, "owner")).await;
        assert_eq!(result.outcomes[0].state, BlockerState::Held);
        assert!(result.outcomes[0].message.contains("HTTP 409"));
        let (mut fake, blocker) = blocker_fake();
        fake.rejection = Some(SubmissionError::Unknown);
        let result = release_blockers(&fake, &request(&blocker, "owner")).await;
        assert_eq!(result.outcomes[0].state, BlockerState::ReleaseReview);
        assert_eq!(fake.writes.load(Ordering::Relaxed), 1, "Uncertain deletions are never repeated");
        let (fake, blocker) = blocker_fake();
        fake.removed.store(true, Ordering::Relaxed);
        let result = release_blockers(&fake, &request(&blocker, "owner")).await;
        assert_eq!(result.outcomes[0].state, BlockerState::Released);
        assert_eq!(fake.writes.load(Ordering::Relaxed), 0, "Already deleted in Outlook");
        let (fake, mut blocker) = blocker_fake();
        blocker.event_id = None;
        assert!(release_blockers(&fake, &request(&blocker, "owner")).await.outcomes.is_empty());
    }
}
