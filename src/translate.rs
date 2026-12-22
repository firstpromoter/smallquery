//! GoogleSQL -> DuckDB SQL.
//!
//! Parse with sqlparser's BigQuery dialect, rewrite the AST bottom-up, print.
//! Rewrites that need a different shape are written as DuckDB SQL templates and
//! re-parsed, so each rule reads like the SQL it produces. Reference for semantics:
//! https://cloud.google.com/bigquery/docs/reference/standard-sql/functions-and-operators

use std::ops::ControlFlow;

use serde_json::Value as Json;
use sqlparser::ast::*;
use sqlparser::dialect::{BigQueryDialect, DuckDbDialect};
use sqlparser::keywords::Keyword;
use sqlparser::parser::Parser;
use sqlparser::tokenizer::{Token, TokenWithSpan, Tokenizer, Word};

use crate::types::{duck_type, quote};

pub struct Stmt {
    pub sql: String,
    pub statement_type: &'static str,
    /// (dataset, table) the statement creates, for CREATE TABLE / VIEW.
    pub target: Option<(String, String)>,
}

pub fn translate(sql: &str, params: &[Json]) -> Result<Vec<Stmt>, String> {
    let tokens = Tokenizer::new(&BigQueryDialect, sql).tokenize_with_location().map_err(|e| e.to_string())?;
    let mut statements = Parser::new(&BigQueryDialect)
        .with_tokens(requote(sql, tokens)?)
        .parse_statements()
        .map_err(|e| e.to_string())?;
    let mut rw = Rewriter { params, positional: 0 };
    statements
        .iter_mut()
        .map(|s| {
            if let ControlFlow::Break(e) = s.visit(&mut rw) {
                return Err(e);
            }
            let (statement_type, target) = kind(s);
            Ok(Stmt { sql: s.to_string(), statement_type, target })
        })
        .collect()
}

/// `` `project.dataset.table` `` is one token in BigQuery; DuckDB wants `"project"."dataset"."table"`.
/// The project part resolves because the database is attached under the project's name.
///
/// Integer literals are INT64 and out-of-range ones are errors, as in BigQuery. `0x1F` / `0X1F` are
/// integers too; sqlparser reads `0x1F` as the hex string `X'1F'` and `0X1F` as `0` followed by the
/// word `X1F`. All become decimal numbers. `X'1F'` written as such is not GoogleSQL and is refused.
/// https://cloud.google.com/bigquery/docs/reference/standard-sql/lexical#integer_literals
fn requote(sql: &str, tokens: Vec<TokenWithSpan>) -> Result<Vec<Token>, String> {
    let is_hex = |d: &str| !d.is_empty() && d.bytes().all(|b| b.is_ascii_hexdigit());
    // Whether the token at this span is spelled `0x...` in the query text.
    let spelled_0x = |span: &sqlparser::tokenizer::Span| {
        let line = sql.lines().nth((span.start.line as usize).saturating_sub(1)).unwrap_or_default();
        line.chars().skip((span.start.column as usize).saturating_sub(1)).take(2).eq("0x".chars())
    };
    let mut out: Vec<Token> = Vec::with_capacity(tokens.len());
    let mut after_int = false;
    for TokenWithSpan { token: t, span } in tokens {
        // An integer literal: (digits, radix, how BigQuery's error spells it).
        let int = match &t {
            Token::HexStringLiteral(d) if is_hex(d) && spelled_0x(&span) => Some((d.clone(), 16, format!("0x{d}"))),
            Token::HexStringLiteral(d) => return Err(format!("Syntax error: unexpected string literal '{d}' after X")),
            Token::Word(w)
                if w.quote_style.is_none()
                    && matches!(out.last(), Some(Token::Number(z, false)) if z == "0")
                    && w.value.strip_prefix('X').is_some_and(is_hex) =>
            {
                out.pop();
                Some((w.value[1..].to_string(), 16, format!("0{}", w.value)))
            }
            // `0x1g`, `12abc`: BigQuery wants whitespace between a literal and an alias.
            Token::Word(_) | Token::Number(..) if after_int => {
                return Err("Syntax error: Missing whitespace between literal and alias".into());
            }
            Token::Number(d, false) if d.bytes().all(|b| b.is_ascii_digit()) => Some((d.clone(), 10, d.clone())),
            _ => None,
        };
        after_int = int.is_some();
        if let Some((digits, radix, text)) = int {
            // The INT64 minimum is only reachable with a minus sign in front.
            // shortcut: a binary minus (`x - 9223372036854775808`) gets that bound too; BigQuery rejects it.
            let minus = matches!(out.iter().rev().find(|t| !matches!(t, Token::Whitespace(_))), Some(Token::Minus));
            match u128::from_str_radix(&digits, radix) {
                Ok(n) if n <= i64::MAX as u128 + minus as u128 => out.push(Token::Number(n.to_string(), false)),
                _ => return Err(format!("Invalid {}integer literal: {text}", if radix == 16 { "hex " } else { "" })),
            }
            continue;
        }
        match t {
            Token::Word(w) if w.quote_style == Some('`') => {
                for (i, part) in w.value.split('.').enumerate() {
                    if i > 0 {
                        out.push(Token::Period);
                    }
                    out.push(Token::Word(Word { value: part.into(), quote_style: Some('"'), keyword: Keyword::NoKeyword }));
                }
            }
            // sqlparser reads `CHANGES` after any table as Snowflake's change-tracking clause, so a table aliased
            // `changes` fails to parse. GoogleSQL has no such clause: there it is a plain name.
            Token::Word(w) if w.keyword == Keyword::CHANGES => out.push(Token::Word(Word { keyword: Keyword::NoKeyword, ..w })),
            t => out.push(t),
        }
    }
    Ok(out)
}

fn kind(s: &Statement) -> (&'static str, Option<(String, String)>) {
    match s {
        Statement::Query(_) => ("SELECT", None),
        Statement::CreateTable(ct) => {
            (if ct.query.is_some() { "CREATE_TABLE_AS_SELECT" } else { "CREATE_TABLE" }, Some(name_parts(&ct.name)))
        }
        Statement::CreateView(v) => ("CREATE_VIEW", Some(name_parts(&v.name))),
        Statement::Insert(_) => ("INSERT", None),
        Statement::Update { .. } => ("UPDATE", None),
        Statement::Delete(_) => ("DELETE", None),
        Statement::Merge { .. } => ("MERGE", None),
        Statement::Truncate { .. } => ("TRUNCATE_TABLE", None),
        Statement::Drop { .. } => ("DROP_TABLE", None),
        Statement::CreateSchema { .. } => ("CREATE_SCHEMA", None),
        _ => ("SCRIPT", None),
    }
}

