//! Enum, domain, composite and range types, and aggregates.

use super::*;

#[derive(PartialEq)]
pub(super) struct Domain {
    base: String,
    collation: String,
    default: Option<String>,
    not_null: bool,
    checks: BTreeMap<String, String>,
}

pub(super) struct Attribute {
    name: String,
    data_type: String,
    collation: String,
    comment: String,
}

pub(super) enum Shape {
    Enum(Vec<String>),
    Domain(Domain),
    Composite(Vec<Attribute>),
    /// The options of `AS RANGE`.
    Range(String),
}

pub(super) struct UserType {
    /// Of the type, or of the relation behind a composite type.
    pub oid: u64,
    pub shape: Shape,
    pub comment: String,
}

impl UserType {
    /// Class of `oid` in the dependency graph.
    pub fn class(&self) -> char {
        match self.shape {
            Shape::Composite(_) => 'r',
            _ => 't',
        }
    }

    fn keyword(&self) -> &'static str {
        match self.shape {
            Shape::Domain(_) => "DOMAIN",
            _ => "TYPE",
        }
    }

    fn sql(&self, name: &str) -> String {
        match &self.shape {
            Shape::Enum(labels) => enum_sql(name, labels),
            Shape::Domain(d) => {
                let mut s = format!("CREATE DOMAIN {} AS {}", q(name), d.base);
                if !d.collation.is_empty() {
                    s.push_str(&format!(" COLLATE {}", q(&d.collation)));
                }
                if let Some(v) = &d.default {
                    s.push_str(&format!(" DEFAULT {v}"));
                }
                if d.not_null {
                    s.push_str(" NOT NULL");
                }
                for (n, c) in &d.checks {
                    s.push_str(&format!(" CONSTRAINT {} {c}", q(n)));
                }
                s
            }
            Shape::Composite(attributes) => {
                let list = attributes.iter().map(|a| format!("    {}", attribute_sql(a))).collect::<Vec<_>>().join(",\n");
                format!("CREATE TYPE {} AS (\n{list}\n)", q(name))
            }
            Shape::Range(options) => format!("CREATE TYPE {} AS RANGE ({options})", q(name)),
        }
    }

    /// Whether nothing but the order of attributes and comments differs.
    fn same(&self, other: &Self) -> bool {
        match (&self.shape, &other.shape) {
            (Shape::Enum(a), Shape::Enum(b)) => a == b,
            (Shape::Domain(a), Shape::Domain(b)) => a == b,
            (Shape::Composite(a), Shape::Composite(b)) => {
                let set = |v: &[Attribute]| v.iter().map(attribute_sql).collect::<BTreeSet<_>>();
                set(a) == set(b)
            }
            (Shape::Range(a), Shape::Range(b)) => a == b,
            _ => false,
        }
    }

    fn parts(&self) -> Vec<Part> {
        match &self.shape {
            Shape::Enum(l) => l.iter().map(|l| Part::new(l, lit(l))).collect(),
            Shape::Domain(d) => d.checks.iter().map(|(n, c)| Part::new(n, c.clone())).collect(),
            Shape::Composite(a) => a.iter().map(|a| Part::new(&a.name, attribute_sql(a))).collect(),
            Shape::Range(_) => Vec::new(),
        }
    }

    /// Comments of the type and, for a composite one, of its attributes.
    fn comments(&self, name: &str) -> Vec<String> {
        let mut out = Vec::new();
        if !self.comment.is_empty() {
            out.push(comment_sql(&format!("{} {}", self.keyword(), q(name)), &self.comment));
        }
        if let Shape::Composite(a) = &self.shape {
            for a in a.iter().filter(|a| !a.comment.is_empty()) {
                out.push(comment_sql(&format!("COLUMN {}.{}", q(name), q(&a.name)), &a.comment));
            }
        }
        out
    }
}

fn attribute_sql(a: &Attribute) -> String {
    let collate = if a.collation.is_empty() { String::new() } else { format!(" COLLATE {}", q(&a.collation)) };
    format!("{} {}{collate}", q(&a.name), a.data_type)
}

