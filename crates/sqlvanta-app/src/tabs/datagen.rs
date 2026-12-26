//! Test-data generator: choose a generator per column, preview rows and
//! insert them in batches (or export them as an SQL script).

use crate::i18n::{mark, tr};
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use chrono::{NaiveDate, NaiveDateTime};
use egui::RichText;
use sqlvanta_core::datagen::{generate_rows, generate_rows_from, insert_changes, ColumnPlan, Generator, InferOptions, Plan};
use sqlvanta_core::db::meta::{ColumnInfo, ForeignKeyInfo};
use sqlvanta_core::db::{CancelToken, Cell, ColumnMeta, ExecOptions, ResultSet};
use sqlvanta_core::engine::Dialect;
use sqlvanta_core::sql::comment_text;
use uuid::Uuid;

use super::{Action, AppCtx, ServerHandle, TabView};
use crate::runtime::{self, Task};
use crate::theme;
use crate::widgets::grid::{self, GridState};

const FK_VALUE_CAP: u64 = 5000;
const PREVIEW_ROWS: usize = 20;
const COPY_LIMIT: usize = 5000;

// ---------------------------------------------------------------------------
// Pure helpers
// ---------------------------------------------------------------------------

/// `SELECT DISTINCT` of one column, capped at `limit` rows.
pub fn distinct_values_sql(dialect: Dialect, db: &str, table: &str, column: &str, limit: u64) -> String {
    let col = dialect.quote_ident(column);
    let from = if db.is_empty() { dialect.quote_ident(table) } else { dialect.qualified(db, table) };
    match dialect {
        Dialect::SqlServer => format!("SELECT DISTINCT TOP ({limit}) {col} FROM {from}"),
        Dialect::Oracle => format!("SELECT DISTINCT {col} FROM {from} FETCH FIRST {limit} ROWS ONLY"),
        _ => format!("SELECT DISTINCT {col} FROM {from} LIMIT {limit}"),
    }
}