fn name_parts(n: &ObjectName) -> (String, String) {
    let parts: Vec<String> = n
        .0
        .iter()
        .filter_map(|p| match p {
            ObjectNamePart::Identifier(i) => Some(i.value.clone()),
            _ => None,
        })
        .collect();
    let len = parts.len();
    let dataset = if len >= 2 { parts[len - 2].clone() } else { String::new() };
    (dataset, parts.last().cloned().unwrap_or_default())
}

struct Rewriter<'a> {
    params: &'a [Json],
    positional: usize,
}

impl VisitorMut for Rewriter<'_> {
    type Break = String;

    fn post_visit_expr(&mut self, e: &mut Expr) -> ControlFlow<String> {
        match self.rewrite(e) {
            Ok(Some(new)) => *e = new,
            Ok(None) => {}
            Err(m) => return ControlFlow::Break(m),
        }
        ControlFlow::Continue(())
    }

    fn post_visit_value(&mut self, v: &mut ValueWithSpan) -> ControlFlow<String> {
        // GoogleSQL "..." and '''...''' / """...""" are strings; in DuckDB "..." is an identifier. Raw strings
        // (R'...') keep backslashes as written, as every DuckDB '...' string does.
        if let Value::DoubleQuotedString(s)
        | Value::TripleDoubleQuotedString(s)
        | Value::TripleSingleQuotedString(s)
        | Value::SingleQuotedRawStringLiteral(s)
        | Value::DoubleQuotedRawStringLiteral(s)
        | Value::TripleSingleQuotedRawStringLiteral(s)
        | Value::TripleDoubleQuotedRawStringLiteral(s) = &v.value
        {
            v.value = Value::SingleQuotedString(s.clone());
        }
        ControlFlow::Continue(())
    }

    fn post_visit_select(&mut self, s: &mut Select) -> ControlFlow<String> {
        // GROUP BY name: BigQuery resolves a SELECT alias first; DuckDB calls it ambiguous when a
        // FROM column shares the name. Grouping by the aliased expression means the same thing.
        if let GroupByExpr::Expressions(exprs, _) = &mut s.group_by {
            for g in exprs.iter_mut() {
                let Expr::Identifier(id) = g else { continue };
                let aliased = s.projection.iter().find_map(|p| match p {
                    SelectItem::ExprWithAlias { expr, alias } if alias.value.eq_ignore_ascii_case(&id.value) => Some(expr),
                    _ => None,
                });
                if let Some(expr) = aliased {
                    *g = expr.clone();
                }
            }
        }
        // BigQuery names an unaliased expression column f0_, f1_, ... by position.
        for (i, item) in s.projection.iter_mut().enumerate() {
            if let SelectItem::UnnamedExpr(e) = item {
                if !matches!(e, Expr::Identifier(_) | Expr::CompoundIdentifier(_)) {
                    *item = SelectItem::ExprWithAlias { expr: e.clone(), alias: Ident::new(format!("f{i}_")) };
                }
            }
        }
        // SELECT * EXCEPT (a) -> SELECT * EXCLUDE (a)
        for item in &mut s.projection {
            if let SelectItem::ExprWithAlias { alias, .. } = item {
                quote_keyword(alias);
            }
            if let SelectItem::Wildcard(o) | SelectItem::QualifiedWildcard(_, o) = item {
                if let Some(ex) = o.opt_except.take() {
                    let cols = std::iter::once(ex.first_element)
                        .chain(ex.additional_elements)
                        .map(|i| ObjectName::from(vec![i]))
                        .collect();
                    o.opt_exclude = Some(ExcludeSelectItem::Multiple(cols));
                }
            }
        }
        ControlFlow::Continue(())
    }

    fn post_visit_table_factor(&mut self, tf: &mut TableFactor) -> ControlFlow<String> {
        if let TableFactor::Table { name, alias, .. } = tf {
            let Some(sql) = information_schema(name, alias.as_ref()) else { return ControlFlow::Continue(()) };
            match Parser::new(&DuckDbDialect).try_with_sql(&sql).and_then(|mut p| p.parse_table_factor()) {
                Ok(new) => *tf = new,
                Err(e) => return ControlFlow::Break(format!("smallquery: cannot rewrite INFORMATION_SCHEMA: {e}")),
            }
            return ControlFlow::Continue(());
        }
        // FROM t, UNNEST(arr) AS x [WITH OFFSET AS i]
        //   -> FROM t, (SELECT unnest(arr) AS x [, generate_subscripts(arr, 1) - 1 AS i]) AS _unnest_x
        let TableFactor::UNNEST { alias, array_exprs, with_offset, with_offset_alias, .. } = tf else {
            return ControlFlow::Continue(());
        };
        let Some(arr) = array_exprs.first() else { return ControlFlow::Continue(()) };
        let col = alias
            .as_ref()
            .map(|a| a.columns.first().map(|c| c.name.value.clone()).unwrap_or(a.name.value.clone()))
            .unwrap_or_else(|| "unnest".into());
        let mut sql = format!("(SELECT unnest({arr}) AS {}", quote(&col));
        if *with_offset {
            let off = with_offset_alias.as_ref().map(|i| i.value.clone()).unwrap_or_else(|| "offset".into());
            sql += &format!(", generate_subscripts({arr}, 1) - 1 AS {}", quote(&off));
        }
        sql += &format!(") AS {}", quote(&format!("_unnest_{col}")));
        match Parser::new(&DuckDbDialect).try_with_sql(&sql).and_then(|mut p| p.parse_table_factor()) {
            Ok(new) => *tf = new,
            Err(e) => return ControlFlow::Break(format!("smallquery: cannot rewrite UNNEST: {e}")),
        }
        ControlFlow::Continue(())
    }

    fn post_visit_statement(&mut self, s: &mut Statement) -> ControlFlow<String> {
        // BigQuery storage/table options mean nothing to DuckDB.
        match s {
            Statement::CreateTable(ct) => {
                ct.partition_by = None;
                ct.cluster_by = None;
                ct.table_options = CreateTableOptions::None;
                for c in &mut ct.columns {
                    c.data_type = custom_type(&c.data_type);
                    c.options.retain(|o| !matches!(o.option, ColumnOption::Options(_)));
                }
                // `CREATE TABLE t (a INT64, ...) AS SELECT` (dbt's enforced contracts) names and types the query's
                // columns by position; DuckDB refuses a column list with AS, so the query casts them instead.
                // shortcut: constraints and defaults are dropped, until a client relies on them.
                let listed = !ct.columns.is_empty();
                if let Some(q) = ct.query.take_if(|_| listed) {
                    let mut seen = std::collections::HashSet::new();
                    if let Some(c) = ct.columns.iter().find(|c| !seen.insert(c.name.value.to_lowercase())) {
                        return ControlFlow::Break(format!("Duplicate column name {} in CREATE TABLE", c.name.value));
                    }
                    // Quoted, because DuckDB reserves words BigQuery doesn't (`offset`). The empty UNION ALL branch names
                    // the columns and makes DuckDB refuse a query with more or fewer of them, as BigQuery does.
                    let (casts, names): (Vec<String>, Vec<String>) = ct
                        .columns
                        .iter()
                        .map(|c| (quote(&c.name.value), &c.data_type))
                        .map(|(n, ty)| (format!("CAST({n} AS {ty}) AS {n}"), format!("NULL AS {n}")))
                        .unzip();
                    let sql = format!(
                        "WITH _ctas_query AS (SELECT 1), _ctas AS (SELECT {} WHERE false UNION ALL SELECT * FROM _ctas_query) SELECT {} FROM _ctas",
                        names.join(", "),
                        casts.join(", ")
                    );
                    let mut query = match Parser::new(&DuckDbDialect).try_with_sql(&sql).and_then(|mut p| p.parse_query()) {
                        Ok(query) => query,
                        Err(e) => return ControlFlow::Break(format!("smallquery: bad rewrite `{sql}`: {e}")),
                    };
                    // The query goes in as parsed: DuckDbDialect cannot read back everything it prints as.
                    query.with.as_mut().expect("the template has a WITH").cte_tables[0].query = q;
                    ct.query = Some(query);
                    ct.columns.clear();
                    ct.constraints.clear();
                }
            }
            Statement::CreateView(v) => v.options = CreateTableOptions::None,
            _ => {}
        }
        ControlFlow::Continue(())
    }
}

