//! Values too large for a SQL literal. A statement that carries one becomes a
//! PL/SQL block that builds the LOB piece by piece. Each piece goes through a
//! variable: the server takes seconds to fold `HEXTORAW` of a long literal.

use std::fmt::Write as _;

use crate::db::Cell;
use crate::engine::Dialect;

/// The longest text and raw value one SQL literal holds, in bytes.
const TEXT_LITERAL: usize = 4000;
const RAW_LITERAL: usize = 2000;
/// Characters and bytes appended per line of a block.
const TEXT_PIECE: usize = 2000;
const RAW_PIECE: usize = 16_000;

/// The large values of one statement (or one block of statements).
#[derive(Default)]
pub struct Lobs {
    declare: String,
    fill: String,
    count: usize,
}

impl Lobs {
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    fn variable(&mut self, kind: &str) -> String {
        self.count += 1;
        let name = format!("sv_lob{}", self.count);
        let _ = writeln!(self.declare, "  {name} {kind};");
        let _ = writeln!(self.fill, "  DBMS_LOB.CREATETEMPORARY({name}, TRUE);");
        if self.count == 1 {
            self.declare.push_str("  sv_piece VARCHAR2(32767);\n");
        }
        name
    }

    /// The literal of a value, or the name of the variable that will hold it.
    pub fn literal(&mut self, cell: &Cell, numeric: bool) -> String {
        match cell {
            Cell::Text(s) if s.len() > TEXT_LITERAL => {
                let name = self.variable("CLOB");
                let mut rest = s.as_str();
                while !rest.is_empty() {
                    let end = rest.char_indices().nth(TEXT_PIECE).map_or(rest.len(), |(i, _)| i);
                    let (piece, tail) = rest.split_at(end);
                    let piece = Dialect::Oracle.quote_literal(piece);
                    let _ = writeln!(self.fill, "  sv_piece := {piece};\n  DBMS_LOB.APPEND({name}, TO_CLOB(sv_piece));");
                    rest = tail;
                }
                name
            }
            Cell::Bytes(b) if b.len() > RAW_LITERAL => {
                let name = self.variable("BLOB");
                for piece in b.chunks(RAW_PIECE) {
                    let hex: String = piece.iter().map(|x| format!("{x:02x}")).collect();
                    let _ =
                        writeln!(self.fill, "  sv_piece := '{hex}';\n  DBMS_LOB.WRITEAPPEND({name}, {}, HEXTORAW(sv_piece));", piece.len());
                }
                name
            }
            _ => Dialect::Oracle.literal(cell, numeric),
        }
    }

    /// The block around `statements` (each without its `;`), or `None` when
    /// every value fitted in a literal.
    fn block(&self, statements: &[String]) -> Option<String> {
        if self.is_empty() {
            return None;
        }
        let body: String = statements.iter().map(|s| format!("  {s};\n")).collect();
        Some(format!("DECLARE\n{}BEGIN\n{}{body}END;", self.declare, self.fill))
    }

    /// One statement: as it is, or inside its block.
    pub fn wrap(self, statement: String) -> String {
        self.block(std::slice::from_ref(&statement)).unwrap_or(statement)
    }

    /// Several statements as one block.
    pub fn wrap_all(self, statements: Vec<String>) -> String {
        self.block(&statements).unwrap_or_else(|| {
            let body: String = statements.iter().map(|s| format!("  {s};\n")).collect();
            format!("BEGIN\n{body}END;")
        })
    }
}

/// How a statement ends in a script: blocks with a `/` line, others with `;`.
pub fn terminated(statement: &str) -> String {
    let block = (statement.starts_with("DECLARE\n") || statement.starts_with("BEGIN\n")) && statement.ends_with("END;");
    if block {
        format!("{statement}\n/")
    } else {
        format!("{statement};")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn large_values_become_a_block() {
        let mut lobs = Lobs::default();
        assert_eq!(lobs.literal(&Cell::Text("x".into()), false), "'x'");
        assert!(lobs.is_empty());
        let text = lobs.literal(&Cell::Text("é'".repeat(3000)), false);
        let raw = lobs.literal(&Cell::Bytes(vec![7; 40_000]), false);
        assert_eq!((text.as_str(), raw.as_str()), ("sv_lob1", "sv_lob2"));
        let sql = lobs.wrap(format!("INSERT INTO t VALUES ({text}, {raw})"));
        assert!(sql.starts_with("DECLARE\n  sv_lob1 CLOB;\n  sv_piece VARCHAR2(32767);\n  sv_lob2 BLOB;\nBEGIN\n"), "{sql}");
        assert_eq!(sql.matches("DBMS_LOB.APPEND(sv_lob1").count(), 3);
        assert_eq!(sql.matches("DBMS_LOB.WRITEAPPEND(sv_lob2").count(), 3);
        assert!(terminated(&sql).ends_with("END;\n/"));
        assert_eq!(crate::engine::oracle::split(&terminated(&sql)).len(), 1);
        assert_eq!(terminated("SELECT 1 FROM dual"), "SELECT 1 FROM dual;");
    }
}
