//! Output formatting and terminal capabilities for the CLI.

use std::env;
use std::fmt;
use std::io::{IsTerminal, Write};

use clap::ValueEnum;
use serde::Serialize;

use crate::exit::{CliError, CliResult};

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum OutputFormat {
    Auto,
    Table,
    Json,
    Ndjson,
    Plain,
}

impl fmt::Display for OutputFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let value = match self {
            OutputFormat::Auto => "auto",
            OutputFormat::Table => "table",
            OutputFormat::Json => "json",
            OutputFormat::Ndjson => "ndjson",
            OutputFormat::Plain => "plain",
        };
        f.write_str(value)
    }
}

impl Default for OutputFormat {
    fn default() -> Self {
        OutputFormat::Auto
    }
}

impl OutputFormat {
    fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(OutputFormat::Auto),
            "table" => Some(OutputFormat::Table),
            "json" => Some(OutputFormat::Json),
            "ndjson" => Some(OutputFormat::Ndjson),
            "plain" => Some(OutputFormat::Plain),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResolvedFormat {
    Table,
    Json,
    Ndjson,
    Plain,
}

#[derive(Clone, Debug)]
pub struct OutputContext {
    resolved: ResolvedFormat,
    quiet: bool,
    use_color: bool,
    use_stderr_color: bool,
}

impl OutputContext {
    pub fn new(
        format: OutputFormat,
        json_flag: bool,
        quiet: bool,
        no_color: bool,
        config_format: Option<&str>,
        config_color: Option<&str>,
    ) -> Self {
        let stdout_is_tty = std::io::stdout().is_terminal();
        let stderr_is_tty = std::io::stderr().is_terminal();

        let config_format = config_format.and_then(OutputFormat::parse);
        let chosen = if json_flag {
            OutputFormat::Json
        } else if format != OutputFormat::Auto {
            format
        } else if let Some(cfg) = config_format.filter(|f| *f != OutputFormat::Auto) {
            cfg
        } else if stdout_is_tty {
            OutputFormat::Table
        } else {
            OutputFormat::Plain
        };

        let resolved = match chosen {
            OutputFormat::Auto | OutputFormat::Table => ResolvedFormat::Table,
            OutputFormat::Json => ResolvedFormat::Json,
            OutputFormat::Ndjson => ResolvedFormat::Ndjson,
            OutputFormat::Plain => ResolvedFormat::Plain,
        };

        let config_color = config_color.map(|value| value.trim().to_ascii_lowercase());
        let use_color = compute_use_color(no_color, config_color.as_deref(), stdout_is_tty);
        let use_stderr_color = compute_use_color(no_color, config_color.as_deref(), stderr_is_tty);

        Self {
            resolved,
            quiet,
            use_color,
            use_stderr_color,
        }
    }

    pub fn resolved_format(&self) -> ResolvedFormat {
        self.resolved
    }

    pub fn is_json(&self) -> bool {
        self.resolved_format() == ResolvedFormat::Json
    }

    pub fn is_ndjson(&self) -> bool {
        self.resolved_format() == ResolvedFormat::Ndjson
    }

    pub fn is_plain(&self) -> bool {
        self.resolved_format() == ResolvedFormat::Plain
    }

    pub fn is_tty_stderr(&self) -> bool {
        std::io::stderr().is_terminal()
    }

    pub fn quiet(&self) -> bool {
        self.quiet
    }

    #[allow(dead_code)]
    pub fn use_color(&self) -> bool {
        self.use_color
    }

    pub fn use_stderr_color(&self) -> bool {
        self.use_stderr_color
    }

    pub fn print_json<T: Serialize>(&self, value: &T) -> CliResult<()> {
        let text = serde_json::to_string_pretty(value)
            .map_err(|err| CliError::general(anyhow::Error::new(err)))?;
        write_stdout(&format!("{text}\n"))
    }

    pub fn print_ndjson<T: Serialize>(&self, value: &T) -> CliResult<()> {
        let text = serde_json::to_string(value)
            .map_err(|err| CliError::general(anyhow::Error::new(err)))?;
        write_stdout(&format!("{text}\n"))
    }

