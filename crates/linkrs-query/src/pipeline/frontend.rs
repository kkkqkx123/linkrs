use super::QueryPipelineManager;
use crate::binder::Binder;
use crate::binder::BoundStatement;
use crate::parser::Parser;
use crate::storage::QueryStorage;
use crate::QueryContext;
use linkrs_core::error::{DBError, DBResult, QueryError};
use linkrs_metrics::MetricType;
use std::sync::Arc;

impl<S: QueryStorage + 'static> QueryPipelineManager<S> {
    pub(crate) fn parse_into_context(
        &mut self,
        query_text: &str,
    ) -> DBResult<crate::parser::ParserResult> {
        // Exact-text parse cache: repeat executions of one query share the
        // immutable tree and skip the parser. Binding still runs per
        // execution, and failures never enter the cache. The DML-shape path
        // resolves its own normalized templates before reaching here, so
        // literal-varying DML texts do not thrash this map.
        if let Some(ast) = self.lookup_read_ast(query_text) {
            return Ok(crate::parser::ParserResult { ast });
        }
        let mut parser = Parser::new(query_text)
            // User-defined type aliases resolve in CAST targets and DDL
            // column types against the shared engine-wide catalog.
            .with_type_alias_manager(self.type_alias_manager.clone());
        let result = match parser.parse() {
            Ok(parsed) => parsed,
            Err(e) => {
                if parser.has_errors() {
                    return Err(DBError::from(QueryError::pipeline_parse_error(
                        parser.take_errors(),
                    )));
                }
                return Err(DBError::from(QueryError::pipeline_parse_error(e)));
            }
        };
        if parser.has_errors() {
            return Err(DBError::from(QueryError::pipeline_parse_error(
                parser.take_errors(),
            )));
        }
        self.read_ast_parse_count
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.store_read_ast(query_text.to_string(), result.ast.clone());
        Ok(result)
    }

    pub(crate) fn record_query_type_counter(&self, stmt: &crate::parser::ast::Stmt) {
        use crate::parser::ast::Stmt;
        let metric_type = match stmt {
            Stmt::Match(_) => Some(MetricType::NumMatchQueries),
            Stmt::Create(_) => Some(MetricType::NumCreateQueries),
            Stmt::Update(_) => Some(MetricType::NumUpdateQueries),
            Stmt::Delete(_) => Some(MetricType::NumDeleteQueries),
            Stmt::Insert(_) => Some(MetricType::NumInsertQueries),
            Stmt::Go(_) => Some(MetricType::NumGoQueries),
            Stmt::Fetch(_) => Some(MetricType::NumFetchQueries),
            Stmt::Lookup(_) => Some(MetricType::NumLookupQueries),
            Stmt::Show(_) => Some(MetricType::NumShowQueries),
            _ => None,
        };
        if let Some(metric) = metric_type {
            self.stats_manager.add_value(metric);
        }
    }

    /// Bind a parsed AST into a [`BoundStatement`].
    ///
    /// The Binder performs both semantic validation and name resolution
    /// in a single pass, so a separate validation phase is unnecessary.
    pub(crate) fn bind_parsed_statement(
        &mut self,
        ast: Arc<crate::parser::ast::stmt::Ast>,
        qctx: Arc<QueryContext>,
    ) -> DBResult<Option<BoundStatement>> {
        let space_id = qctx.space_id().unwrap_or(0);
        let space_name = qctx
            .space_name()
            .or_else(|| qctx.request_context().space_name.clone());

        let mut binder = Binder::new().with_space(space_name.clone(), space_id);

        if let Some(ref schema_manager) = self.schema_manager {
            binder = binder.with_schema_manager(schema_manager.clone());
        }
        // User-defined macros expand at bind time against the shared
        // engine-wide catalog.
        binder = binder.with_macro_manager(self.macro_manager.clone());

        binder.bind(ast).map(Some)
    }
}
