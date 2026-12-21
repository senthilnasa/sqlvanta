//! Pure SQL generation for the visual query builder.
//!
//! The generator only knows about a [`QuerySpec`] and a [`Dialect`]; it has no
//! UI or database dependencies so every dialect can be unit tested.

use sqlvanta_core::engine::Dialect;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum JoinKind {
    #[default]
    Inner,
    Left,
    Right,
    Full,
}

impl JoinKind {
    pub const ALL: [JoinKind; 4] = [JoinKind::Inner, JoinKind::Left, JoinKind::Right, JoinKind::Full];

    pub fn keyword(self) -> &'static str {
        match self {
            JoinKind::Inner => "INNER JOIN",
            JoinKind::Left => "LEFT JOIN",
            JoinKind::Right => "RIGHT JOIN",
            JoinKind::Full => "FULL JOIN",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            JoinKind::Inner => "INNER",
            JoinKind::Left => "LEFT",
            JoinKind::Right => "RIGHT",
            JoinKind::Full => "FULL",
        }
    }

    /// Whether the engine can run this kind of join. SQLite only gets INNER
    /// and LEFT (RIGHT/FULL need SQLite 3.39+), MySQL has no FULL JOIN.
    pub fn supported(self, d: Dialect) -> bool {
        match (self, d) {
            (JoinKind::Inner | JoinKind::Left, _) => true,
            (JoinKind::Right, Dialect::Sqlite) => false,
            (JoinKind::Right, _) => true,
            (JoinKind::Full, Dialect::Postgres | Dialect::SqlServer) => true,
            (JoinKind::Full, _) => false,
        }
    }

    /// The same join seen from the other table.
    pub fn flipped(self) -> JoinKind {
        match self {
            JoinKind::Left => JoinKind::Right,
            JoinKind::Right => JoinKind::Left,
            k => k,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Agg {
    #[default]
    None,
    Count,
    Sum,
    Avg,
    Min,
    Max,
}

impl Agg {
    pub const ALL: [Agg; 6] = [Agg::None, Agg::Count, Agg::Sum, Agg::Avg, Agg::Min, Agg::Max];
    pub fn label(self) -> &'static str {
        match self {
            Agg::None => "—",
            Agg::Count => "COUNT",
            Agg::Sum => "SUM",
            Agg::Avg => "AVG",
            Agg::Min => "MIN",
            Agg::Max => "MAX",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SortDir {
    #[default]
    None,
    Asc,
    Desc,
}

impl SortDir {
    pub const ALL: [SortDir; 3] = [SortDir::None, SortDir::Asc, SortDir::Desc];
    pub fn label(self) -> &'static str {
        match self {
            SortDir::None => "—",
            SortDir::Asc => "ASC",
            SortDir::Desc => "DESC",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CmpOp {
    #[default]
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    Like,
    NotLike,
    In,
    NotIn,
    Between,
    IsNull,
    NotNull,
}

impl CmpOp {
    pub const ALL: [CmpOp; 13] = [
        CmpOp::Eq,
        CmpOp::Ne,
        CmpOp::Lt,
        CmpOp::Le,
        CmpOp::Gt,
        CmpOp::Ge,
        CmpOp::Like,
        CmpOp::NotLike,
        CmpOp::In,
        CmpOp::NotIn,
        CmpOp::Between,
        CmpOp::IsNull,
        CmpOp::NotNull,
    ];
    pub fn label(self) -> &'static str {
        match self {
            CmpOp::Eq => "=",
            CmpOp::Ne => "<>",
            CmpOp::Lt => "<",
            CmpOp::Le => "<=",
            CmpOp::Gt => ">",
            CmpOp::Ge => ">=",
            CmpOp::Like => "LIKE",
            CmpOp::NotLike => "NOT LIKE",
            CmpOp::In => "IN",
            CmpOp::NotIn => "NOT IN",
            CmpOp::Between => "BETWEEN",
            CmpOp::IsNull => "IS NULL",
            CmpOp::NotNull => "IS NOT NULL",
        }
    }
    pub fn needs_value(self) -> bool {
        !matches!(self, CmpOp::IsNull | CmpOp::NotNull)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableRef {
    pub db: String,
    pub table: String,
    pub alias: String,
}

/// Join between two tables (indexes into [`QuerySpec::tables`]). `pairs` are
/// (column of `a`, column of `b`); `kind` reads "a KIND JOIN b".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JoinSpec {
    pub a: usize,
    pub b: usize,
    pub kind: JoinKind,
    pub pairs: Vec<(String, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectItem {
    pub table: usize,
    /// Column name, or `*` (for `COUNT(*)`).
    pub column: String,
    pub alias: String,
    pub agg: Agg,
    pub sort: SortDir,
    /// Position among the ORDER BY items (lower first).
    pub sort_order: u32,
    pub group: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cond {
    pub table: usize,
    pub column: String,
    pub op: CmpOp,
    pub value: String,
    /// Combine with the previous condition using OR (otherwise AND).
    pub or: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HavingCond {
    pub table: usize,
    pub column: String,
    pub agg: Agg,
    pub op: CmpOp,
    pub value: String,
    pub or: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuerySpec {
    pub dialect: Dialect,
    pub tables: Vec<TableRef>,
    pub joins: Vec<JoinSpec>,
    pub select: Vec<SelectItem>,
    pub wheres: Vec<Cond>,
    pub havings: Vec<HavingCond>,
    pub distinct: bool,
    pub limit: Option<u64>,
    pub offset: Option<u64>,
}

impl QuerySpec {
    pub fn new(dialect: Dialect) -> Self {
        Self {
            dialect,
            tables: Vec::new(),
            joins: Vec::new(),
            select: Vec::new(),
            wheres: Vec::new(),
            havings: Vec::new(),
            distinct: false,
            limit: None,
            offset: None,
        }
    }
}

/// True for plain decimal numbers that can be written without quotes.
pub fn is_plain_number(v: &str) -> bool {
    let v = v.trim();
    if v.is_empty() || !v.chars().all(|c| c.is_ascii_digit() || matches!(c, '.' | '-' | 'e' | 'E' | '+')) {
        return false;
    }
    if v.starts_with('+') || v.parse::<f64>().map(|f| !f.is_finite()).unwrap_or(true) {
        return false;
    }
    // "007" is an identifier-like string, not a number.
    let digits = v.trim_start_matches('-');
    !(digits.len() > 1 && digits.starts_with('0') && digits.as_bytes()[1].is_ascii_digit())
}

/// A value as an SQL literal: numbers as they are, everything else quoted.
pub fn literal(d: Dialect, v: &str) -> String {
    if is_plain_number(v) {
        v.trim().to_string()
    } else {
        d.quote_literal(v)
    }
}

fn col_ref(spec: &QuerySpec, table: usize, column: &str) -> String {
    let d = spec.dialect;
    if column == "*" {
        return "*".into();
    }
    match spec.tables.get(table) {
        Some(t) => format!("{}.{}", d.quote_ident(&t.alias), d.quote_ident(column)),
        None => d.quote_ident(column),
    }
}

fn agg_expr(spec: &QuerySpec, agg: Agg, table: usize, column: &str) -> String {
    let c = col_ref(spec, table, column);
    match agg {
        Agg::None => c,
        a => format!("{}({c})", a.label()),
    }
}

fn compare(d: Dialect, lhs: &str, op: CmpOp, value: &str) -> String {
    match op {
        CmpOp::IsNull => format!("{lhs} IS NULL"),
        CmpOp::NotNull => format!("{lhs} IS NOT NULL"),
        CmpOp::In | CmpOp::NotIn => {
            let items: Vec<String> = value.split(',').map(str::trim).filter(|s| !s.is_empty()).map(|s| literal(d, s)).collect();
            let list = if items.is_empty() { "NULL".to_string() } else { items.join(", ") };
            format!("{lhs} {} ({list})", op.label())
        }
        CmpOp::Between => {
            let (a, b) = value.split_once(',').unwrap_or((value, value));
            format!("{lhs} BETWEEN {} AND {}", literal(d, a.trim()), literal(d, b.trim()))
        }
        _ => format!("{lhs} {} {}", op.label(), literal(d, value)),
    }
}

fn join_conditions(parts: Vec<(String, bool)>) -> String {
    let mut out = String::new();
    for (i, (p, or)) in parts.into_iter().enumerate() {
        if i > 0 {
            out.push_str(if or { " OR " } else { " AND " });
        }
        out.push_str(&p);
    }
    out
}

fn table_sql(spec: &QuerySpec, t: &TableRef) -> String {
    let d = spec.dialect;
    let q = d.qualified(&t.db, &t.table);
    if t.alias.is_empty() {
        q
    } else {
        format!("{q} AS {}", d.quote_ident(&t.alias))
    }
}

/// Problems that would make the generated SQL invalid or surprising.
pub fn warnings(spec: &QuerySpec) -> Vec<String> {
    let mut w = Vec::new();
    for (i, t) in spec.tables.iter().enumerate() {
        if t.alias.trim().is_empty() {
            w.push(format!("Table {} has no alias", t.table));
        }
        if spec.tables[..i].iter().any(|o| o.alias == t.alias) {
            w.push(format!("Alias \"{}\" is used twice", t.alias));
        }
    }
    for j in &spec.joins {
        if j.pairs.is_empty() && j.a != j.b {
            w.push("A join has no column pair".into());
        }
    }
    w
}

/// Build the SELECT statement. Returns an empty string when no table is used.
pub fn generate(spec: &QuerySpec) -> String {
    let d = spec.dialect;
    if spec.tables.is_empty() {
        return String::new();
    }
    let has_limit = spec.limit.is_some();
    let offset = spec.offset.filter(|&o| o > 0);
    let sqlserver = d == Dialect::SqlServer;
    // SQL Server: TOP when there is no offset, OFFSET/FETCH otherwise.
    let top = sqlserver && has_limit && offset.is_none();

    // SELECT list
    let mut head = String::from("SELECT");
    if spec.distinct {
        head.push_str(" DISTINCT");
    }
    if top {
        head.push_str(&format!(" TOP ({})", spec.limit.unwrap_or(0)));
    }
    let items: Vec<String> = spec
        .select
        .iter()
        .map(|s| {
            let e = agg_expr(spec, s.agg, s.table, &s.column);
            let alias = s.alias.trim();
            if alias.is_empty() || (s.agg == Agg::None && alias == s.column) {
                e
            } else {
                format!("{e} AS {}", d.quote_ident(alias))
            }
        })
        .collect();
    let mut sql = String::new();
    if items.is_empty() {
        sql.push_str(&format!("{head} *"));
    } else {
        sql.push_str(&head);
        sql.push('\n');
        sql.push_str(&items.iter().map(|i| format!("  {i}")).collect::<Vec<_>>().join(",\n"));
    }

    // FROM + joins
    sql.push_str("\nFROM ");
    sql.push_str(&table_sql(spec, &spec.tables[0]));
    for i in 1..spec.tables.len() {
        let t = &spec.tables[i];
        // Joins that attach table i to tables placed before it.
        let mine: Vec<&JoinSpec> = spec
            .joins
            .iter()
            .filter(|j| j.a != j.b && j.a.max(j.b) == i && j.a.min(j.b) < i)
            .collect();
        match mine.first() {
            None => {
                sql.push_str(&format!("\nCROSS JOIN {}", table_sql(spec, t)));
            }
            Some(first) => {
                let kind = if first.b == i { first.kind } else { first.kind.flipped() };
                let mut conds = Vec::new();
                for j in &mine {
                    for (ca, cb) in &j.pairs {
                        conds.push((format!("{} = {}", col_ref(spec, j.a, ca), col_ref(spec, j.b, cb)), false));
                    }
                }
                let on = if conds.is_empty() { "1 = 1".to_string() } else { join_conditions(conds) };
                sql.push_str(&format!("\n{} {} ON {on}", kind.keyword(), table_sql(spec, t)));
            }
        }
    }

    // WHERE
    let conds: Vec<(String, bool)> = spec
        .wheres
        .iter()
        .map(|c| (compare(d, &col_ref(spec, c.table, &c.column), c.op, &c.value), c.or))
        .collect();
    if !conds.is_empty() {
        sql.push_str(&format!("\nWHERE {}", join_conditions(conds)));
    }

    // GROUP BY: flagged columns, plus every plain column when aggregates are used.
    let any_agg = spec.select.iter().any(|s| s.agg != Agg::None);
    let mut groups: Vec<String> = Vec::new();
    for s in &spec.select {
        if s.agg == Agg::None && s.column != "*" && (s.group || any_agg) {
            let e = col_ref(spec, s.table, &s.column);
            if !groups.contains(&e) {
                groups.push(e);
            }
        }
    }
    if !groups.is_empty() {
        sql.push_str(&format!("\nGROUP BY {}", groups.join(", ")));
    }

    // HAVING
    let having: Vec<(String, bool)> = spec
        .havings
        .iter()
        .map(|h| (compare(d, &agg_expr(spec, h.agg, h.table, &h.column), h.op, &h.value), h.or))
        .collect();
    if !having.is_empty() {
        sql.push_str(&format!("\nHAVING {}", join_conditions(having)));
    }

    // ORDER BY
    let mut order: Vec<(u32, usize, String)> = spec
        .select
        .iter()
        .enumerate()
        .filter(|(_, s)| s.sort != SortDir::None)
        .map(|(i, s)| {
            let dir = if s.sort == SortDir::Desc { "DESC" } else { "ASC" };
            (s.sort_order, i, format!("{} {dir}", agg_expr(spec, s.agg, s.table, &s.column)))
        })
        .collect();
    order.sort();
    let mut order_sql: Vec<String> = order.into_iter().map(|(_, _, e)| e).collect();

    // LIMIT / OFFSET
    let mut tail = String::new();
    match d {
        Dialect::SqlServer => {
            if !top && (has_limit || offset.is_some()) {
                if order_sql.is_empty() {
                    order_sql.push("(SELECT NULL)".into());
                }
                tail = format!("\nOFFSET {} ROWS", offset.unwrap_or(0));
                if let Some(l) = spec.limit {
                    tail.push_str(&format!(" FETCH NEXT {l} ROWS ONLY"));
                }
            }
        }
        Dialect::MySql => match (spec.limit, offset) {
            (Some(l), Some(o)) => tail = format!("\nLIMIT {l} OFFSET {o}"),
            (Some(l), None) => tail = format!("\nLIMIT {l}"),
            (None, Some(o)) => tail = format!("\nLIMIT 18446744073709551615 OFFSET {o}"),
            _ => {}
        },
        Dialect::Postgres => match (spec.limit, offset) {
            (Some(l), Some(o)) => tail = format!("\nLIMIT {l} OFFSET {o}"),
            (Some(l), None) => tail = format!("\nLIMIT {l}"),
            (None, Some(o)) => tail = format!("\nOFFSET {o}"),
            _ => {}
        },
        Dialect::Sqlite => match (spec.limit, offset) {
            (Some(l), Some(o)) => tail = format!("\nLIMIT {l} OFFSET {o}"),
            (Some(l), None) => tail = format!("\nLIMIT {l}"),
            (None, Some(o)) => tail = format!("\nLIMIT -1 OFFSET {o}"),
            _ => {}
        },
    }
    if !order_sql.is_empty() {
        sql.push_str(&format!("\nORDER BY {}", order_sql.join(", ")));
    }
    sql.push_str(&tail);
    sql
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(db: &str, table: &str, alias: &str) -> TableRef {
        TableRef {
            db: db.into(),
            table: table.into(),
            alias: alias.into(),
        }
    }

    fn sel(table: usize, column: &str) -> SelectItem {
        SelectItem {
            table,
            column: column.into(),
            alias: String::new(),
            agg: Agg::None,
            sort: SortDir::None,
            sort_order: 0,
            group: false,
        }
    }

    fn base(d: Dialect) -> QuerySpec {
        let mut s = QuerySpec::new(d);
        s.tables = vec![t("shop", "users", "u"), t("shop", "teams", "t")];
        s.joins = vec![JoinSpec {
            a: 0,
            b: 1,
            kind: JoinKind::Inner,
            pairs: vec![("team_id".into(), "id".into())],
        }];
        s.select = vec![sel(0, "name"), sel(1, "name")];
        s.select[1].alias = "team".into();
        s
    }

    #[test]
    fn empty_spec() {
        assert_eq!(generate(&QuerySpec::new(Dialect::MySql)), "");
    }

    #[test]
    fn select_star_without_columns() {
        let mut s = QuerySpec::new(Dialect::Sqlite);
        s.tables = vec![t("main", "users", "users")];
        assert_eq!(generate(&s), "SELECT *\nFROM \"main\".\"users\" AS \"users\"");
    }

    #[test]
    fn mysql_join() {
        let sql = generate(&base(Dialect::MySql));
        assert_eq!(
            sql,
            "SELECT\n  `u`.`name`,\n  `t`.`name` AS `team`\nFROM `shop`.`users` AS `u`\nINNER JOIN `shop`.`teams` AS `t` ON `u`.`team_id` = `t`.`id`"
        );
    }

    #[test]
    fn postgres_and_sqlite_quote_with_double_quotes() {
        for d in [Dialect::Postgres, Dialect::Sqlite] {
            let sql = generate(&base(d));
            assert!(sql.contains("\"shop\".\"users\" AS \"u\""), "{sql}");
            assert!(sql.contains("\"u\".\"team_id\" = \"t\".\"id\""), "{sql}");
        }
    }

    #[test]
    fn sqlserver_brackets() {
        let sql = generate(&base(Dialect::SqlServer));
        assert!(sql.contains("[shop].[dbo].[users] AS [u]"), "{sql}");
        assert!(sql.contains("[u].[team_id] = [t].[id]"), "{sql}");
    }

    #[test]
    fn quotes_in_identifiers_are_escaped() {
        let mut s = QuerySpec::new(Dialect::MySql);
        s.tables = vec![t("d`b", "a`b", "x")];
        s.select = vec![sel(0, "c`d")];
        let sql = generate(&s);
        assert!(sql.contains("`d``b`.`a``b`"), "{sql}");
        assert!(sql.contains("`x`.`c``d`"), "{sql}");
        s.dialect = Dialect::SqlServer;
        s.select = vec![sel(0, "c]d")];
        assert!(generate(&s).contains("[c]]d]"));
    }

    #[test]
    fn join_kinds_and_flipping() {
        let mut s = base(Dialect::Postgres);
        s.joins[0].kind = JoinKind::Left;
        assert!(generate(&s).contains("\nLEFT JOIN"));
        // The join is defined from the later table: LEFT becomes RIGHT.
        s.joins[0] = JoinSpec {
            a: 1,
            b: 0,
            kind: JoinKind::Left,
            pairs: vec![("id".into(), "team_id".into())],
        };
        let sql = generate(&s);
        assert!(sql.contains("\nRIGHT JOIN \"shop\".\"teams\" AS \"t\" ON \"t\".\"id\" = \"u\".\"team_id\""), "{sql}");
        s.joins[0].kind = JoinKind::Full;
        s.joins[0].a = 0;
        s.joins[0].b = 1;
        assert!(generate(&s).contains("\nFULL JOIN"));
    }

    #[test]
    fn join_support_per_dialect() {
        assert!(JoinKind::Left.supported(Dialect::Sqlite));
        assert!(!JoinKind::Right.supported(Dialect::Sqlite));
        assert!(!JoinKind::Full.supported(Dialect::Sqlite));
        assert!(JoinKind::Right.supported(Dialect::MySql));
        assert!(!JoinKind::Full.supported(Dialect::MySql));
        assert!(JoinKind::Full.supported(Dialect::Postgres));
        assert!(JoinKind::Full.supported(Dialect::SqlServer));
    }

    #[test]
    fn cross_join_and_multiple_pairs() {
        let mut s = base(Dialect::MySql);
        s.joins.clear();
        assert!(generate(&s).contains("\nCROSS JOIN `shop`.`teams` AS `t`"));
        s.joins.push(JoinSpec {
            a: 0,
            b: 1,
            kind: JoinKind::Inner,
            pairs: vec![("a".into(), "b".into()), ("c".into(), "d".into())],
        });
        assert!(generate(&s).contains("ON `u`.`a` = `t`.`b` AND `u`.`c` = `t`.`d`"));
        s.joins[0].pairs.clear();
        assert!(generate(&s).contains("ON 1 = 1"));
    }

    #[test]
    fn where_literals() {
        let mut s = base(Dialect::MySql);
        s.wheres = vec![
            Cond { table: 0, column: "age".into(), op: CmpOp::Ge, value: "18".into(), or: false },
            Cond { table: 0, column: "name".into(), op: CmpOp::Like, value: "O'Neil%".into(), or: false },
            Cond { table: 1, column: "id".into(), op: CmpOp::In, value: "1, 2, x".into(), or: true },
            Cond { table: 0, column: "deleted_at".into(), op: CmpOp::IsNull, value: String::new(), or: false },
            Cond { table: 0, column: "zip".into(), op: CmpOp::Eq, value: "007".into(), or: false },
            Cond { table: 0, column: "score".into(), op: CmpOp::Between, value: "1.5, 9".into(), or: false },
        ];
        let sql = generate(&s);
        assert!(sql.contains("\nWHERE `u`.`age` >= 18 AND `u`.`name` LIKE 'O''Neil%' OR `t`.`id` IN (1, 2, 'x') AND `u`.`deleted_at` IS NULL AND `u`.`zip` = '007' AND `u`.`score` BETWEEN 1.5 AND 9"), "{sql}");
        s.dialect = Dialect::Postgres;
        assert!(generate(&s).contains("LIKE 'O''Neil%'"));
    }

    #[test]
    fn number_detection() {
        for ok in ["0", "12", "-3", "1.5", "2e10", "0.5", " 42 "] {
            assert!(is_plain_number(ok), "{ok}");
        }
        for bad in ["", "abc", "007", "+1", "1,5", "NaN", "inf", "1-2", "--1", "0x10", "e"] {
            assert!(!is_plain_number(bad), "{bad}");
        }
    }

    #[test]
    fn aggregates_group_having_order() {
        let mut s = base(Dialect::Postgres);
        s.select = vec![sel(1, "name"), sel(0, "*")];
        s.select[1].agg = Agg::Count;
        s.select[1].alias = "members".into();
        s.select[1].sort = SortDir::Desc;
        s.select[0].sort = SortDir::Asc;
        s.select[0].sort_order = 1;
        s.havings = vec![HavingCond { table: 0, column: "*".into(), agg: Agg::Count, op: CmpOp::Gt, value: "3".into(), or: false }];
        let sql = generate(&s);
        assert_eq!(
            sql,
            "SELECT\n  \"t\".\"name\",\n  COUNT(*) AS \"members\"\nFROM \"shop\".\"users\" AS \"u\"\nINNER JOIN \"shop\".\"teams\" AS \"t\" ON \"u\".\"team_id\" = \"t\".\"id\"\nGROUP BY \"t\".\"name\"\nHAVING COUNT(*) > 3\nORDER BY COUNT(*) DESC, \"t\".\"name\" ASC"
        );
    }

    #[test]
    fn order_uses_sort_order_then_position() {
        let mut s = base(Dialect::MySql);
        s.select[0].sort = SortDir::Asc;
        s.select[0].sort_order = 2;
        s.select[1].sort = SortDir::Desc;
        s.select[1].sort_order = 1;
        assert!(generate(&s).ends_with("ORDER BY `t`.`name` DESC, `u`.`name` ASC"));
    }

    #[test]
    fn explicit_group_flag_without_aggregates() {
        let mut s = base(Dialect::MySql);
        s.select[0].group = true;
        assert!(generate(&s).contains("\nGROUP BY `u`.`name`"));
        s.select[0].group = false;
        assert!(!generate(&s).contains("GROUP BY"));
    }

    #[test]
    fn aggregate_with_column() {
        let mut s = base(Dialect::MySql);
        s.select = vec![sel(0, "age")];
        s.select[0].agg = Agg::Avg;
        let sql = generate(&s);
        assert!(sql.contains("AVG(`u`.`age`)"), "{sql}");
        assert!(!sql.contains("GROUP BY"));
    }

    #[test]
    fn distinct_and_limits_per_dialect() {
        let mut s = base(Dialect::MySql);
        s.distinct = true;
        s.limit = Some(50);
        let sql = generate(&s);
        assert!(sql.starts_with("SELECT DISTINCT\n"));
        assert!(sql.ends_with("\nLIMIT 50"));
        s.offset = Some(10);
        assert!(generate(&s).ends_with("\nLIMIT 50 OFFSET 10"));
        s.limit = None;
        assert!(generate(&s).ends_with("LIMIT 18446744073709551615 OFFSET 10"));

        s.dialect = Dialect::Postgres;
        assert!(generate(&s).ends_with("\nOFFSET 10"));
        s.limit = Some(5);
        assert!(generate(&s).ends_with("\nLIMIT 5 OFFSET 10"));

        s.dialect = Dialect::Sqlite;
        s.limit = None;
        assert!(generate(&s).ends_with("\nLIMIT -1 OFFSET 10"));
        s.offset = None;
        assert!(!generate(&s).contains("LIMIT"));
        s.limit = Some(1);
        assert!(generate(&s).ends_with("\nLIMIT 1"));
    }

    #[test]
    fn sqlserver_top_and_offset_fetch() {
        let mut s = base(Dialect::SqlServer);
        s.limit = Some(25);
        let sql = generate(&s);
        assert!(sql.starts_with("SELECT TOP (25)\n"), "{sql}");
        assert!(!sql.contains("OFFSET"));
        s.distinct = true;
        assert!(generate(&s).starts_with("SELECT DISTINCT TOP (25)\n"));

        s.distinct = false;
        s.offset = Some(50);
        let sql = generate(&s);
        assert!(!sql.contains("TOP"), "{sql}");
        assert!(sql.ends_with("\nORDER BY (SELECT NULL)\nOFFSET 50 ROWS FETCH NEXT 25 ROWS ONLY"), "{sql}");

        s.select[0].sort = SortDir::Asc;
        assert!(generate(&s).ends_with("\nORDER BY [u].[name] ASC\nOFFSET 50 ROWS FETCH NEXT 25 ROWS ONLY"));
        s.limit = None;
        assert!(generate(&s).ends_with("\nOFFSET 50 ROWS"));
        s.offset = Some(0);
        assert!(!generate(&s).contains("OFFSET"));
    }

    #[test]
    fn three_tables_join_chain_and_self_join() {
        let mut s = QuerySpec::new(Dialect::MySql);
        s.tables = vec![t("d", "emp", "e"), t("d", "emp", "m"), t("d", "dept", "p")];
        s.joins = vec![
            JoinSpec { a: 0, b: 1, kind: JoinKind::Left, pairs: vec![("manager_id".into(), "id".into())] },
            JoinSpec { a: 2, b: 0, kind: JoinKind::Inner, pairs: vec![("id".into(), "dept_id".into())] },
        ];
        s.select = vec![sel(0, "name"), sel(1, "name")];
        let sql = generate(&s);
        assert!(sql.contains("\nLEFT JOIN `d`.`emp` AS `m` ON `e`.`manager_id` = `m`.`id`"), "{sql}");
        assert!(sql.contains("\nINNER JOIN `d`.`dept` AS `p` ON `p`.`id` = `e`.`dept_id`"), "{sql}");
    }

    #[test]
    fn warnings_detect_alias_problems() {
        let mut s = base(Dialect::MySql);
        assert!(warnings(&s).is_empty());
        s.tables[1].alias = "u".into();
        assert!(warnings(&s).iter().any(|w| w.contains("twice")));
        s.tables[1].alias = String::new();
        assert!(warnings(&s).iter().any(|w| w.contains("no alias")));
        s.tables[1].alias = "t".into();
        s.joins[0].pairs.clear();
        assert!(warnings(&s).iter().any(|w| w.contains("column pair")));
    }
}
