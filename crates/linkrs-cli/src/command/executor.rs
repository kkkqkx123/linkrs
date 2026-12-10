use std::collections::HashMap;
use std::fs;
use std::future::Future;
use std::io::Write;
use std::pin::Pin;

use crate::analysis::timing::QueryTimer;
use crate::command::parser::{Command, MetaCommand};
use crate::command::script::{
    ConditionExpr, ConditionalStack, ScriptExecutionContext, ScriptParser,
};
use crate::input::buffer::QueryBuffer;
use crate::output::formatter::OutputFormatter;
use crate::session::SessionManager;
use crate::transaction::TransactionManager;
use crate::utils::error::{CliError, Result};
use linkrs_client::http_client::HttpClient;

pub mod meta;

pub struct CommandExecutor {
    formatter: OutputFormatter,
    output_file: Option<std::fs::File>,
    query_buffer: QueryBuffer,
    conditional_stack: ConditionalStack,
    script_ctx: ScriptExecutionContext,
    force_mode: bool,
    single_transaction: bool,
    quiet: bool,
    transaction_active: bool,
    tx_manager: TransactionManager,
    active_cursor: Option<u64>,
}

impl CommandExecutor {
    /// Upper bound on statements sent in a single batch request, bounding the
    /// server-side write-gate hold time and the HTTP request body size.
    const MAX_BATCH_STATEMENTS: usize = 10_000;

    /// Whether a statement is a pure `INSERT` (vertex/edge) DML statement that
    /// can be batched into a shared auto-commit window. The first whitespace
    /// token must be `INSERT`.
    fn is_insert_statement(content: &str) -> bool {
        content
            .split_whitespace()
            .next()
            .is_some_and(|word| word.eq_ignore_ascii_case("INSERT"))
    }
    pub fn new(formatter: OutputFormatter) -> Self {
        Self {
            formatter,
            output_file: None,
            query_buffer: QueryBuffer::new(),
            conditional_stack: ConditionalStack::new(),
            script_ctx: ScriptExecutionContext::new(),
            force_mode: false,
            single_transaction: false,
            quiet: false,
            transaction_active: false,
            tx_manager: TransactionManager::new(),
            active_cursor: None,
        }
    }

    pub fn with_options(formatter: OutputFormatter, force: bool, single_transaction: bool) -> Self {
        Self {
            formatter,
            output_file: None,
            query_buffer: QueryBuffer::new(),
            conditional_stack: ConditionalStack::new(),
            script_ctx: ScriptExecutionContext::new(),
            force_mode: force,
            single_transaction,
            quiet: false,
            transaction_active: false,
            tx_manager: TransactionManager::new(),
            active_cursor: None,
        }
    }

    /// Quiet mode suppresses the long-query liveness notice on stderr.
    pub fn set_quiet(&mut self, quiet: bool) {
        self.quiet = quiet;
    }

    /// Route all subsequent `write_output` calls to a file. The `--output/-o`
    /// startup flag uses the same sink as the `\o` meta command; a later `\o`
    /// call replaces the file.
    pub fn set_output_file(&mut self, path: &str) -> Result<()> {
        self.output_file = Some(fs::File::create(path).map_err(CliError::IoError)?);
        Ok(())
    }

    /// Stop writing to a file and send subsequent output back to the terminal.
    pub fn clear_output_file(&mut self) {
        self.output_file = None;
    }

    pub fn active_cursor(&self) -> Option<u64> {
        self.active_cursor
    }

    /// Execute the current query-buffer content through the normal query
    /// path (transaction checks, `USE` handling, formatting, accounting).
    pub async fn replay_buffer_once(&mut self, session_mgr: &mut SessionManager) -> Result<bool> {
        if !self.conditional_stack.is_active() {
            return Ok(true);
        }
        let content = self.query_buffer.content();
        if content.trim().is_empty() {
            self.write_output("(query buffer is empty)")?;
            return Ok(true);
        }
        self.execute_query(&content, session_mgr).await
    }