    pub fn print_table(&self, headers: &[&str], rows: &[Vec<String>]) {
        if self.is_plain() {
            let mut out = String::new();
            for row in rows {
                out.push_str(&row.join("\t"));
                out.push('\n');
            }
            let _ = write_stdout(&out);
            return;
        }

        let mut widths: Vec<usize> = headers.iter().map(|h| h.chars().count()).collect();
        widths.resize(headers.len().max(1), 0);
        for row in rows {
            for (i, cell) in row.iter().enumerate() {
                if i < widths.len() {
                    widths[i] = widths[i].max(cell.chars().count());
                }
            }
        }

        let mut out = String::new();
        if !headers.is_empty() {
            let line = format_cells(
                &headers.iter().map(|h| (*h).to_string()).collect::<Vec<_>>(),
                &widths,
            );
            out.push_str(&line);
            out.push('\n');
        }
        for row in rows {
            out.push_str(&format_cells(row, &widths));
            out.push('\n');
        }
        let _ = write_stdout(&out);
    }

    pub fn print_kv(&self, pairs: &[(&str, String)]) {
        let mut out = String::new();
        if self.is_plain() {
            for (key, value) in pairs {
                out.push_str(key);
                out.push('\t');
                out.push_str(value);
                out.push('\n');
            }
        } else {
            let width = pairs
                .iter()
                .map(|(key, _)| key.chars().count())
                .max()
                .unwrap_or(0);
            for (key, value) in pairs {
                let pad = width.saturating_sub(key.chars().count()) + 2;
                out.push_str(key);
                out.push(':');
                out.push_str(&" ".repeat(pad));
                out.push_str(value);
                out.push('\n');
            }
        }
        let _ = write_stdout(&out);
    }

    pub fn status_line(&self, msg: &str) {
        if self.quiet {
            return;
        }
        let mut err = std::io::stderr().lock();
        let _ = writeln!(err, "{msg}");
        let _ = err.flush();
    }

    pub fn print_error(&self, err: &CliError) {
        if self.is_json() || self.is_ndjson() {
            let payload = serde_json::json!({
                "error": {
                    "code": err.code(),
                    "message": err.message(),
                    "hint": err.hint(),
                }
            });
            if let Ok(line) = serde_json::to_string(&payload) {
                let mut stderr = std::io::stderr().lock();
                let _ = writeln!(stderr, "{line}");
                let _ = stderr.flush();
            }
            return;
        }

        let mut stderr = std::io::stderr().lock();
        let _ = writeln!(stderr, "error: {}", err.message());
        if let Some(hint) = err.hint() {
            let _ = writeln!(stderr, "hint: {hint}");
        }
        let _ = stderr.flush();
    }
}

fn compute_use_color(no_color: bool, config_color: Option<&str>, is_tty: bool) -> bool {
    if no_color
        || env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty())
        || config_color == Some("never")
    {
        return false;
    }
    if config_color == Some("always") {
        return true;
    }
    if let Ok(force) = env::var("CLICOLOR_FORCE")
        && !force.is_empty()
        && force != "0"
    {
        return true;
    }
    if env::var("CLICOLOR").ok().as_deref() == Some("0") {
        return false;
    }
    is_tty
}

fn format_cells(cells: &[String], widths: &[usize]) -> String {
    let mut line = String::new();
    for (i, cell) in cells.iter().enumerate() {
        if i > 0 {
            line.push_str("  ");
        }
        let width = widths.get(i).copied().unwrap_or(0);
        let len = cell.chars().count();
        line.push_str(cell);
        if i + 1 < cells.len() && len < width {
            line.push_str(&" ".repeat(width - len));
        }
    }
    line
}

fn write_stdout(text: &str) -> CliResult<()> {
    let mut out = std::io::stdout().lock();
    out.write_all(text.as_bytes())?;
    out.flush()?;
    Ok(())
}
