use std::sync::Arc;

use ekapkgs_update::database::Database;

use crate::review::Portal;

/// Shared application state
#[derive(Clone)]
pub struct AppState {
    pub db: Database,
    /// The review portal, when configured (GitHub App with a client secret
    /// and a public URL).
    pub portal: Option<Arc<Portal>>,
}

impl AppState {
    pub fn new(db: Database) -> Self {
        Self { db, portal: None }
    }

    pub fn with_portal(db: Database, portal: Arc<Portal>) -> Self {
        Self {
            db,
            portal: Some(portal),
        }
    }
}
