//! The query tab's side of the assistant panel.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use sqlvanta_core::assist::{explainable, read_plan};
use sqlvanta_core::engine::Session;

use super::QueryTab;
use crate::tabs::assist::{Host, Panel};
use crate::tabs::AppCtx;

impl Host for QueryTab {
    fn id(&self) -> egui::Id {
        egui::Id::unique(self.id)
    }

    fn session(&self) -> Arc<Session> {
        self.server.session.clone()
    }

    fn database(&self) -> Option<String> {
        self.database.clone()
    }

    fn statement(&self) -> String {
        self.target_sql(true).0
    }

    fn last_error(&self) -> (String, String) {
        self.outcomes.iter().find_map(|o| o.error.as_ref().map(|e| (o.sql.clone(), e.clone()))).unwrap_or_default()
    }

    fn selection(&self) -> Option<bool> {
        Some(self.editor.selection.as_ref().is_some_and(|s| !s.is_empty()))
    }

    /// At the cursor, on lines of its own, without replacing anything.
    fn insert(&mut self, code: &str) {
        // Completions of the text that was there would be out of place.
        self.editor.popup_open = false;
        self.editor.insert_block(&mut self.sql, code);
    }

    fn replace(&mut self, code: &str) {
        self.editor.popup_open = false;
        self.editor.insert(&mut self.sql, code);
    }

    fn busy(&self) -> bool {
        self.running()
    }

    fn explainable(&self, statement: &str) -> Option<String> {
        explainable(statement, self.server.session.dialect())
    }

    fn plan(&self, sql: String) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send>> {
        let session = self.server.session.clone();
        let (conn, db) = (self.conn.clone(), self.database.clone());
        // A failed EXPLAIN would spoil an open transaction on PostgreSQL.
        let own = !self.txn.open;
        Box::pin(async move {
            if own {
                if let Some(c) = conn.lock().await.as_mut() {
                    return read_plan(c, &sql).await;
                }
            }
            let mut c = session.conn().await.map_err(|e| e.to_string())?;
            if let Some(d) = &db {
                let _ = c.use_database(d).await;
            }
            read_plan(&mut c, &sql).await
        })
    }
}

impl QueryTab {
    /// Draw the panel at the right of `full` and return what is left of it.
    pub(super) fn assistant_split(&mut self, ui: &mut egui::Ui, full: egui::Rect, ctx: &mut AppCtx) -> egui::Rect {
        let mut panel: Panel = std::mem::take(&mut self.assist);
        let left = panel.split(self, ui, full, ctx);
        self.assist = panel;
        left
    }
}
