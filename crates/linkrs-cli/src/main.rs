use clap::Parser;
use colored::Colorize;

use linkrs_cli::app::{run_with, RunOptions};
use linkrs_cli::cli::Cli;
use linkrs_cli::command::executor::CommandExecutor;
use linkrs_cli::config::settings::Config;
use linkrs_cli::output::formatter::{OutputFormat, OutputFormatter};
use linkrs_cli::session::SessionManager;
use linkrs_cli::utils::error::Result;

#[tokio::main]
async fn main() {
    // Diagnostics use a dedicated client log; stdout stays reserved for results.
    if let Err(e) = linkrs_config::logging::init_client("linkrs-cli") {
        eprintln!("WARNING: client logging unavailable: {}", e);
    }

    let cli = Cli::parse();

    if let Err(e) = run(cli).await {
        eprintln!("{}: {}", "ERROR".red().bold(), e);
        std::process::exit(1);
    }
}

async fn run(mut cli: Cli) -> Result<()> {
    if let Some(subcommand) = cli.subcommand.take() {
        match subcommand {
            linkrs_cli::cli::Commands::Service { action } => match action {
                linkrs_cli::cli::ServiceAction::Start {
                    bin,
                    config,
                    data_dir,
                    http_port,
                    grpc_port,
                    foreground,
                } => {
                    linkrs_cli::service::start(
                        bin.as_deref(),
                        config.as_deref(),
                        data_dir.as_deref(),
                        http_port,
                        grpc_port,
                        foreground,
                    )
                    .map_err(|e| linkrs_cli::utils::error::CliError::CommandError(e))?;
                }
                linkrs_cli::cli::ServiceAction::Stop => {
                    linkrs_cli::service::stop()
                        .map_err(|e| linkrs_cli::utils::error::CliError::CommandError(e))?;
                }
                linkrs_cli::cli::ServiceAction::Restart => {
                    linkrs_cli::service::restart(None, None, None, None, None)
                        .map_err(|e| linkrs_cli::utils::error::CliError::CommandError(e))?;
                }
                linkrs_cli::cli::ServiceAction::Status => {
                    linkrs_cli::service::status()
                        .map_err(|e| linkrs_cli::utils::error::CliError::CommandError(e))?;
                }
            },
        }
        return Ok(());
    }

    let config = Config::load().unwrap_or_default();

    let host = if cli.host == "127.0.0.1" && config.connection.default_host != "127.0.0.1" {
        config.connection.default_host.clone()
    } else {
        cli.host.clone()
    };

    let port = if cli.port == 9758 && config.connection.default_port != 9758 {
        config.connection.default_port
    } else {
        cli.port
    };

    let mut session_mgr = SessionManager::new_http(&host, port)?;

    let user = if cli.user == "root" && config.connection.default_user != "root" {
        config.connection.default_user.clone()
    } else {
        cli.user.clone()
    };

    let password = if cli.password {
        read_password()?
    } else {
        String::new()
    };

    let mut formatter = OutputFormatter::new();
    formatter.set_null_string(config.output.null_string.clone());

    if let Some(fmt) = OutputFormat::parse(&cli.exec.format) {
        if cli.exec.format.to_lowercase() == "table" {
            formatter.set_format(fmt);
        } else {
            formatter.set_format_explicit(fmt);
        }
    } else if let Some(fmt) = OutputFormat::parse(&config.output.format) {
        formatter.set_format(fmt);
    }

    let mut executor =
        CommandExecutor::with_options(formatter, cli.exec.force, cli.exec.single_transaction);
    executor.set_quiet(cli.exec.quiet);

    if let Some(ref path) = cli.exec.output {
        executor.set_output_file(path)?;
    }

    match session_mgr.connect(&user, &password).await {
        Ok(()) => {
            if !cli.exec.quiet {
                println!("Connected to Linkrs at {}:{} as {}", host, port, user);
            }
        }
        Err(e) => {
            eprintln!("{}: Failed to connect: {}", "ERROR".red().bold(), e);
            eprintln!("Starting in offline mode. Use \\login <username> to connect to a server.");
        }
    }

    let agent = if cli.exec.no_agent {
        Some(false)
    } else if cli.exec.agent {
        Some(true)
    } else {
        None
    };

    let options = RunOptions {
        database: cli.exec.database.clone(),
        command: cli.exec.command.clone(),
        file: cli.exec.file.clone(),
        format: None,
        config_format: Some(config.output.format.clone()),
        quiet: cli.exec.quiet,
        variables: cli.exec.variables.clone(),
        force: cli.exec.force,
        single_transaction: cli.exec.single_transaction,
        agent,
        history_path: cli.exec.history_path.clone(),
    };

    run_with(&mut session_mgr, &mut executor, &options).await
}

fn read_password() -> Result<String> {
    rpassword::prompt_password("Password: ").map_err(|e| {
        linkrs_cli::utils::error::CliError::auth(format!("Failed to read password: {}", e))
    })
}
