//! Texts of `sqlvanta-core` that the interface shows, listed so that they can
//! be translated (the interface looks them up with [`tr_or`](crate::i18n::tr_or)).

use crate::i18n::mark;

#[rustfmt::skip]
pub const CORE_TEXTS: &[&str] = &[
    // Kinds of objects, as folder names and in questions.
    mark("Tables"), mark("Views"), mark("Materialized Views"), mark("Stored Procedures"), mark("Functions"), mark("Triggers"),
    mark("Events"), mark("Packages"), mark("Sequences"), mark("Synonyms"), mark("Types"), mark("Schemas"),
    mark("table"), mark("view"), mark("materialized view"), mark("procedure"), mark("function"), mark("trigger"), mark("event"),
    mark("package"), mark("sequence"), mark("synonym"), mark("type"), mark("database"), mark("schema"), mark("column"),
    mark("index"), mark("foreign key"),
    // Maintenance.
    mark("Vacuum"), mark("Vacuum and analyze"), mark("Analyze"), mark("Reindex"), mark("Update statistics"),
    mark("Rebuild indexes"), mark("Reorganize indexes"), mark("Check table"), mark("Vacuum database"), mark("Integrity check"),
    mark("Foreign key check"), mark("Gather statistics"), mark("Check"), mark("Optimize"), mark("Repair"),
    // Charts.
    mark("Column"), mark("Bar (horizontal)"), mark("Line"), mark("Area"), mark("Scatter"), mark("Pie"), mark("Donut"),
    mark("Single value"), mark("None"), mark("Sum"), mark("Average"), mark("Count"), mark("Minimum"), mark("Maximum"),
    mark("Automatic"), mark("Label A \u{2192} Z"), mark("Label Z \u{2192} A"), mark("Value, smallest first"),
    mark("Value, largest first"),
    // Grid filters.
    mark("contains"), mark("starts with"), mark("ends with"), mark("is NULL"), mark("is not NULL"),
    // Export and import.
    mark("SQL INSERT statements"), mark("Markdown table"), mark("HTML table"), mark("Insert"), mark("Insert new rows only"),
    mark("Replace existing rows"), mark("Insert or update existing rows"), mark("Append"), mark("Truncate first"),
    mark("Drop and recreate"), mark("Skip"),
    // Scheduled jobs and their mail.
    mark("Backup"), mark("Data synchronization"), mark("Schema synchronization"), mark("Import"), mark("SQL report"),
    mark("Never"), mark("Only on error"), mark("Always"), mark("Only when the query returns rows"), mark("No date"),
    // Data search.
    mark("Text (char, text, enum, set, json)"), mark("Numbers"), mark("Date and time"), mark("Binary (blob, binary, bit)"),
    mark("Other (spatial, arrays, ...)"),
];
