//! `taildrop inbox`: list, accept, reject, and watch pending incoming drops.

use serde::Serialize;
use serde_json::{Value, json};
use taildrop_core::control::{ControlClient, ControlEvent};
use taildrop_core::protocol::format_bytes;
use uuid::Uuid;

use super::AppContext;
use crate::cli::{InboxArgs, InboxCommand};
use crate::exit::{CliError, CliResult};

pub async fn run(ctx: &AppContext, args: InboxArgs) -> CliResult<()> {
    match args.command.unwrap_or(InboxCommand::List) {
        InboxCommand::List => list(ctx).await,
        InboxCommand::Accept { offer_id, all } => {
            accept_or_reject(ctx, "accept", offer_id.as_deref(), all).await
        }
        InboxCommand::Reject { offer_id, all } => {
            accept_or_reject(ctx, "reject", offer_id.as_deref(), all).await
        }
        InboxCommand::Watch => watch(ctx).await,
    }
}

pub(super) async fn connect_client(ctx: &AppContext) -> CliResult<ControlClient> {
    ControlClient::connect(&ctx.control_socket_path())
        .await
        .map_err(|_| {
            CliError::unavailable("no running Taildrop daemon found")
                .with_hint("start one with `taildrop daemon` or `taildrop service start`")
        })
}

pub(super) fn serialize_items<T: Serialize>(items: &[T]) -> CliResult<Vec<Value>> {
    items
        .iter()
        .map(|item| {
            serde_json::to_value(item)
                .map_err(|err| CliError::general(format!("failed to encode item: {err}")))
        })
        .collect()
}

async fn fetch_inbox(client: &mut ControlClient) -> CliResult<Vec<Value>> {
    let items = client
        .list_inbox()
        .await
        .map_err(|err| CliError::general(err.context("failed to list inbox")))?;
    serialize_items(&items)
}

async fn count_pending(client: &mut ControlClient) -> CliResult<usize> {
    let status = client
        .status()
        .await
        .map_err(|err| CliError::general(err.context("failed to read daemon status")))?;
    Ok(status.pending_inbox)
}

/// One reply can't hold every offer when several are huge.
fn note_unlisted(ctx: &AppContext, pending: usize, listed: usize) {
    if pending > listed && !ctx.output.quiet() {
        eprintln!(
            "note: {} more pending offers don't fit in this list; they show up once others are handled",
            pending - listed
        );
    }
}

/// Up to `count` offers of a newest-first listing that aren't handled yet, oldest first: newer
/// ones may have arrived since the command started.
fn left_out(listed: Vec<Uuid>, handled: &[Uuid], count: usize) -> Vec<Uuid> {
    listed
        .into_iter()
        .rev()
        .filter(|id| !handled.contains(id))
        .take(count)
        .collect()
}

async fn list(ctx: &AppContext) -> CliResult<()> {
    let mut client = connect_client(ctx).await?;
    let pending = count_pending(&mut client).await?;
    let values = fetch_inbox(&mut client).await?;
    note_unlisted(ctx, pending, values.len());

    if ctx.output.is_json() {
        return ctx.output.print_json(&values);
    }
    if ctx.output.is_ndjson() {
        for value in &values {
            ctx.output.print_ndjson(value)?;
        }
        return Ok(());
    }

    let rows: Vec<Vec<String>> = values
        .iter()
        .map(|value| {
            vec![
                item_offer_id(value).unwrap_or_default(),
                item_sender(value).unwrap_or_default(),
                item_kind(value),
                item_summary(value),
            ]
        })
        .collect();
    ctx.output
        .print_table(&["OFFER ID", "SENDER", "KIND", "SUMMARY"], &rows);
    Ok(())
}