impl Rewriter<'_> {
    fn rewrite(&mut self, e: &mut Expr) -> Result<Option<Expr>, String> {
        let sql = match e {
            Expr::Value(v) => match &v.value {
                Value::Placeholder(p) => self.param(p)?,
                _ => return Ok(None),
            },
            // BigQuery's tokenizer reads `@name` as an identifier.
            Expr::Identifier(i) if i.quote_style.is_none() && i.value.starts_with('@') => self.param(&i.value)?,
            Expr::Identifier(i) => {
                quote_keyword(i);
                return Ok(None);
            }
            Expr::CompoundIdentifier(parts) => {
                parts.iter_mut().for_each(quote_keyword);
                return Ok(None);
            }
            Expr::Cast { kind, data_type, .. } => {
                if *kind == CastKind::SafeCast {
                    *kind = CastKind::TryCast;
                }
                *data_type = custom_type(data_type);
                return Ok(None);
            }
            Expr::TypedString(ts) => {
                ts.data_type = custom_type(&ts.data_type);
                return Ok(None);
            }
            Expr::In { expr, target: InTarget::Unnest(array_expr), negated, .. } => {
                format!("{expr} {}IN (SELECT unnest({array_expr}))", if *negated { "NOT " } else { "" })
            }
            Expr::Struct { values, fields } => {
                let items: Vec<String> = values
                    .iter()
                    .enumerate()
                    .map(|(i, v)| {
                        let (val, name) = match v {
                            Expr::Named { expr, name } => (expr.to_string(), name.value.clone()),
                            v => (
                                v.to_string(),
                                fields
                                    .get(i)
                                    .and_then(|f| f.field_name.as_ref().map(|n| n.value.clone()))
                                    .unwrap_or(format!("_field_{}", i + 1)),
                            ),
                        };
                        let val = match fields.get(i) {
                            Some(f) => format!("CAST({val} AS {})", duck_type(&f.field_type.to_string())),
                            None => val,
                        };
                        format!("{} := {val}", quote(&name))
                    })
                    .collect();
                format!("struct_pack({})", items.join(", "))
            }
            Expr::CompoundFieldAccess { access_chain, .. } => {
                // arr[OFFSET(i)] (0-based) / arr[ORDINAL(i)] (1-based) -> DuckDB's 1-based arr[i]
                for a in access_chain.iter_mut() {
                    if let AccessExpr::Subscript(Subscript::Index { index }) = a {
                        if let Expr::Function(f) = index {
                            let name = f.name.to_string().to_uppercase();
                            let args = args_of(f);
                            if args.len() == 1 {
                                let i = &args[0];
                                *index = match name.as_str() {
                                    "OFFSET" | "SAFE_OFFSET" => parse(&format!("({i}) + 1"))?,
                                    "ORDINAL" | "SAFE_ORDINAL" => parse(i)?,
                                    _ => continue,
                                };
                            }
                        }
                    }
                }
                return Ok(None);
            }
            Expr::Extract { field: DateTimeField::Custom(f), expr, .. } if f.value.eq_ignore_ascii_case("DAYOFWEEK") => {
                format!("(dayofweek({expr}) + 1)") // BigQuery: Sunday = 1
            }
            Expr::Function(f) if f.name.to_string().eq_ignore_ascii_case("ARRAY_AGG") => {
                // ARRAY_AGG(x IGNORE NULLS ORDER BY y LIMIT n) -> list_slice(array_agg(x ORDER BY y) FILTER (x IS NOT NULL), 1, n)
                let FunctionArguments::List(l) = &mut f.args else { return Ok(None) };
                let mut limit = None;
                let mut ignore_nulls = false;
                l.clauses.retain(|c| match c {
                    FunctionArgumentClause::Limit(n) => {
                        limit = Some(n.to_string());
                        false
                    }
                    FunctionArgumentClause::IgnoreOrRespectNulls(n) => {
                        ignore_nulls = *n == NullTreatment::IgnoreNulls;
                        false
                    }
                    _ => true,
                });
                if ignore_nulls && f.filter.is_none() {
                    let arg = args_of(f).into_iter().next().unwrap_or_default();
                    f.filter = Some(Box::new(parse(&format!("({arg}) IS NOT NULL"))?));
                }
                match limit {
                    Some(n) => format!("list_slice({f}, 1, {n})"),
                    None => return Ok(None),
                }
            }
            Expr::Function(f) if f.name.to_string().eq_ignore_ascii_case("APPROX_QUANTILES") => {
                // APPROX_QUANTILES([DISTINCT] x, n) -> quantile_disc([DISTINCT] x, [0 / n, 1 / n, ..., n / n]):
                // n + 1 values of x's type, NULLs ignored, NULL for no rows. DuckDB's quantiles are
                // exact and give the documented examples' results; `[OFFSET(k)]` then indexes the list.
                // https://cloud.google.com/bigquery/docs/reference/standard-sql/aggregate_functions#approx_quantiles
                let FunctionArguments::List(l) = &f.args else { return Ok(None) };
                if f.over.is_some() || f.filter.is_some() || !f.within_group.is_empty() {
                    return Err("smallquery: APPROX_QUANTILES takes no OVER, FILTER or WITHIN GROUP".into());
                }
                for c in &l.clauses {
                    match c {
                        FunctionArgumentClause::IgnoreOrRespectNulls(NullTreatment::IgnoreNulls) => {}
                        // shortcut: RESPECT NULLS is refused (DuckDB quantiles skip NULLs); fix if a client needs it.
                        // shortcut: WHERE is refused. BigQuery wants `n IGNORE NULLS WHERE c`, which sqlparser cannot
                        // parse; the orders it does parse are invalid in BigQuery. Fix when sqlparser accepts it.
                        other => return Err(format!("smallquery: APPROX_QUANTILES with {other} is not supported")),
                    }
                }
                if f.null_treatment == Some(NullTreatment::RespectNulls) {
                    return Err("smallquery: APPROX_QUANTILES with RESPECT NULLS is not supported".into());
                }
                let distinct = match l.duplicate_treatment {
                    Some(DuplicateTreatment::Distinct) => "DISTINCT ",
                    Some(DuplicateTreatment::All) => return Err("smallquery: APPROX_QUANTILES takes DISTINCT, not ALL".into()),
                    None => "",
                };
                let a = args_of(f);
                // shortcut: n is capped at 100000 so one query cannot build a huge quantile list.
                let n = a.get(1).and_then(|n| int_literal(n)).filter(|n| a.len() == 2 && (1..=100_000).contains(n));
                let Some(n) = n else {
                    return Err("smallquery: APPROX_QUANTILES needs a number of quantiles from 1 to 100000".into());
                };
                let qs: Vec<String> = (0..=n).map(|k| format!("{k} / {n}")).collect();
                format!("quantile_disc({distinct}{}, [{}])", a[0], qs.join(", "))
            }
            Expr::Function(f) => {
                let name = f.name.to_string().to_uppercase();
                match function(&name, &args_of(f))? {
                    Some(sql) => sql,
                    None => return Ok(None),
                }
            }
            _ => return Ok(None),
        };
        parse(&sql).map(Some)
    }

    /// `@name` / `?` -> a typed literal built from the request's queryParameters.
    fn param(&mut self, p: &str) -> Result<String, String> {
        let found = if let Some(name) = p.strip_prefix('@') {
            self.params.iter().find(|x| x["name"].as_str().is_some_and(|n| n.eq_ignore_ascii_case(name)))
        } else {
            self.positional += 1;
            self.params.get(self.positional - 1)
        };
        let found = found.ok_or(format!("Query parameter '{p}' not found"))?;
        literal(&found["parameterType"], &found["parameterValue"])
    }
}

