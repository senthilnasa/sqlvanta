//! Test-data generation.
//!
//! A [`Plan`] holds one [`Generator`] per column. [`Plan::infer`] chooses
//! sensible generators from each column's name and type (email, first name,
//! phone, dates, enum members, varchar lengths, ...); callers can override
//! any of them with [`Plan::set`]. Auto-increment, identity and generated
//! columns are skipped.
//!
//! Output is deterministic: row `i` of a plan depends only on the plan's seed
//! and `i`, so the same plan always produces the same rows and batches can be
//! generated independently with [`generate_rows_from`].
//!
//! No external data sets are used; small word lists are embedded.

use std::collections::BTreeMap;

use chrono::{Duration, NaiveDate, NaiveDateTime};
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use serde::{Deserialize, Serialize};

use crate::db::data::RowChange;
use crate::db::meta::{ColumnInfo, ForeignKeyInfo};
use crate::db::value::Cell;
use crate::engine::Dialect;

/// How the value of one column is produced.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Generator {
    /// The column is not inserted (auto-increment, generated, or disabled).
    Skip,
    Null,
    /// The same text every row.
    Constant(String),
    /// `inner`, but `ratio` (0..=1) of the rows get NULL. Ignored (never
    /// NULL) when the column is not nullable.
    NullRatio {
        ratio: f64,
        inner: Box<Generator>,
    },
    /// `start + step * row_index`.
    Sequence {
        start: i64,
        step: i64,
    },
    RandomInt {
        min: i64,
        max: i64,
    },
    /// Fixed-point number rendered as text with `scale` decimals.
    Decimal {
        min: f64,
        max: f64,
        scale: u32,
    },
    Float {
        min: f64,
        max: f64,
    },
    Boolean,
    /// Random pick from a list of texts.
    FromList(Vec<String>),
    /// Pattern: `#` digit, `A` upper-case letter, `a` lower-case letter,
    /// `*` letter or digit, `\x` literal `x`; everything else literal.
    /// Example: `###-AAA`.
    Pattern(String),
    /// Random pick from existing values of the referenced column.
    ForeignKey(Vec<Cell>),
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
    /// 1-3 words.
    Words,
    /// A paragraph of `min..=max` words.
    Text {
        min_words: u32,
        max_words: u32,
    },
    /// Random string of letters/digits of `min..=max` characters.
    RandomString {
        min: u32,
        max: u32,
    },
    HexString {
        len: u32,
    },
    Date {
        from: NaiveDate,
        to: NaiveDate,
    },
    DateTime {
        from: NaiveDateTime,
        to: NaiveDateTime,
    },
    Time,
    Year,
    Json,
    /// One member of an enum.
    EnumMember(Vec<String>),
    /// A non-empty random subset of a `SET`, comma-joined.
    SetMembers(Vec<String>),
    /// Random bytes (`BLOB`, `BINARY`, `bytea`).
    Bytes {
        len: u32,
    },
}

/// Generator for one column plus the facts needed to honour its constraints.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ColumnPlan {
    pub name: String,
    pub column_type: String,
    pub nullable: bool,
    /// Primary or unique key: text values get a row-index suffix so they
    /// do not collide.
    pub unique: bool,
    /// Maximum character length (varchar/char), when the type has one.
    pub max_len: Option<usize>,
    pub generator: Generator,
}

impl ColumnPlan {
    pub fn enabled(&self) -> bool {
        self.generator != Generator::Skip
    }
}

/// Options for [`Plan::infer`].
#[derive(Debug, Clone)]
pub struct InferOptions {
    pub seed: u64,
    pub date_from: NaiveDate,
    pub date_to: NaiveDate,
    /// Share of NULLs for nullable, non-key columns.
    pub null_ratio: f64,
}