async fn accept_or_reject(
    ctx: &AppContext,
    action: &str,
    offer_id: Option<&str>,
    all: bool,
) -> CliResult<()> {
    match (offer_id, all) {
        (None, false) => {
            return Err(
                CliError::usage("provide an offer id or --all").with_hint(format!(
                    "pass an offer id, or `--all` to {action} every pending offer"
                )),
            );
        }
        (Some(_), true) => {
            return Err(CliError::usage(
                "provide either an offer id or --all, not both",
            ));
        }
        _ => {}
    }

    let mut client = connect_client(ctx).await?;

    let single = offer_id.is_some();
    let pending = if all {
        count_pending(&mut client).await?
    } else {
        0
    };
    let mut ids: Vec<Uuid> = if all {
        let values = fetch_inbox(&mut client).await?;
        values.iter().filter_map(extract_offer_uuid).collect()
    } else {
        let raw = offer_id.unwrap_or_default().trim();
        if raw.is_empty() {
            return Err(CliError::usage("offer id cannot be empty"));
        }
        match Uuid::parse_str(raw) {
            Ok(id) => vec![id],
            Err(_) => {
                let values = fetch_inbox(&mut client).await?;
                let needle = raw.to_ascii_lowercase();
                let matches: Vec<Uuid> = values
                    .iter()
                    .filter_map(extract_offer_uuid)
                    .filter(|id| id.to_string().starts_with(&needle))
                    .collect();
                match matches.len() {
                    1 => vec![matches[0]],
                    0 => {
                        return Err(CliError::usage(format!(
                            "no pending inbox offer matches '{raw}'"
                        ))
                        .with_hint("run `taildrop inbox list` to see pending offer ids"));
                    }
                    _ => {
                        return Err(CliError::usage(format!(
                            "offer id prefix '{raw}' is ambiguous ({} matches)",
                            matches.len()
                        ))
                        .with_hint("provide a longer prefix or the full offer id"));
                    }
                }
            }
        }
    };

    if ctx.dry_run && all {
        note_unlisted(ctx, pending, ids.len());
    }
    let mut done = 0;
    while !ctx.dry_run && done < ids.len() {
        for id in &ids[done..] {
            let result = if action == "accept" {
                client.accept_offer(*id).await
            } else {
                client.reject_offer(*id).await
            };
            if let Err(err) = result {
                return Err(CliError::general(
                    err.context(format!("failed to {action} offer {id}")),
                ));
            }
        }
        done = ids.len();
        // Offers left out of the listing show up now. Stopping at the initial count leaves alone
        // those that arrive meanwhile.
        if done < pending {
            let values = fetch_inbox(&mut client).await.map_err(|err| {
                err.with_hint(format!("{done} of {pending} offers were already handled"))
            })?;
            let listed = values.iter().filter_map(extract_offer_uuid).collect();
            ids.extend(left_out(listed, &ids, pending - done));
        }
    }

    let id_strings: Vec<String> = ids.iter().map(|id| id.to_string()).collect();
    let payload = if single && id_strings.len() == 1 {
        json!({
            "action": action,
            "offer_id": &id_strings[0],
            "offer_ids": &id_strings,
            "count": id_strings.len(),
            "dry_run": ctx.dry_run,
        })
    } else {
        json!({
            "action": action,
            "offer_ids": &id_strings,
            "count": id_strings.len(),
            "dry_run": ctx.dry_run,
        })
    };

    if ctx.output.is_json() {
        ctx.output.print_json(&payload)?;
    } else if ctx.output.is_ndjson() {
        ctx.output.print_ndjson(&payload)?;
    } else {
        let mut pairs: Vec<(&str, String)> = vec![("Action", action.to_string())];
        if single && id_strings.len() == 1 {
            pairs.push(("Offer ID", id_strings[0].clone()));
        } else {
            pairs.push(("Count", id_strings.len().to_string()));
            for id in &id_strings {
                pairs.push(("Offer ID", id.clone()));
            }
        }
        if ctx.dry_run {
            pairs.push(("Dry Run", "true".to_string()));
        }
        ctx.output.print_kv(&pairs);
    }
    Ok(())
}

async fn watch(ctx: &AppContext) -> CliResult<()> {
    let client = connect_client(ctx).await?;
    let mut stream = client
        .subscribe_events()
        .await
        .map_err(|err| CliError::general(err.context("failed to subscribe to daemon events")))?;

    let ctrl_c = tokio::signal::ctrl_c();
    tokio::pin!(ctrl_c);
    let json_lines = ctx.output.is_json() || ctx.output.is_ndjson();

    loop {
        tokio::select! {
            _ = &mut ctrl_c => {
                return Ok(());
            }
            event = stream.next_event() => {
                match event {
                    Ok(Some(event)) => {
                        if json_lines {
                            ctx.output.print_ndjson(&event)?;
                        } else {
                            println!("{}", format_event_human(&event)?);
                        }
                    }
                    Ok(None) => return Ok(()),
                    Err(err) => {
                        return Err(CliError::general(err.context("daemon event stream failed")));
                    }
                }
            }
        }
    }
}

fn format_event_human(event: &ControlEvent) -> CliResult<String> {
    let value = serde_json::to_value(event)
        .map_err(|err| CliError::general(format!("failed to encode event: {err}")))?;
    Ok(format_event_value(&value))
}