pub(super) async fn load(conn: &PgConn, schema: &str, side: &mut Side) -> Result<()> {
    let filter =
        format!("FROM pg_type t JOIN pg_namespace n ON n.oid = t.typnamespace WHERE n.nspname = $1 AND {}", own("pg_type", "t.oid"));
    let from = |joins: &str| filter.replacen(" WHERE ", &format!(" {joins} WHERE "), 1);
    let mut add = |name: String, oid: u64, shape: Shape, comment: String| {
        side.types.insert(name, UserType { oid, shape, comment });
    };

    let enums = conn
        .rows(
            &format!(
                "SELECT t.oid::text, t.typname::text, obj_description(t.oid, 'pg_type'), \
                 (SELECT string_agg(e.enumlabel::text, chr(1) ORDER BY e.enumsortorder) FROM pg_enum e WHERE e.enumtypid = t.oid) \
                 {filter} AND t.typtype = 'e'"
            ),
            &[&schema],
        )
        .await?;
    for r in &enums {
        add(s(r, 1), n(r, 0), Shape::Enum(list(r, 3)), s(r, 2));
    }

    let checks = conn
        .rows(
            "SELECT t.typname::text, c.conname::text, pg_get_constraintdef(c.oid, true) FROM pg_constraint c \
             JOIN pg_type t ON t.oid = c.contypid JOIN pg_namespace n ON n.oid = t.typnamespace \
             WHERE n.nspname = $1 AND c.contype = 'c'",
            &[&schema],
        )
        .await?;
    let domains = conn
        .rows(
            &format!(
                "SELECT t.oid::text, t.typname::text, obj_description(t.oid, 'pg_type'), \
                 format_type(t.typbasetype, t.typtypmod), t.typnotnull::text, pg_get_expr(t.typdefaultbin, 0), \
                 CASE WHEN t.typcollation <> b.typcollation THEN co.collname::text END {} AND t.typtype = 'd'",
                from("JOIN pg_type b ON b.oid = t.typbasetype LEFT JOIN pg_collation co ON co.oid = t.typcollation")
            ),
            &[&schema],
        )
        .await?;
    for r in &domains {
        let name = s(r, 1);
        let own_checks = checks.iter().filter(|c| s(c, 0) == name).map(|c| (s(c, 1), s(c, 2))).collect();
        let domain = Domain { base: s(r, 3), not_null: flag(r, 4), default: r[5].clone(), collation: s(r, 6), checks: own_checks };
        add(name, n(r, 0), Shape::Domain(domain), s(r, 2));
    }

    let attributes = conn
        .rows(
            &format!(
                "SELECT t.typrelid::text, t.typname::text, obj_description(t.oid, 'pg_type'), a.attname::text, \
                 format_type(a.atttypid, a.atttypmod), CASE WHEN a.attcollation <> y.typcollation THEN co.collname::text END, \
                 col_description(c.oid, a.attnum) {} AND t.typtype = 'c' ORDER BY t.typname, a.attnum",
                from(
                    "JOIN pg_class c ON c.oid = t.typrelid AND c.relkind = 'c' \
                     LEFT JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped \
                     LEFT JOIN pg_type y ON y.oid = a.atttypid LEFT JOIN pg_collation co ON co.oid = a.attcollation"
                )
            ),
            &[&schema],
        )
        .await?;
    let mut composites: BTreeMap<String, (u64, String, Vec<Attribute>)> = BTreeMap::new();
    for r in &attributes {
        let entry = composites.entry(s(r, 1)).or_insert_with(|| (n(r, 0), s(r, 2), Vec::new()));
        if r[3].is_some() {
            entry.2.push(Attribute { name: s(r, 3), data_type: s(r, 4), collation: s(r, 5), comment: s(r, 6) });
        }
    }
    for (name, (oid, comment, attributes)) in composites {
        add(name, oid, Shape::Composite(attributes), comment);
    }

    let ranges = conn
        .rows(
            &format!(
                "SELECT t.oid::text, t.typname::text, obj_description(t.oid, 'pg_type'), concat_ws(', ', \
                 'SUBTYPE = ' || format_type(r.rngsubtype, NULL), \
                 CASE WHEN NOT o.opcdefault THEN 'SUBTYPE_OPCLASS = ' || quote_ident(o.opcname) END, \
                 CASE WHEN r.rngcollation <> y.typcollation THEN 'COLLATION = ' || quote_ident(co.collname) END, \
                 'SUBTYPE_DIFF = ' || NULLIF(r.rngsubdiff::text, '-')), NULLIF(r.rngcanonical::text, '-') {} AND t.typtype = 'r'",
                from(
                    "JOIN pg_range r ON r.rngtypid = t.oid JOIN pg_type y ON y.oid = r.rngsubtype \
                     JOIN pg_opclass o ON o.oid = r.rngsubopc LEFT JOIN pg_collation co ON co.oid = r.rngcollation"
                )
            ),
            &[&schema],
        )
        .await?;
    for r in &ranges {
        if r[4].is_some() {
            side.warnings.push(format!("Range type {schema}.{} has a canonical function and is not compared", s(r, 1)));
            continue;
        }
        side.types.insert(s(r, 1), UserType { oid: n(r, 0), shape: Shape::Range(s(r, 3)), comment: s(r, 2) });
    }
    Ok(())
}