/// `[project.]dataset.INFORMATION_SCHEMA.{COLUMNS,TABLES}` and `[region.]INFORMATION_SCHEMA.SCHEMATA`
/// -> DuckDB's information_schema, filtered to that dataset, with GoogleSQL type names
/// (`bq_type` is a macro installed at startup).
fn information_schema(name: &ObjectName, alias: Option<&TableAlias>) -> Option<String> {
    let parts: Vec<String> = name.0.iter().map(|p| p.to_string().trim_matches('"').to_string()).collect();
    let n = parts.len();
    if n < 2 || !parts[n - 2].eq_ignore_ascii_case("INFORMATION_SCHEMA") {
        return None;
    }
    let view = parts[n - 1].to_uppercase();
    let dataset = (n >= 3).then(|| format!(" AND table_schema = '{}'", parts[n - 3].replace('\'', "''")));
    let alias = alias.map(|a| a.to_string()).unwrap_or_else(|| quote(&view.to_lowercase()));
    let body = match view.as_str() {
        "COLUMNS" => format!(
            "SELECT table_catalog, table_schema, table_name, column_name, ordinal_position, is_nullable, \
             bq_type(data_type) AS data_type FROM information_schema.columns \
             WHERE table_catalog = current_database(){}",
            dataset.unwrap_or_default()
        ),
        "TABLES" => format!(
            "SELECT table_catalog, table_schema, table_name, \
             CASE table_type WHEN 'VIEW' THEN 'VIEW' ELSE 'BASE TABLE' END AS table_type \
             FROM information_schema.tables WHERE table_catalog = current_database(){}",
            dataset.unwrap_or_default()
        ),
        "SCHEMATA" => "SELECT catalog_name, schema_name FROM information_schema.schemata \
             WHERE catalog_name = current_database() AND schema_name NOT IN ('main', '_smallquery')"
            .to_string(),
        _ => return None,
    };
    Some(format!("({body}) AS {alias}"))
}

fn literal(ty: &Json, val: &Json) -> Result<String, String> {
    let t = ty["type"].as_str().unwrap_or("STRING").to_uppercase();
    if t == "ARRAY" {
        let items: Result<Vec<String>, String> = val["arrayValues"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|v| literal(&ty["arrayType"], v))
            .collect();
        let elem = duck_type(ty["arrayType"]["type"].as_str().unwrap_or("STRING"));
        return Ok(format!("CAST([{}] AS {elem}[])", items?.join(", ")));
    }
    if t == "STRUCT" {
        return Err("smallquery: STRUCT query parameters are not supported".into());
    }
    Ok(match &val["value"] {
        Json::Null => format!("CAST(NULL AS {})", duck_type(&t)),
        Json::String(s) => format!("CAST('{}' AS {})", s.replace('\'', "''"), duck_type(&t)),
        other => format!("CAST('{other}' AS {})", duck_type(&t)),
    })
}

/// The value of an INT64 literal or query parameter argument, as it prints after the rewrite:
/// `2`, `+2`, `(2)`, `0x2` (already decimal, see `requote`), or `CAST('2' AS BIGINT)` from `literal`.
fn int_literal(s: &str) -> Option<i64> {
    let mut s = s.trim();
    while let Some(inner) = s.strip_prefix('(').and_then(|x| x.strip_suffix(')')) {
        s = inner.trim();
    }
    s = s.strip_prefix("CAST('").and_then(|x| x.strip_suffix("' AS BIGINT)")).unwrap_or(s);
    s.strip_prefix('+').map(str::trim).unwrap_or(s).parse().ok()
}

fn args_of(f: &Function) -> Vec<String> {
    match &f.args {
        FunctionArguments::List(l) => l
            .args
            .iter()
            .map(|a| match a {
                FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => e.to_string(),
                other => other.to_string(),
            })
            .collect(),
        _ => vec![],
    }
}

