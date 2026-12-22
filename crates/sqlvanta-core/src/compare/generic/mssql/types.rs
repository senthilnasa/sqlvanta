//! User-defined types (alias and table types) and synonyms.
//!
//! Neither can be altered: a changed one is dropped and created again, with
//! the procedures and functions that take it as a parameter out of the way.

use super::*;

pub(super) struct UserType {
    pub id: i64,
    /// Columns and constraints of a table type.
    pub table: Option<Table>,
    /// `nvarchar(20) NOT NULL` of an alias type.
    pub base: String,
    pub grants: Vec<String>,
}

pub(super) struct Synonym {
    /// The name it stands for.
    pub target: String,
    pub grants: Vec<String>,
}

/// Marks the schema of a table type while its columns, keys and checks are
/// read along with those of the tables.
const MARK: char = '\u{1}';

/// Every object that has columns: `(object_id, schema, name, type)`.
pub(super) const OWNERS: &str = "(SELECT o.object_id, s.name AS schema_name, o.name, o.type FROM sys.objects o \
     JOIN sys.schemas s ON s.schema_id = o.schema_id WHERE o.type IN ('U', 'V') AND o.is_ms_shipped = 0 \
     UNION ALL SELECT tt.type_table_object_id, NCHAR(1) + s.name, tt.name, N'TT' FROM sys.table_types tt \
     JOIN sys.schemas s ON s.schema_id = tt.schema_id WHERE tt.is_user_defined = 1)";

fn type_name(schema_and_name: &Name) -> Name {
    Name { schema: schema_and_name.schema.trim_start_matches(MARK).to_string(), name: schema_and_name.name.clone() }
}

/// The types, before the columns are read.
pub(super) async fn load_types(conn: &mut MsConn, side: &mut Side) -> Result<()> {
    let rows = conn
        .fetch(
            "SELECT s.name, t.name, t.user_type_id, b.name, t.max_length, t.precision, t.scale, t.is_nullable, \
             t.is_table_type, t.is_assembly_type, ISNULL(tt.is_memory_optimized, 0) FROM sys.types t \
             JOIN sys.schemas s ON s.schema_id = t.schema_id \
             LEFT JOIN sys.types b ON b.user_type_id = t.system_type_id \
             LEFT JOIN sys.table_types tt ON tt.user_type_id = t.user_type_id WHERE t.is_user_defined = 1",
            &[],
        )
        .await?;
    for r in &rows {
        let name = name_at(r, 0);
        if flag(r, 9) || flag(r, 10) {
            side.warnings.push(format!("CLR or memory optimized type {} is not compared", name.label()));
            continue;
        }
        let table = flag(r, 8);
        if table {
            let marked = Name { schema: format!("{MARK}{}", name.schema), name: name.name.clone() };
            side.tables.insert(marked, Table::default());
        }
        let base = if table {
            String::new()
        } else {
            let null = if flag(r, 7) { "NULL" } else { "NOT NULL" };
            format!("{} {null}", format_type(&s(r, 3), int(r, 4), int(r, 5), int(r, 6)))
        };
        side.types.insert(name, UserType { id: int(r, 2), table: table.then(Table::default), base, grants: Vec::new() });
    }
    Ok(())
}

/// Move the table types out of the tables, and read synonyms, permissions and
/// which modules use a type.
pub(super) async fn finish_load(conn: &mut MsConn, side: &mut Side) -> Result<()> {
    let marked: Vec<Name> = side.tables.keys().filter(|n| n.schema.starts_with(MARK)).cloned().collect();
    for name in marked {
        let table = side.tables.remove(&name);
        if let Some(t) = side.types.get_mut(&type_name(&name)) {
            t.table = table;
        }
    }

    let synonyms = conn
        .fetch(
            "SELECT s.name, y.name, y.base_object_name FROM sys.synonyms y JOIN sys.schemas s ON s.schema_id = y.schema_id \
             WHERE y.is_ms_shipped = 0",
            &[],
        )
        .await?;
    for r in &synonyms {
        side.synonyms.insert(name_at(r, 0), Synonym { target: s(r, 2), grants: Vec::new() });
    }

    let grants = conn
        .fetch(
            "SELECT s.name, t.name, p.state_desc, p.permission_name, USER_NAME(p.grantee_principal_id) \
             FROM sys.database_permissions p JOIN sys.types t ON t.user_type_id = p.major_id \
             JOIN sys.schemas s ON s.schema_id = t.schema_id WHERE p.class = 6",
            &[],
        )
        .await?;
    for r in &grants {
        let name = name_at(r, 0);
        let sql = grant_sql(&s(r, 2), &s(r, 3), &format!("TYPE::{}", name.sql()), &s(r, 4));
        if let Some(t) = side.types.get_mut(&name) {
            t.grants.push(sql);
        }
    }

    let users = conn
        .fetch(
            "SELECT p.object_id, p.user_type_id FROM sys.parameters p JOIN sys.types t ON t.user_type_id = p.user_type_id \
             WHERE t.is_user_defined = 1",
            &[],
        )
        .await?;
    side.type_users = users.iter().map(|r| (int(r, 0), int(r, 1))).collect();
    Ok(())
}

