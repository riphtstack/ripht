use std::sync::PoisonError;

use crate::app::App;
use crate::ast::ProjectIndex;
use crate::{Result, SourceEngine};

/// Whether to reuse a matching source snapshot or rebuild it from disk.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum IndexRefresh {
    /// Reuse the cached snapshot when its files and project descriptor match.
    #[default]
    Reuse,
    /// Rebuild the snapshot even when the files are unchanged.
    Rebuild,
}

impl App {
    /// Indexes the project's PHP source with the default traversal policy.
    pub fn index(&self) -> Result<ProjectIndex> {
        self.index_with(IndexRefresh::Reuse)
    }

    /// Indexes the project's PHP source with an explicit refresh policy.
    pub fn index_with(&self, refresh: IndexRefresh) -> Result<ProjectIndex> {
        let engine = {
            let mut cached = self.source.lock().unwrap_or_else(PoisonError::into_inner);
            match cached.as_ref().filter(|engine| engine.is_current_process()) {
                Some(engine) => engine.clone(),
                None => {
                    let engine = SourceEngine::builder().build()?;
                    *cached = Some(engine.clone());
                    engine
                }
            }
        };

        let descriptor = Some(self.fingerprint().as_str());
        let index = match refresh {
            IndexRefresh::Reuse => engine.index(self.root(), false, descriptor)?,
            IndexRefresh::Rebuild => engine.refresh_index(self.root(), false, descriptor)?,
        };
        Ok(index)
    }
}
