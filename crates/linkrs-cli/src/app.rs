use crate::command::executor::CommandExecutor;
use crate::command::parser::{self};
use crate::command::script::{is_statement_complete, ScriptParser};
use crate::input::handler::{InputHandler, ReadKind};
use colored::Colorize;

use crate::session::SessionManager;
use crate::utils::error::Result;

#[derive(Debug, Default, Clone)]
pub struct RunOptions {
    pub database: Option<String>,
    pub command: Option<String>,
    pub file: Option<String>,
    pub format: Option<String>,
    pub config_format: Option<String>,
    pub quiet: bool,
    pub variables: Vec<String>,
    pub force: bool,
    pub single_transaction: bool,
    pub agent: Option<bool>,
    pub history_path: Option<String>,
}

/// Agent identifying environment variables shared with the reference shell.
pub const AGENT_ENV_VARS: &[&str] = &[
    "AI_AGENT",
    "AGENT",
    "CLAUDECODE",
    "CODEX_CI",
    "CODEX_SANDBOX",
    "CODEX_THREAD_ID",
    "CURSOR_AGENT",
    "GEMINI_CLI",
    "COPILOT_AGENT",
    "COPILOT_CLI",
    "COPILOT_AGENT_SESSION_ID",
];

fn env_forces_agent_on() -> bool {
    for name in ["LINKRS_AGENT_MODE", "LBUG_AGENT_MODE"] {
        if let Ok(value) = std::env::var(name) {
            let normalized = value.to_lowercase();
            if matches!(normalized.as_str(), "1" | "true" | "yes" | "on") {
                return true;
            }
        }
    }
    false
}

fn detect_agent_env() -> Option<String> {
    AGENT_ENV_VARS
        .iter()
        .find(|name| std::env::var_os(name).is_some_and(|value| !value.is_empty()))
        .map(|name| name.to_string())
}

/// Decide agent mode from the explicit preference, explicit format choices
/// and the surrounding environment. Returns the mode and the trigger.
pub fn detect_agent_mode(
    preference: Option<bool>,
    format_explicit: bool,
) -> (bool, Option<String>) {
    if let Some(forced) = preference {
        return (forced, None);
    }
    if env_forces_agent_on() {
        return (true, None);
    }
    if format_explicit {
        return (false, None);
    }
    match detect_agent_env() {
        Some(name) if !std::io::IsTerminal::is_terminal(&std::io::stdout()) => (true, Some(name)),
        _ => (false, None),
    }
}

fn report_error(executor: &CommandExecutor, error: &str) {
    if executor.formatter().agent_mode() {
        eprintln!("{}", executor.formatter().format_error_json("Error", error));
    } else {
        eprintln!("{}: {}", "ERROR".red().bold(), error);
    }
}

pub async fn run_with(
    session_mgr: &mut SessionManager,
    executor: &mut CommandExecutor,
    options: &RunOptions,
) -> Result<()> {
    let (agent_mode, trigger) =
        detect_agent_mode(options.agent, executor.formatter().format_is_explicit());
    executor.formatter_mut().set_agent_mode(agent_mode);

    if let Some(ref space) = options.database {
        match session_mgr.switch_space(space).await {
            Ok(()) => {
                if !options.quiet {
                    println!("Space changed to '{}'", space);
                }
            }
            Err(e) => {
                eprintln!(
                    "{}: Failed to switch to space '{}': {}",
                    "WARNING".yellow().bold(),
                    space,
                    e
                );
            }
        }
    }

    if !options.variables.is_empty() {
        for var_def in &options.variables {
            if let Some((name, value)) = var_def.split_once('=') {
                if let Some(session) = session_mgr.session_mut() {
                    session.set_variable(name.to_string(), value.to_string())?;
                }
            }
        }
    }

    if let Some(ref cmd) = options.command {
        for statement in ScriptParser::split_multi_statements(cmd) {
            let command = parser::parse_command(&statement);
            match executor.execute(command, session_mgr).await {
                Ok(_) => {}
                Err(e) => {
                    report_error(executor, &e.to_string());
                    if !options.force {
                        std::process::exit(1);
                    }
                }
            }
        }
        return Ok(());
    }

    if let Some(ref file) = options.file {
        let command =
            parser::Command::MetaCommand(parser::MetaCommand::ExecuteScript { path: file.clone() });
        match executor.execute(command, session_mgr).await {
            Ok(_) => {}
            Err(e) => {
                report_error(executor, &e.to_string());
                if !options.force {
                    std::process::exit(1);
                }
            }
        }
        return Ok(());
    }

    if agent_mode && !options.quiet {
        match trigger {
            Some(name) => eprintln!(
                "linkrs agent mode on: {} is set and stdout is not a terminal",
                name
            ),
            None => eprintln!("linkrs agent mode on"),
        }
    }

    run_repl(session_mgr, executor, options.history_path.clone()).await
}

fn rc_paths(history_path: Option<&str>) -> Vec<std::path::PathBuf> {
    let mut paths = Vec::new();
    if let Some(home) = dirs::home_dir() {
        paths.push(home.join(".linkrs").join("linkrsrc"));
    }
    paths.push(std::path::PathBuf::from(".linkrsrc"));
    if let Some(custom) = history_path {
        let custom = std::path::PathBuf::from(custom);
        if let Some(parent) = custom.parent() {
            let candidate = parent.join("linkrsrc");
            if !paths.contains(&candidate) {
                paths.push(candidate);
            }
        }
    }
    paths
}