impl Default for InferOptions {
    fn default() -> Self {
        Self {
            seed: 42,
            date_from: NaiveDate::from_ymd_opt(2015, 1, 1).unwrap(),
            date_to: NaiveDate::from_ymd_opt(2025, 12, 31).unwrap(),
            null_ratio: 0.05,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Plan {
    pub seed: u64,
    pub columns: Vec<ColumnPlan>,
}

impl Plan {
    /// Choose a generator for every column.
    ///
    /// `fks` are the table's foreign keys; for every column that is part of
    /// one, `fk_values[column]` (existing values of the referenced column)
    /// is used when present.
    pub fn infer(columns: &[ColumnInfo], fks: &[ForeignKeyInfo], fk_values: &BTreeMap<String, Vec<Cell>>, opts: &InferOptions) -> Plan {
        let mut out = Vec::with_capacity(columns.len());
        for c in columns {
            let in_fk = fks.iter().any(|f| f.columns.iter().any(|x| x.eq_ignore_ascii_case(&c.name)));
            let class = classify(c);
            let max_len = class.max_len();
            let unique = c.key == "PRI" || c.key == "UNI";
            let mut generator = if is_auto_value(c) {
                Generator::Skip
            } else if in_fk {
                Generator::ForeignKey(fk_values.get(&c.name).cloned().unwrap_or_default())
            } else {
                infer_generator(c, &class, unique, opts)
            };
            if generator != Generator::Skip
                && c.nullable
                && !unique
                && opts.null_ratio > 0.0
                && !matches!(generator, Generator::ForeignKey(_))
            {
                generator = Generator::NullRatio { ratio: opts.null_ratio, inner: Box::new(generator) };
            }
            out.push(ColumnPlan {
                name: c.name.clone(),
                column_type: c.column_type.clone(),
                nullable: c.nullable,
                unique,
                max_len,
                generator,
            });
        }
        Plan { seed: opts.seed, columns: out }
    }

    /// Override the generator of a column. Returns false when there is no
    /// such column.
    pub fn set(&mut self, column: &str, generator: Generator) -> bool {
        match self.columns.iter_mut().find(|c| c.name.eq_ignore_ascii_case(column)) {
            Some(c) => {
                c.generator = generator;
                true
            }
            None => false,
        }
    }

    pub fn get(&self, column: &str) -> Option<&ColumnPlan> {
        self.columns.iter().find(|c| c.name.eq_ignore_ascii_case(column))
    }

    /// Columns that are actually generated, in table order.
    pub fn active(&self) -> impl Iterator<Item = &ColumnPlan> {
        self.columns.iter().filter(|c| c.enabled())
    }

    pub fn active_names(&self) -> Vec<&str> {
        self.active().map(|c| c.name.as_str()).collect()
    }

    /// Problems the user should know about before inserting.
    pub fn warnings(&self) -> Vec<String> {
        let mut w = Vec::new();
        for c in &self.columns {
            if let Generator::ForeignKey(v) = &c.generator {
                if v.is_empty() {
                    if c.nullable {
                        w.push(format!("{}: no values of the referenced column are known; NULL will be inserted", c.name));
                    } else {
                        w.push(format!("{}: foreign key without known parent values; inserts will fail", c.name));
                    }
                }
            }
            if !c.nullable && matches!(c.generator, Generator::Null) {
                w.push(format!("{}: NOT NULL column set to NULL", c.name));
            }
        }
        w
    }
}

// ---------------------------------------------------------------------------
// Type classification
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
enum Class {
    Int { lo: i128, hi: i128 },
    Decimal { precision: u32, scale: u32 },
    Float,
    Bool,
    Bit(u32),
    Year,
    Date,
    DateTime { mysql_timestamp: bool },
    Time,
    Text { max: Option<usize> },
    Enum(Vec<String>),
    Set(Vec<String>),
    Json,
    Binary { max: Option<usize>, fixed: bool },
    Uuid,
    Other,
}

impl Class {
    fn max_len(&self) -> Option<usize> {
        match self {
            Class::Text { max } => *max,
            _ => None,
        }
    }
}

/// `(n)` or `(n, m)` after the type name.
fn type_args(column_type: &str) -> Vec<String> {
    let Some(open) = column_type.find('(') else { return Vec::new() };
    let Some(close) = column_type[open..].find(')') else { return Vec::new() };
    column_type[open + 1..open + close].split(',').map(|s| s.trim().to_string()).collect()
}

/// Members of `enum('a','b')` / `set('a','b')`, with `''` unescaped.
fn parse_members(column_type: &str) -> Vec<String> {
    let Some(open) = column_type.find('(') else { return Vec::new() };
    let body = &column_type[open + 1..];
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_q = false;
    let mut chars = body.chars().peekable();
    while let Some(c) = chars.next() {
        if in_q {
            if c == '\'' {
                if chars.peek() == Some(&'\'') {
                    cur.push('\'');
                    chars.next();
                } else {
                    in_q = false;
                    out.push(std::mem::take(&mut cur));
                }
            } else if c == '\\' {
                if let Some(n) = chars.next() {
                    cur.push(n);
                }
            } else {
                cur.push(c);
            }
        } else if c == '\'' {
            in_q = true;
        } else if c == ')' {
            break;
        }
    }
    out
}

fn classify(c: &ColumnInfo) -> Class {
    let ct = c.column_type.trim().to_ascii_lowercase();
    let mut dt = c.data_type.trim().to_ascii_lowercase();
    if dt.is_empty() {
        dt = ct.split(|ch: char| ch == '(' || ch.is_whitespace()).next().unwrap_or("").to_string();
    }
    let unsigned = ct.contains("unsigned");
    let args = type_args(&ct);
    let first_num = args.first().and_then(|a| a.parse::<i64>().ok());
    let len = first_num.filter(|n| *n > 0).map(|n| n as usize);
    let int = |bits: u32| {
        if unsigned {
            Class::Int { lo: 0, hi: (1i128 << bits) - 1 }
        } else {
            Class::Int { lo: -(1i128 << (bits - 1)), hi: (1i128 << (bits - 1)) - 1 }
        }
    };
    match dt.as_str() {
        "tinyint" if first_num == Some(1) => Class::Bool,
        "tinyint" => int(8),
        "smallint" | "int2" | "smallserial" => int(16),
        "mediumint" => int(24),
        "int" | "integer" | "int4" | "serial" => int(32),
        "bigint" | "int8" | "bigserial" => int(64),
        "decimal" | "numeric" | "dec" | "fixed" | "money" | "smallmoney" => {
            let p = args.first().and_then(|a| a.parse().ok()).unwrap_or(10);
            let s = args.get(1).and_then(|a| a.parse().ok()).unwrap_or(0);
            if dt.contains("money") {
                Class::Decimal { precision: 12, scale: 2 }
            } else {
                Class::Decimal { precision: p, scale: s }
            }
        }
        "float" | "double" | "real" | "double precision" | "float4" | "float8" => Class::Float,
        "bool" | "boolean" => Class::Bool,
        "bit" => {
            let n = first_num.unwrap_or(1).clamp(1, 63) as u32;
            if n == 1 {
                Class::Bool
            } else {
                Class::Bit(n)
            }
        }
        "year" => Class::Year,
        "date" => Class::Date,
        "datetime"
        | "datetime2"
        | "smalldatetime"
        | "datetimeoffset"
        | "timestamp without time zone"
        | "timestamp with time zone"
        | "timestamptz" => Class::DateTime { mysql_timestamp: false },
        "timestamp" => Class::DateTime { mysql_timestamp: true },
        "time" | "time without time zone" | "time with time zone" | "timetz" => Class::Time,
        "enum" => {
            let m = parse_members(&c.column_type);
            if m.is_empty() {
                Class::Other
            } else {
                Class::Enum(m)
            }
        }
        "set" => {
            let m = parse_members(&c.column_type);
            if m.is_empty() {
                Class::Other
            } else {
                Class::Set(m)
            }
        }
        "json" | "jsonb" => Class::Json,
        "uuid" | "uniqueidentifier" => Class::Uuid,
        "tinytext" => Class::Text { max: Some(255) },
        "text" | "mediumtext" | "longtext" | "ntext" | "clob" => Class::Text { max: None },
        "char" | "varchar" | "nchar" | "nvarchar" | "character" | "character varying" | "bpchar" | "varchar2" | "string" => {
            // `varchar(max)` and `-1` mean unbounded.
            Class::Text { max: len }
        }
        "binary" | "char byte" => Class::Binary { max: len, fixed: true },
        "varbinary" | "bytea" | "image" => Class::Binary { max: len, fixed: false },
        "tinyblob" | "blob" | "mediumblob" | "longblob" => Class::Binary { max: None, fixed: false },
        _ => Class::Other,
    }
}

fn is_auto_value(c: &ColumnInfo) -> bool {
    let extra = c.extra.to_ascii_lowercase();
    c.is_auto_increment()
        || c.is_generated()
        || extra.contains("identity")
        || extra.contains("auto_increment")
        || c.default.as_deref().map(|d| d.to_ascii_lowercase().starts_with("nextval(")).unwrap_or(false)
}

// ---------------------------------------------------------------------------
// Inference
// ---------------------------------------------------------------------------

fn has_any(name: &str, needles: &[&str]) -> bool {
    needles.iter().any(|n| name.contains(n))
}

fn infer_generator(c: &ColumnInfo, class: &Class, unique: bool, opts: &InferOptions) -> Generator {
    let name = c.name.to_ascii_lowercase();
    let dt_from = opts.date_from.and_hms_opt(0, 0, 0).unwrap();
    let dt_to = opts.date_to.and_hms_opt(23, 59, 59).unwrap();
    match class {
        Class::Int { lo, hi } => {
            if unique {
                return Generator::Sequence { start: 1, step: 1 };
            }
            let hi_i = (*hi).min(i64::MAX as i128) as i64;
            let lo_i = (*lo).max(i64::MIN as i128) as i64;
            let clamp = |a: i64, b: i64| (a.max(lo_i), b.min(hi_i));
            let (mn, mx) = if name == "age" || name.ends_with("_age") {
                clamp(18, 90)
            } else if has_any(&name, &["year"]) {
                clamp(1990, 2030)
            } else if has_any(&name, &["qty", "quantity", "count", "stock"]) {
                clamp(0, 100)
            } else if name.starts_with("is_") || name.starts_with("has_") || name.starts_with("can_") {
                clamp(0, 1)
            } else if has_any(&name, &["price", "amount", "total", "cost", "salary"]) {
                clamp(1, 10_000)
            } else {
                clamp(1, 100_000)
            };
            if mn > mx {
                Generator::RandomInt { min: lo_i, max: hi_i }
            } else {
                Generator::RandomInt { min: mn, max: mx }
            }
        }
        Class::Decimal { precision, scale } => {
            let int_digits = precision.saturating_sub(*scale).min(9);
            let cap = 10f64.powi(int_digits as i32) - 1.0;
            let max = cap.min(if has_any(&name, &["lat"]) { 90.0 } else { 10_000.0 });
            Generator::Decimal { min: 0.0, max: max.max(0.0), scale: (*scale).min(8) }
        }
        Class::Float => {
            if name.starts_with("lat") {
                Generator::Float { min: -90.0, max: 90.0 }
            } else if name.starts_with("lng") || name.starts_with("lon") {
                Generator::Float { min: -180.0, max: 180.0 }
            } else {
                Generator::Float { min: 0.0, max: 1000.0 }
            }
        }
        Class::Bool => Generator::Boolean,
        Class::Bit(n) => Generator::RandomInt { min: 0, max: ((1u64 << n) - 1).min(i64::MAX as u64) as i64 },
        Class::Year => Generator::Year,
        Class::Date => Generator::Date { from: opts.date_from, to: opts.date_to },
        Class::DateTime { mysql_timestamp } => {
            let _ = mysql_timestamp; // default range is inside the 1970-2038 window
            Generator::DateTime { from: dt_from, to: dt_to }
        }
        Class::Time => Generator::Time,
        Class::Enum(m) => Generator::EnumMember(m.clone()),
        Class::Set(m) => Generator::SetMembers(m.clone()),
        Class::Json => Generator::Json,
        Class::Uuid => Generator::Uuid,
        Class::Binary { max, .. } => Generator::Bytes { len: max.map(|m| m.min(16)).unwrap_or(16).max(1) as u32 },
        Class::Text { max } => infer_text(&name, *max),
        Class::Other => Generator::Words,
    }
}

fn infer_text(name: &str, max: Option<usize>) -> Generator {
    let short = max.map(|m| m < 8).unwrap_or(false);
    if max == Some(36) && has_any(name, &["uuid", "guid", "id"]) {
        return Generator::Uuid;
    }
    if has_any(name, &["uuid", "guid"]) {
        return Generator::Uuid;
    }
    if short {
        // Codes, flags, one-letter columns.
        let n = max.unwrap_or(1).max(1) as u32;
        return Generator::RandomString { min: n, max: n };
    }
    if name.contains("email") || name == "mail" {
        return Generator::Email;
    }
    if has_any(name, &["first_name", "firstname", "fname", "given_name", "forename"]) {
        return Generator::FirstName;
    }
    if has_any(name, &["last_name", "lastname", "lname", "surname", "family_name"]) {
        return Generator::LastName;
    }
    if has_any(name, &["username", "user_name", "login", "handle", "nickname"]) {
        return Generator::Username;
    }
    if name == "name"
        || has_any(
            name,
            &[
                "full_name",
                "fullname",
                "customer_name",
                "contact_name",
                "person",
                "employee_name",
                "author",
                "owner_name",
                "user_name_full",
            ],
        )
    {
        return Generator::FullName;
    }
    if has_any(name, &["phone", "mobile", "tel", "fax"]) && !name.contains("telegram") {
        return Generator::Phone;
    }
    if name == "ip" || has_any(name, &["ip_addr", "ipaddr", "ip_address", "remote_addr"]) {
        return Generator::Ip;
    }
    if has_any(name, &["city", "town"]) {
        return Generator::City;
    }
    if name.contains("country") {
        return Generator::Country;
    }
    if has_any(name, &["state", "province", "region"]) && !name.contains("statement") {
        return Generator::State;
    }
    if has_any(name, &["zip", "postal", "postcode"]) {
        return Generator::Zip;
    }
    if has_any(name, &["address", "street"]) {
        return Generator::Address;
    }
    if has_any(name, &["company", "organization", "organisation", "employer", "vendor", "supplier"]) {
        return Generator::Company;
    }
    if has_any(name, &["url", "website", "homepage", "link", "uri"]) {
        return Generator::Url;
    }
    if has_any(name, &["password", "passwd", "hash", "token", "secret", "salt", "checksum"]) {
        return Generator::HexString { len: max.map(|m| m.min(64)).unwrap_or(32) as u32 };
    }
    if has_any(name, &["description", "comment", "note", "bio", "body", "content", "message", "summary", "text", "details", "remark"]) {
        return Generator::Text { min_words: 8, max_words: 40 };
    }
    if has_any(name, &["status", "state"]) {
        return Generator::FromList(vec!["active".into(), "pending".into(), "inactive".into()]);
    }
    if name.contains("title") || name.ends_with("_name") || name.contains("label") || name.contains("category") || name.contains("product")
    {
        return Generator::Words;
    }
    if max.is_none() {
        Generator::Text { min_words: 5, max_words: 30 }
    } else {
        Generator::Words
    }
}

// ---------------------------------------------------------------------------
// Word lists
// ---------------------------------------------------------------------------

const FIRST_NAMES: &[&str] = &[
    "James",
    "Mary",
    "John",
    "Patricia",
    "Robert",
    "Jennifer",
    "Michael",
    "Linda",
    "William",
    "Elizabeth",
    "David",
    "Barbara",
    "Richard",
    "Susan",
    "Joseph",
    "Jessica",
    "Thomas",
    "Sarah",
    "Charles",
    "Karen",
    "Daniel",
    "Nancy",
    "Matthew",
    "Lisa",
    "Anthony",
    "Betty",
    "Mark",
    "Sandra",
    "Paul",
    "Ashley",
    "Steven",
    "Emily",
    "Andrew",
    "Priya",
    "Arjun",
    "Wei",
    "Mei",
    "Hiroshi",
    "Yuki",
    "Carlos",
    "Sofia",
    "Ahmed",
    "Fatima",
    "Olga",
    "Ivan",
    "Lars",
    "Ingrid",
    "Chloe",
    "Lucas",
];
const LAST_NAMES: &[&str] = &[
    "Smith",
    "Johnson",
    "Williams",
    "Brown",
    "Jones",
    "Garcia",
    "Miller",
    "Davis",
    "Rodriguez",
    "Martinez",
    "Hernandez",
    "Lopez",
    "Gonzalez",
    "Wilson",
    "Anderson",
    "Thomas",
    "Taylor",
    "Moore",
    "Jackson",
    "Martin",
    "Lee",
    "Perez",
    "Thompson",
    "White",
    "Harris",
    "Sanchez",
    "Clark",
    "Ramirez",
    "Lewis",
    "Robinson",
    "Walker",
    "Young",
    "Allen",
    "King",
    "Wright",
    "Scott",
    "Torres",
    "Nguyen",
    "Hill",
    "Kumar",
    "Singh",
    "Chen",
    "Tanaka",
    "Silva",
    "Novak",
    "Kowalski",
    "Muller",
    "Rossi",
    "Dubois",
    "Ivanov",
];
const CITIES: &[&str] = &[
    "New York",
    "London",
    "Paris",
    "Berlin",
    "Madrid",
    "Rome",
    "Tokyo",
    "Seoul",
    "Mumbai",
    "Chennai",
    "Delhi",
    "Singapore",
    "Sydney",
    "Toronto",
    "Chicago",
    "Boston",
    "Seattle",
    "Austin",
    "Denver",
    "Dublin",
    "Lisbon",
    "Vienna",
    "Prague",
    "Warsaw",
    "Oslo",
    "Helsinki",
    "Cairo",
    "Nairobi",
    "Lagos",
    "Lima",
    "Bogota",
    "Santiago",
    "Dubai",
    "Bangkok",
    "Jakarta",
    "Manila",
];
const COUNTRIES: &[&str] = &[
    "United States",
    "United Kingdom",
    "France",
    "Germany",
    "Spain",
    "Italy",
    "Japan",
    "South Korea",
    "India",
    "Singapore",
    "Australia",
    "Canada",
    "Ireland",
    "Portugal",
    "Austria",
    "Czechia",
    "Poland",
    "Norway",
    "Finland",
    "Egypt",
    "Kenya",
    "Nigeria",
    "Peru",
    "Colombia",
    "Chile",
    "United Arab Emirates",
    "Thailand",
    "Indonesia",
    "Philippines",
    "Brazil",
    "Mexico",
    "Netherlands",
    "Sweden",
    "Switzerland",
];
const STATES: &[&str] = &[
    "California",
    "Texas",
    "New York",
    "Florida",
    "Illinois",
    "Ohio",
    "Washington",
    "Oregon",
    "Colorado",
    "Georgia",
    "Ontario",
    "Bavaria",
    "Tamil Nadu",
    "Maharashtra",
    "Karnataka",
    "Queensland",
    "Victoria",
    "Andalusia",
    "Lombardy",
    "Normandy",
];
const STREETS: &[&str] = &[
    "Main St",
    "High St",
    "Park Ave",
    "Oak St",
    "Maple Ave",
    "Cedar Rd",
    "Elm St",
    "Washington Blvd",
    "Lake View Dr",
    "Hillside Rd",
    "Station Rd",
    "Church Ln",
    "Mill Rd",
    "River St",
    "Sunset Blvd",
];
const COMPANIES: &[&str] = &[
    "Acme",
    "Globex",
    "Initech",
    "Umbrella",
    "Hooli",
    "Stark",
    "Wayne",
    "Wonka",
    "Cyberdyne",
    "Soylent",
    "Vandelay",
    "Pied Piper",
    "Aperture",
    "Tyrell",
    "Massive Dynamic",
    "Gringotts",
    "Dunder",
    "Prestige",
    "Oscorp",
    "Nakatomi",
];
const COMPANY_SUFFIX: &[&str] = &["Inc", "LLC", "Ltd", "Corp", "GmbH", "Group", "Labs", "Partners"];
const DOMAINS: &[&str] = &["example.com", "example.org", "example.net", "test.example", "mail.example"];
const TLDS: &[&str] = &["com", "org", "net", "io", "dev"];
const LOREM: &[&str] = &[
    "lorem",
    "ipsum",
    "dolor",
    "sit",
    "amet",
    "consectetur",
    "adipiscing",
    "elit",
    "sed",
    "do",
    "eiusmod",
    "tempor",
    "incididunt",
    "ut",
    "labore",
    "et",
    "dolore",
    "magna",
    "aliqua",
    "enim",
    "ad",
    "minim",
    "veniam",
    "quis",
    "nostrud",
    "exercitation",
    "ullamco",
    "laboris",
    "nisi",
    "aliquip",
    "ex",
    "ea",
    "commodo",
    "consequat",
    "duis",
    "aute",
    "irure",
    "in",
    "reprehenderit",
    "voluptate",
    "velit",
    "esse",
    "cillum",
    "fugiat",
    "nulla",
    "pariatur",
    "excepteur",
    "sint",
    "occaecat",
    "cupidatat",
    "non",
    "proident",
    "sunt",
    "culpa",
    "qui",
    "officia",
    "deserunt",
    "mollit",
    "anim",
    "id",
    "est",
    "laborum",
];

fn pick<'a, R: Rng>(rng: &mut R, list: &[&'a str]) -> &'a str {
    list[rng.gen_range(0..list.len())]
}