fn format_event_value(value: &Value) -> String {
    let mut event_name = None;
    if let Some(obj) = value.as_object() {
        if let Some(name) = lookup_str_in_map(obj, &["event", "type", "kind"]) {
            event_name = Some(name);
        } else if obj.len() == 1
            && let Some((key, _)) = obj.iter().next()
        {
            event_name = Some(key.clone());
        }
    }
    let name = normalize_event_name(event_name.as_deref().unwrap_or("event"));

    let mut parts = vec![name];
    if let Some(offer_id) = fact_str(value, &["offer_id"]) {
        parts.push(format!("offer_id={offer_id}"));
    }
    if let Some(direction) = fact_str(value, &["direction"]) {
        parts.push(format!("direction={direction}"));
    }
    if let Some(from) = fact_str(value, &["from", "sender_name", "peer_name", "peer"]) {
        parts.push(format!("from={from}"));
    }
    if let Some(kind) = fact_str(value, &["kind", "payload_kind"]) {
        parts.push(format!("kind={kind}"));
    } else if let Some(offer) = fact_value(value, &["offer"]) {
        let kind = item_kind(&offer);
        if kind != "-" {
            parts.push(format!("kind={kind}"));
        }
    }
    if let Some(status) = fact_value(value, &["status"]) {
        parts.push(format!("status={}", render_status(&status)));
    }
    if let Some(summary) = fact_str(value, &["summary"]) {
        parts.push(format!("summary={summary}"));
    } else if let Some(offer) = fact_value(value, &["offer"]) {
        let summary = item_summary(&offer);
        if !summary.is_empty() {
            parts.push(format!("summary={summary}"));
        }
    } else if fact_value(value, &["payload"]).is_some() {
        let summary = item_summary(value);
        if !summary.is_empty() {
            parts.push(format!("summary={summary}"));
        }
    }
    if let Some(count) = fact_str(value, &["count"]) {
        parts.push(format!("count={count}"));
    }
    if let Some(file_name) = fact_str(value, &["file_name", "file"]) {
        parts.push(format!("file={file_name}"));
    }
    if let Some(transferred) = fact_str(value, &["transferred_bytes"])
        && let Some(total) = fact_str(value, &["total_bytes"])
    {
        parts.push(format!("{transferred}/{total} bytes"));
    }
    if let Some(saved) = fact_str_list(value, &["saved_paths", "saved"]) {
        parts.push(format!("saved={}", saved.join(",")));
    }
    if let Some(error) = fact_str(value, &["error", "message"]) {
        parts.push(format!("error={error}"));
    }
    parts.join(" ")
}

fn normalize_event_name(name: &str) -> String {
    let mut out = String::new();
    for (index, ch) in name.chars().enumerate() {
        if ch.is_uppercase() {
            if index > 0 {
                out.push('_');
            }
            for lower in ch.to_lowercase() {
                out.push(lower);
            }
        } else if ch == '-' || ch == ' ' {
            out.push('_');
        } else {
            out.push(ch);
        }
    }
    out
}

fn fact_value(value: &Value, keys: &[&str]) -> Option<Value> {
    if let Some(obj) = value.as_object() {
        if let Some(found) = lookup_map_key(obj, keys)
            && !found.is_null()
        {
            return Some(found.clone());
        }
        for nested_key in ["data", "event", "details", "offer"] {
            if let Some(nested) = obj.get(nested_key) {
                if let Some(found) = fact_value(nested, keys) {
                    return Some(found);
                }
                if let Some(inner_obj) = nested.as_object()
                    && let Some(found) = lookup_map_key(inner_obj, keys)
                    && !found.is_null()
                {
                    return Some(found.clone());
                }
            }
        }
        if obj.len() == 1
            && let Some((_, inner)) = obj.iter().next()
            && inner.is_object()
        {
            return fact_value(inner, keys);
        }
    }
    None
}

fn fact_str(value: &Value, keys: &[&str]) -> Option<String> {
    fact_value(value, keys).and_then(|v| value_to_string(&v))
}

fn fact_str_list(value: &Value, keys: &[&str]) -> Option<Vec<String>> {
    let found = fact_value(value, keys)?;
    let array = found.as_array()?;
    let items: Vec<String> = array.iter().filter_map(value_to_string).collect();
    if items.is_empty() { None } else { Some(items) }
}

fn lookup_map_key<'a>(obj: &'a serde_json::Map<String, Value>, keys: &[&str]) -> Option<&'a Value> {
    for key in keys {
        if let Some(value) = obj.get(*key) {
            return Some(value);
        }
    }
    None
}

fn lookup_str_in_map(obj: &serde_json::Map<String, Value>, keys: &[&str]) -> Option<String> {
    lookup_map_key(obj, keys).and_then(value_to_string)
}

fn value_to_string(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        Value::Null => None,
        other => serde_json::to_string(other).ok(),
    }
}

pub(super) fn item_offer_id(value: &Value) -> Option<String> {
    item_field_str(value, &["offer_id", "id"])
}