/// Aggregates, listed with the functions.
pub(super) async fn load_aggregates(conn: &PgConn, schema: &str, side: &mut Side) -> Result<()> {
    let function = |label: &str, column: &str| format!("'{label} = ' || NULLIF(a.{column}::text, '-')");
    let modify = |label: &str, function: &str, column: &str| {
        format!(
            "CASE WHEN a.{function}::oid <> 0 THEN '{label} = ' || \
             CASE a.{column} WHEN 'r' THEN 'READ_ONLY' WHEN 's' THEN 'SHAREABLE' ELSE 'READ_WRITE' END END"
        )
    };
    let options = [
        function("SFUNC", "aggtransfn"),
        "'STYPE = ' || format_type(a.aggtranstype, NULL)".into(),
        "'SSPACE = ' || NULLIF(a.aggtransspace, 0)".into(),
        function("FINALFUNC", "aggfinalfn"),
        "CASE WHEN a.aggfinalextra THEN 'FINALFUNC_EXTRA' END".into(),
        modify("FINALFUNC_MODIFY", "aggfinalfn", "aggfinalmodify"),
        function("COMBINEFUNC", "aggcombinefn"),
        function("SERIALFUNC", "aggserialfn"),
        function("DESERIALFUNC", "aggdeserialfn"),
        "'INITCOND = ' || quote_literal(a.agginitval)".into(),
        function("MSFUNC", "aggmtransfn"),
        function("MINVFUNC", "aggminvtransfn"),
        "'MSTYPE = ' || CASE WHEN a.aggmtranstype <> 0 THEN format_type(a.aggmtranstype, NULL) END".into(),
        "'MSSPACE = ' || NULLIF(a.aggmtransspace, 0)".into(),
        function("MFINALFUNC", "aggmfinalfn"),
        "CASE WHEN a.aggmfinalextra THEN 'MFINALFUNC_EXTRA' END".into(),
        modify("MFINALFUNC_MODIFY", "aggmfinalfn", "aggmfinalmodify"),
        "'MINITCOND = ' || quote_literal(a.aggminitval)".into(),
        "(SELECT 'SORTOP = ' || o.oprname FROM pg_operator o WHERE o.oid = a.aggsortop)".into(),
        "CASE p.proparallel WHEN 's' THEN 'PARALLEL = SAFE' WHEN 'r' THEN 'PARALLEL = RESTRICTED' END".into(),
        "CASE WHEN a.aggkind = 'h' THEN 'HYPOTHETICAL' END".into(),
    ]
    .join(", ");
    let rows = conn
        .rows(
            &format!(
                "SELECT p.oid::text, p.proname::text, pg_get_function_identity_arguments(p.oid), \
                 pg_get_function_arguments(p.oid), concat_ws(', ', {options}), format_type(p.prorettype, NULL), \
                 obj_description(p.oid, 'pg_proc') FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace \
                 JOIN pg_aggregate a ON a.aggfnoid = p.oid WHERE n.nspname = $1 AND {}",
                own("pg_proc", "p.oid")
            ),
            &[&schema],
        )
        .await?;
    for r in &rows {
        // `count(*)` is how an aggregate without arguments is written.
        let star = |v: String| if v.is_empty() { "*".to_string() } else { v };
        let (name, identity, arguments) = (s(r, 1), star(s(r, 2)), star(s(r, 3)));
        let def = format!("CREATE AGGREGATE {}({arguments}) ({})", q(&name), s(r, 4));
        let routine =
            Routine { oid: n(r, 0), kind: RoutineKind::Aggregate, def, signature: format!("{}|{arguments}", s(r, 5)), comment: s(r, 6) };
        side.routines.insert(format!("{name}({identity})"), routine);
    }
    Ok(())
}