/// Whether values of this column type are written without quotes.
pub fn is_numeric_type(column_type: &str) -> bool {
    let t = column_type.trim().to_lowercase();
    let base = t.split(['(', ' ']).next().unwrap_or("");
    matches!(
        base,
        "int"
            | "integer"
            | "tinyint"
            | "smallint"
            | "mediumint"
            | "bigint"
            | "decimal"
            | "numeric"
            | "float"
            | "double"
            | "real"
            | "serial"
            | "bigserial"
            | "smallserial"
            | "money"
            | "int2"
            | "int4"
            | "int8"
            | "float4"
            | "float8"
            | "number"
            | "binary_float"
            | "binary_double"
    ) || t.starts_with("double")
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// A literal for `cell` valid in `dialect`.
pub fn literal(dialect: Dialect, cell: &Cell, numeric: bool) -> String {
    if dialect == Dialect::Oracle {
        return dialect.literal(cell, numeric);
    }
    match cell {
        Cell::Text(s) => {
            if numeric && sqlvanta_core::db::value::looks_numeric(s) {
                s.clone()
            } else {
                dialect.text_literal(s)
            }
        }
        Cell::Bytes(b) => match dialect {
            Dialect::Postgres => dialect.quote_literal(&format!("\\x{}", hex(b))),
            Dialect::Sqlite => format!("X'{}'", hex(b)),
            _ => format!("0x{}", hex(b)),
        },
        other => other.to_sql_literal(numeric),
    }
}

/// Literal multi-row `INSERT` statements for `rows` (one value per active
/// column), `batch` rows per statement.
pub fn script_sql(dialect: Dialect, db: &str, table: &str, plan: &Plan, rows: &[Vec<Cell>], batch: usize) -> String {
    let active: Vec<&ColumnPlan> = plan.active().collect();
    if active.is_empty() || rows.is_empty() {
        return String::new();
    }
    let target = if db.is_empty() { dialect.quote_ident(table) } else { dialect.qualified(db, table) };
    let cols = active.iter().map(|c| dialect.quote_ident(&c.name)).collect::<Vec<_>>().join(", ");
    let numeric: Vec<bool> = active.iter().map(|c| is_numeric_type(&c.column_type)).collect();
    let batch = match dialect {
        Dialect::SqlServer => batch.clamp(1, 1000),
        // One row per `VALUES` in Oracle.
        Dialect::Oracle => 1,
        _ => batch.max(1),
    };
    let mut out = String::new();
    for chunk in rows.chunks(batch) {
        let tuples: Vec<String> = chunk
            .iter()
            .map(|r| format!("({})", r.iter().zip(&numeric).map(|(c, n)| literal(dialect, c, *n)).collect::<Vec<_>>().join(", ")))
            .collect();
        out.push_str(&format!("INSERT INTO {target} ({cols}) VALUES\n  {};\n", tuples.join(",\n  ")));
    }
    out
}

/// Split free text into list items (commas or new lines).
pub fn split_list(s: &str) -> Vec<String> {
    s.split(['\n', ',']).map(str::trim).filter(|x| !x.is_empty()).map(String::from).collect()
}

/// Separate the optional NULL wrapper from a column generator.
pub fn split_null(g: &Generator) -> (f64, Generator) {
    match g {
        Generator::NullRatio { ratio, inner } => (*ratio, (**inner).clone()),
        other => (0.0, other.clone()),
    }
}

pub fn join_null(ratio: f64, inner: Generator, nullable: bool) -> Generator {
    if nullable && ratio > 0.0 && !matches!(inner, Generator::Skip | Generator::Null | Generator::ForeignKey(_)) {
        Generator::NullRatio { ratio, inner: Box::new(inner) }
    } else {
        inner
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Skip,
    Null,
    Constant,
    Sequence,
    RandomInt,
    Decimal,
    Float,
    Boolean,
    FromList,
    Pattern,
    ForeignKey,
    Email,
    Username,
    FirstName,
    LastName,
    FullName,
    Phone,
    City,
    Country,
    State,
    Zip,
    Address,
    Company,
    Url,
    Uuid,
    Ip,
    Words,
    Text,
    RandomString,
    HexString,
    Date,
    DateTime,
    Time,
    Year,
    Json,
    EnumMember,
    SetMembers,
    Bytes,
}

const KINDS: [(Kind, &str); 38] = [
    (Kind::Skip, mark("Skip (not inserted)")),
    (Kind::Null, "NULL"),
    (Kind::Constant, mark("Constant")),
    (Kind::Sequence, mark("Sequence")),
    (Kind::RandomInt, mark("Random integer")),
    (Kind::Decimal, mark("Decimal")),
    (Kind::Float, mark("Float")),
    (Kind::Boolean, mark("Boolean")),
    (Kind::FromList, mark("Pick from list")),
    (Kind::Pattern, mark("Pattern")),
    (Kind::ForeignKey, mark("Foreign key value")),
    (Kind::Email, mark("Email")),
    (Kind::Username, mark("Username")),
    (Kind::FirstName, mark("First name")),
    (Kind::LastName, mark("Last name")),
    (Kind::FullName, mark("Full name")),
    (Kind::Phone, mark("Phone")),
    (Kind::City, mark("City")),
    (Kind::Country, mark("Country")),
    (Kind::State, mark("State")),
    (Kind::Zip, mark("ZIP code")),
    (Kind::Address, mark("Address")),
    (Kind::Company, mark("Company")),
    (Kind::Url, "URL"),
    (Kind::Uuid, "UUID"),
    (Kind::Ip, mark("IP address")),
    (Kind::Words, mark("Words")),
    (Kind::Text, mark("Text")),
    (Kind::RandomString, mark("Random string")),
    (Kind::HexString, mark("Hex string")),
    (Kind::Date, mark("Date")),
    (Kind::DateTime, mark("Date and time")),
    (Kind::Time, mark("Time")),
    (Kind::Year, mark("Year")),
    (Kind::Json, "JSON"),
    (Kind::EnumMember, mark("Enum member")),
    (Kind::SetMembers, mark("Set members")),
    (Kind::Bytes, mark("Random bytes")),
];

fn kind_of(g: &Generator) -> Kind {
    match g {
        Generator::Skip => Kind::Skip,
        Generator::Null => Kind::Null,
        Generator::Constant(_) => Kind::Constant,
        Generator::NullRatio { inner, .. } => kind_of(inner),
        Generator::Sequence { .. } => Kind::Sequence,
        Generator::RandomInt { .. } => Kind::RandomInt,
        Generator::Decimal { .. } => Kind::Decimal,
        Generator::Float { .. } => Kind::Float,
        Generator::Boolean => Kind::Boolean,
        Generator::FromList(_) => Kind::FromList,
        Generator::Pattern(_) => Kind::Pattern,
        Generator::ForeignKey(_) => Kind::ForeignKey,
        Generator::Email => Kind::Email,
        Generator::Username => Kind::Username,
        Generator::FirstName => Kind::FirstName,
        Generator::LastName => Kind::LastName,
        Generator::FullName => Kind::FullName,
        Generator::Phone => Kind::Phone,
        Generator::City => Kind::City,
        Generator::Country => Kind::Country,
        Generator::State => Kind::State,
        Generator::Zip => Kind::Zip,
        Generator::Address => Kind::Address,
        Generator::Company => Kind::Company,
        Generator::Url => Kind::Url,
        Generator::Uuid => Kind::Uuid,
        Generator::Ip => Kind::Ip,
        Generator::Words => Kind::Words,
        Generator::Text { .. } => Kind::Text,
        Generator::RandomString { .. } => Kind::RandomString,
        Generator::HexString { .. } => Kind::HexString,
        Generator::Date { .. } => Kind::Date,
        Generator::DateTime { .. } => Kind::DateTime,
        Generator::Time => Kind::Time,
        Generator::Year => Kind::Year,
        Generator::Json => Kind::Json,
        Generator::EnumMember(_) => Kind::EnumMember,
        Generator::SetMembers(_) => Kind::SetMembers,
        Generator::Bytes { .. } => Kind::Bytes,
    }
}

fn d(y: i32, m: u32, day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, day).unwrap_or_default()
}

/// A generator of `kind` with sensible default parameters. `fk` supplies the
/// parent values for [`Kind::ForeignKey`].
fn make(kind: Kind, fk: &[Cell]) -> Generator {
    match kind {
        Kind::Skip => Generator::Skip,
        Kind::Null => Generator::Null,
        Kind::Constant => Generator::Constant(String::new()),
        Kind::Sequence => Generator::Sequence { start: 1, step: 1 },
        Kind::RandomInt => Generator::RandomInt { min: 0, max: 1000 },
        Kind::Decimal => Generator::Decimal { min: 0.0, max: 1000.0, scale: 2 },
        Kind::Float => Generator::Float { min: 0.0, max: 1000.0 },
        Kind::Boolean => Generator::Boolean,
        Kind::FromList => Generator::FromList(vec!["a".into(), "b".into(), "c".into()]),
        Kind::Pattern => Generator::Pattern("###-AAA".into()),
        Kind::ForeignKey => Generator::ForeignKey(fk.to_vec()),
        Kind::Email => Generator::Email,
        Kind::Username => Generator::Username,
        Kind::FirstName => Generator::FirstName,
        Kind::LastName => Generator::LastName,
        Kind::FullName => Generator::FullName,
        Kind::Phone => Generator::Phone,
        Kind::City => Generator::City,
        Kind::Country => Generator::Country,
        Kind::State => Generator::State,
        Kind::Zip => Generator::Zip,
        Kind::Address => Generator::Address,
        Kind::Company => Generator::Company,
        Kind::Url => Generator::Url,
        Kind::Uuid => Generator::Uuid,
        Kind::Ip => Generator::Ip,
        Kind::Words => Generator::Words,
        Kind::Text => Generator::Text { min_words: 5, max_words: 30 },
        Kind::RandomString => Generator::RandomString { min: 5, max: 12 },
        Kind::HexString => Generator::HexString { len: 16 },
        Kind::Date => Generator::Date { from: d(2015, 1, 1), to: d(2025, 12, 31) },
        Kind::DateTime => Generator::DateTime {
            from: d(2015, 1, 1).and_hms_opt(0, 0, 0).unwrap_or_default(),
            to: d(2025, 12, 31).and_hms_opt(23, 59, 59).unwrap_or_default(),
        },
        Kind::Time => Generator::Time,
        Kind::Year => Generator::Year,
        Kind::Json => Generator::Json,
        Kind::EnumMember => Generator::EnumMember(vec!["a".into(), "b".into()]),
        Kind::SetMembers => Generator::SetMembers(vec!["a".into(), "b".into()]),
        Kind::Bytes => Generator::Bytes { len: 16 },
    }
}

fn col_meta(name: &str, numeric: bool) -> ColumnMeta {
    ColumnMeta {
        name: name.to_string(),
        org_name: String::new(),
        table: String::new(),
        org_table: String::new(),
        schema: String::new(),
        type_name: String::new(),
        numeric,
        binary: false,
        primary_key: false,
        not_null: false,
        auto_increment: false,
        unsigned: false,
    }
}

/// Preview rows as a result set for the grid.
pub fn preview_set(plan: &Plan, count: usize) -> ResultSet {
    let rows = generate_rows(plan, count);
    ResultSet {
        columns: plan.active().map(|c| col_meta(&c.name, is_numeric_type(&c.column_type))).collect(),
        total_rows: rows.len() as u64,
        rows,
        truncated: false,
    }
}

// ---------------------------------------------------------------------------
// Loading
// ---------------------------------------------------------------------------

struct Loaded {
    columns: Vec<ColumnInfo>,
    fks: Vec<ForeignKeyInfo>,
    fk_values: BTreeMap<String, Vec<Cell>>,
}

type InsertResult = Result<u64, (u64, String)>;

pub struct DataGenTab {
    id: Uuid,
    server: ServerHandle,
    database: String,
    table: String,
    load: Task<Result<Loaded, String>>,
    loaded: Option<Loaded>,
    error: Option<String>,
    plan: Option<Plan>,
    rows: usize,
    seed: u64,
    batch: usize,
    null_ratio: f64,
    preview: Option<ResultSet>,
    preview_dirty: bool,
    grid: GridState,
    bufs: HashMap<(String, &'static str), String>,
    confirm: bool,
    insert: Task<InsertResult>,
    progress: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    total: usize,
    save_task: Task<Result<String, String>>,
}

impl DataGenTab {
    pub fn new(server: ServerHandle, database: String, table: String) -> Self {
        Self {
            id: Uuid::new_v4(),
            server,
            database,
            table,
            load: Task::idle(),
            loaded: None,
            error: None,
            plan: None,
            rows: 100,
            seed: 42,
            batch: 500,
            null_ratio: 0.05,
            preview: None,
            preview_dirty: true,
            grid: GridState::default(),
            bufs: HashMap::new(),
            confirm: false,
            insert: Task::idle(),
            progress: Arc::default(),
            stop: Arc::default(),
            total: 0,
            save_task: Task::idle(),
        }
    }

    fn start_load(&mut self, egui_ctx: &egui::Context) {
        let session = self.server.session.clone();
        let (db, table) = (self.database.clone(), self.table.clone());
        self.error = None;
        self.load = runtime::spawn(egui_ctx, async move {
            let dialect = session.dialect();
            let mut c = session.conn().await.map_err(|e| e.to_string())?;
            let columns = c.columns(&db, &table).await.map_err(|e| e.to_string())?;
            let fks = c.foreign_keys(&db, &table).await.unwrap_or_default();
            let mut fk_values: BTreeMap<String, Vec<Cell>> = BTreeMap::new();
            for fk in &fks {
                for (i, col) in fk.columns.iter().enumerate() {
                    let Some(ref_col) = fk.ref_columns.get(i) else { continue };
                    let ref_db = if fk.ref_schema.is_empty() { db.as_str() } else { fk.ref_schema.as_str() };
                    let sql = distinct_values_sql(dialect, ref_db, &fk.ref_table, ref_col, FK_VALUE_CAP);
                    let opts = ExecOptions { row_limit: FK_VALUE_CAP as usize, stop_on_error: true, read_only: false };
                    let out = c.execute_script(&sql, &opts, &CancelToken::new(), |_, _| {}).await;
                    let values: Vec<Cell> = out
                        .into_iter()
                        .next()
                        .filter(|o| o.error.is_none())
                        .and_then(|o| o.result_sets.into_iter().next())
                        .map(|rs| rs.rows.into_iter().filter_map(|r| r.into_iter().next()).filter(|c| !c.is_null()).collect())
                        .unwrap_or_default();
                    fk_values.insert(col.clone(), values);
                }
            }
            Ok(Loaded { columns, fks, fk_values })
        });
    }

    fn infer(&mut self) {
        if let Some(l) = &self.loaded {
            let opts = InferOptions { seed: self.seed, null_ratio: self.null_ratio, ..Default::default() };
            self.plan = Some(Plan::infer(&l.columns, &l.fks, &l.fk_values, &opts));
            self.bufs.clear();
            self.preview_dirty = true;
        }
    }

    fn start_insert(&mut self, egui_ctx: &egui::Context) {
        let Some(plan) = self.plan.clone() else { return };
        let session = self.server.session.clone();
        let (db, table) = (self.database.clone(), self.table.clone());
        let (total, batch) = (self.rows, self.batch.max(1));
        let progress = self.progress.clone();
        let stop = self.stop.clone();
        progress.store(0, Ordering::SeqCst);
        stop.store(false, Ordering::SeqCst);
        self.total = total;
        self.insert = runtime::spawn(egui_ctx, async move {
            let mut c = session.conn().await.map_err(|e| (0, e.to_string()))?;
            let mut done = 0u64;
            let mut start = 0usize;
            while start < total {
                if stop.load(Ordering::SeqCst) {
                    return Err((done, tr("Cancelled").to_string()));
                }
                let n = batch.min(total - start);
                let rows = generate_rows_from(&plan, start, n);
                let changes = insert_changes(&plan, &rows);
                match c.apply_changes(&db, &table, &changes, false).await {
                    Ok(r) => done += r.inserted,
                    Err(e) => return Err((done, e.to_string())),
                }
                start += n;
                progress.store(done, Ordering::SeqCst);
            }
            Ok(done)
        });
    }

    fn script_for(&self, count: usize) -> String {
        let Some(plan) = self.plan.as_ref() else { return String::new() };
        let rows = generate_rows(plan, count);
        let mut s = format!(
            "-- Test data for {} ({} rows, seed {})\n",
            comment_text(&format!("{}.{}", self.database, self.table)),
            count,
            plan.seed
        );
        s.push_str(&self.server.session.dialect().script_setup());
        s.push_str(&script_sql(self.server.session.dialect(), &self.database, &self.table, plan, &rows, self.batch));
        s
    }

    fn save_script(&mut self, egui_ctx: &egui::Context) {
        let Some(plan) = self.plan.clone() else { return };
        let Some(path) =
            rfd::FileDialog::new().add_filter("SQL", &["sql"]).set_file_name(format!("{}_testdata.sql", self.table)).save_file()
        else {
            return;
        };
        let dialect = self.server.session.dialect();
        let (db, table) = (self.database.clone(), self.table.clone());
        let (total, batch) = (self.rows, self.batch.max(1));
        self.save_task = runtime::spawn(egui_ctx, async move {
            use std::io::Write;
            let file = std::fs::File::create(&path).map_err(|e| e.to_string())?;
            let mut w = std::io::BufWriter::new(file);
            writeln!(w, "-- Test data for {} ({total} rows, seed {})", comment_text(&format!("{db}.{table}")), plan.seed)
                .map_err(|e| e.to_string())?;
            w.write_all(dialect.script_setup().as_bytes()).map_err(|e| e.to_string())?;
            let chunk = (batch * 20).max(1000);
            let mut start = 0;
            while start < total {
                let n = chunk.min(total - start);
                let rows = generate_rows_from(&plan, start, n);
                w.write_all(script_sql(dialect, &db, &table, &plan, &rows, batch).as_bytes()).map_err(|e| e.to_string())?;
                start += n;
            }
            w.flush().map_err(|e| e.to_string())?;
            Ok(path.display().to_string())
        });
    }
}

/// Edit a text list through a buffer so partially typed separators survive.
fn buffered(
    ui: &mut egui::Ui,
    bufs: &mut HashMap<(String, &'static str), String>,
    col: &str,
    key: &'static str,
    current: String,
    width: f32,
) -> Option<String> {
    let buf = bufs.entry((col.to_string(), key)).or_insert(current);
    let r = ui.add(egui::TextEdit::singleline(buf).desired_width(width));
    r.changed().then(|| buf.clone())
}

fn drag_i64(ui: &mut egui::Ui, v: &mut i64) -> bool {
    ui.add(egui::DragValue::new(v)).changed()
}

fn drag_f64(ui: &mut egui::Ui, v: &mut f64) -> bool {
    ui.add(egui::DragValue::new(v).speed(0.5)).changed()
}

fn drag_u32(ui: &mut egui::Ui, v: &mut u32) -> bool {
    ui.add(egui::DragValue::new(v).range(0..=100_000)).changed()
}

/// Parameter widgets of a generator; returns true when something changed.
fn params_ui(ui: &mut egui::Ui, bufs: &mut HashMap<(String, &'static str), String>, col: &str, g: &mut Generator) -> bool {
    let mut ch = false;
    match g {
        Generator::Constant(s) => ch |= ui.add(egui::TextEdit::singleline(s).desired_width(160.0)).changed(),
        Generator::Sequence { start, step } => {
            ui.label(tr("start"));
            ch |= drag_i64(ui, start);
            ui.label(tr("step"));
            ch |= drag_i64(ui, step);
        }
        Generator::RandomInt { min, max } => {
            ui.label(tr("min"));
            ch |= drag_i64(ui, min);
            ui.label(tr("max"));
            ch |= drag_i64(ui, max);
        }
        Generator::Decimal { min, max, scale } => {
            ui.label(tr("min"));
            ch |= drag_f64(ui, min);
            ui.label(tr("max"));
            ch |= drag_f64(ui, max);
            ui.label(tr("scale"));
            ch |= ui.add(egui::DragValue::new(scale).range(0..=12)).changed();
        }
        Generator::Float { min, max } => {
            ui.label(tr("min"));
            ch |= drag_f64(ui, min);
            ui.label(tr("max"));
            ch |= drag_f64(ui, max);
        }
        Generator::FromList(v) | Generator::EnumMember(v) | Generator::SetMembers(v) => {
            if let Some(t) = buffered(ui, bufs, col, "list", v.join(", "), 220.0) {
                *v = split_list(&t);
                ch = true;
            }
        }
        Generator::Pattern(p) => {
            ch |= ui
                .add(egui::TextEdit::singleline(p).desired_width(160.0))
                .on_hover_text(tr("# digit, A upper, a lower, * letter/digit, \\x literal"))
                .changed();
        }
        Generator::ForeignKey(v) => {
            ui.label(RichText::new(tr!("{count} parent values", count = v.len())).color(if v.is_empty() {
                theme::warning()
            } else {
                theme::muted(ui)
            }));
        }
        Generator::Text { min_words, max_words } => {
            ui.label(tr("words"));
            ch |= drag_u32(ui, min_words);
            ui.label("–");
            ch |= drag_u32(ui, max_words);
        }
        Generator::RandomString { min, max } => {
            ui.label(tr("length"));
            ch |= drag_u32(ui, min);
            ui.label("–");
            ch |= drag_u32(ui, max);
        }
        Generator::HexString { len } | Generator::Bytes { len } => {
            ui.label(tr("length"));
            ch |= drag_u32(ui, len);
        }
        Generator::Date { from, to } => {
            if let Some(t) = buffered(ui, bufs, col, "from", from.format("%Y-%m-%d").to_string(), 90.0) {
                if let Ok(v) = NaiveDate::parse_from_str(t.trim(), "%Y-%m-%d") {
                    *from = v;
                    ch = true;
                }
            }
            ui.label("➡");
            if let Some(t) = buffered(ui, bufs, col, "to", to.format("%Y-%m-%d").to_string(), 90.0) {
                if let Ok(v) = NaiveDate::parse_from_str(t.trim(), "%Y-%m-%d") {
                    *to = v;
                    ch = true;
                }
            }
        }
        Generator::DateTime { from, to } => {
            const F: &str = "%Y-%m-%d %H:%M:%S";
            if let Some(t) = buffered(ui, bufs, col, "from", from.format(F).to_string(), 140.0) {
                if let Ok(v) = NaiveDateTime::parse_from_str(t.trim(), F) {
                    *from = v;
                    ch = true;
                }
            }
            ui.label("➡");
            if let Some(t) = buffered(ui, bufs, col, "to", to.format(F).to_string(), 140.0) {
                if let Ok(v) = NaiveDateTime::parse_from_str(t.trim(), F) {
                    *to = v;
                    ch = true;
                }
            }
        }
        _ => {}
    }
    ch
}

fn plan_table(
    ui: &mut egui::Ui,
    id: Uuid,
    plan: &mut Plan,
    fk_values: &BTreeMap<String, Vec<Cell>>,
    bufs: &mut HashMap<(String, &'static str), String>,
) -> bool {
    let mut changed = false;
    egui::ScrollArea::both().id_salt(("dg-plan", id)).max_height(300.0).auto_shrink([false, true]).show(ui, |ui| {
        egui::Grid::new(("dg-grid", id)).striped(true).spacing([10.0, 4.0]).show(ui, |ui| {
            for h in [tr("Column"), tr("Type"), tr("Generator"), tr("Parameters"), tr("NULL %")] {
                ui.strong(h);
            }
            ui.end_row();
            for c in plan.columns.iter_mut() {
                ui.label(RichText::new(&c.name).monospace());
                ui.label(
                    RichText::new(format!("{}{}", c.column_type, if c.nullable { "" } else { " NOT NULL" }))
                        .small()
                        .color(theme::muted(ui)),
                );
                let (mut ratio, mut inner) = split_null(&c.generator);
                let mut kind = kind_of(&inner);
                let mut col_changed = false;
                egui::ComboBox::from_id_salt(("dg-kind", id, &c.name))
                    .selected_text(KINDS.iter().find(|(k, _)| *k == kind).map(|(_, l)| tr(l)).unwrap_or("?"))
                    .width(170.0)
                    .show_ui(ui, |ui| {
                        for (k, label) in KINDS.iter() {
                            if ui.selectable_value(&mut kind, *k, tr(label)).clicked() {
                                col_changed = true;
                            }
                        }
                    });
                if col_changed {
                    let fk = fk_values.get(&c.name).map(Vec::as_slice).unwrap_or(&[]);
                    inner = make(kind, fk);
                    bufs.retain(|(n, _), _| n != &c.name);
                }
                ui.horizontal(|ui| col_changed |= params_ui(ui, bufs, &c.name, &mut inner));
                if c.nullable && !matches!(inner, Generator::Skip | Generator::Null | Generator::ForeignKey(_)) {
                    let mut pct = ratio * 100.0;
                    if ui.add(egui::DragValue::new(&mut pct).range(0.0..=100.0).suffix("%")).changed() {
                        ratio = pct / 100.0;
                        col_changed = true;
                    }
                } else {
                    ui.label("");
                }
                if col_changed {
                    c.generator = join_null(ratio, inner, c.nullable);
                    changed = true;
                }
                ui.end_row();
            }
        });
    });
    changed
}

impl TabView for DataGenTab {
    fn title(&self) -> String {
        tr!("Test data: {table}", table = self.table)
    }
    fn icon(&self) -> crate::icons::Icon {
        crate::icons::Icon::RowCopy
    }
    fn busy(&mut self) -> bool {
        self.insert.working()
    }
    fn server(&self) -> Option<Uuid> {
        Some(self.server.id)
    }
    fn key(&self) -> Option<String> {
        Some(format!("datagen:{}:{}:{}", self.server.id, self.database, self.table))
    }

    fn ui(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx) {
        let egui_ctx = ui.ctx().clone();
        if let Some(r) = self.load.take() {
            match r {
                Ok(l) => {
                    self.loaded = Some(l);
                    self.infer();
                }
                Err(e) => self.error = Some(e),
            }
        }
        if self.loaded.is_none() && self.error.is_none() && !self.load.is_running() {
            self.start_load(&egui_ctx);
        }
        if let Some(r) = self.insert.take() {
            let progress = self.progress.load(Ordering::SeqCst);
            ctx.push(Action::Refresh { server: self.server.id, database: Some(self.database.clone()) });
            match r {
                Ok(n) => ctx.toasts.success(tr!("Inserted {n} rows into {table}", n = n, table = self.table)),
                Err((n, e)) => ctx.toasts.error(tr!("Stopped after {max} rows: {e}", max = n.max(progress), e = e)),
            }
        }
        if let Some(r) = self.save_task.take() {
            match r {
                Ok(p) => ctx.toasts.success(tr!("Saved {p}", p = p)),
                Err(e) => ctx.toasts.error(tr!("Cannot save script: {e}", e = e)),
            }
        }

        let read_only = self.server.session.profile().read_only;
        let inserting = self.insert.is_running();

        ui.horizontal(|ui| {
            ui.label(RichText::new(format!("{}.{}", self.database, self.table)).strong().size(15.0));
            if self.load.is_running() {
                ui.spinner();
            }
        });
        if let Some(e) = &self.error {
            ui.colored_label(theme::danger(), e);
            if ui.button(tr("Retry")).clicked() {
                self.error = None;
            }
            return;
        }
        if self.plan.is_none() {
            ui.label(tr("Loading columns…"));
            return;
        }

        // Settings.
        let mut regenerate = false;
        ui.horizontal_wrapped(|ui| {
            ui.label(tr("Rows"));
            ui.add_enabled(!inserting, egui::DragValue::new(&mut self.rows).range(1..=10_000_000).speed(10.0));
            ui.label(tr("Seed"));
            if ui.add_enabled(!inserting, egui::DragValue::new(&mut self.seed)).changed() {
                if let Some(p) = self.plan.as_mut() {
                    p.seed = self.seed;
                }
                self.preview_dirty = true;
            }
            if ui.add_enabled(!inserting, egui::Button::new("🎲")).on_hover_text(tr("New random seed")).clicked() {
                self.seed = (chrono::Utc::now().timestamp_millis() as u64) % 1_000_000;
                if let Some(p) = self.plan.as_mut() {
                    p.seed = self.seed;
                }
                self.preview_dirty = true;
            }
            ui.label(tr("Batch"));
            ui.add_enabled(!inserting, egui::DragValue::new(&mut self.batch).range(1..=5000));
            ui.separator();
            ui.label(tr("NULL share"));
            ui.add_enabled(!inserting, egui::DragValue::new(&mut self.null_ratio).range(0.0..=0.9).speed(0.01));
            regenerate = ui
                .add_enabled(!inserting, egui::Button::new(tr("↺ Re-infer generators")))
                .on_hover_text(tr("Discard changes and choose generators from column names and types"))
                .clicked();
        });
        if regenerate {
            self.infer();
        }

        // Plan table.
        if let (Some(plan), Some(loaded)) = (self.plan.as_mut(), self.loaded.as_ref()) {
            let enabled = !inserting;
            ui.add_enabled_ui(enabled, |ui| {
                if plan_table(ui, self.id, plan, &loaded.fk_values, &mut self.bufs) {
                    self.preview_dirty = true;
                }
            });
        }
        let Some(plan) = self.plan.as_ref() else { return };
        for w in plan.warnings() {
            ui.label(RichText::new(format!("⚠ {w}")).color(theme::warning()));
        }
        if self.loaded.as_ref().map(|l| l.fks.iter().any(|f| f.columns.len() > 1)).unwrap_or(false) {
            ui.label(
                RichText::new(tr("⚠ Composite foreign keys are filled per column; combinations may not exist in the parent table."))
                    .color(theme::warning()),
            );
        }
        if plan.active().next().is_none() {
            ui.label(RichText::new(tr("Every column is skipped; nothing would be inserted.")).color(theme::warning()));
        }

        // Actions.
        ui.add_space(4.0);
        let has_active = plan.active().next().is_some();
        let mut copy = false;
        let mut save = false;
        ui.horizontal(|ui| {
            let can_insert = !read_only && !inserting && has_active;
            let btn = ui.add_enabled(
                can_insert,
                egui::Button::new(RichText::new(tr!("▶ Insert {rows} rows", rows = self.rows)).color(theme::success())),
            );
            if read_only {
                btn.on_disabled_hover_text(tr("This connection is read-only"));
                ui.label(RichText::new(tr("READ-ONLY connection: inserting is disabled")).color(theme::warning()));
            } else if btn.clicked() {
                self.confirm = true;
            }
            if ui
                .add_enabled(has_active, egui::Button::new(tr("📋 Copy as SQL")))
                .on_hover_text(tr!("Literal INSERT statements (up to {COPY_LIMIT} rows)", COPY_LIMIT = COPY_LIMIT))
                .clicked()
            {
                if self.rows > COPY_LIMIT {
                    ctx.toasts.warn(tr!("Too many rows to copy ({rows}); use Save SQL", rows = self.rows));
                } else {
                    copy = true;
                }
            }
            if ui.add_enabled(!self.save_task.is_running() && has_active, egui::Button::new(tr("💾 Save SQL…"))).clicked() {
                save = true;
            }
            if self.save_task.is_running() {
                ui.spinner();
            }
        });

        if copy {
            let text = self.script_for(self.rows);
            egui_ctx.copy_text(text);
            ctx.toasts.success(tr("SQL copied to the clipboard"));
        }

        if inserting {
            let done = self.progress.load(Ordering::SeqCst);
            let frac = if self.total == 0 { 0.0 } else { done as f32 / self.total as f32 };
            ui.horizontal(|ui| {
                ui.add(egui::ProgressBar::new(frac).text(format!("{done} / {}", self.total)).desired_width(320.0));
                if ui.button(tr("⏹ Cancel")).clicked() {
                    self.stop.store(true, Ordering::SeqCst);
                }
            });
            egui_ctx.request_repaint_after(std::time::Duration::from_millis(100));
        }

        // Preview.
        ui.separator();
        ui.label(RichText::new(tr!("Preview (first {PREVIEW_ROWS} rows)", PREVIEW_ROWS = PREVIEW_ROWS)).strong());
        if self.preview_dirty || self.preview.is_none() {
            self.preview = Some(preview_set(plan, PREVIEW_ROWS));
            self.grid = GridState::default();
            self.preview_dirty = false;
        }
        if let Some(rs) = &self.preview {
            grid::simple_grid(ui, egui::Id::unique(self.id).with("dg-preview"), rs, &mut self.grid, ctx.settings.font_size);
        }

        if self.confirm {
            let mut go = false;
            let mut cancel = false;
            egui::Modal::new(egui::Id::unique(self.id).with("dg-confirm")).show(&egui_ctx, |ui| {
                ui.heading(tr("Insert test data"));
                ui.label(tr!(
                    "Insert {rows} generated rows into {database}.{table} on {name}?",
                    rows = self.rows,
                    database = self.database,
                    table = self.table,
                    name = self.server.name
                ));
                ui.label(
                    RichText::new(tr("Rows are inserted in batches; batches already committed are not rolled back on cancel or error."))
                        .small()
                        .color(theme::muted(ui)),
                );
                ui.horizontal(|ui| {
                    go = ui.button(RichText::new(tr("Insert")).color(theme::success())).clicked();
                    cancel = ui.button(tr("Cancel")).clicked();
                });
            });
            if go {
                self.confirm = false;
                self.start_insert(&egui_ctx);
            } else if cancel {
                self.confirm = false;
            }
        }
        if save {
            self.save_script(&egui_ctx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan() -> Plan {
        let cols = vec![
            ColumnInfo { name: "id".into(), column_type: "int".into(), data_type: "int".into(), ..Default::default() },
            ColumnInfo { name: "name".into(), column_type: "varchar(20)".into(), data_type: "varchar".into(), ..Default::default() },
        ];
        let mut p = Plan::infer(&cols, &[], &BTreeMap::new(), &InferOptions::default());
        p.set("id", Generator::Sequence { start: 1, step: 1 });
        p.set("name", Generator::Constant("O'Neil".into()));
        p
    }

    #[test]
    fn distinct_sql() {
        assert_eq!(distinct_values_sql(Dialect::MySql, "d", "t", "c", 10), "SELECT DISTINCT `c` FROM `d`.`t` LIMIT 10");
        assert_eq!(distinct_values_sql(Dialect::SqlServer, "d", "t", "c", 10), "SELECT DISTINCT TOP (10) [c] FROM [d].[dbo].[t]");
        assert_eq!(distinct_values_sql(Dialect::Postgres, "", "t", "c", 5), "SELECT DISTINCT \"c\" FROM \"t\" LIMIT 5");
    }

    #[test]
    fn script_literals() {
        let p = plan();
        let rows = generate_rows(&p, 2);
        let s = script_sql(Dialect::Postgres, "public", "t", &p, &rows, 10);
        assert!(s.starts_with("INSERT INTO \"public\".\"t\" (\"id\", \"name\") VALUES\n  (1, 'O''Neil'),\n  (2, 'O''Neil');"), "{s}");
        // Batches split into several statements.
        let s = script_sql(Dialect::Sqlite, "main", "t", &p, &rows, 1);
        assert_eq!(s.matches("INSERT INTO").count(), 2);
        assert!(script_sql(Dialect::MySql, "d", "t", &p, &[], 10).is_empty());
    }

    #[test]
    fn literals_by_dialect() {
        assert_eq!(literal(Dialect::Postgres, &Cell::Bytes(vec![0xab]), false), "E'\\\\xab'");
        assert_eq!(literal(Dialect::Sqlite, &Cell::Bytes(vec![0xab]), false), "X'ab'");
        assert_eq!(literal(Dialect::MySql, &Cell::Text("12".into()), true), "12");
        assert_eq!(literal(Dialect::MySql, &Cell::Text("12".into()), false), "'12'");
        assert_eq!(literal(Dialect::Postgres, &Cell::Null, false), "NULL");
    }

    #[test]
    fn numeric_types() {
        assert!(is_numeric_type("int unsigned"));
        assert!(is_numeric_type("DECIMAL(10,2)"));
        assert!(!is_numeric_type("varchar(10)"));
    }

    #[test]
    fn lists_and_null_wrapper() {
        assert_eq!(split_list("a, b\nc,, "), vec!["a", "b", "c"]);
        let g = join_null(0.1, Generator::Email, true);
        assert!(matches!(g, Generator::NullRatio { .. }));
        let (r, inner) = split_null(&g);
        assert_eq!(r, 0.1);
        assert_eq!(inner, Generator::Email);
        assert_eq!(join_null(0.1, Generator::Email, false), Generator::Email);
        assert_eq!(join_null(0.1, Generator::Skip, true), Generator::Skip);
    }

    #[test]
    fn kinds_roundtrip() {
        for (k, _) in KINDS.iter() {
            assert_eq!(kind_of(&make(*k, &[])), *k);
        }
    }

    #[test]
    fn preview_matches_active_columns() {
        let p = plan();
        let rs = preview_set(&p, 5);
        assert_eq!(rs.columns.len(), 2);
        assert_eq!(rs.rows.len(), 5);
    }
}
