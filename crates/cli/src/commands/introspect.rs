//! `taildrop cli search` and `taildrop schema`: discover CLI commands and introspect
//! machine-readable command schemas using clap's command tree.

use clap::{ArgAction, Command, CommandFactory};
use serde::Serialize;

use super::AppContext;
use crate::cli::{Cli, CliMetaArgs, CliMetaCommand, SchemaArgs};
use crate::exit::{CliError, CliResult};

#[derive(Debug, Clone, Serialize)]
struct ArgInfo {
    id: String,
    long: Option<String>,
    short: Option<char>,
    required: bool,
    positional: bool,
    takes_value: bool,
    multiple: bool,
    default_values: Vec<String>,
    possible_values: Vec<String>,
    help: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct SchemaNode {
    name: String,
    path: Vec<String>,
    version: String,
    about: Option<String>,
    args: Vec<ArgInfo>,
    subcommands: Vec<SchemaNode>,
}

#[derive(Debug, Clone, Serialize)]
struct SearchHit {
    name: String,
    path: Vec<String>,
    about: Option<String>,
    score: u32,
    args: Vec<ArgInfo>,
    subcommands: Vec<String>,
}

pub fn run_cli_meta(ctx: &AppContext, args: CliMetaArgs) -> CliResult<()> {
    match args.command {
        CliMetaCommand::Search { query, limit } => search(ctx, &query, limit),
    }
}

pub fn run_schema(ctx: &AppContext, args: SchemaArgs) -> CliResult<()> {
    let mut root = Cli::command();
    root.build();

    let version = root
        .get_version()
        .map(str::to_string)
        .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string());

    let (start, full_path) = resolve_command(&root, &args.command)?;
    let parent_path = &full_path[..full_path.len().saturating_sub(1)];
    let node = build_node(start, parent_path, &version);

    if ctx.output.is_ndjson() {
        ctx.output.print_ndjson(&node)
    } else {
        ctx.output.print_json(&node)
    }
}

fn search(ctx: &AppContext, query: &[String], limit: usize) -> CliResult<()> {
    let terms = tokenize(query);
    if terms.is_empty() {
        return Err(CliError::usage("missing search query")
            .with_hint("pass one or more words, e.g. `taildrop cli search send file`"));
    }

    let mut root = Cli::command();
    root.build();
    let version = root
        .get_version()
        .map(str::to_string)
        .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string());
    let tree = build_node(&root, &[], &version);

    let mut hits = Vec::new();
    flatten_for_search(&tree, &mut hits);
    for hit in &mut hits {
        hit.score = score_hit(hit, &terms);
    }
    hits.retain(|hit| hit.score > 0);
    hits.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.name.cmp(&b.name)));
    hits.truncate(limit);

    if ctx.output.is_json() {
        return ctx.output.print_json(&hits);
    }
    if ctx.output.is_ndjson() {
        for hit in &hits {
            ctx.output.print_ndjson(hit)?;
        }
        return Ok(());
    }

    let rows: Vec<Vec<String>> = hits
        .iter()
        .map(|hit| {
            vec![
                hit.name.clone(),
                hit.score.to_string(),
                hit.about.clone().unwrap_or_default(),
            ]
        })
        .collect();
    ctx.output
        .print_table(&["COMMAND", "SCORE", "ABOUT"], &rows);
    Ok(())
}

fn tokenize(query: &[String]) -> Vec<String> {
    let mut terms: Vec<String> = Vec::new();
    for part in query {
        for term in part
            .to_lowercase()
            .split(|c: char| !c.is_alphanumeric())
            .filter(|term| !term.is_empty())
        {
            if !terms.iter().any(|existing| existing == term) {
                terms.push(term.to_string());
            }
        }
    }
    terms
}

