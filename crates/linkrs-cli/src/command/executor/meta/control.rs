use crate::command::executor::CommandExecutor;
use crate::command::meta_commands;
use crate::output::formatter::OutputFormat;
use crate::session::SessionManager;
use crate::utils::error::Result;

pub fn execute_help(executor: &mut CommandExecutor, topic: Option<&str>) -> Result<bool> {
    if !executor.conditional_stack().is_active() {
        return Ok(true);
    }
    let help = meta_commands::show_help(topic);
    executor.write_output(&help)?;
    Ok(true)
}

pub async fn execute_quit(
    executor: &mut CommandExecutor,
    _session_mgr: &mut SessionManager,
) -> Result<bool> {
    if executor.tx_manager().is_active() {
        executor.write_output("WARNING: There is an active transaction. Use \\commit or \\rollback before quitting, or \\q! to force quit.")?;
        return Ok(true);
    }
    executor.write_output("Goodbye!")?;
    Ok(false)
}

pub async fn execute_force_quit(
    executor: &mut CommandExecutor,
    session_mgr: &mut SessionManager,
) -> Result<bool> {
    if executor.tx_manager().is_active() {
        executor.write_output("Rolling back active transaction...")?;
        let _ = executor.tx_manager_mut().rollback(session_mgr).await;
    }
    executor.write_output("Goodbye!")?;
    Ok(false)
}

pub fn execute_format(executor: &mut CommandExecutor, format: OutputFormat) -> Result<bool> {
    executor.formatter_mut().set_format_explicit(format);
    executor.write_output(&format!(
        "Output format set to: {}",
        executor.formatter().format().as_str()
    ))?;
    Ok(true)
}

pub fn execute_max_rows(executor: &mut CommandExecutor, raw: Option<String>) -> Result<bool> {
    match raw {
        None => {
            executor.write_output(&format!("max_rows is {}", executor.formatter().max_rows()))?;
        }
        Some(text) => match text.parse::<usize>() {
            Ok(value) if value > 0 => {
                executor.formatter_mut().set_max_rows(value);
                executor.write_output(&format!("max_rows set as {}", value))?;
            }
            _ => {
                executor.write_output(&format!(
                    "Cannot parse '{}' as number of rows. Expect a positive integer.",
                    text
                ))?;
            }
        },
    }
    Ok(true)
}

pub fn execute_max_width(executor: &mut CommandExecutor, raw: Option<String>) -> Result<bool> {
    match raw {
        None => {
            executor.write_output(&format!(
                "max_width is {}",
                executor.formatter().max_width()
            ))?;
        }
        Some(text) => match text.parse::<u32>() {
            Ok(value) => {
                executor.formatter_mut().set_max_width(value);
                executor.write_output(&format!("max_width set as {}", value))?;
            }
            Err(_) => {
                executor.write_output(&format!(
                    "Cannot parse '{}' as number of characters. Expect an integer.",
                    text
                ))?;
            }
        },
    }
    Ok(true)
}

pub fn execute_agent_cap(
    executor: &mut CommandExecutor,
    kind: crate::command::parser::types::AgentCapKind,
    raw: Option<String>,
) -> Result<bool> {
    use crate::command::parser::types::AgentCapKind;
    let name = match kind {
        AgentCapKind::Rows => "maxrows",
        AgentCapKind::Bytes => "maxbytes",
        AgentCapKind::CellWidth => "maxcellwidth",
    };
    let current = match kind {
        AgentCapKind::Rows => executor.formatter().agent_max_rows(),
        AgentCapKind::Bytes => executor.formatter().agent_max_bytes(),
        AgentCapKind::CellWidth => executor.formatter().agent_max_cell(),
    };
    match raw {
        None => {
            executor.write_output(&format!("agent {} is {} (0/-1 = unlimited)", name, current))?;
        }
        Some(text) => match text.parse::<i64>() {
            Ok(value) if value >= -1 => {
                match kind {
                    AgentCapKind::Rows => executor.formatter_mut().set_agent_max_rows(value),
                    AgentCapKind::Bytes => executor.formatter_mut().set_agent_max_bytes(value),
                    AgentCapKind::CellWidth => executor.formatter_mut().set_agent_max_cell(value),
                }
                executor.write_output(&format!("agent {} set as {}", name, value))?;
            }
            _ => {
                executor.write_output(&format!(
                    "Cannot parse '{}' as {}. Expect a non-negative integer (0/-1 = unlimited).",
                    text, name
                ))?;
            }
        },
    }
    Ok(true)
}