/// Tables and types of the target that hold values of type `t`.
fn used_by(ctx: &Ctx, t: &UserType) -> Vec<String> {
    let key = (t.class(), t.oid);
    let mut out = BTreeSet::new();
    for (from, _) in ctx.b.edges.iter().filter(|(from, to)| *to == key && *from != key) {
        let table = ctx.b.tables.iter().find(|(_, x)| ('r', x.oid) == *from).map(|(n, _)| format!("table {n}"));
        let other = ctx.b.types.iter().find(|(_, x)| (x.class(), x.oid) == *from).map(|(n, _)| format!("type {n}"));
        out.extend(table.or(other));
    }
    out.into_iter().collect()
}

pub(super) fn types(ctx: &Ctx, out: &mut Builder, opts: &SchemaCompareOptions, remake: &mut Remake) {
    for name in names(&ctx.a.types, &ctx.b.types) {
        let (s, t) = (ctx.a.types.get(name), ctx.b.types.get(name));
        let text = |x: &UserType| format!("{};", x.sql(name));
        let item = out.item(DiffKind::Type, name, s.map(text), t.map(text));
        let parts = |x: Option<&UserType>| x.map(UserType::parts).unwrap_or_default();
        let part = match s.or(t).map(|x| &x.shape) {
            Some(Shape::Domain(_)) => "Check",
            Some(Shape::Composite(_)) => "Attribute",
            _ => "Value",
        };
        children(&mut out.items[item].children, part, &parts(s), &parts(t));
        match (s, t) {
            (Some(s), None) => {
                let rank = ctx.rank(OBJECTS, s.oid, s.class());
                out.step(Mode::Both, rank, item, s.sql(name));
                for c in s.comments(name) {
                    out.step(Mode::Both, (COMMENT, 0), item, c);
                }
            }
            (None, Some(t)) => {
                let sql = format!("DROP {} IF EXISTS {}", t.keyword(), q(name));
                out.step(Mode::Full, ctx.drop_rank(DROP_FUNCTION, t.oid, t.class()), item, sql);
            }
            (Some(s), Some(t)) => {
                if !opts.ignore_comments && s.comment != t.comment {
                    let what = format!("{} {}", s.keyword(), q(name));
                    out.step(Mode::Both, (COMMENT, 0), item, comment_sql(&what, &s.comment));
                }
                if let (Shape::Composite(a), Shape::Composite(b), false) = (&s.shape, &t.shape, opts.ignore_comments) {
                    for x in a {
                        let old = b.iter().find(|y| y.name == x.name).map(|y| y.comment.as_str());
                        if x.comment != old.unwrap_or_default() {
                            let what = format!("COLUMN {}.{}", q(name), q(&x.name));
                            out.step(Mode::Both, (COMMENT, 0), item, comment_sql(&what, &x.comment));
                        }
                    }
                }
                if !s.same(t) {
                    change(ctx, out, item, name, s, t, remake);
                }
            }
            (None, None) => {}
        }
    }
}