/// GoogleSQL function -> DuckDB SQL. None = same name and meaning in DuckDB.
fn function(name: &str, a: &[String]) -> Result<Option<String>, String> {
    let arg = |i: usize, default: &str| a.get(i).cloned().unwrap_or(default.into());
    Ok(Some(match (name, a.len()) {
        ("DATE", 1) => format!("CAST({} AS DATE)", a[0]),
        ("DATE", 3) => format!("make_date({}, {}, {})", a[0], a[1], a[2]),
        ("DATETIME", 1) => format!("CAST({} AS TIMESTAMP)", a[0]),
        ("TIMESTAMP", 1) => format!("CAST({} AS TIMESTAMPTZ)", a[0]),
        ("DATE_ADD", 2) => format!("CAST(({}) + {} AS DATE)", a[0], a[1]),
        ("DATE_SUB", 2) => format!("CAST(({}) - {} AS DATE)", a[0], a[1]),
        ("DATETIME_ADD" | "TIMESTAMP_ADD", 2) => format!("(({}) + {})", a[0], a[1]),
        ("DATETIME_SUB" | "TIMESTAMP_SUB", 2) => format!("(({}) - {})", a[0], a[1]),
        // shortcut: WEEK diffs use DuckDB's ISO (Monday) weeks, BigQuery's are Sunday-based.
        ("DATE_DIFF", 3) => format!("date_diff('{}', {}, {})", part(&a[2]), a[1], a[0]),
        ("DATETIME_DIFF" | "TIMESTAMP_DIFF", 3) => format!("date_sub('{}', {}, {})", part(&a[2]), a[1], a[0]),
        ("DATE_TRUNC", 2) => format!("CAST({} AS DATE)", trunc(&a[0], &a[1])?),
        ("DATETIME_TRUNC" | "TIMESTAMP_TRUNC", 2) => trunc(&a[0], &a[1])?,
        // https://cloud.google.com/bigquery/docs/reference/standard-sql/net_functions#nethost
        ("NET.HOST", 1) => format!(
            r"NULLIF(regexp_extract(trim({}), '^(?:(?:[A-Za-z][A-Za-z0-9+.\-]*:)?//)?(?:[^@/?#]*@)?(\[[^\]]*\]|[^:/?#]*)', 1), '')",
            a[0]
        ),
        ("LAST_DAY", 1) => format!("last_day({})", a[0]),
        ("CURRENT_DATE", 0) => "current_date".into(),
        ("CURRENT_TIMESTAMP", 0) => "get_current_timestamp()".into(),
        ("CURRENT_DATETIME", 0) => "CAST(get_current_timestamp() AS TIMESTAMP)".into(),
        ("PARSE_DATE", 2) => format!("CAST(strptime({}, {}) AS DATE)", a[1], a[0]),
        ("PARSE_DATETIME", 2) => format!("CAST(strptime({}, {}) AS TIMESTAMP)", a[1], a[0]),
        ("PARSE_TIMESTAMP", 2) => format!("CAST(strptime({}, {}) AS TIMESTAMPTZ)", a[1], a[0]),
        ("FORMAT_DATE" | "FORMAT_DATETIME" | "FORMAT_TIMESTAMP", 2) => format!("strftime({}, {})", a[1], a[0]),
        ("UNIX_SECONDS", 1) => format!("CAST(epoch({}) AS BIGINT)", a[0]),
        ("UNIX_MILLIS", 1) => format!("epoch_ms({})", a[0]),
        ("UNIX_MICROS", 1) => format!("epoch_us({})", a[0]),
        ("TIMESTAMP_SECONDS", 1) => format!("to_timestamp({})", a[0]),
        ("TIMESTAMP_MILLIS", 1) => format!("CAST(make_timestamp(({}) * 1000) AS TIMESTAMPTZ)", a[0]),
        ("TIMESTAMP_MICROS", 1) => format!("CAST(make_timestamp({}) AS TIMESTAMPTZ)", a[0]),
        ("GENERATE_DATE_ARRAY", 2 | 3) => format!(
            "CAST(generate_series(CAST({} AS DATE), CAST({} AS DATE), {}) AS DATE[])",
            a[0],
            a[1],
            arg(2, "INTERVAL 1 DAY")
        ),
        ("COUNTIF", 1) => format!("count_if({})", a[0]),
        ("LOGICAL_OR", 1) => format!("bool_or({})", a[0]),
        ("LOGICAL_AND", 1) => format!("bool_and({})", a[0]),
        ("SAFE_DIVIDE", 2) => format!("(CASE WHEN ({1}) = 0 THEN NULL ELSE ({0}) / ({1}) END)", a[0], a[1]),
        ("DIV", 2) => format!("(({}) // ({}))", a[0], a[1]),
        // shortcut: goes through DOUBLE, so it can be off in the last digit for >15 significant digits.
        ("TRUNC", 2) => format!("(trunc(({0}) * pow(10, {1})) / pow(10, {1}))", a[0], a[1]),
        ("SPLIT", 1 | 2) => format!("string_split({}, {})", a[0], arg(1, "','")),
        ("ARRAY_LENGTH", 1) => format!("len({})", a[0]),
        ("JSON_VALUE" | "JSON_EXTRACT_SCALAR", 1 | 2) => format!("json_extract_string({}, {})", a[0], arg(1, "'$'")),
        ("JSON_QUERY" | "JSON_EXTRACT", 1 | 2) => format!("json_extract({}, {})", a[0], arg(1, "'$'")),
        ("JSON_QUERY_ARRAY" | "JSON_EXTRACT_ARRAY", 1 | 2) => {
            format!("CAST(json_extract({}, {}) AS JSON[])", a[0], arg(1, "'$'"))
        }
        // shortcut: PARSE_JSON's wide_number_mode argument is ignored; DuckDB keeps numbers as written.
        ("PARSE_JSON", 1 | 2) => format!("CAST({} AS JSON)", a[0]),
        ("TO_JSON_STRING", 1) => format!("CAST(to_json({}) AS VARCHAR)", a[0]),
        ("REGEXP_CONTAINS", 2) => format!("regexp_matches({}, {})", a[0], a[1]),
        ("GENERATE_UUID", 0) => "CAST(uuid() AS VARCHAR)".into(),
        _ => return Ok(None),
    }))
}

/// `MONTH`, `WEEK`, `WEEK(MONDAY)`, `ISOWEEK` -> DuckDB date_trunc.
fn trunc(x: &str, p: &str) -> Result<String, String> {
    Ok(match p.to_uppercase().replace(' ', "").as_str() {
        "WEEK" | "WEEK(SUNDAY)" => format!("(date_trunc('week', ({x}) + INTERVAL 1 DAY) - INTERVAL 1 DAY)"),
        "WEEK(MONDAY)" | "ISOWEEK" => format!("date_trunc('week', {x})"),
        w if w.starts_with("WEEK(") => return Err(format!("smallquery: DATE_TRUNC to {w} is not supported")),
        other => format!("date_trunc('{}', {x})", part(other)),
    })
}