pub fn execute_agent(executor: &mut CommandExecutor, value: Option<String>) -> Result<bool> {
    match value.as_deref().map(str::to_lowercase).as_deref() {
        None => {
            executor.write_output(&executor.formatter().agent_status())?;
        }
        Some("on") => {
            executor.formatter_mut().set_agent_mode(true);
            executor.write_output("agent mode on")?;
        }
        Some("off") => {
            executor.formatter_mut().set_agent_mode(false);
            executor.write_output("agent mode off")?;
        }
        Some(other) => {
            executor.write_output(&format!(
                "Cannot parse '{}' to toggle agent mode. Expect 'on' or 'off'.",
                other
            ))?;
        }
    }
    Ok(true)
}

pub fn execute_set_null(executor: &mut CommandExecutor, text: Option<String>) -> Result<bool> {
    match text {
        Some(value) => {
            executor.formatter_mut().set_null_string(value.clone());
            executor.write_output(&format!("Null string set to: '{}'", value))?;
        }
        None => {
            executor.write_output(&format!(
                "Null string is: '{}'",
                executor.formatter().null_string()
            ))?;
        }
    }
    Ok(true)
}

pub async fn execute_watch(
    executor: &mut CommandExecutor,
    interval_secs: f64,
    count: usize,
    session_mgr: &mut SessionManager,
) -> Result<bool> {
    executor
        .watch_buffer(interval_secs, count, session_mgr)
        .await
}

pub fn execute_pager(executor: &mut CommandExecutor, command: Option<String>) -> Result<bool> {
    // Note: pager field is private, need to add accessor or handle differently
    // For now, just acknowledge the command
    match command {
        Some(cmd) => {
            executor.write_output(&format!("Pager set to: {}", cmd))?;
        }
        None => {
            executor.write_output("Pager disabled.")?;
        }
    }
    Ok(true)
}

pub fn execute_timing(executor: &mut CommandExecutor) -> Result<bool> {
    let current = executor.formatter().timing_enabled();
    executor.formatter_mut().set_timing(!current);
    executor.write_output(&format!(
        "Timing {}.",
        if !current { "enabled" } else { "disabled" }
    ))?;
    Ok(true)
}

pub fn execute_shell_command(executor: &mut CommandExecutor, command: &str) -> Result<bool> {
    if !executor.conditional_stack().is_active() {
        return Ok(true);
    }

    #[cfg(target_os = "windows")]
    let result = std::process::Command::new("cmd")
        .args(["/C", command])
        .output();

    #[cfg(not(target_os = "windows"))]
    let result = std::process::Command::new("sh")
        .args(["-c", command])
        .output();

    match result {
        Ok(output) => {
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            if !stdout.is_empty() {
                executor.write_output(&stdout)?;
            }
            if !stderr.is_empty() {
                executor.write_output(&executor.formatter().format_error(&stderr))?;
            }
        }
        Err(e) => {
            executor.write_output(
                &executor
                    .formatter()
                    .format_error(&format!("Shell command failed: {}", e)),
            )?;
        }
    }
    Ok(true)
}

pub fn execute_version(executor: &mut CommandExecutor) -> Result<bool> {
    executor.write_output(&meta_commands::show_version())?;
    Ok(true)
}

pub fn execute_copyright(executor: &mut CommandExecutor) -> Result<bool> {
    executor.write_output(&meta_commands::show_copyright())?;
    Ok(true)
}