fn score_hit(hit: &SearchHit, terms: &[String]) -> u32 {
    let name = hit.name.to_lowercase();
    let about = hit.about.as_deref().unwrap_or("").to_lowercase();
    let args_blob = hit
        .args
        .iter()
        .map(|arg| {
            let mut text = String::new();
            text.push_str(&arg.id);
            if let Some(long) = &arg.long {
                text.push(' ');
                text.push_str(long);
            }
            if let Some(help) = &arg.help {
                text.push(' ');
                text.push_str(help);
            }
            text
        })
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();

    let mut score = 0u32;
    for term in terms {
        if name.contains(term.as_str()) {
            score += 3;
        }
        if about.contains(term.as_str()) {
            score += 2;
        }
        if args_blob.contains(term.as_str()) {
            score += 1;
        }
    }
    score
}

fn flatten_for_search(node: &SchemaNode, out: &mut Vec<SearchHit>) {
    for child in &node.subcommands {
        out.push(SearchHit {
            name: child.name.clone(),
            path: child.path.clone(),
            about: child.about.clone(),
            score: 0,
            args: child.args.clone(),
            subcommands: child
                .subcommands
                .iter()
                .map(|sub| sub.name.clone())
                .collect(),
        });
        flatten_for_search(child, out);
    }
}

fn resolve_command<'a>(
    root: &'a Command,
    segments: &[String],
) -> CliResult<(&'a Command, Vec<String>)> {
    let mut current = root;
    let mut path = vec![current.get_name().to_string()];
    let mut remaining = segments;

    if let Some((first, rest)) = remaining.split_first()
        && first == current.get_name()
    {
        remaining = rest;
    }

    for segment in remaining {
        let next = current.get_subcommands().find(|sub| {
            sub.get_name() != "help"
                && (sub.get_name() == segment.as_str()
                    || sub.get_all_aliases().any(|alias| alias == segment.as_str()))
        });
        match next {
            Some(command) => {
                path.push(command.get_name().to_string());
                current = command;
            }
            None => {
                let attempted = format!("{} {segment}", path.join(" "));
                let available: Vec<&str> = current
                    .get_subcommands()
                    .filter(|sub| sub.get_name() != "help")
                    .map(|sub| sub.get_name())
                    .collect();
                let hint = if available.is_empty() {
                    format!("`{}` has no subcommands", path.join(" "))
                } else {
                    format!("available subcommands: {}", available.join(", "))
                };
                return Err(
                    CliError::usage(format!("unknown command '{attempted}'")).with_hint(hint)
                );
            }
        }
    }

    Ok((current, path))
}

fn build_node(cmd: &Command, parent: &[String], version: &str) -> SchemaNode {
    let path = if parent.is_empty() {
        vec![cmd.get_name().to_string()]
    } else {
        let mut path = parent.to_vec();
        path.push(cmd.get_name().to_string());
        path
    };
    let name = path.join(" ");
    let subcommands = cmd
        .get_subcommands()
        .filter(|sub| sub.get_name() != "help")
        .map(|sub| build_node(sub, &path, version))
        .collect();

    SchemaNode {
        name,
        path,
        version: version.to_string(),
        about: cmd.get_about().map(|about| about.to_string()),
        args: cmd
            .get_arguments()
            .filter(|arg| !matches!(arg.get_id().as_str(), "help" | "version"))
            .map(arg_info)
            .collect(),
        subcommands,
    }
}

fn arg_info(arg: &clap::Arg) -> ArgInfo {
    let takes_value = arg.get_action().takes_values();
    let multiple = matches!(arg.get_action(), ArgAction::Append)
        || arg
            .get_num_args()
            .is_some_and(|range| range.max_values() > 1);

    ArgInfo {
        id: arg.get_id().as_str().to_string(),
        long: arg.get_long().map(str::to_string),
        short: arg.get_short(),
        required: arg.is_required_set(),
        positional: arg.is_positional(),
        takes_value,
        multiple,
        default_values: arg
            .get_default_values()
            .iter()
            .map(|value| value.to_string_lossy().into_owned())
            .collect(),
        possible_values: arg
            .get_possible_values()
            .into_iter()
            .map(|value| value.get_name().to_string())
            .collect(),
        help: arg.get_help().map(|help| help.to_string()),
    }
}