fn change(ctx: &Ctx, out: &mut Builder, item: usize, name: &str, s: &UserType, t: &UserType, remake: &mut Remake) {
    let rank = ctx.rank(OBJECTS, s.oid, s.class());
    let root = (t.class(), t.oid);
    match (&s.shape, &t.shape) {
        (Shape::Enum(a), Shape::Enum(b)) => change_enum(ctx, out, item, name, s, t, (a, b), remake),
        (Shape::Domain(a), Shape::Domain(b)) if a.base == b.base && a.collation == b.collation => {
            let alter = format!("ALTER DOMAIN {}", q(name));
            if a.default != b.default {
                let action = a.default.as_ref().map_or("DROP DEFAULT".into(), |d| format!("SET DEFAULT {d}"));
                out.step(Mode::Both, rank, item, format!("{alter} {action}"));
            }
            if a.not_null != b.not_null {
                let action = if a.not_null { "SET" } else { "DROP" };
                out.step(Mode::Both, rank, item, format!("{alter} {action} NOT NULL"));
            }
            for (n, def) in &b.checks {
                let wanted = a.checks.get(n);
                if wanted != Some(def) {
                    let mode = Mode::when(wanted.is_none());
                    out.step(mode, rank, item, format!("{alter} DROP CONSTRAINT {}", q(n)));
                }
            }
            for (n, def) in a.checks.iter().filter(|(n, def)| b.checks.get(*n) != Some(def)) {
                out.step(Mode::Both, rank, item, format!("{alter} ADD CONSTRAINT {} {def}", q(n)));
            }
        }
        (Shape::Composite(a), Shape::Composite(b)) => {
            let alter = format!("ALTER TYPE {}", q(name));
            let used = used_by(ctx, t);
            for old in b.iter().filter(|o| !a.iter().any(|x| x.name == o.name)) {
                remake.dependents(ctx, item, root, true);
                let loss = (!used.is_empty()).then(|| format!("drops attribute {name}.{} from stored values", old.name));
                let sql = format!("{alter} DROP ATTRIBUTE {}", q(&old.name));
                out.lossy_step(Mode::Full, rank, item, sql, loss.as_deref());
            }
            for x in a {
                match b.iter().find(|o| o.name == x.name) {
                    None => out.step(Mode::Both, rank, item, format!("{alter} ADD ATTRIBUTE {}", attribute_sql(x))),
                    Some(o) if attribute_sql(o) != attribute_sql(x) => {
                        // The server cannot convert stored values.
                        if !used.is_empty() {
                            let why = format!("attribute {} changes type and {} holds values of it", x.name, used.join(", "));
                            out.refuse(Mode::Both, item, why);
                            return;
                        }
                        remake.dependents(ctx, item, root, false);
                        let collate = if x.collation.is_empty() { String::new() } else { format!(" COLLATE {}", q(&x.collation)) };
                        let sql = format!("{alter} ALTER ATTRIBUTE {} SET DATA TYPE {}{collate}", q(&x.name), x.data_type);
                        out.step(Mode::Both, rank, item, sql);
                    }
                    Some(_) => {}
                }
            }
        }
        // Nothing alters the rest: drop it and create it again.
        _ => {
            let used = used_by(ctx, t);
            if !used.is_empty() {
                out.refuse(Mode::Both, item, format!("it has to be created again, and {} uses it", used.join(", ")));
                return;
            }
            remake.dependents(ctx, item, root, false);
            out.step(Mode::Both, rank, item, format!("DROP {} {}", t.keyword(), q(name)));
            out.step(Mode::Both, rank, item, s.sql(name));
            for c in s.comments(name) {
                out.step(Mode::Both, (COMMENT, 0), item, c);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn change_enum(
    ctx: &Ctx,
    out: &mut Builder,
    item: usize,
    name: &str,
    s: &UserType,
    t: &UserType,
    (new, old_labels): (&[String], &[String]),
    remake: &mut Remake,
) {
    let rank = ctx.rank(OBJECTS, s.oid, 't');
    // New labels only, in the same order: add them, unless the script would
    // use one in the same transaction.
    let mut rest = new.iter();
    let additions_only = old_labels.iter().all(|l| rest.any(|x| x == l));
    let used = new.iter().filter(|l| !old_labels.contains(l)).any(|l| {
        let quoted = lit(l);
        ctx.a.tables.values().any(|x| {
            x.columns.iter().any(|c| c.default.as_ref().is_some_and(|d| d.contains(&quoted)))
                || x.constraints.values().any(|c| c.def.contains(&quoted))
                || x.indexes.values().any(|i| i.def.contains(&quoted))
        }) || ctx.a.views.values().any(|v| v.body.contains(&quoted))
    });
    if additions_only && !used {
        for (i, l) in new.iter().enumerate().filter(|(_, l)| !old_labels.contains(l)) {
            let place = match i.checked_sub(1) {
                Some(p) => format!("AFTER {}", lit(&new[p])),
                None => format!("BEFORE {}", lit(&old_labels[0])),
            };
            out.step(Mode::Both, rank, item, format!("ALTER TYPE {} ADD VALUE {} {place}", q(name), lit(l)));
        }
        return;
    }
    // Replace the type and convert the columns that use it.
    let types: Vec<String> = used_by(ctx, t).into_iter().filter(|u| u.starts_with("type ")).collect();
    if !types.is_empty() {
        out.refuse(Mode::Both, item, format!("it has to be created again, and {} uses it", types.join(", ")));
        return;
    }
    let removed: Vec<&String> = old_labels.iter().filter(|l| !new.contains(l)).collect();
    // Without drops the extra labels stay, which may be all there is.
    let extra_only = new.iter().chain(removed.iter().copied()).eq(old_labels.iter());
    remake.dependents(ctx, item, ('t', t.oid), extra_only);
    for (mode, keep) in [(Mode::Safe, true), (Mode::Full, false)] {
        let mut labels = new.to_vec();
        if keep {
            labels.extend(removed.iter().map(|l| l.to_string()));
            if extra_only {
                continue;
            }
        }
        let old = format!("{name}__sv_old");
        out.step(mode, rank, item, format!("ALTER TYPE {} RENAME TO {}", q(name), q(&old)));
        out.step(mode, rank, item, enum_sql(name, &labels));
        // Partitions change with their parent.
        for (table, x) in ctx.b.tables.iter().filter(|(_, x)| x.partition_of.is_none()) {
            for c in &x.columns {
                let array = c.data_type.ends_with("[]");
                if c.data_type.trim_end_matches("[]") != q(name) && c.data_type.trim_end_matches("[]") != name {
                    continue;
                }
                around_retype(ctx, out, item, mode, table, &c.name);
                let alter = format!("ALTER TABLE {} ALTER COLUMN {}", q(table), q(&c.name));
                let ty = format!("{}{}", q(name), if array { "[]" } else { "" });
                let via = if array { "text[]" } else { "text" };
                if c.default.is_some() {
                    out.step(mode, rank, item, format!("{alter} DROP DEFAULT"));
                }
                let loss = (!keep && !removed.is_empty()).then(|| format!("removes values of type {name}"));
                let sql = format!("{alter} TYPE {ty} USING {}::{via}::{ty}", q(&c.name));
                out.lossy_step(mode, rank, item, sql, loss.as_deref());
                // The source default where there is one.
                let wanted = ctx
                    .a
                    .tables
                    .get(table)
                    .and_then(|a| a.columns.iter().find(|a| a.name == c.name))
                    .map_or(c.default.as_ref(), |a| a.default.as_ref());
                if let Some(d) = wanted {
                    out.step(mode, rank, item, format!("{alter} SET DEFAULT {d}"));
                }
            }
        }
        out.step(mode, rank, item, format!("DROP TYPE {}", q(&old)));
        for c in s.comments(name) {
            out.step(mode, (COMMENT, 0), item, c);
        }
    }
}