// ---------------------------------------------------------------------------
// Generation
// ---------------------------------------------------------------------------

struct Ctx {
    index: u64,
    max_len: Option<usize>,
    unique: bool,
    nullable: bool,
}

fn row_rng(seed: u64, index: u64) -> StdRng {
    // splitmix64-style mixing so neighbouring rows get unrelated streams.
    let mut z = seed.wrapping_add(index.wrapping_add(1).wrapping_mul(0x9E37_79B9_7F4A_7C15));
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^= z >> 31;
    StdRng::seed_from_u64(z)
}

fn truncate_chars(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

/// Make a text value fit `ctx` (length limit, uniqueness suffix).
fn fit(s: String, ctx: &Ctx, suffix_ok: bool) -> String {
    if ctx.unique && suffix_ok {
        let suffix = (ctx.index + 1).to_string();
        let (local, domain) = match s.split_once('@') {
            Some((l, d)) => (l.to_string(), format!("@{d}")),
            None => (s, String::new()),
        };
        let budget = ctx.max_len.map(|m| m.saturating_sub(suffix.chars().count() + domain.chars().count()));
        let local = match budget {
            Some(b) => truncate_chars(&local, b),
            None => local,
        };
        let joined = format!("{local}{suffix}{domain}");
        return match ctx.max_len {
            Some(m) => truncate_chars(&joined, m),
            None => joined,
        };
    }
    match ctx.max_len {
        Some(m) if s.chars().count() > m => truncate_chars(&s, m),
        _ => s,
    }
}

fn words<R: Rng>(rng: &mut R, n: usize) -> String {
    (0..n).map(|_| pick(rng, LOREM)).collect::<Vec<_>>().join(" ")
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

fn eval(g: &Generator, rng: &mut StdRng, ctx: &Ctx) -> Cell {
    match g {
        Generator::Skip | Generator::Null => Cell::Null,
        Generator::Constant(s) => Cell::Text(fit(s.clone(), ctx, false)),
        Generator::NullRatio { ratio, inner } => {
            // Always draw so the stream of later columns does not depend on nullability.
            let roll: f64 = rng.gen();
            if ctx.nullable && roll < *ratio {
                Cell::Null
            } else {
                eval(inner, rng, ctx)
            }
        }
        Generator::Sequence { start, step } => Cell::Int(start.wrapping_add(step.wrapping_mul(ctx.index as i64))),
        Generator::RandomInt { min, max } => {
            let (a, b) = if min <= max { (*min, *max) } else { (*max, *min) };
            Cell::Int(rng.gen_range(a..=b))
        }
        Generator::Decimal { min, max, scale } => {
            let (a, b) = if min <= max { (*min, *max) } else { (*max, *min) };
            let v = if a == b { a } else { rng.gen_range(a..=b) };
            Cell::Text(format!("{:.*}", *scale as usize, v))
        }
        Generator::Float { min, max } => {
            let (a, b) = if min <= max { (*min, *max) } else { (*max, *min) };
            let v = if a == b { a } else { rng.gen_range(a..=b) };
            Cell::Double((v * 1000.0).round() / 1000.0)
        }
        Generator::Boolean => Cell::Int(rng.gen_range(0..=1)),
        Generator::FromList(list) => {
            if list.is_empty() {
                Cell::Null
            } else {
                Cell::Text(fit(list[rng.gen_range(0..list.len())].clone(), ctx, false))
            }
        }
        Generator::Pattern(p) => Cell::Text(fit(render_pattern(p, rng), ctx, false)),
        Generator::ForeignKey(values) => {
            if values.is_empty() {
                Cell::Null
            } else {
                values[rng.gen_range(0..values.len())].clone()
            }
        }
        Generator::Email => {
            let f = pick(rng, FIRST_NAMES).to_lowercase();
            let l = pick(rng, LAST_NAMES).to_lowercase();
            let sep = ["", ".", "_"][rng.gen_range(0..3)];
            Cell::Text(fit(format!("{f}{sep}{l}@{}", pick(rng, DOMAINS)), ctx, true))
        }
        Generator::Username => {
            let f = pick(rng, FIRST_NAMES).to_lowercase();
            let n: u32 = rng.gen_range(1..1000);
            Cell::Text(fit(format!("{f}{n}"), ctx, true))
        }
        Generator::FirstName => Cell::Text(fit(pick(rng, FIRST_NAMES).to_string(), ctx, false)),
        Generator::LastName => Cell::Text(fit(pick(rng, LAST_NAMES).to_string(), ctx, false)),
        Generator::FullName => Cell::Text(fit(format!("{} {}", pick(rng, FIRST_NAMES), pick(rng, LAST_NAMES)), ctx, ctx.unique)),
        Generator::Phone => {
            let s = format!("+1-{:03}-{:03}-{:04}", rng.gen_range(200..999), rng.gen_range(200..999), rng.gen_range(0..10000));
            Cell::Text(fit(s, ctx, false))
        }
        Generator::City => Cell::Text(fit(pick(rng, CITIES).to_string(), ctx, false)),
        Generator::Country => Cell::Text(fit(pick(rng, COUNTRIES).to_string(), ctx, false)),
        Generator::State => Cell::Text(fit(pick(rng, STATES).to_string(), ctx, false)),
        Generator::Zip => Cell::Text(fit(format!("{:05}", rng.gen_range(1000..99999)), ctx, false)),
        Generator::Address => Cell::Text(fit(format!("{} {}", rng.gen_range(1..9999), pick(rng, STREETS)), ctx, ctx.unique)),
        Generator::Company => Cell::Text(fit(format!("{} {}", pick(rng, COMPANIES), pick(rng, COMPANY_SUFFIX)), ctx, ctx.unique)),
        Generator::Url => {
            let host = pick(rng, COMPANIES).to_lowercase().replace(' ', "");
            let path = words(rng, 1);
            Cell::Text(fit(format!("https://www.{host}.{}/{path}", pick(rng, TLDS)), ctx, ctx.unique))
        }
        Generator::Uuid => {
            let mut b = [0u8; 16];
            rng.fill(&mut b);
            b[6] = (b[6] & 0x0f) | 0x40;
            b[8] = (b[8] & 0x3f) | 0x80;
            let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
            Cell::Text(format!("{}-{}-{}-{}-{}", &h[0..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32]))
        }
        Generator::Ip => {
            Cell::Text(format!("{}.{}.{}.{}", rng.gen_range(1..224), rng.gen_range(0..256), rng.gen_range(0..256), rng.gen_range(1..255)))
        }
        Generator::Words => {
            let n = rng.gen_range(1..=3);
            Cell::Text(fit(capitalize(&words(rng, n)), ctx, true))
        }
        Generator::Text { min_words, max_words } => {
            let (a, b) = ((*min_words).min(*max_words).max(1), (*min_words).max(*max_words).max(1));
            let n = rng.gen_range(a..=b) as usize;
            let mut sentence = capitalize(&words(rng, n));
            sentence.push('.');
            Cell::Text(fit(sentence, ctx, ctx.unique))
        }
        Generator::RandomString { min, max } => {
            let (a, b) = ((*min).min(*max), (*min).max(*max));
            let n = rng.gen_range(a..=b) as usize;
            const CS: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
            let s: String = (0..n).map(|_| CS[rng.gen_range(0..CS.len())] as char).collect();
            Cell::Text(fit(s, ctx, ctx.unique && n > 4))
        }
        Generator::HexString { len } => {
            let s: String = (0..*len).map(|_| char::from_digit(rng.gen_range(0..16), 16).unwrap()).collect();
            Cell::Text(fit(s, ctx, false))
        }
        Generator::Date { from, to } => {
            let (a, b) = if from <= to { (*from, *to) } else { (*to, *from) };
            let days = (b - a).num_days();
            let d = a + Duration::days(rng.gen_range(0..=days));
            Cell::Text(d.format("%Y-%m-%d").to_string())
        }
        Generator::DateTime { from, to } => {
            let (a, b) = if from <= to { (*from, *to) } else { (*to, *from) };
            let secs = (b - a).num_seconds();
            let d = a + Duration::seconds(rng.gen_range(0..=secs));
            Cell::Text(d.format("%Y-%m-%d %H:%M:%S").to_string())
        }
        Generator::Time => Cell::Text(format!("{:02}:{:02}:{:02}", rng.gen_range(0..24), rng.gen_range(0..60), rng.gen_range(0..60))),
        Generator::Year => Cell::Int(rng.gen_range(1990..=2030)),
        Generator::Json => {
            let s = format!(
                "{{\"id\": {}, \"name\": \"{}\", \"active\": {}, \"tags\": [\"{}\", \"{}\"]}}",
                rng.gen_range(1..10000),
                pick(rng, FIRST_NAMES),
                rng.gen_bool(0.5),
                pick(rng, LOREM),
                pick(rng, LOREM)
            );
            Cell::Text(s)
        }
        Generator::EnumMember(m) => {
            if m.is_empty() {
                Cell::Null
            } else {
                Cell::Text(m[rng.gen_range(0..m.len())].clone())
            }
        }
        Generator::SetMembers(m) => {
            if m.is_empty() {
                return Cell::Null;
            }
            let mut chosen: Vec<&str> = m.iter().filter(|_| rng.gen_bool(0.4)).map(|s| s.as_str()).collect();
            if chosen.is_empty() {
                chosen.push(&m[rng.gen_range(0..m.len())]);
            }
            Cell::Text(chosen.join(","))
        }
        Generator::Bytes { len } => {
            let mut v = vec![0u8; *len as usize];
            rng.fill(&mut v[..]);
            Cell::Bytes(v)
        }
    }
}

/// Expand a `###-AAA` style pattern.
pub fn render_pattern<R: Rng>(pattern: &str, rng: &mut R) -> String {
    let mut out = String::with_capacity(pattern.len());
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        match c {
            '#' => out.push(char::from_digit(rng.gen_range(0..10), 10).unwrap()),
            'A' => out.push((b'A' + rng.gen_range(0..26)) as char),
            'a' => out.push((b'a' + rng.gen_range(0..26)) as char),
            '*' => {
                let n = rng.gen_range(0..36);
                out.push(if n < 10 { (b'0' + n) as char } else { (b'a' + n - 10) as char });
            }
            '\\' => {
                if let Some(n) = chars.next() {
                    out.push(n);
                }
            }
            other => out.push(other),
        }
    }
    out
}

/// Generate `count` rows starting at row 0.
pub fn generate_rows(plan: &Plan, count: usize) -> Vec<Vec<Cell>> {
    generate_rows_from(plan, 0, count)
}

/// Generate `count` rows starting at row index `start` (for batching:
/// `generate_rows_from(p, 1000, 1000)` equals rows 1000..2000 of
/// `generate_rows(p, 2000)`).
pub fn generate_rows_from(plan: &Plan, start: usize, count: usize) -> Vec<Vec<Cell>> {
    let active: Vec<&ColumnPlan> = plan.active().collect();
    (0..count)
        .map(|i| {
            let index = (start + i) as u64;
            let mut rng = row_rng(plan.seed, index);
            active
                .iter()
                .map(|c| {
                    let ctx = Ctx { index, max_len: c.max_len, unique: c.unique, nullable: c.nullable };
                    eval(&c.generator, &mut rng, &ctx)
                })
                .collect()
        })
        .collect()
}

/// Rows as [`RowChange::Insert`] values for the grid's change pipeline.
pub fn insert_changes(plan: &Plan, rows: &[Vec<Cell>]) -> Vec<RowChange> {
    let names = plan.active_names();
    rows.iter().map(|r| RowChange::Insert { values: names.iter().map(|n| n.to_string()).zip(r.iter().cloned()).collect() }).collect()
}

fn max_params(d: Dialect) -> usize {
    match d {
        Dialect::MySql => 65_000,
        Dialect::Postgres => 65_000,
        Dialect::SqlServer => 2_000,
        Dialect::Sqlite => 900,
        Dialect::Oracle => 30_000,
    }
}

fn max_rows_per_statement(d: Dialect) -> usize {
    match d {
        Dialect::SqlServer => 1000,
        _ => usize::MAX,
    }
}

fn placeholder(d: Dialect, n: usize) -> String {
    match d {
        Dialect::MySql | Dialect::Sqlite => "?".into(),
        Dialect::Postgres => format!("${n}"),
        Dialect::SqlServer => format!("@P{n}"),
        Dialect::Oracle => format!(":{n}"),
    }
}

/// Multi-row `INSERT` statements with bound parameters (`?`, `$n`, `@Pn`
/// depending on the dialect). `batch` is the number of rows per statement;
/// it is reduced when the engine's parameter limit would be exceeded.
/// `rows` must hold one value per *active* column (as returned by
/// [`generate_rows`]). `db` may be empty for an unqualified table name.
pub fn insert_statements(
    dialect: Dialect,
    db: &str,
    table: &str,
    plan: &Plan,
    rows: &[Vec<Cell>],
    batch: usize,
) -> Vec<(String, Vec<Cell>)> {
    let names = plan.active_names();
    if names.is_empty() || rows.is_empty() {
        return Vec::new();
    }
    let per_row = names.len();
    let batch = batch.max(1).min(max_params(dialect) / per_row).min(max_rows_per_statement(dialect)).max(1);
    let target = if db.is_empty() { dialect.quote_ident(table) } else { dialect.qualified(db, table) };
    let cols = names.iter().map(|n| dialect.quote_ident(n)).collect::<Vec<_>>().join(", ");
    rows.chunks(batch)
        .map(|chunk| {
            let mut n = 0;
            let tuples: Vec<String> = chunk
                .iter()
                .map(|_| {
                    let ph: Vec<String> = (0..per_row)
                        .map(|_| {
                            n += 1;
                            placeholder(dialect, n)
                        })
                        .collect();
                    format!("({})", ph.join(", "))
                })
                .collect();
            let params: Vec<Cell> = chunk.iter().flat_map(|r| r.iter().cloned()).collect();
            // Oracle takes one row per VALUES; `UNION ALL` works on every version.
            let sql = if dialect == Dialect::Oracle {
                let rows: Vec<String> = tuples.iter().map(|t| format!("SELECT {} FROM dual", &t[1..t.len() - 1])).collect();
                format!("INSERT INTO {target} ({cols}) {}", rows.join(" UNION ALL "))
            } else {
                format!("INSERT INTO {target} ({cols}) VALUES {}", tuples.join(", "))
            };
            (sql, params)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn col(name: &str, column_type: &str, nullable: bool) -> ColumnInfo {
        let data_type = column_type.split(['(', ' ']).next().unwrap_or("").to_string();
        ColumnInfo { name: name.into(), column_type: column_type.into(), data_type, nullable, ..Default::default() }
    }

    fn infer(cols: &[ColumnInfo]) -> Plan {
        Plan::infer(cols, &[], &BTreeMap::new(), &InferOptions::default())
    }

    fn text(c: &Cell) -> &str {
        match c {
            Cell::Text(s) => s,
            other => panic!("expected text, got {other:?}"),
        }
    }

    #[test]
    fn name_based_inference() {
        let cols = vec![
            col("email", "varchar(255)", false),
            col("first_name", "varchar(50)", false),
            col("last_name", "varchar(50)", false),
            col("phone", "varchar(30)", false),
            col("city", "varchar(80)", false),
            col("country", "varchar(80)", false),
            col("website", "varchar(200)", false),
            col("uuid", "char(36)", false),
            col("ip_address", "varchar(45)", false),
            col("bio", "text", false),
            col("created_at", "datetime", false),
            col("birthday", "date", false),
            col("is_active", "tinyint(1)", false),
            col("settings", "json", false),
        ];
        let p = infer(&cols);
        let g = |n: &str| p.get(n).unwrap().generator.clone();
        assert_eq!(g("email"), Generator::Email);
        assert_eq!(g("first_name"), Generator::FirstName);
        assert_eq!(g("last_name"), Generator::LastName);
        assert_eq!(g("phone"), Generator::Phone);
        assert_eq!(g("city"), Generator::City);
        assert_eq!(g("country"), Generator::Country);
        assert_eq!(g("website"), Generator::Url);
        assert_eq!(g("uuid"), Generator::Uuid);
        assert_eq!(g("ip_address"), Generator::Ip);
        assert!(matches!(g("bio"), Generator::Text { .. }));
        assert!(matches!(g("created_at"), Generator::DateTime { .. }));
        assert!(matches!(g("birthday"), Generator::Date { .. }));
        assert_eq!(g("is_active"), Generator::Boolean);
        assert_eq!(g("settings"), Generator::Json);
    }

    #[test]
    fn skips_auto_increment_and_generated() {
        let mut id = col("id", "int", false);
        id.extra = "auto_increment".into();
        id.key = "PRI".into();
        let mut gen = col("total", "int", false);
        gen.extra = "VIRTUAL GENERATED".into();
        gen.generation_expression = "a+b".into();
        let mut pg = col("seq", "integer", false);
        pg.default = Some("nextval('s'::regclass)".into());
        let mut ident = col("ident", "int", false);
        ident.extra = "identity".into();
        let p = infer(&[id, gen, pg, ident, col("name", "varchar(20)", false)]);
        assert_eq!(p.active_names(), vec!["name"]);
        let rows = generate_rows(&p, 3);
        assert!(rows.iter().all(|r| r.len() == 1));
    }

    #[test]
    fn respects_varchar_length_for_every_generator() {
        let mut cols = Vec::new();
        for (n, len) in [
            ("email", 12),
            ("first_name", 4),
            ("bio", 20),
            ("name", 9),
            ("url", 15),
            ("title", 6),
            ("phone", 8),
            ("city", 5),
            ("code", 3),
            ("x", 1),
        ] {
            cols.push(col(n, &format!("varchar({len})"), false));
        }
        let p = infer(&cols);
        let rows = generate_rows(&p, 300);
        for r in &rows {
            for (c, v) in p.active().zip(r) {
                let len = c.max_len.unwrap();
                assert!(text(v).chars().count() <= len, "{} = {:?} exceeds {len}", c.name, v);
            }
        }
    }

    #[test]
    fn unique_text_is_distinct_even_when_short() {
        let mut email = col("email", "varchar(40)", false);
        email.key = "UNI".into();
        let mut user = col("username", "varchar(16)", false);
        user.key = "UNI".into();
        let p = infer(&[email, user]);
        let rows = generate_rows(&p, 500);
        for ci in 0..2 {
            let set: HashSet<&str> = rows.iter().map(|r| text(&r[ci])).collect();
            assert_eq!(set.len(), 500, "column {ci} not unique");
        }
        for r in &rows {
            assert!(text(&r[0]).contains('@') && text(&r[0]).chars().count() <= 40);
        }
    }

    #[test]
    fn unique_int_gets_sequence() {
        let mut id = col("id", "int", false);
        id.key = "PRI".into();
        let p = infer(&[id]);
        let rows = generate_rows(&p, 4);
        let v: Vec<_> = rows.iter().map(|r| r[0].clone()).collect();
        assert_eq!(v, vec![Cell::Int(1), Cell::Int(2), Cell::Int(3), Cell::Int(4)]);
    }

    #[test]
    fn enum_and_set_members() {
        let p = infer(&[col("status_e", "enum('new','it''s ok','done')", false), col("flags", "set('a','b','c')", false)]);
        let members: HashSet<&str> = ["new", "it's ok", "done"].into_iter().collect();
        let rows = generate_rows(&p, 200);
        let mut seen = HashSet::new();
        for r in &rows {
            let e = text(&r[0]);
            assert!(members.contains(e), "{e}");
            seen.insert(e.to_string());
            let parts: Vec<&str> = text(&r[1]).split(',').collect();
            assert!(!parts.is_empty() && parts.iter().all(|x| ["a", "b", "c"].contains(x)));
        }
        assert_eq!(seen.len(), 3);
        assert_eq!(parse_members("enum('a','b')"), vec!["a", "b"]);
        assert_eq!(parse_members("enum('')"), vec![""]);
    }

    #[test]
    fn nullability() {
        let mut p = infer(&[col("a", "int", false), col("b", "int", true)]);
        // default: NOT NULL never null
        assert!(generate_rows(&p, 500).iter().all(|r| !r[0].is_null()));
        // forced 50% on both: only the nullable column becomes null
        p.set("a", Generator::NullRatio { ratio: 0.5, inner: Box::new(Generator::RandomInt { min: 1, max: 5 }) });
        p.set("b", Generator::NullRatio { ratio: 0.5, inner: Box::new(Generator::RandomInt { min: 1, max: 5 }) });
        let rows = generate_rows(&p, 1000);
        assert!(rows.iter().all(|r| !r[0].is_null()));
        let nulls = rows.iter().filter(|r| r[1].is_null()).count();
        assert!((350..650).contains(&nulls), "got {nulls}");
        // inferred nullable columns get ~5% nulls
        let p = infer(&[col("x", "varchar(10)", true)]);
        let nulls = generate_rows(&p, 2000).iter().filter(|r| r[0].is_null()).count();
        assert!((40..200).contains(&nulls), "got {nulls}");
    }

    #[test]
    fn deterministic_with_seed() {
        let cols = vec![col("email", "varchar(100)", true), col("n", "int", false), col("d", "date", false), col("s", "text", false)];
        let a = generate_rows(&infer(&cols), 100);
        let b = generate_rows(&infer(&cols), 100);
        assert_eq!(a, b);
        let mut p2 = infer(&cols);
        p2.seed = 7;
        assert_ne!(a, generate_rows(&p2, 100));
        // batches reproduce the same rows
        let p = infer(&cols);
        let tail = generate_rows_from(&p, 60, 40);
        assert_eq!(tail, a[60..].to_vec());
    }

    #[test]
    fn int_and_decimal_ranges() {
        let p = infer(&[
            col("t", "tinyint", false),
            col("u", "tinyint unsigned", false),
            col("s", "smallint", false),
            col("age", "int", false),
            col("price", "decimal(5,2)", false),
            col("tiny_dec", "decimal(3,3)", false),
        ]);
        let rows = generate_rows(&p, 500);
        for r in &rows {
            let Cell::Int(t) = r[0] else { panic!() };
            assert!((-128..=127).contains(&t));
            let Cell::Int(u) = r[1] else { panic!() };
            assert!((0..=255).contains(&u));
            let Cell::Int(a) = r[3] else { panic!() };
            assert!((18..=90).contains(&a));
            let price: f64 = text(&r[4]).parse().unwrap();
            assert!((0.0..1000.0).contains(&price), "{price}");
            assert_eq!(text(&r[4]).split('.').nth(1).unwrap().len(), 2);
            let tiny: f64 = text(&r[5]).parse().unwrap();
            assert!(tiny < 1.0, "{tiny}");
        }
    }

    #[test]
    fn dates_inside_range_and_valid() {
        let opts = InferOptions {
            date_from: NaiveDate::from_ymd_opt(2020, 2, 28).unwrap(),
            date_to: NaiveDate::from_ymd_opt(2020, 3, 2).unwrap(),
            ..Default::default()
        };
        let p = Plan::infer(
            &[col("d", "date", false), col("ts", "datetime", false), col("t", "timestamp", false)],
            &[],
            &BTreeMap::new(),
            &opts,
        );
        for r in generate_rows(&p, 300) {
            let d = NaiveDate::parse_from_str(text(&r[0]), "%Y-%m-%d").unwrap();
            assert!(d >= opts.date_from && d <= opts.date_to);
            let ts = NaiveDateTime::parse_from_str(text(&r[1]), "%Y-%m-%d %H:%M:%S").unwrap();
            assert!(ts.date() >= opts.date_from && ts.date() <= opts.date_to);
            NaiveDateTime::parse_from_str(text(&r[2]), "%Y-%m-%d %H:%M:%S").unwrap();
        }
    }

    #[test]
    fn overrides() {
        let mut p = infer(&[
            col("a", "varchar(30)", false),
            col("b", "int", false),
            col("c", "varchar(30)", false),
            col("d", "varchar(30)", false),
            col("e", "int", false),
        ]);
        assert!(p.set("A", Generator::Constant("x".into())));
        assert!(p.set("b", Generator::Sequence { start: 100, step: 5 }));
        assert!(p.set("c", Generator::Pattern("###-AAA-a*".into())));
        assert!(p.set("d", Generator::FromList(vec!["red".into(), "green".into()])));
        assert!(p.set("e", Generator::RandomInt { min: 7, max: 9 }));
        assert!(!p.set("zzz", Generator::Null));
        let rows = generate_rows(&p, 50);
        assert_eq!(rows[0][0], Cell::Text("x".into()));
        assert_eq!(rows[3][1], Cell::Int(115));
        for r in &rows {
            let c = text(&r[2]).as_bytes().to_vec();
            assert_eq!(c.len(), 10, "{:?}", r[2]);
            assert!(c[0..3].iter().all(u8::is_ascii_digit) && c[3] == b'-' && c[4..7].iter().all(u8::is_ascii_uppercase) && c[7] == b'-');
            assert!(["red", "green"].contains(&text(&r[3])));
            let Cell::Int(e) = r[4] else { panic!() };
            assert!((7..=9).contains(&e));
        }
        let mut rng = StdRng::seed_from_u64(1);
        assert_eq!(render_pattern("\\#\\A-#", &mut rng).chars().take(3).collect::<String>(), "#A-");
    }

    #[test]
    fn foreign_keys() {
        let cols = vec![col("user_id", "int", false), col("note", "varchar(20)", true)];
        let fks = vec![ForeignKeyInfo {
            name: "fk".into(),
            table: "t".into(),
            columns: vec!["user_id".into()],
            ref_schema: "d".into(),
            ref_table: "users".into(),
            ref_columns: vec!["id".into()],
            on_update: String::new(),
            on_delete: String::new(),
        }];
        let mut vals = BTreeMap::new();
        vals.insert("user_id".to_string(), vec![Cell::Int(10), Cell::Int(20), Cell::Int(30)]);
        let p = Plan::infer(&cols, &fks, &vals, &InferOptions::default());
        assert!(p.warnings().is_empty());
        for r in generate_rows(&p, 100) {
            assert!([Cell::Int(10), Cell::Int(20), Cell::Int(30)].contains(&r[0]));
        }
        let p = Plan::infer(&cols, &fks, &BTreeMap::new(), &InferOptions::default());
        assert_eq!(p.warnings().len(), 1);
        assert!(p.warnings()[0].contains("user_id"));
    }

    #[test]
    fn binary_and_misc_types() {
        let p = infer(&[
            col("b", "binary(4)", false),
            col("v", "varbinary(100)", false),
            col("bl", "blob", false),
            col("y", "year", false),
            col("bt", "bit(8)", false),
            col("z", "geometry", false),
        ]);
        for r in generate_rows(&p, 20) {
            assert!(matches!(&r[0], Cell::Bytes(b) if b.len() == 4));
            assert!(matches!(&r[1], Cell::Bytes(b) if b.len() == 16));
            assert!(matches!(&r[2], Cell::Bytes(_)));
            let Cell::Int(y) = r[3] else { panic!() };
            assert!((1901..=2155).contains(&y));
            let Cell::Int(b) = r[4] else { panic!() };
            assert!((0..=255).contains(&b));
        }
    }

    #[test]
    fn insert_statement_shapes() {
        let p = infer(&[col("a", "int", false), col("b", "varchar(10)", false)]);
        let rows = generate_rows(&p, 5);
        let s = insert_statements(Dialect::MySql, "db", "t", &p, &rows, 2);
        assert_eq!(s.len(), 3);
        assert_eq!(s[0].0, "INSERT INTO `db`.`t` (`a`, `b`) VALUES (?, ?), (?, ?)");
        assert_eq!(s[0].1.len(), 4);
        assert_eq!(s[2].1.len(), 2);
        let s = insert_statements(Dialect::Postgres, "public", "t", &p, &rows, 10);
        assert_eq!(s.len(), 1);
        assert!(s[0].0.starts_with("INSERT INTO \"public\".\"t\" (\"a\", \"b\") VALUES ($1, $2), ($3, $4)"));
        assert!(s[0].0.ends_with("($9, $10)"));
        let s = insert_statements(Dialect::SqlServer, "d", "dbo.t", &p, &rows, 3);
        assert!(s[0].0.starts_with("INSERT INTO [d].[dbo].[t] ([a], [b]) VALUES (@P1, @P2)"));
        let s = insert_statements(Dialect::Sqlite, "", "t", &p, &rows, 100);
        assert!(s[0].0.starts_with("INSERT INTO \"t\" (\"a\", \"b\") VALUES (?, ?)"));
        assert!(insert_statements(Dialect::MySql, "d", "t", &p, &[], 10).is_empty());
    }

    #[test]
    fn insert_batches_respect_param_limits() {
        let cols: Vec<_> = (0..20).map(|i| col(&format!("c{i}"), "int", false)).collect();
        let p = infer(&cols);
        let rows = generate_rows(&p, 500);
        let s = insert_statements(Dialect::SqlServer, "d", "t", &p, &rows, 10_000);
        assert!(s.iter().all(|(_, params)| params.len() <= 2000));
        assert_eq!(s.iter().map(|(_, p)| p.len()).sum::<usize>(), 500 * 20);
        let s = insert_statements(Dialect::Sqlite, "main", "t", &p, &rows, 10_000);
        assert!(s.iter().all(|(_, params)| params.len() <= 999));
    }

    #[test]
    fn row_changes() {
        let p = infer(&[col("a", "int", false), col("b", "varchar(10)", false)]);
        let rows = generate_rows(&p, 2);
        let ch = insert_changes(&p, &rows);
        assert_eq!(ch.len(), 2);
        match &ch[0] {
            RowChange::Insert { values } => {
                assert_eq!(values[0].0, "a");
                assert_eq!(values[1].0, "b");
                assert_eq!(values[0].1, rows[0][0]);
            }
            _ => panic!(),
        }
    }

    #[test]
    fn plan_serializes() {
        let p = infer(&[col("a", "int", true), col("d", "date", false)]);
        let json = serde_json::to_string(&p).unwrap();
        let back: Plan = serde_json::from_str(&json).unwrap();
        assert_eq!(p, back);
    }
}