async fn run_rc_file(
    executor: &mut CommandExecutor,
    session_mgr: &mut SessionManager,
    path: &std::path::Path,
) -> Result<()> {
    let content = match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(_) => return Ok(()),
    };
    println!("-- Processing: {}", path.display());
    let mut pending = String::new();
    for line in content.lines() {
        if pending.is_empty() && line.trim().is_empty() {
            continue;
        }
        if !pending.is_empty() {
            pending.push('\n');
        }
        pending.push_str(line);
        if !is_statement_complete(&pending) {
            continue;
        }
        let command = parser::parse_command(&pending);
        pending.clear();
        if let Err(e) = executor.execute(command, session_mgr).await {
            report_error(executor, &e.to_string());
        }
    }
    if !pending.trim().is_empty() {
        let command = parser::parse_command(&pending);
        if let Err(e) = executor.execute(command, session_mgr).await {
            report_error(executor, &e.to_string());
        }
    }
    Ok(())
}

pub async fn run_repl(
    session_mgr: &mut SessionManager,
    executor: &mut CommandExecutor,
    history_path: Option<String>,
) -> Result<()> {
    let mut input_handler = match history_path {
        Some(path) => InputHandler::with_history_path(std::path::PathBuf::from(path))?,
        None => InputHandler::new()?,
    };

    for path in rc_paths(
        input_handler
            .history_manager()
            .history_path()
            .as_os_str()
            .to_str(),
    ) {
        if path.exists() {
            run_rc_file(executor, session_mgr, &path).await?;
        }
    }

    let mut interrupted_once = false;
    loop {
        let prompt = session_mgr.prompt();

        let line = match input_handler.read_kind(&prompt)? {
            ReadKind::Line(line) => {
                interrupted_once = false;
                line
            }
            ReadKind::Interrupted => {
                if interrupted_once {
                    break;
                }
                interrupted_once = true;
                continue;
            }
            ReadKind::Eof => break,
        };

        if line.trim().is_empty() {
            continue;
        }

        let mut full_input = line;

        while !is_statement_complete(&full_input) {
            let cont_prompt = session_mgr.continuation_prompt();

            match input_handler.read_kind(&cont_prompt)? {
                ReadKind::Line(next_line) => {
                    full_input.push('\n');
                    full_input.push_str(&next_line);
                }
                ReadKind::Interrupted => {
                    interrupted_once = true;
                    full_input.clear();
                    break;
                }
                ReadKind::Eof => break,
            }
        }

        if full_input.is_empty() {
            continue;
        }

        if full_input.trim().eq_ignore_ascii_case("exit")
            || full_input.trim().eq_ignore_ascii_case("quit")
            || full_input.trim() == "\\q"
        {
            break;
        }

        input_handler.add_history(&full_input, session_mgr.current_space());

        if full_input.trim_start().starts_with('\\') {
            let command = parser::parse_command(&full_input);
            if let parser::Command::MetaCommand(parser::MetaCommand::History { action }) = command {
                match handle_history_action(&mut input_handler, executor, &action)? {
                    Some(retrieved) => {
                        let retrieved_command = parser::parse_command(&retrieved);
                        if let Err(e) = executor.execute(retrieved_command, session_mgr).await {
                            report_error(executor, &e.to_string());
                        }
                    }
                    None => {}
                }
                continue;
            }
            match executor.execute(command, session_mgr).await {
                Ok(should_exit) => {
                    if should_exit {
                        break;
                    }
                }
                Err(e) => {
                    report_error(executor, &e.to_string());
                }
            }
            continue;
        }

        let mut should_exit = false;
        for statement in ScriptParser::split_multi_statements(&full_input) {
            let command = parser::parse_command(&statement);
            match executor.execute(command, session_mgr).await {
                Ok(exit) => {
                    if !exit {
                        should_exit = true;
                        break;
                    }
                }
                Err(e) => {
                    report_error(executor, &e.to_string());
                }
            }
        }
        if should_exit {
            break;
        }
    }

    input_handler.save_history();
    let _ = session_mgr.disconnect().await;
    Ok(())
}

fn handle_history_action(
    input_handler: &mut InputHandler,
    executor: &mut CommandExecutor,
    action: &crate::command::parser::HistoryAction,
) -> Result<Option<String>> {
    use crate::command::parser::HistoryAction;
    match action {
        HistoryAction::Show { count } => {
            let entries = input_handler.history_manager().recent(count.unwrap_or(20));
            if entries.is_empty() {
                executor.write_output("(no history)")?;
            } else {
                let mut out = String::new();
                for entry in entries {
                    out.push_str(&format!("  {}  {}\n", entry.id, entry.command));
                }
                executor.write_output(out.trim_end())?;
            }
            Ok(None)
        }
        HistoryAction::Search { pattern } => {
            let entries = input_handler.history_manager().search(pattern);
            if entries.is_empty() {
                executor.write_output("(no matches)")?;
            } else {
                let mut out = String::new();
                for entry in entries {
                    out.push_str(&format!("  {}  {}\n", entry.id, entry.command));
                }
                executor.write_output(out.trim_end())?;
            }
            Ok(None)
        }
        HistoryAction::Clear => {
            input_handler.clear_history()?;
            executor.write_output("History cleared.")?;
            Ok(None)
        }
        HistoryAction::Exec { id } => {
            let command = input_handler
                .history_manager()
                .get_by_id(*id)
                .map(|entry| entry.command.clone());
            match command {
                Some(command) => {
                    if matches!(
                        parser::parse_command(&command),
                        parser::Command::MetaCommand(parser::MetaCommand::History {
                            action: HistoryAction::Exec { .. },
                        })
                    ) {
                        executor.write_output(
                            "Refusing to exec a history entry that is itself `\\history exec`.",
                        )?;
                        Ok(None)
                    } else {
                        Ok(Some(command))
                    }
                }
                None => {
                    executor.write_output(&format!("No history entry with ID {}", id))?;
                    Ok(None)
                }
            }
        }
    }
}