    /// Re-execute the current buffer a bounded number of times with a fixed
    /// pause between runs. The loop is finite by construction so control
    /// always returns to the REPL without signal handling.
    pub async fn watch_buffer(
        &mut self,
        interval_secs: f64,
        count: usize,
        session_mgr: &mut SessionManager,
    ) -> Result<bool> {
        if !self.conditional_stack.is_active() {
            return Ok(true);
        }
        if self.query_buffer.content().trim().is_empty() {
            self.write_output("(query buffer is empty)")?;
            return Ok(true);
        }
        for i in 0..count {
            let content = self.query_buffer.content();
            self.execute_query(&content, session_mgr).await?;
            if i + 1 < count {
                tokio::time::sleep(std::time::Duration::from_secs_f64(interval_secs)).await;
            }
        }
        Ok(true)
    }

    pub fn set_active_cursor(&mut self, cursor_id: Option<u64>) {
        self.active_cursor = cursor_id;
    }

    pub fn formatter(&self) -> &OutputFormatter {
        &self.formatter
    }

    pub fn formatter_mut(&mut self) -> &mut OutputFormatter {
        &mut self.formatter
    }

    pub fn query_buffer(&self) -> &QueryBuffer {
        &self.query_buffer
    }

    pub fn query_buffer_mut(&mut self) -> &mut QueryBuffer {
        &mut self.query_buffer
    }

    pub fn conditional_stack(&self) -> &ConditionalStack {
        &self.conditional_stack
    }

    pub fn tx_manager(&self) -> &TransactionManager {
        &self.tx_manager
    }

    pub fn tx_manager_mut(&mut self) -> &mut TransactionManager {
        &mut self.tx_manager
    }

    pub fn set_force_mode(&mut self, force: bool) {
        self.force_mode = force;
    }

    /// Whether destructive confirmations are skipped (script/force mode).
    pub fn is_force_mode(&self) -> bool {
        self.force_mode
    }

    pub fn set_single_transaction(&mut self, single: bool) {
        self.single_transaction = single;
    }