fn extract_offer_uuid(value: &Value) -> Option<Uuid> {
    let raw = item_offer_id(value)?;
    Uuid::parse_str(&raw).ok()
}

pub(super) fn item_sender(value: &Value) -> Option<String> {
    item_field_str(
        value,
        &["sender_name", "sender", "peer_name", "peer", "from"],
    )
}

pub(super) fn item_field_str(value: &Value, keys: &[&str]) -> Option<String> {
    if let Some(obj) = value.as_object() {
        for key in keys {
            if let Some(found) = obj.get(*key).and_then(value_to_string) {
                return Some(found);
            }
        }
    }
    None
}

pub(super) fn item_kind(value: &Value) -> String {
    if let Some(kind) = item_field_str(value, &["kind", "payload_kind"]) {
        return kind.to_ascii_lowercase();
    }
    if let Some(payload) = value.get("payload") {
        return payload_kind(payload);
    }
    "-".to_string()
}

fn payload_kind(payload: &Value) -> String {
    if let Some(s) = payload.as_str() {
        return s.to_string();
    }
    let Some(obj) = payload.as_object() else {
        return "-".to_string();
    };
    if let Some(kind) = lookup_str_in_map(obj, &["type", "kind", "payload_type"]) {
        return kind.to_ascii_lowercase();
    }
    if obj.contains_key("text") {
        return "text".to_string();
    }
    if obj.contains_key("url") {
        return "link".to_string();
    }
    if obj.contains_key("files") {
        return "files".to_string();
    }
    if obj.len() == 1
        && let Some((key, _)) = obj.iter().next()
    {
        return key.to_ascii_lowercase();
    }
    "-".to_string()
}

pub(super) fn item_summary(value: &Value) -> String {
    if let Some(summary) = item_field_str(value, &["summary", "preview"]) {
        return summary;
    }
    if let Some(payload) = value.get("payload")
        && let Some(summary) = payload_summary(payload)
    {
        return summary;
    }
    String::new()
}

fn payload_summary(payload: &Value) -> Option<String> {
    if let Some(s) = payload.as_str() {
        return Some(s.to_string());
    }
    let obj = payload.as_object()?;
    if let Some(text) = obj.get("text").and_then(Value::as_str) {
        let mut preview: String = text.chars().take(80).collect();
        if text.chars().count() > 80 {
            preview.push('…');
        }
        return Some(preview);
    }
    if let Some(url) = obj.get("url").and_then(Value::as_str) {
        if let Some(title) = obj.get("title").and_then(Value::as_str) {
            return Some(format!("{title} ({url})"));
        }
        return Some(url.to_string());
    }
    if let Some(files) = obj.get("files").and_then(Value::as_array) {
        if files.len() == 1 {
            let file = &files[0];
            let name = file.get("name").and_then(Value::as_str).unwrap_or("file");
            let size = file.get("size").and_then(Value::as_u64).unwrap_or(0);
            return Some(format!("{name} ({})", format_bytes(size)));
        }
        let total: u64 = files
            .iter()
            .filter_map(|file| file.get("size").and_then(Value::as_u64))
            .sum();
        return Some(format!("{} files ({})", files.len(), format_bytes(total)));
    }
    if obj.len() == 1
        && let Some((_, inner)) = obj.iter().next()
    {
        return payload_summary(inner);
    }
    None
}

pub(super) fn render_status(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Null => "-".to_string(),
        Value::Object(obj) => {
            if let Some(status) = lookup_str_in_map(obj, &["status", "state", "type"]) {
                return status;
            }
            if obj.len() == 1
                && let Some((key, inner)) = obj.iter().next()
            {
                match inner {
                    Value::Null => return key.clone(),
                    Value::String(detail) => return format!("{key}: {detail}"),
                    Value::Object(fields) => {
                        if let (Some(transferred), Some(total)) = (
                            fields.get("transferred").and_then(Value::as_u64),
                            fields.get("total").and_then(Value::as_u64),
                        ) {
                            return format!("{key} ({transferred}/{total} bytes)");
                        }
                        if let Some(detail) = fields.get("error").and_then(value_to_string) {
                            return format!("{key}: {detail}");
                        }
                        return key.clone();
                    }
                    _ => return key.clone(),
                }
            }
            serde_json::to_string(value).unwrap_or_else(|_| "-".to_string())
        }
        other => value_to_string(other).unwrap_or_else(|| "-".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offers_that_arrived_meanwhile_are_not_taken_for_left_out_ones() {
        let [arrived, old, oldest, handled] = [1, 2, 3, 4].map(Uuid::from_u128);
        let listed = vec![arrived, handled, old, oldest];
        assert_eq!(left_out(listed, &[handled], 2), [oldest, old]);
    }
}
