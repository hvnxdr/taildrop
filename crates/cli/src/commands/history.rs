//! `taildrop history`: show recent sent and received drops from the running daemon.

use serde_json::Value;

use super::AppContext;
use super::inbox::{
    connect_client, item_field_str, item_offer_id, item_sender, item_summary, render_status,
    serialize_items,
};
use crate::cli::HistoryArgs;
use crate::exit::{CliError, CliResult};

pub async fn run(ctx: &AppContext, args: HistoryArgs) -> CliResult<()> {
    let mut client = connect_client(ctx).await?;
    let records = client
        .list_history(Some(args.limit))
        .await
        .map_err(|err| CliError::general(err))?;
    let values = serialize_items(&records)?;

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
                item_direction(value),
                item_sender(value).unwrap_or_default(),
                item_status(value),
                item_summary(value),
                item_offer_id(value).unwrap_or_default(),
            ]
        })
        .collect();
    ctx.output.print_table(
        &["DIRECTION", "PEER", "STATUS", "SUMMARY", "OFFER ID"],
        &rows,
    );
    Ok(())
}

fn item_direction(value: &Value) -> String {
    match item_field_str(value, &["direction"]) {
        Some(direction) => direction.to_ascii_lowercase(),
        None => "-".to_string(),
    }
}

fn item_status(value: &Value) -> String {
    if let Some(status) = value.get("status") {
        if !status.is_null() {
            return render_status(status);
        }
    }
    if let Some(status) = item_field_str(value, &["status", "state"]) {
        return status;
    }
    "-".to_string()
}