impl UserType {
    fn sql(&self, name: &Name) -> String {
        let Some(t) = &self.table else {
            return format!("CREATE TYPE {} FROM {}", name.sql(), self.base);
        };
        let marked = Name { schema: format!("{MARK}{}", name.schema), name: name.name.clone() };
        let mut lines: Vec<String> = t.columns.iter().map(|c| format!("    {}", c.sql(true))).collect();
        let mut constraints: Vec<String> = t
            .constraints
            .iter()
            .map(|c| {
                // An index is written inside the list, not as a statement.
                let index = format!("INDEX ON {} ", marked.sql());
                match c.def.strip_prefix("CREATE ").and_then(|d| d.split_once(&index)) {
                    Some((kind, rest)) => format!("    INDEX {} {kind}{rest}", q(&c.name)),
                    None => format!("    {}", c.def),
                }
            })
            .collect();
        constraints.sort();
        lines.append(&mut constraints);
        format!("CREATE TYPE {} AS TABLE (\n{}\n)", name.sql(), lines.join(",\n"))
    }
}

/// Target columns that are of the alias type `name`.
fn columns_of(side: &Side, name: &Name) -> Vec<String> {
    let ty = name.sql();
    let tables = side.tables.iter().map(|(n, t)| (n.label(), t));
    let types = side.types.iter().filter_map(|(n, t)| t.table.as_ref().map(|t| (n.label(), t)));
    tables
        .chain(types)
        .flat_map(|(table, t)| t.columns.iter().filter(|c| c.data_type == ty).map(move |c| format!("{table}.{}", c.name)))
        .collect()
}

pub(super) fn types(ctx: &Ctx, out: &mut Builder, schema_items: &[(String, usize)], remake: &mut Remake) {
    for name in names(&ctx.a.types, &ctx.b.types) {
        let (s, t) = (ctx.a.types.get(name), ctx.b.types.get(name));
        let item = out.item(DiffKind::Type, &name.label(), s.map(|x| x.sql(name)), t.map(|x| x.sql(name)));
        // Table types may use alias types, so those come first.
        let order = |x: &UserType| u32::from(x.table.is_some());
        match (s, t) {
            (Some(s), None) => {
                with_schema(out, schema_items, name, item);
                out.step(Mode::Both, (TYPE, order(s)), item, s.sql(name));
            }
            (None, Some(t)) => {
                out.step(Mode::Full, (DROP_TYPE, 1 - order(t)), item, format!("DROP TYPE IF EXISTS {}", name.sql()));
            }
            (Some(s), Some(t)) if canonical(&s.sql(name), true) != canonical(&t.sql(name), true) => {
                let used = columns_of(ctx.b, name);
                if !used.is_empty() {
                    out.refuse(Mode::Both, item, format!("the type of {} has to be changed first", used.join(", ")));
                    continue;
                }
                for (object, _) in ctx.b.type_users.iter().filter(|(_, ty)| *ty == t.id) {
                    for (module, m) in ctx.b.modules.iter().filter(|(_, m)| m.id == *object) {
                        remake.entry(module.clone()).or_default().insert((item, false));
                        for bound in ctx.bound_to(m.id) {
                            remake.entry(bound).or_default().insert((item, false));
                        }
                    }
                }
                out.step(Mode::Both, (DROP_CHANGED_TYPE, 1 - order(t)), item, format!("DROP TYPE {}", name.sql()));
                out.step(Mode::Both, (TYPE, order(s)), item, s.sql(name));
                for g in &t.grants {
                    out.step(Mode::Both, (TYPE, 2), item, g);
                }
            }
            _ => {}
        }
    }
}

pub(super) fn synonyms(ctx: &Ctx, out: &mut Builder, schema_items: &[(String, usize)]) {
    for name in names(&ctx.a.synonyms, &ctx.b.synonyms) {
        let (s, t) = (ctx.a.synonyms.get(name), ctx.b.synonyms.get(name));
        let create = |x: &Synonym| format!("CREATE SYNONYM {} FOR {}", name.sql(), x.target);
        let item = out.item(DiffKind::Synonym, &name.label(), s.map(create), t.map(create));
        let drop = format!("DROP SYNONYM IF EXISTS {}", name.sql());
        match (s, t) {
            (Some(s), None) => {
                with_schema(out, schema_items, name, item);
                out.step(Mode::Both, (TYPE, 3), item, create(s));
            }
            (None, Some(_)) => out.step(Mode::Full, (DROP_MODULE, 0), item, drop),
            (Some(s), Some(t)) if canonical(&s.target, true) != canonical(&t.target, true) => {
                out.step(Mode::Both, (DROP_CHANGED_TYPE, 2), item, drop);
                out.step(Mode::Both, (TYPE, 3), item, create(s));
                for g in &t.grants {
                    out.step(Mode::Both, (TYPE, 4), item, g);
                }
            }
            _ => {}
        }
    }
}