fn part(p: &str) -> String {
    p.trim().to_lowercase()
}

/// DuckDB keywords that cannot be a bare column name (`SELECT duckdb_keywords()` where the category
/// is not 'unreserved'), minus the ones BigQuery reserves too, which arrive quoted already.
const DUCKDB_KEYWORDS: &[&str] = &[
    "ANALYSE", "ANALYZE", "ANTI", "ASOF", "ASYMMETRIC", "AT", "AUTHORIZATION", "BIGINT", "BINARY", "BIT",
    "BOOLEAN", "BOTH", "CHAR", "CHARACTER", "CHECK", "COALESCE", "COLLATION", "COLUMN", "COLUMNS",
    "CONCURRENTLY", "CONSTRAINT", "DEC", "DECIMAL", "DEFERRABLE", "DESCRIBE", "DO", "EXTRACT", "FLOAT",
    "FOREIGN", "FREEZE", "GENERATED", "GLOB", "GROUPING_ID", "ILIKE", "INITIALLY", "INOUT", "INT", "INTEGER",
    "ISNULL", "LAMBDA", "LEADING", "LIMIT", "MAP", "NATIONAL", "NCHAR", "NONE", "NOTNULL", "NULLIF", "NUMERIC",
    "OFFSET", "ONLY", "OUT", "OVERLAPS", "OVERLAY", "PIVOT", "PIVOT_LONGER", "PIVOT_WIDER", "PLACING",
    "POSITION", "POSITIONAL", "PRECISION", "PRIMARY", "QUALIFY", "REAL", "REFERENCES", "RETURNING", "ROW",
    "SEMI", "SETOF", "SHOW", "SIMILAR", "SMALLINT", "STRUCT", "SUBSTRING", "SUMMARIZE", "SYMMETRIC", "TABLE",
    "TABLESAMPLE", "TIME", "TIMESTAMP", "TRAILING", "TREAT", "TRIM", "TRY_CAST", "TUPLE", "UNIQUE", "UNPACK",
    "UNPIVOT", "VALUES", "VARCHAR", "VARIADIC", "VERBOSE",
];

/// A column or alias named like a DuckDB keyword (`at`, `time`, `values`) must be quoted there.
fn quote_keyword(i: &mut Ident) {
    if i.quote_style.is_none() && DUCKDB_KEYWORDS.iter().any(|k| k.eq_ignore_ascii_case(&i.value)) {
        i.quote_style = Some('"');
    }
}

fn custom_type(dt: &DataType) -> DataType {
    DataType::Custom(ObjectName::from(vec![Ident::new(duck_type(&dt.to_string()))]), vec![])
}