    pub fn execute<'a>(
        &'a mut self,
        command: Command,
        session_mgr: &'a mut SessionManager,
    ) -> Pin<Box<dyn Future<Output = Result<bool>> + Send + 'a>> {
        Box::pin(async move {
            match command {
                Command::Empty => Ok(true),
                Command::Query(query) => self.execute_query(&query, session_mgr).await,
                Command::MetaCommand(meta) => self.execute_meta(meta, session_mgr).await,
            }
        })
    }

    async fn execute_query(
        &mut self,
        query: &str,
        session_mgr: &mut SessionManager,
    ) -> Result<bool> {
        let query = query.trim();

        if query.is_empty() {
            return Ok(true);
        }

        if !self.conditional_stack.is_active() {
            return Ok(true);
        }

        if self.tx_manager.is_failed() {
            let error = self
                .tx_manager
                .state()
                .error_message()
                .unwrap_or("Transaction is in failed state")
                .to_string();
            return Err(CliError::TransactionFailed(error));
        }

        let use_match = query.trim_start().to_uppercase();
        if use_match.starts_with("USE ") {
            let space = query.trim_start()[4..].trim().trim_end_matches(';').trim();
            return self.execute_use_space(space, session_mgr).await;
        }

        let mut timer = QueryTimer::new();

        let result = self.execute_cancellable(session_mgr, query).await?;
        timer.record_phase("execution");

        self.tx_manager.record_query();

        let output = self.formatter.format_result(&result);
        self.write_output(&output)?;

        if self.formatter.timing_enabled() {
            self.write_output(&timer.format_time())?;
        }

        Ok(true)
    }

    /// Run one query with interrupt support and liveness feedback. Remote
    /// execution waits on both the server response and the interrupt signal;
    /// embedded execution runs directly since no remote cancel exists.
    async fn execute_cancellable(
        &mut self,
        session_mgr: &mut SessionManager,
        query: &str,
    ) -> Result<crate::client::QueryResult> {
        if session_mgr.is_embedded() {
            return session_mgr.execute_query(query).await;
        }
        let client = session_mgr.client().clone();
        let session_id = session_mgr.session().map(|s| s.session_id);
        let liveness = if !self.quiet && !self.formatter.agent_mode() {
            Some(tokio::spawn(async move {
                let mut elapsed = 2u64;
                loop {
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                    eprintln!("... still running ({}s elapsed)", elapsed);
                    elapsed += 2;
                }
            }))
        } else {
            None
        };
        let outcome = tokio::select! {
            result = session_mgr.execute_query(query) => result,
            _ = tokio::signal::ctrl_c() => {
                let killed = Self::cancel_running_queries(&client, session_id).await;
                if killed > 0 {
                    eprintln!("(interrupted; {} running queries killed)", killed);
                }
                Err(CliError::cancelled())
            }
        };
        if let Some(handle) = liveness {
            handle.abort();
        }
        outcome
    }

    /// Best-effort termination of this session's running queries.
    /// Query id selection lives in `select_query_ids` for testability.
    async fn cancel_running_queries(client: &HttpClient, session_id: Option<i64>) -> usize {
        let Some(session_id) = session_id else {
            return 0;
        };
        let payload = match client.list_queries().await {
            Ok(payload) => payload,
            Err(_) => return 0,
        };
        let mut killed = 0;
        for query_id in select_query_ids(&payload, session_id) {
            if client.kill_query(session_id, query_id).await.is_ok() {
                killed += 1;
            }
        }
        killed
    }

    async fn execute_use_space(
        &mut self,
        space: &str,
        session_mgr: &mut SessionManager,
    ) -> Result<bool> {
        session_mgr.switch_space(space).await?;
        self.write_output(&format!("Space changed to '{}'", space))?;
        Ok(true)
    }

    async fn execute_meta(
        &mut self,
        meta: MetaCommand,
        session_mgr: &mut SessionManager,
    ) -> Result<bool> {
        match meta {
            MetaCommand::Quit => meta::control::execute_quit(self, session_mgr).await,
            MetaCommand::ForceQuit => meta::control::execute_force_quit(self, session_mgr).await,
            MetaCommand::Help { topic } => meta::control::execute_help(self, topic.as_deref()),
            MetaCommand::Connect { space } => {
                meta::connection::execute_connect(self, &space, session_mgr).await
            }
            MetaCommand::Disconnect => {
                meta::connection::execute_disconnect(self, session_mgr).await
            }
            MetaCommand::ConnInfo => meta::connection::execute_conninfo(self, session_mgr),
            MetaCommand::WhoAmI => meta::connection::execute_whoami(self, session_mgr).await,
            MetaCommand::Login { username, password } => {
                meta::connection::execute_login(self, &username, password, session_mgr).await
            }
            MetaCommand::Passwd => meta::connection::execute_passwd(self, session_mgr).await,
            MetaCommand::ShowUsers => meta::users::execute_show_users(self, session_mgr).await,
            MetaCommand::Users { action } => {
                meta::users::execute_users(self, &action, session_mgr).await
            }
            MetaCommand::Sessions { action } => {
                meta::users::execute_sessions(self, &action, session_mgr).await
            }
            MetaCommand::ShowSpaces => meta::schema::execute_show_spaces(self, session_mgr).await,
            MetaCommand::ShowTags { pattern } => {
                meta::schema::execute_show_tags(self, pattern.as_deref(), session_mgr).await
            }
            MetaCommand::ShowEdges { pattern } => {
                meta::schema::execute_show_edges(self, pattern.as_deref(), session_mgr).await
            }
            MetaCommand::ShowFunctions => {
                meta::schema::execute_show_functions(self, session_mgr).await
            }
            MetaCommand::ShowFunction { name } => {
                meta::functions::execute_show_function(self, &name, session_mgr).await
            }
            MetaCommand::RegisterFunction {
                name,
                implementation,
            } => {
                meta::functions::execute_register_function(
                    self,
                    &name,
                    &implementation,
                    session_mgr,
                )
                .await
            }
            MetaCommand::UnregisterFunction { name } => {
                meta::functions::execute_unregister_function(self, &name, session_mgr).await
            }
            MetaCommand::Describe { object } => {
                meta::schema::execute_describe(self, &object, session_mgr).await
            }
            MetaCommand::DescribeEdge { name } => {
                meta::schema::execute_describe_edge(self, &name, session_mgr).await
            }
            MetaCommand::SchemaVersions {
                space,
                label,
                is_edge,
            } => {
                meta::schema_version::execute_schema_versions(
                    self,
                    &space,
                    &label,
                    is_edge,
                    session_mgr,
                )
                .await
            }
            MetaCommand::SchemaChanges {
                space,
                label,
                from,
                to,
                is_edge,
            } => {
                meta::schema_version::execute_schema_changes(
                    self,
                    &space,
                    &label,
                    from,
                    to,
                    is_edge,
                    session_mgr,
                )
                .await
            }
            MetaCommand::SchemaBreaking {
                space,
                label,
                from,
                to,
                is_edge,
            } => {
                meta::schema_version::execute_schema_breaking(
                    self,
                    &space,
                    &label,
                    from,
                    to,
                    is_edge,
                    session_mgr,
                )
                .await
            }
            MetaCommand::Migration { action } => {
                meta::migration::execute_migration(self, &action, session_mgr).await
            }
            MetaCommand::Format { format } => meta::control::execute_format(self, format),
            MetaCommand::MaxRows { raw } => meta::control::execute_max_rows(self, raw),
            MetaCommand::MaxWidth { raw } => meta::control::execute_max_width(self, raw),
            MetaCommand::AgentCap { kind, raw } => {
                meta::control::execute_agent_cap(self, kind, raw)
            }
            MetaCommand::Agent { value } => meta::control::execute_agent(self, value),
            MetaCommand::Pager { command } => meta::control::execute_pager(self, command),
            MetaCommand::Timing => meta::control::execute_timing(self),
            MetaCommand::Set {
                name,
                value,
                remote,
            } => meta::variables::execute_set(self, name, value, remote, session_mgr).await,
            MetaCommand::Unset { name, remote } => {
                meta::variables::execute_unset(self, name, remote, session_mgr).await
            }
            MetaCommand::ShowVariables { remote } => {
                meta::variables::execute_show_variables(self, remote, session_mgr).await
            }
            MetaCommand::ExecuteScript { path } => {
                self.execute_script(&path, session_mgr, false).await
            }
            MetaCommand::ExecuteScriptRaw { path } => {
                self.execute_script(&path, session_mgr, true).await
            }
            MetaCommand::OutputRedirect { path } => meta::io::execute_output_redirect(self, path),
            MetaCommand::ShellCommand { command } => {
                meta::control::execute_shell_command(self, &command)
            }
            MetaCommand::Version => meta::control::execute_version(self),
            MetaCommand::Copyright => meta::control::execute_copyright(self),
            MetaCommand::Begin => meta::transaction::execute_begin(self, session_mgr).await,
            MetaCommand::Commit => meta::transaction::execute_commit(self, session_mgr).await,
            MetaCommand::Rollback => meta::transaction::execute_rollback(self, session_mgr).await,
            MetaCommand::Autocommit { value } => {
                meta::transaction::execute_autocommit(self, value).await
            }
            MetaCommand::Isolation { level } => {
                meta::transaction::execute_isolation(self, level).await
            }
            MetaCommand::Savepoint { name } => {
                meta::transaction::execute_savepoint(self, &name, session_mgr).await
            }
            MetaCommand::RollbackTo { name } => {
                meta::transaction::execute_rollback_to(self, &name, session_mgr).await
            }
            MetaCommand::ReleaseSavepoint { name } => {
                meta::transaction::execute_release_savepoint(self, &name, session_mgr).await
            }
            MetaCommand::TxStatus => meta::transaction::execute_txstatus(self),
            MetaCommand::Edit { file, line } => {
                meta::buffer::execute_edit(self, file.as_deref(), line, session_mgr)
            }
            MetaCommand::PrintBuffer => meta::buffer::execute_print_buffer(self),
            MetaCommand::ResetBuffer => meta::buffer::execute_reset_buffer(self),
            MetaCommand::WriteBuffer { file } => meta::buffer::execute_write_buffer(self, &file),
            MetaCommand::ReplayBuffer => {
                meta::buffer::execute_replay_buffer(self, session_mgr).await
            }
            MetaCommand::WatchBuffer {
                interval_secs,
                count,
            } => meta::control::execute_watch(self, interval_secs, count, session_mgr).await,
            MetaCommand::SetNull { text } => meta::control::execute_set_null(self, text),
            MetaCommand::History { .. } => {
                // Command history lives in the line editor (`InputHandler`);
                // the executor never sees it, so `\history` only documents
                // the in-REPL navigation.
                self.write_output(
                    "Command history is kept by the REPL line editor; use UP/DOWN arrows to navigate it.",
                )?;
                Ok(true)
            }
            MetaCommand::If { condition } => {
                self.handle_if(condition, session_mgr)?;
                Ok(true)
            }
            MetaCommand::Elif { condition } => {
                self.handle_elif(condition, session_mgr)?;
                Ok(true)
            }
            MetaCommand::Else => {
                self.conditional_stack.push_else();
                Ok(true)
            }
            MetaCommand::EndIf => {
                self.conditional_stack.pop();
                Ok(true)
            }
            MetaCommand::Explain { query, analyze } => {
                meta::analyze::execute_explain(self, &query, analyze, session_mgr).await
            }
            MetaCommand::Profile { query } => {
                meta::analyze::execute_profile(self, &query, session_mgr).await
            }
            MetaCommand::Validate { query } => {
                meta::analyze::execute_validate(self, &query, session_mgr).await
            }
            MetaCommand::Fulltext { action } => {
                meta::search::execute_fulltext(self, &action, session_mgr).await
            }
            MetaCommand::Vector { action } => {
                meta::search::execute_vector(self, &action, session_mgr).await
            }
            MetaCommand::Import {
                format,
                file_path,
                target,
                batch_size,
                server,
            } => {
                meta::io::execute_import(
                    self,
                    format,
                    file_path,
                    target,
                    batch_size,
                    server,
                    session_mgr,
                )
                .await
            }
            MetaCommand::Export {
                format,
                file_path,
                query,
                streaming,
                chunk_size,
                server,
            } => {
                meta::io::execute_export(
                    self,
                    format,
                    file_path,
                    &query,
                    streaming,
                    chunk_size,
                    server,
                    session_mgr,
                )
                .await
            }
            MetaCommand::Copy {
                direction,
                target,
                file_path,
                streaming,
                chunk_size,
            } => {
                meta::io::execute_copy(
                    self,
                    direction,
                    target,
                    file_path,
                    streaming,
                    chunk_size,
                    session_mgr,
                )
                .await
            }
            MetaCommand::ExportSpace {
                space_name,
                output_path,
                format,
                tags,
                edge_types,
            } => {
                meta::io::execute_export_space(
                    self,
                    space_name,
                    output_path,
                    format,
                    tags,
                    edge_types,
                    session_mgr,
                )
                .await
            }
            MetaCommand::ExportSchema {
                output_path,
                format,
            } => meta::io::execute_export_schema(self, output_path, format, session_mgr).await,
            MetaCommand::ImportSchema { file_path } => {
                meta::io::execute_import_schema(self, file_path, session_mgr).await
            }
            MetaCommand::Stream { query } => {
                meta::cursor::execute_stream(self, &query, session_mgr).await
            }
            MetaCommand::CursorOpen { query } => {
                meta::cursor::execute_cursor_open(self, &query, session_mgr).await
            }
            MetaCommand::CursorFetch {
                cursor_id,
                page_size,
            } => meta::cursor::execute_cursor_fetch(self, cursor_id, page_size, session_mgr).await,
            MetaCommand::CursorClose { cursor_id } => {
                meta::cursor::execute_cursor_close(self, cursor_id, session_mgr).await
            }
            MetaCommand::Statistics { target } => {
                meta::stats::execute_statistics(self, target.as_deref(), session_mgr).await
            }
            MetaCommand::Status => meta::stats::execute_status(self, session_mgr).await,
            MetaCommand::Health => meta::stats::execute_health(self, session_mgr).await,
            MetaCommand::Config { action } => {
                meta::config::execute_config(self, &action, session_mgr).await
            }
            MetaCommand::Batch { action } => {
                meta::batch::execute_batch(self, &action, session_mgr).await
            }
            MetaCommand::Sync { action } => {
                meta::sync::execute_sync(self, &action, session_mgr).await
            }
            MetaCommand::Transactions { action } => {
                meta::transactions::execute_transactions(self, &action, session_mgr).await
            }
            MetaCommand::Queries { action } => {
                meta::queries::execute_queries(self, &action, session_mgr).await
            }
        }
    }

    fn handle_if(&mut self, condition: String, session_mgr: &mut SessionManager) -> Result<()> {
        let vars = self.get_all_variables(session_mgr);
        let expr = ConditionExpr::parse(&condition)?;
        let result = expr.evaluate(&vars);
        self.conditional_stack.push_if(result);
        Ok(())
    }

    fn handle_elif(&mut self, condition: String, session_mgr: &mut SessionManager) -> Result<()> {
        let vars = self.get_all_variables(session_mgr);
        let expr = ConditionExpr::parse(&condition)?;
        let result = expr.evaluate(&vars);
        self.conditional_stack.push_elif(result);
        Ok(())
    }

    fn get_all_variables(&self, session_mgr: &SessionManager) -> HashMap<String, String> {
        let mut vars = HashMap::new();

        for (key, val) in std::env::vars() {
            vars.insert(format!("ENV_{}", key), val);
        }

        if let Some(session) = session_mgr.session() {
            for (key, val) in session.variable_store.all_variables() {
                vars.insert(key.clone(), val.clone());
            }
        }

        vars
    }

    async fn execute_script(
        &mut self,
        path: &str,
        session_mgr: &mut SessionManager,
        raw: bool,
    ) -> Result<bool> {
        self.script_ctx.enter_script(path)?;

        let content =
            fs::read_to_string(path).map_err(|_| CliError::ScriptNotFound(path.to_string()))?;

        let statements = ScriptParser::parse(&content);

        if self.single_transaction && !self.transaction_active {
            session_mgr.execute_query("BEGIN TRANSACTION").await?;
            self.transaction_active = true;
        }

        let mut index = 0;
        while index < statements.len() {
            let stmt = &statements[index];
            if !self.conditional_stack.is_active()
                && !matches!(
                    stmt.kind,
                    crate::command::script::StatementKind::MetaCommand
                )
            {
                index += 1;
                continue;
            }

            let content = Self::substitute_content(session_mgr, &stmt.content, raw)?;

            // Batch consecutive pure INSERT statements (auto-commit DML load):
            // they run inside a single server-side auto-commit batch window.
            // Any interleaved meta command, non-INSERT statement, or the batch
            // size cap breaks the run; the server falls back to per-statement
            // execution inside an explicit transaction.
            if Self::is_insert_statement(&content) {
                let (end, stop) = self
                    .execute_script_batch(path, &statements, index, content, raw, session_mgr)
                    .await?;
                index = end;
                if stop {
                    break;
                }
                continue;
            }

            let command = crate::command::parser::parse_command(&content);
            match self.execute(command, session_mgr).await {
                Ok(should_continue) => {
                    if !should_continue {
                        break;
                    }
                }
                Err(e) => {
                    if self.handle_script_error(
                        path,
                        stmt.start_line,
                        stmt.end_line,
                        &e.to_string(),
                        session_mgr,
                    )? {
                        break;
                    }
                }
            }
            index += 1;
        }

        if self.single_transaction && self.transaction_active {
            match session_mgr.execute_query("COMMIT").await {
                Ok(_) => {
                    self.transaction_active = false;
                    self.write_output("Transaction committed.")?;
                }
                Err(e) => {
                    let _ = session_mgr.execute_query("ROLLBACK").await;
                    self.transaction_active = false;
                    self.write_output(
                        &self
                            .formatter
                            .format_error(&format!("Transaction failed, rolled back: {}", e)),
                    )?;
                }
            }
        }

        self.script_ctx.exit_script();
        Ok(true)
    }

    /// Substitute `\set` variables in one script statement, unless raw mode.
    fn substitute_content(
        session_mgr: &SessionManager,
        content: &str,
        raw: bool,
    ) -> Result<String> {
        if raw {
            return Ok(content.to_string());
        }
        match session_mgr.session() {
            Some(s) => s.substitute_variables(content),
            None => Ok(content.to_string()),
        }
    }

    /// Run a consecutive INSERT run inside one server-side auto-commit batch
    /// window. Returns the first unconsumed statement index plus whether the
    /// script must stop (`ON_ERROR_STOP` after a failure).
    async fn execute_script_batch(
        &mut self,
        path: &str,
        statements: &[crate::command::script::ParsedStatement],
        start: usize,
        first: String,
        raw: bool,
        session_mgr: &mut SessionManager,
    ) -> Result<(usize, bool)> {
        let mut batch = vec![first];
        let mut end = start + 1;
        while end < statements.len() && batch.len() < Self::MAX_BATCH_STATEMENTS {
            let next = &statements[end];
            if !self.conditional_stack.is_active()
                && !matches!(
                    next.kind,
                    crate::command::script::StatementKind::MetaCommand
                )
            {
                break;
            }
            if !matches!(next.kind, crate::command::script::StatementKind::Query) {
                break;
            }
            let next_content = Self::substitute_content(session_mgr, &next.content, raw)?;
            if !Self::is_insert_statement(&next_content) {
                break;
            }
            batch.push(next_content);
            end += 1;
        }

        if self.tx_manager.is_failed() {
            let error = self
                .tx_manager
                .state()
                .error_message()
                .unwrap_or("Transaction is in failed state")
                .to_string();
            return Err(CliError::TransactionFailed(error));
        }

        let outcomes = session_mgr.execute_batch(&batch).await?;
        let mut stop = false;
        for (offset, result) in outcomes.iter().enumerate() {
            let batch_stmt = &statements[start + offset];
            self.tx_manager.record_query();
            if result.error.is_none() {
                let output = self.formatter.format_result(result);
                self.write_output(&output)?;
            } else {
                let error = result
                    .error
                    .as_ref()
                    .map(|e| format!("{}: {}", e.code, e.message))
                    .unwrap_or_else(|| "Unknown error".to_string());
                if self.handle_script_error(
                    path,
                    batch_stmt.start_line,
                    batch_stmt.end_line,
                    &error,
                    session_mgr,
                )? {
                    stop = true;
                    break;
                }
            }
        }
        Ok((end, stop))
    }

    /// Report one failed script statement. Returns `true` when execution
    /// must stop (`ON_ERROR_STOP` set without force mode).
    fn handle_script_error(
        &mut self,
        path: &str,
        start_line: usize,
        end_line: usize,
        error: &str,
        session_mgr: &SessionManager,
    ) -> Result<bool> {
        let line_info = if start_line == end_line {
            format!("line {}", start_line)
        } else {
            format!("lines {}-{}", start_line, end_line)
        };
        self.write_output(
            &self
                .formatter
                .format_error(&format!("{}: {} (in {})", path, error, line_info)),
        )?;

        let on_error_stop = session_mgr
            .session()
            .map(|s| s.variable_store.get_bool("ON_ERROR_STOP"))
            .unwrap_or(false);

        Ok(on_error_stop && !self.force_mode)
    }

    pub fn write_output(&mut self, content: &str) -> Result<()> {
        if let Some(ref mut file) = self.output_file {
            file.write_all(content.as_bytes())
                .map_err(CliError::IoError)?;
            file.write_all(b"\n").map_err(CliError::IoError)?;
        } else {
            println!("{}", content);
        }
        Ok(())
    }
}

/// Pick the running query ids of one session out of a `SHOW QUERIES`
/// payload. Rows missing either id are ignored.
fn select_query_ids(payload: &serde_json::Value, session_id: i64) -> Vec<i64> {
    payload
        .get("data")
        .and_then(|data| data.get("rows"))
        .and_then(|rows| rows.as_array())
        .map(|rows| {
            rows.iter()
                .filter_map(|row| {
                    let sid = row.get("session_id")?.as_i64()?;
                    let qid = row.get("query_id")?.as_i64()?;
                    (sid == session_id).then_some(qid)
                })
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn select_query_ids_filters_own_session() {
        let payload = serde_json::json!({
            "data": {
                "rows": [
                    {"session_id": 7, "query_id": 11},
                    {"session_id": 8, "query_id": 12},
                    {"session_id": 7, "query_id": 13},
                    {"no_ids": true}
                ]
            }
        });
        assert_eq!(select_query_ids(&payload, 7), vec![11, 13]);
        assert_eq!(select_query_ids(&payload, 8), vec![12]);
        assert!(select_query_ids(&payload, 9).is_empty());
    }
}