fn parse(sql: &str) -> Result<Expr, String> {
    Parser::new(&DuckDbDialect)
        .try_with_sql(sql)
        .and_then(|mut p| p.parse_expr())
        .map_err(|e| format!("smallquery: bad rewrite `{sql}`: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(sql: &str) -> String {
        translate(sql, &[]).unwrap().remove(0).sql
    }

    #[test]
    fn rewrites_googlesql() {
        assert_eq!(
            t("SELECT DATE_SUB(CURRENT_DATE(), INTERVAL 2 DAY) FROM `p.d.t`"),
            "SELECT CAST((current_date) - INTERVAL 2 DAY AS DATE) AS f0_ FROM \"p\".\"d\".\"t\""
        );
        assert_eq!(t("SELECT SPLIT(url, '?')[OFFSET(0)] FROM x"), "SELECT string_split(url, '?')[(0) + 1] AS f0_ FROM x");
        assert_eq!(t("SELECT SAFE_CAST(a AS INT64) FROM x"), "SELECT TRY_CAST(a AS BIGINT) AS f0_ FROM x");
        assert_eq!(t("SELECT * EXCEPT (a) FROM x"), "SELECT * EXCLUDE (a) FROM x");
        assert_eq!(
            t("SELECT \"it's\" AS s, DATE \"2026-03-01\" AS d FROM x"),
            "SELECT 'it''s' AS s, DATE '2026-03-01' AS d FROM x"
        );
        assert_eq!(t("SELECT at, x.time AS values FROM x"), "SELECT \"at\", x.\"time\" AS \"values\" FROM x");
        assert_eq!(
            t("SELECT 1 FROM x WHERE id IN UNNEST([1, 2])"),
            "SELECT 1 AS f0_ FROM x WHERE id IN (SELECT unnest([1, 2]))"
        );
        assert_eq!(
            t("SELECT DATE_TRUNC(DATE(created_at), WEEK(MONDAY)) FROM x"),
            "SELECT CAST(date_trunc('week', CAST(created_at AS DATE)) AS DATE) AS f0_ FROM x"
        );
    }

    #[test]
    fn rewrites_unnest_with_offset() {
        assert_eq!(
            t("SELECT item, i FROM e CROSS JOIN UNNEST(e.items) AS item WITH OFFSET AS i"),
            "SELECT item, i FROM e CROSS JOIN (SELECT unnest(e.items) AS \"item\", generate_subscripts(e.items, 1) - 1 AS \"i\") AS \"_unnest_item\""
        );
    }

    #[test]
    fn reads_changes_as_a_name() {
        // BigQuery has no CHANGES clause; sqlparser reads one after any table for Snowflake.
        assert_eq!(t("SELECT changes.id FROM events changes"), "SELECT changes.id FROM events changes");
        assert_eq!(
            t("SELECT c.id FROM events changes CROSS JOIN UNNEST(changes.items) AS c"),
            "SELECT c.id FROM events changes CROSS JOIN (SELECT unnest(changes.items) AS \"c\") AS \"_unnest_c\""
        );
        assert_eq!(t("SELECT changes FROM events"), "SELECT changes FROM events");
    }

    #[test]
    fn reads_raw_strings() {
        assert_eq!(
            t(r#"SELECT REGEXP_REPLACE(host, R'^www\.', ''), r"a\d", R'''it's''' FROM x"#),
            r"SELECT REGEXP_REPLACE(host, '^www\.', '') AS f0_, 'a\d' AS f1_, 'it''s' AS f2_ FROM x"
        );
    }

    #[test]
    fn net_host_matches_bigquery() {
        // The examples in BigQuery's NET.HOST documentation.
        let db = duckdb::Connection::open_in_memory().unwrap();
        let host = |url: &str| -> Option<String> {
            db.query_row(&t(&format!("SELECT NET.HOST('{url}')")), [], |r| r.get(0)).unwrap()
        };
        assert_eq!(host(""), None);
        assert_eq!(host("http://abc.xyz").as_deref(), Some("abc.xyz"));
        assert_eq!(host("//user:password@a.b:80/path?query").as_deref(), Some("a.b"));
        assert_eq!(host("https://[::1]:80").as_deref(), Some("[::1]"));
        assert_eq!(host("http://例子.卷筒纸.中国").as_deref(), Some("例子.卷筒纸.中国"));
        assert_eq!(host("    www.Example.Co.UK    ").as_deref(), Some("www.Example.Co.UK"));
        assert_eq!(host("mailto:?to=&subject=&body=").as_deref(), Some("mailto"));
    }

    #[test]
    fn casts_a_ctas_column_list() {
        let s = translate("CREATE OR REPLACE TABLE d.t (id INT64 NOT NULL, name STRING) AS (SELECT 1 AS x, 'a' AS y)", &[])
            .unwrap()
            .remove(0);
        assert_eq!(
            s.sql,
            "CREATE OR REPLACE TABLE d.t AS WITH _ctas_query AS ((SELECT 1 AS x, 'a' AS y)), _ctas AS (SELECT NULL AS \"id\", NULL AS \"name\" WHERE false UNION ALL SELECT * FROM _ctas_query) SELECT CAST(\"id\" AS BIGINT) AS \"id\", CAST(\"name\" AS VARCHAR) AS \"name\" FROM _ctas"
        );
        assert_eq!(s.statement_type, "CREATE_TABLE_AS_SELECT");
        let db = duckdb::Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE SCHEMA d").unwrap();
        db.execute_batch(&s.sql).unwrap();
        let row: (i64, String) = db.query_row("SELECT id, name FROM d.t", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(row, (1, "a".into()));
        // A column list longer or shorter than the query's is an error, not a table with columns missing.
        for sql in ["CREATE TABLE d.u (a INT64) AS SELECT 1, 'x'", "CREATE TABLE d.u (a INT64, b INT64) AS SELECT 1"] {
            assert!(db.execute_batch(&t(sql)).unwrap_err().to_string().contains("same number of result columns"));
        }
        assert!(translate("CREATE TABLE d.u (a INT64, A INT64) AS SELECT 1, 2", &[]).err().unwrap().contains("Duplicate column"));
        // A table constraint, and a query DuckDbDialect cannot parse back once printed.
        db.execute_batch(&t(
            "CREATE TABLE d.w (a INT64, PRIMARY KEY (a) NOT ENFORCED) AS SELECT LAST_VALUE(id IGNORE NULLS) OVER (ORDER BY id) FROM d.t",
        ))
        .unwrap();
        // Names DuckDB reserves and BigQuery doesn't, and a query with its own WITH, ORDER BY and struct column.
        db.execute_batch(&t(
            "CREATE TABLE d.v (offset INT64, `my col` DATE, s STRUCT<x INT64>) AS WITH q AS (SELECT 2 AS n UNION ALL SELECT 1) SELECT n, '2026-01-02', STRUCT(n AS x) FROM q ORDER BY n LIMIT 1",
        ))
        .unwrap();
        let row: (i64, String, i64) = db
            .query_row("SELECT \"offset\", CAST(\"my col\" AS VARCHAR), s.x FROM d.v", [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .unwrap();
        assert_eq!(row, (1, "2026-01-02".into(), 1));
    }

    #[test]
    fn reads_epoch_milliseconds_and_microseconds() {
        let db = duckdb::Connection::open_in_memory().unwrap();
        let text = |sql: &str| -> String {
            db.query_row(&format!("SELECT strftime(({}), '%Y-%m-%d %H:%M:%S.%f')", t(sql).trim_start_matches("SELECT ").trim_end_matches(" AS f0_")), [], |r| r.get(0)).unwrap()
        };
        assert_eq!(text("SELECT TIMESTAMP_MILLIS(1230219000123)"), "2008-12-25 15:30:00.123000");
        assert_eq!(text("SELECT TIMESTAMP_MICROS(1230219000123456)"), "2008-12-25 15:30:00.123456");
    }

    #[test]
    fn parses_json() {
        assert_eq!(t("SELECT PARSE_JSON('{\"a\": 70}')"), "SELECT CAST('{\"a\": 70}' AS JSON) AS f0_");
        let db = duckdb::Connection::open_in_memory().unwrap();
        let sql = t("SELECT JSON_VALUE(PARSE_JSON('{\"a\": 70}'), '$.a')");
        assert_eq!(db.query_row(&sql, [], |r| r.get::<_, String>(0)).unwrap(), "70");
    }

    #[test]
    fn strips_table_options_and_reports_target() {
        let s = translate(
            "create or replace table `p`.`d`.`t` partition by created_at cluster by a, b OPTIONS() as (select 1 as a)",
            &[],
        )
        .unwrap()
        .remove(0);
        assert_eq!(s.statement_type, "CREATE_TABLE_AS_SELECT");
        assert_eq!(s.target, Some(("d".into(), "t".into())));
        assert!(!s.sql.to_uppercase().contains("PARTITION"), "{}", s.sql);
    }

    #[test]
    fn rewrites_approx_quantiles() {
        assert_eq!(
            t("SELECT APPROX_QUANTILES(x, 4) FROM e"),
            "SELECT quantile_disc(x, [0 / 4, 1 / 4, 2 / 4, 3 / 4, 4 / 4]) AS f0_ FROM e"
        );
        assert_eq!(
            t("SELECT APPROX_QUANTILES(DISTINCT x, 2)[SAFE_OFFSET(1)] AS m FROM e"),
            "SELECT quantile_disc(DISTINCT x, [0 / 2, 1 / 2, 2 / 2])[(1) + 1] AS m FROM e"
        );
        assert_eq!(
            t("SELECT APPROX_QUANTILES(x, 2 IGNORE NULLS) FROM e"),
            "SELECT quantile_disc(x, [0 / 2, 1 / 2, 2 / 2]) AS f0_ FROM e"
        );
        // Every INT64 literal spelling works for n.
        for n in ["+2", "0x2", "0X2", "(2)"] {
            assert_eq!(
                t(&format!("SELECT APPROX_QUANTILES(x, {n}) FROM e")),
                "SELECT quantile_disc(x, [0 / 2, 1 / 2, 2 / 2]) AS f0_ FROM e",
                "{n}"
            );
        }
        let n = serde_json::json!([{"name": "n", "parameterType": {"type": "INT64"}, "parameterValue": {"value": "2"}}]);
        assert_eq!(
            translate("SELECT APPROX_QUANTILES(x, @n) FROM e", n.as_array().unwrap()).unwrap().remove(0).sql,
            "SELECT quantile_disc(x, [0 / 2, 1 / 2, 2 / 2]) AS f0_ FROM e"
        );
        for refused in [
            "SELECT APPROX_QUANTILES(x, 2 RESPECT NULLS) FROM e",
            "SELECT APPROX_QUANTILES(ALL x, 2) FROM e",
            "SELECT APPROX_QUANTILES(x, 2) OVER () FROM e",
            "SELECT APPROX_QUANTILES(x, 2 WHERE x > 5) FROM e",
            "SELECT APPROX_QUANTILES(x, 2 WHERE x > 5 IGNORE NULLS) FROM e",
            "SELECT APPROX_QUANTILES(x, 0) FROM e",
            "SELECT APPROX_QUANTILES(x, -2) FROM e",
            "SELECT APPROX_QUANTILES(x, 4000000000) FROM e",
        ] {
            assert!(translate(refused, &[]).is_err(), "{refused}");
        }
    }

    /// Runs the translated SQL in DuckDB and returns the first column of each row.
    fn run(sql: &str) -> Vec<Option<i64>> {
        let db = duckdb::Connection::open_in_memory().unwrap();
        let mut stmt = db.prepare(&t(sql)).unwrap();
        let rows = stmt.query_map([], |r| r.get::<_, Option<i64>>(0)).unwrap();
        rows.map(Result::unwrap).collect()
    }

    #[test]
    fn approx_quantiles_match_bigquery() {
        let xs = "FROM UNNEST([1, 2, 3, 4, 5, 6, 7, 8, 9, 10]) AS x";
        // Median and 90th percentile; INT64 in, INT64 out.
        assert_eq!(run(&format!("SELECT APPROX_QUANTILES(x, 100)[SAFE_OFFSET(50)] {xs}")), [Some(5)]);
        assert_eq!(run(&format!("SELECT APPROX_QUANTILES(x, 100)[OFFSET(90)] {xs}")), [Some(9)]);
        // ORDINAL is 1-based: [ORDINAL(1)] is the minimum, [ORDINAL(n + 1)] the maximum.
        assert_eq!(run(&format!("SELECT APPROX_QUANTILES(x, 4)[ORDINAL(1)] {xs}")), [Some(1)]);
        assert_eq!(run(&format!("SELECT APPROX_QUANTILES(x, 4)[SAFE_ORDINAL(5)] {xs}")), [Some(10)]);
        // NULLs are ignored.
        assert_eq!(
            run("SELECT APPROX_QUANTILES(x, 2)[OFFSET(1)] FROM UNNEST([NULL, NULL, 1, 2, 3]) AS x"),
            [Some(2)]
        );
        // The BigQuery docs' examples: [1, 5, 10], and [1, 6, 10] with DISTINCT.
        let dup = "FROM UNNEST([1, 1, 1, 4, 5, 6, 7, 8, 9, 10]) AS x";
        assert_eq!(run(&format!("SELECT APPROX_QUANTILES(x, 2)[OFFSET(1)] {dup}")), [Some(5)]);
        assert_eq!(run(&format!("SELECT APPROX_QUANTILES(DISTINCT x, 2)[OFFSET(1)] {dup}")), [Some(6)]);
        // An empty group gives NULL with SAFE_OFFSET.
        assert_eq!(run(&format!("SELECT APPROX_QUANTILES(x, 100)[SAFE_OFFSET(50)] {xs} WHERE x > 10")), [None]);
    }

    #[test]
    fn reads_hex_integer_literals() {
        assert_eq!(t("SELECT 0x10, 0X1F, -0x2 FROM x"), "SELECT 16 AS f0_, 31 AS f1_, -2 AS f2_ FROM x");
        assert_eq!(t("SELECT 1 FROM x WHERE id = 0xff"), "SELECT 1 AS f0_ FROM x WHERE id = 255");
        // A column named like X1F after a space is still a column.
        assert_eq!(t("SELECT 0 X1F FROM x"), "SELECT 0 AS X1F FROM x");
        // Only the 0x spelling is an integer; BigQuery has no X'...' literal. Works on later lines too.
        assert!(translate("SELECT X'1F'", &[]).is_err());
        // A literal running straight into a name is a typo, not `literal AS name`.
        for typo in ["SELECT 0x1g", "SELECT 0X1g", "SELECT 0x1F2g FROM x", "SELECT 12abc"] {
            assert!(translate(typo, &[]).is_err(), "{typo}");
        }
        assert_eq!(t("SELECT 0x1 g, 12 abc FROM x"), "SELECT 1 AS g, 12 AS abc FROM x");
        // Digits in unquoted dashed project names stay as written.
        for name in ["my-project-007", "my-project-123"] {
            assert_eq!(t(&format!("SELECT a FROM {name}.d.t")), format!("SELECT a FROM {name}.d.t"));
        }
        assert_eq!(t("SELECT a-1, a - 0x1F FROM x"), "SELECT a - 1 AS f0_, a - 31 AS f1_ FROM x");
        assert_eq!(t("SELECT 1 AS a,\n  0x1F AS b FROM x"), "SELECT 1 AS a, 31 AS b FROM x");
        // INT64 bounds, as BigQuery checks them: the minimum needs its minus sign.
        assert_eq!(
            t("SELECT 0x7FFFFFFFFFFFFFFF, -0x8000000000000000, - 9223372036854775808 FROM x"),
            "SELECT 9223372036854775807 AS f0_, -9223372036854775808 AS f1_, -9223372036854775808 AS f2_ FROM x"
        );
        for (sql, err) in [
            ("SELECT 0x8000000000000000", "Invalid hex integer literal: 0x8000000000000000"),
            ("SELECT 0X8000000000000000", "Invalid hex integer literal: 0X8000000000000000"),
            ("SELECT 9223372036854775808", "Invalid integer literal: 9223372036854775808"),
            ("SELECT 123456789012345678901234567890123456789012", "Invalid integer literal: 123456789012345678901234567890123456789012"),
        ] {
            assert_eq!(translate(sql, &[]).err().as_deref(), Some(err), "{sql}");
        }
    }

    #[test]
    fn binds_parameters_as_literals() {
        let params = serde_json::json!([
            {"name": "ids", "parameterType": {"type": "ARRAY", "arrayType": {"type": "STRING"}},
             "parameterValue": {"arrayValues": [{"value": "1"}, {"value": "o'k"}]}},
            {"name": "d", "parameterType": {"type": "DATE"}, "parameterValue": {"value": "2024-01-01"}}
        ]);
        let s = translate("SELECT 1 FROM x WHERE d >= @d AND id IN UNNEST(@ids)", params.as_array().unwrap())
            .unwrap()
            .remove(0)
            .sql;
        assert!(s.contains("CAST('2024-01-01' AS DATE)"), "{s}");
        assert!(s.contains("'o''k'"), "{s}");
    }
}
